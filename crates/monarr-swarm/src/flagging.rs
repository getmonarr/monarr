//! Bad-upload flagging, cryptographic/probe [`ManifestMismatchProof`],
//! anti-brigading cross-subtree/cross-subnet `SoftQuarantine`, strike-free
//! `Self-Retract`, C4-locked uploader-fee-funded arbitration, and signed
//! [`ReleaseTombstone`] issuance clearing snatcher HnR obligations.
//!
//! All `mBP` ledger transitions reuse `monarr-swarm-econ::flagging` and
//! `monarr-swarm-econ::ledger` inside a single `BEGIN IMMEDIATE` SQLite
//! transaction alongside `swarm_flags`, `swarm_member_state`, and
//! `swarm_obligations` updates (`SUM(delta_mbp) == 0`).

use std::collections::{BTreeMap, BTreeSet};
use std::net::IpAddr;
use std::path::{Component, Path};

use chrono::{TimeZone, Utc};
use monarr_core::{MonarrError, Result};
use monarr_swarm_crypto::SwarmSigningKey;
use monarr_swarm_econ::flagging::{
    FlagEvidence, FlagRecord, FlagVerdict, FlaggingEngine, MemberFlagHistory, ReleaseFlagState,
    ReleaseFlags, ResolveFlagOutcome, SelfRetractOutcome, SubmitFlagOutcome, PATROL_CAP_30D_MBP,
    REJECTED_FLAG_WINDOW_SECS, SELF_RETRACT_FREE_LIMIT_90D, SELF_RETRACT_WINDOW_SECS,
    SENTINEL_EXEMPTION_SUSPEND_SECS, SENTINEL_MAX_OPEN_FLAGS, UPLOAD_PREFLIGHT_MIN_MBP,
};
use monarr_swarm_econ::ledger::{AccountId, Ledger, FLAG_BOND_MBP};
use monarr_swarm_econ::requests::{select_arbitrators, ArbitratorCandidate};
use monarr_swarm_econ::{MemberId, Rank, SubnetPrefix, SECS_PER_DAY};
use rusqlite::{params, OptionalExtension, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest as Sha2Digest, Sha256};

use crate::catalog::{ReleaseManifest, ReleaseTombstone, ReleaseTombstonePayload};
use crate::db::{SwarmCatalogDb, SwarmDb};
use crate::requests::{
    account_balance_in_tx, epoch_day_from_secs, hydrate_ledger_account, is_blocked_executable_name,
    map_econ_err, normalize_audio_codec, normalize_container, normalize_video_codec,
    persist_new_ledger_txs, rfc3339_to_secs, secs_to_rfc3339, validate_hex40, validate_hex64,
    validate_id,
};

/// Specific pure-data discrepancy contradicting a signed [`ReleaseManifest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MismatchKind {
    RawInfoSha256 {
        expected: String,
        actual: String,
    },
    InfoHashV1 {
        expected: String,
        actual: String,
    },
    InfoHashV2 {
        expected: String,
        actual: String,
    },
    FilePiecesRoot {
        file_index: usize,
        rel_path: String,
        expected: String,
        actual: String,
    },
    FileLength {
        file_index: usize,
        rel_path: String,
        expected: u64,
        actual: u64,
    },
    Container {
        expected: String,
        actual: String,
    },
    VideoCodec {
        expected: String,
        actual: String,
    },
    AudioCodec {
        expected: String,
        actual: String,
    },
    ExecutableFilePresent {
        rel_path: String,
    },
}

/// Pure-data proof contradicting a signed [`ReleaseManifest`] (triggers instant `SoftQuarantine`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestMismatchProof {
    pub info_hash_v1: String,
    pub manifest_sha256: String,
    pub kind: MismatchKind,
}

impl ManifestMismatchProof {
    /// Verify proof structurally against the signed [`ReleaseManifest`] so forged
    /// mismatches (`expected == actual` or wrong manifest binding) fail closed.
    pub fn verify_against_manifest(&self, manifest: &ReleaseManifest) -> Result<()> {
        let manifest_bytes = manifest.to_bounded_json()?;
        let actual_manifest_sha = hex::encode(Sha256::digest(&manifest_bytes));
        if self.manifest_sha256 != actual_manifest_sha {
            return Err(MonarrError::Policy(
                "ManifestMismatchProof manifest_sha256 does not match signed ReleaseManifest"
                    .into(),
            ));
        }
        let p = manifest.payload();
        if self.info_hash_v1 != p.info_hash_v1 {
            return Err(MonarrError::Policy(
                "ManifestMismatchProof info_hash_v1 does not match ReleaseManifest".into(),
            ));
        }
        match &self.kind {
            MismatchKind::RawInfoSha256 { expected, actual } => {
                validate_hex64(actual, "actual raw_info_sha256")?;
                if expected != &p.raw_info_sha256 || expected == actual {
                    return Err(MonarrError::Policy(
                        "invalid RawInfoSha256 mismatch proof".into(),
                    ));
                }
            }
            MismatchKind::InfoHashV1 { expected, actual } => {
                validate_hex40(actual, "actual info_hash_v1")?;
                if expected != &p.info_hash_v1 || expected == actual {
                    return Err(MonarrError::Policy(
                        "invalid InfoHashV1 mismatch proof".into(),
                    ));
                }
            }
            MismatchKind::InfoHashV2 { expected, actual } => {
                validate_hex64(actual, "actual info_hash_v2")?;
                if expected != &p.info_hash_v2 || expected == actual {
                    return Err(MonarrError::Policy(
                        "invalid InfoHashV2 mismatch proof".into(),
                    ));
                }
            }
            MismatchKind::FilePiecesRoot {
                file_index,
                rel_path,
                expected,
                actual,
            } => {
                validate_hex64(actual, "actual pieces_root")?;
                let file = p.files.get(*file_index).ok_or_else(|| {
                    MonarrError::Policy("ManifestMismatchProof file_index out of range".into())
                })?;
                if &file.rel_path != rel_path || expected != &file.pieces_root || expected == actual
                {
                    return Err(MonarrError::Policy(
                        "invalid FilePiecesRoot mismatch proof".into(),
                    ));
                }
            }
            MismatchKind::FileLength {
                file_index,
                rel_path,
                expected,
                actual,
            } => {
                let file = p.files.get(*file_index).ok_or_else(|| {
                    MonarrError::Policy("ManifestMismatchProof file_index out of range".into())
                })?;
                if &file.rel_path != rel_path || *expected != file.length || expected == actual {
                    return Err(MonarrError::Policy(
                        "invalid FileLength mismatch proof".into(),
                    ));
                }
            }
            MismatchKind::Container { expected, actual } => {
                if expected.trim().is_empty()
                    || actual.trim().is_empty()
                    || normalize_container(expected) == normalize_container(actual)
                {
                    return Err(MonarrError::Policy(
                        "invalid Container mismatch proof".into(),
                    ));
                }
                let matches_manifest_ext = p.files.iter().any(|f| {
                    f.rel_path.rsplit_once('.').is_some_and(|(_, ext)| {
                        normalize_container(ext) == normalize_container(expected)
                    })
                });
                if !matches_manifest_ext {
                    return Err(MonarrError::Policy(
                        "Container mismatch proof expected container does not match ReleaseManifest"
                            .into(),
                    ));
                }
            }
            MismatchKind::VideoCodec { expected, actual } => {
                let Some(manifest_vc) = p.mediainfo.video_codec.as_deref() else {
                    return Err(MonarrError::Policy(
                        "ReleaseManifest lacks video_codec to contradict".into(),
                    ));
                };
                if normalize_video_codec(expected) != normalize_video_codec(manifest_vc)
                    || normalize_video_codec(expected) == normalize_video_codec(actual)
                {
                    return Err(MonarrError::Policy(
                        "invalid VideoCodec mismatch proof".into(),
                    ));
                }
            }
            MismatchKind::AudioCodec { expected, actual } => {
                let Some(manifest_ac) = p.mediainfo.audio_codec.as_deref() else {
                    return Err(MonarrError::Policy(
                        "ReleaseManifest lacks audio_codec to contradict".into(),
                    ));
                };
                if normalize_audio_codec(expected) != normalize_audio_codec(manifest_ac)
                    || normalize_audio_codec(expected) == normalize_audio_codec(actual)
                {
                    return Err(MonarrError::Policy(
                        "invalid AudioCodec mismatch proof".into(),
                    ));
                }
            }
            MismatchKind::ExecutableFilePresent { rel_path } => {
                validate_safe_rel_path(rel_path)?;
                if !is_blocked_executable_name(rel_path) {
                    return Err(MonarrError::Policy(
                        "ExecutableFilePresent path is not a blocked executable extension".into(),
                    ));
                }
                if !p.files.iter().any(|f| &f.rel_path == rel_path) {
                    return Err(MonarrError::Policy(
                        "ExecutableFilePresent path does not exist in ReleaseManifest".into(),
                    ));
                }
            }
        }
        Ok(())
    }

    /// Derive a proof automatically by comparing a signed [`ReleaseManifest`] against
    /// observed `raw_info_sha256`, file tuples `(rel_path, length, pieces_root)`, or
    /// `monarr-probe` JSON. Returns `Ok(None)` when everything matches.
    pub fn derive_from_observation(
        manifest: &ReleaseManifest,
        observed_raw_info_sha256: Option<&str>,
        observed_files: &[(String, u64, String)],
        observed_probe: Option<&Value>,
    ) -> Result<Option<Self>> {
        let p = manifest.payload();
        let manifest_sha256 = hex::encode(Sha256::digest(manifest.to_bounded_json()?));

        if let Some(actual_sha) = observed_raw_info_sha256 {
            if !actual_sha.eq_ignore_ascii_case(&p.raw_info_sha256) {
                return Ok(Some(Self {
                    info_hash_v1: p.info_hash_v1.clone(),
                    manifest_sha256,
                    kind: MismatchKind::RawInfoSha256 {
                        expected: p.raw_info_sha256.clone(),
                        actual: actual_sha.to_ascii_lowercase(),
                    },
                }));
            }
        }

        for (idx, file) in p.files.iter().enumerate() {
            if is_blocked_executable_name(&file.rel_path) {
                return Ok(Some(Self {
                    info_hash_v1: p.info_hash_v1.clone(),
                    manifest_sha256,
                    kind: MismatchKind::ExecutableFilePresent {
                        rel_path: file.rel_path.clone(),
                    },
                }));
            }
            if let Some((obs_path, obs_len, obs_root)) = observed_files.get(idx) {
                if obs_path == &file.rel_path && *obs_len != file.length {
                    return Ok(Some(Self {
                        info_hash_v1: p.info_hash_v1.clone(),
                        manifest_sha256,
                        kind: MismatchKind::FileLength {
                            file_index: idx,
                            rel_path: file.rel_path.clone(),
                            expected: file.length,
                            actual: *obs_len,
                        },
                    }));
                }
                if obs_path == &file.rel_path
                    && !file.pieces_root.is_empty()
                    && !obs_root.eq_ignore_ascii_case(&file.pieces_root)
                {
                    return Ok(Some(Self {
                        info_hash_v1: p.info_hash_v1.clone(),
                        manifest_sha256,
                        kind: MismatchKind::FilePiecesRoot {
                            file_index: idx,
                            rel_path: file.rel_path.clone(),
                            expected: file.pieces_root.clone(),
                            actual: obs_root.to_ascii_lowercase(),
                        },
                    }));
                }
            }
        }

        if let Some(probe) = observed_probe {
            if let Some(streams) = probe.get("streams").and_then(Value::as_array) {
                if let Some(expected_vc) = p.mediainfo.video_codec.as_deref() {
                    if let Some(actual_vc) = streams
                        .iter()
                        .find(|s| {
                            s.get("codec_type")
                                .and_then(Value::as_str)
                                .is_some_and(|t| t.eq_ignore_ascii_case("video"))
                        })
                        .and_then(|s| s.get("codec_name"))
                        .and_then(Value::as_str)
                    {
                        if normalize_video_codec(expected_vc) != normalize_video_codec(actual_vc) {
                            return Ok(Some(Self {
                                info_hash_v1: p.info_hash_v1.clone(),
                                manifest_sha256,
                                kind: MismatchKind::VideoCodec {
                                    expected: expected_vc.to_string(),
                                    actual: actual_vc.to_string(),
                                },
                            }));
                        }
                    }
                }
                if let Some(expected_ac) = p.mediainfo.audio_codec.as_deref() {
                    if let Some(actual_ac) = streams
                        .iter()
                        .find(|s| {
                            s.get("codec_type")
                                .and_then(Value::as_str)
                                .is_some_and(|t| t.eq_ignore_ascii_case("audio"))
                        })
                        .and_then(|s| s.get("codec_name"))
                        .and_then(Value::as_str)
                    {
                        if normalize_audio_codec(expected_ac) != normalize_audio_codec(actual_ac) {
                            return Ok(Some(Self {
                                info_hash_v1: p.info_hash_v1.clone(),
                                manifest_sha256,
                                kind: MismatchKind::AudioCodec {
                                    expected: expected_ac.to_string(),
                                    actual: actual_ac.to_string(),
                                },
                            }));
                        }
                    }
                }
            }
        }
        Ok(None)
    }
}

/// Pure-data proof of malware attached to a flag (hard-blocks uploader `Self-Retract`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MalwareProof {
    pub info_hash_v1: String,
    pub detected_rel_path: String,
    pub artifact_sha256: String,
    pub detector_tag: String,
}

impl MalwareProof {
    pub fn validate(&self, expected_info_hash_v1: &str) -> Result<()> {
        validate_hex40(&self.info_hash_v1, "MalwareProof info_hash_v1")?;
        if self.info_hash_v1 != expected_info_hash_v1 {
            return Err(MonarrError::Policy(
                "MalwareProof info_hash_v1 mismatch".into(),
            ));
        }
        validate_safe_rel_path(&self.detected_rel_path)?;
        validate_hex64(&self.artifact_sha256, "MalwareProof artifact_sha256")?;
        if self.detector_tag.trim().is_empty() || self.detector_tag.len() > 64 {
            return Err(MonarrError::Policy(
                "MalwareProof detector_tag must be 1..=64 chars".into(),
            ));
        }
        Ok(())
    }
}

/// Serialized proof envelope stored in `swarm_flags.mismatch_proof_json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "proof_kind", rename_all = "snake_case")]
pub enum FlagProofEnvelope {
    ManifestMismatch(ManifestMismatchProof),
    Malware(MalwareProof),
}

/// Input parameters for submitting a bad-upload flag.
#[derive(Debug, Clone)]
pub struct SubmitFlagInput {
    pub flag_id: String,
    pub info_hash_v1: String,
    pub reporter_id: String,
    pub reporter_sponsor_id: String,
    pub reporter_subnet: SubnetPrefix,
    pub reporter_rank: Rank,
    pub reporter_is_supernode: bool,
    pub reason_code: String,
    pub evidence: FlagEvidence,
    pub mismatch_proof: Option<ManifestMismatchProof>,
    pub malware_proof: Option<MalwareProof>,
}

/// Outcome returned when submitting a flag.
#[derive(Debug, Clone)]
pub struct PersistedSubmitFlagOutcome {
    pub outcome: SubmitFlagOutcome,
    pub swap_receipt_bps: u32,
    pub catalog_state: String,
    pub quarantine_tombstone: Option<ReleaseTombstone>,
}

/// Outcome returned when an uploader executes `Self-Retract`.
#[derive(Debug, Clone)]
pub struct PersistedSelfRetractOutcome {
    pub outcome: SelfRetractOutcome,
    pub hnr_obligations_waived: usize,
    pub self_retract_count_90d: u32,
    pub tombstone: Option<ReleaseTombstone>,
}

/// Outcome returned when a `2-of-3` arbitration verdict resolves a flag.
#[derive(Debug, Clone)]
pub struct PersistedResolveFlagOutcome {
    pub outcome: ResolveFlagOutcome,
    pub catalog_state: String,
    pub hnr_obligations_waived: usize,
    pub auto_ingest_paused_reason: Option<String>,
    pub tombstone: Option<ReleaseTombstone>,
}

/// Outcome of recording a `2-of-3` flag arbitrator vote.
#[derive(Debug, Clone)]
pub enum FlagVoteOutcome {
    Pending { votes_cast: usize },
    Resolved(Box<PersistedResolveFlagOutcome>),
}

/// Read projection of a member's flagging/retract/clawback state from `swarm.db`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemberFlagStateView {
    pub member_id: String,
    pub unpaid_clawback_debt_mbp: i64,
    pub self_retract_count_90d: u32,
    pub auto_ingest_paused_reason: Option<String>,
    pub open_exempt_flags: usize,
    pub rejected_flags_30d: usize,
    pub exemption_suspended_until: Option<String>,
    pub patrol_earned_30d_mbp: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedFlagArbitration {
    arbitrators: Vec<MemberId>,
    votes: BTreeMap<MemberId, FlagVerdict>,
}

#[derive(Debug, Clone)]
struct CatalogReleaseMeta {
    uploader_id: String,
    published_at_secs: i64,
    quarantined_state: String,
    total_bytes: u64,
    log_seq: u64,
    manifest_json: String,
}

/// Runtime service enforcing bad-upload flagging, anti-brigading quarantine,
/// `Self-Retract`, and C4-locked Patrol accounting across `SwarmDb` and `SwarmCatalogDb`.
#[derive(Clone)]
pub struct SwarmFlaggingService {
    swarm_db: SwarmDb,
    catalog_db: SwarmCatalogDb,
    swarm_id_hex: String,
}

impl SwarmFlaggingService {
    pub fn new(swarm_db: SwarmDb, catalog_db: SwarmCatalogDb, swarm_id_hex: String) -> Self {
        Self {
            swarm_db,
            catalog_db,
            swarm_id_hex,
        }
    }

    pub fn swarm_db(&self) -> &SwarmDb {
        &self.swarm_db
    }

    pub fn catalog_db(&self) -> &SwarmCatalogDb {
        &self.catalog_db
    }

    /// Upload publish preflight check (C4 locked): requires `USER:{uploader} >= 200 BP`.
    pub async fn check_upload_preflight(&self, uploader_id: &str) -> Result<i64> {
        validate_id(uploader_id, "uploader_id")?;
        let bal = self
            .swarm_db
            .account_balance_mbp(format!("USER:{uploader_id}"))
            .await?;
        if bal < UPLOAD_PREFLIGHT_MIN_MBP {
            return Err(map_econ_err(
                monarr_swarm_econ::EconError::InsufficientBalance {
                    account: format!("USER:{uploader_id}"),
                    needed_mbp: UPLOAD_PREFLIGHT_MIN_MBP,
                    available_mbp: bal,
                },
            ));
        }
        Ok(bal)
    }

    /// Submit a bad-upload flag enforcing `>= 10%` `SwapReceipt` (or non-suspended
    /// `Sentinel+`/Supernode `0 BP` exemption capped at 5 open), verified
    /// `ManifestMismatchProof` / `MalwareProof`, and cross-subtree/cross-subnet `SoftQuarantine`.
    pub async fn submit_flag(
        &self,
        input: SubmitFlagInput,
        now_secs: i64,
        tombstone_signer: Option<&SwarmSigningKey>,
    ) -> Result<PersistedSubmitFlagOutcome> {
        validate_id(&input.flag_id, "flag_id")?;
        validate_hex40(&input.info_hash_v1, "info_hash_v1")?;
        validate_id(&input.reporter_id, "reporter_id")?;
        validate_id(&input.reporter_sponsor_id, "reporter_sponsor_id")?;
        validate_id(&input.reason_code, "reason_code")?;

        let rel_meta = self.load_catalog_release(&input.info_hash_v1).await?;

        let proof_json: Option<String> = match input.evidence {
            FlagEvidence::Subjective => None,
            FlagEvidence::ManifestMismatchProof => {
                let proof = input.mismatch_proof.ok_or_else(|| {
                    MonarrError::Policy(
                        "ManifestMismatchProof evidence requires mismatch_proof payload".into(),
                    )
                })?;
                let manifest =
                    ReleaseManifest::from_bounded_json(rel_meta.manifest_json.as_bytes())?;
                proof.verify_against_manifest(&manifest)?;
                Some(
                    serde_json::to_string(&FlagProofEnvelope::ManifestMismatch(proof)).map_err(
                        |e| MonarrError::Parse(format!("serialize mismatch proof: {e}")),
                    )?,
                )
            }
            FlagEvidence::MalwareProof => {
                let proof = input.malware_proof.ok_or_else(|| {
                    MonarrError::Policy(
                        "MalwareProof evidence requires malware_proof payload".into(),
                    )
                })?;
                proof.validate(&input.info_hash_v1)?;
                Some(
                    serde_json::to_string(&FlagProofEnvelope::Malware(proof))
                        .map_err(|e| MonarrError::Parse(format!("serialize malware proof: {e}")))?,
                )
            }
        };

        let now_rfc = secs_to_rfc3339(now_secs)?;
        let subnet_str = input.reporter_subnet.to_string();
        let severity_class = match input.evidence {
            FlagEvidence::Subjective => "subjective",
            FlagEvidence::ManifestMismatchProof => "manifest_mismatch",
            FlagEvidence::MalwareProof => "malware",
        };
        let flag_id = input.flag_id.clone();
        let ih = input.info_hash_v1.clone();
        let reporter_id = input.reporter_id.clone();
        let reporter_sponsor_id = input.reporter_sponsor_id.clone();
        let reporter_subnet = input.reporter_subnet.clone();
        let uploader_id = rel_meta.uploader_id.clone();
        let published_at_secs = rel_meta.published_at_secs;
        let current_cat_state = rel_meta.quarantined_state.clone();
        let total_bytes = rel_meta.total_bytes;
        let reason_code_for_db = input.reason_code.clone();

        let (outcome, swap_bps, next_cat_state) = self
            .swarm_db
            .call_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(format!("flag submit begin: {e}")))?;

                let exists: Option<i64> = tx
                    .query_row(
                        "SELECT 1 FROM swarm_flags WHERE flag_id = ?1",
                        params![flag_id],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(format!("flag dup check: {e}")))?;
                if exists.is_some() {
                    return Err(MonarrError::Policy(format!("flag '{flag_id}' already exists")));
                }

                let conflicting_sponsor: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM swarm_flags WHERE info_hash_v1 = ?1
                     AND reporter_id = ?2 AND status = 'open' AND reporter_sponsor_id != ?3)",
                    params![ih, reporter_id, reporter_sponsor_id], |r| r.get(0),
                ).map_err(|e| MonarrError::Database(format!("flag sponsor check: {e}")))?;
                if conflicting_sponsor {
                    return Err(MonarrError::Policy("conflicting sponsor for open reporter flag".into()));
                }
                let swap_bps = compute_swap_receipt_bps(&tx, &ih, &reporter_id, total_bytes)?;
                let mut engine = hydrate_flag_engine(
                    &tx,
                    &ih,
                    &uploader_id,
                    published_at_secs,
                    &current_cat_state,
                    &reporter_id,
                    now_secs,
                )?;
                let mut ledger = Ledger::new();
                // Hydrate reporter balance for non-exempt bond lock; also ensure econ preflight sees uploader balance.
                let rep_bal = account_balance_in_tx(&tx, &format!("USER:{reporter_id}"))?;
                hydrate_ledger_account(
                    &mut ledger,
                    AccountId::user(reporter_id.as_str()),
                    rep_bal,
                    now_secs,
                )?;
                let pre_len = ledger.journal().len();
                let out = engine
                    .submit_flag(
                        &mut ledger,
                        flag_id.clone(),
                        &ih,
                        MemberId::new(reporter_id.as_str()),
                        MemberId::new(reporter_sponsor_id.as_str()),
                        reporter_subnet,
                        input.reporter_rank,
                        input.reporter_is_supernode,
                        swap_bps,
                        input.evidence,
                        now_secs,
                    )
                    .map_err(map_econ_err)?;

                // Resolving a flag frees a concurrent slot, not its daily allowance.
                if out.bond_locked_mbp == 0 {
                    let cutoff = secs_to_rfc3339(now_secs.saturating_sub(SECS_PER_DAY))?;
                    let recent: i64 = tx.query_row(
                        "SELECT COUNT(*) FROM swarm_flags WHERE reporter_id = ?1
                         AND bond_mbp = 0 AND created_at > ?2",
                        params![reporter_id, cutoff], |r| r.get(0),
                    ).map_err(|e| MonarrError::Database(format!("exempt flag window: {e}")))?;
                    if recent >= SENTINEL_MAX_OPEN_FLAGS as i64 {
                        return Err(MonarrError::Policy("exempt flag daily limit reached".into()));
                    }
                }

                persist_new_ledger_txs(
                    &tx,
                    &ledger.journal()[pre_len..],
                    epoch_day_from_secs(now_secs),
                    Some(&ih),
                    &now_rfc,
                )?;

                tx.execute(
                    "INSERT INTO swarm_flags (
                        flag_id, info_hash_v1, reporter_id, reporter_sponsor_id, reporter_subnet,
                        reason_code, severity_class, mismatch_proof_json, bond_mbp, status, created_at
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 'open', ?10)",
                    params![
                        flag_id,
                        ih,
                        reporter_id,
                        reporter_sponsor_id,
                        subnet_str,
                        reason_code_for_db,
                        severity_class,
                        proof_json,
                        out.bond_locked_mbp,
                        now_rfc,
                    ],
                )
                .map_err(|e| MonarrError::Database(format!("flag insert failed: {e}")))?;

                tx.commit()
                    .map_err(|e| MonarrError::Database(format!("flag submit commit: {e}")))?;
                let next_cat_state = release_state_to_str(&out.release_state).to_string();
                Ok((out, swap_bps, next_cat_state))
            })
            .await?;

        let mut quarantine_tombstone = None;
        if rel_meta.quarantined_state == "active" && next_cat_state == "soft_quarantined" {
            self.update_catalog_state_monotonic(
                &input.info_hash_v1,
                "soft_quarantined",
                None,
                &input.reason_code,
            )
            .await?;
            if let Some(key) = tombstone_signer {
                quarantine_tombstone = Some(sign_tombstone(
                    key,
                    &self.swarm_id_hex,
                    rel_meta.log_seq,
                    &input.info_hash_v1,
                    "soft_quarantined",
                    &input.reason_code,
                    now_secs,
                )?);
            }
        }

        Ok(PersistedSubmitFlagOutcome {
            outcome,
            swap_receipt_bps: swap_bps,
            catalog_state: next_cat_state,
            quarantine_tombstone,
        })
    }

    /// Uploader `Self-Retract` (`<= 2 / 90d` strike-free, `<= 24h` post-publish OR
    /// `<= 12h` post-1st-flag, hard-blocked once `MalwareProof` is attached, `0 BP`
    /// Patrol reward, refunds open bonds, emits `ReleaseTombstone` clearing snatcher HnRs).
    pub async fn self_retract(
        &self,
        info_hash_v1: &str,
        uploader_id: &str,
        now_secs: i64,
        tombstone_signer: Option<&SwarmSigningKey>,
    ) -> Result<PersistedSelfRetractOutcome> {
        validate_hex40(info_hash_v1, "info_hash_v1")?;
        validate_id(uploader_id, "uploader_id")?;

        let rel_meta = self.load_catalog_release(info_hash_v1).await?;
        let ih = info_hash_v1.to_string();
        let up = uploader_id.to_string();
        let now_rfc = secs_to_rfc3339(now_secs)?;
        let cat_uploader = rel_meta.uploader_id.clone();
        let published_at_secs = rel_meta.published_at_secs;
        let current_cat_state = rel_meta.quarantined_state.clone();

        let (outcome, hnr_waived, retract_count_90d) = self
            .swarm_db
            .call_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(format!("self_retract begin: {e}")))?;

                let mut engine = hydrate_flag_engine(
                    &tx,
                    &ih,
                    &cat_uploader,
                    published_at_secs,
                    &current_cat_state,
                    &up,
                    now_secs,
                )?;
                let persisted_retract_count = load_self_retract_count_90d(&tx, &up, now_secs)?;
                let hist = engine
                    .member_history
                    .entry(MemberId::new(up.as_str()))
                    .or_default();
                // The engine only needs to know how many free slots are already used.
                hist.self_retracts_at.resize(
                    (persisted_retract_count as usize).min(SELF_RETRACT_FREE_LIMIT_90D),
                    now_secs,
                );

                let mut ledger = Ledger::new();
                if let Some(rel) = engine.releases.get(&ih) {
                    for f in &rel.flags {
                        if f.verdict.is_none() && f.bond_mbp > 0 {
                            let esc_bal =
                                account_balance_in_tx(&tx, &format!("ESCROW:FLAG:{}", f.flag_id))?;
                            hydrate_ledger_account(
                                &mut ledger,
                                AccountId::EscrowFlag(f.flag_id.clone()),
                                esc_bal,
                                now_secs,
                            )?;
                        }
                    }
                }
                let pre_len = ledger.journal().len();
                let out = engine
                    .self_retract(&mut ledger, &ih, &MemberId::new(up.as_str()), now_secs)
                    .map_err(map_econ_err)?;

                persist_new_ledger_txs(
                    &tx,
                    &ledger.journal()[pre_len..],
                    epoch_day_from_secs(now_secs),
                    Some(&ih),
                    &now_rfc,
                )?;

                tx.execute(
                    "UPDATE swarm_flags \
                     SET status = 'resolved', ruling = 'self_retracted', ruled_at = ?2 \
                     WHERE info_hash_v1 = ?1 AND status = 'open'",
                    params![ih, now_rfc],
                )
                .map_err(|e| MonarrError::Database(format!("self_retract flags update: {e}")))?;

                // Include retractions without flags. A unique hash also guards against
                // overlapping requests while the catalog tombstone is being recorded.
                tx.execute(
                    "INSERT INTO swarm_self_retracts(info_hash_v1, member_id, retracted_at)
                     VALUES (?1, ?2, ?3)",
                    params![ih, up, now_secs],
                )
                .map_err(|e| MonarrError::Database(format!("record self-retract: {e}")))?;
                let next_count = persisted_retract_count
                    .checked_add(1)
                    .ok_or_else(|| MonarrError::Policy("self-retract count overflow".into()))?;
                upsert_self_retract_count(&tx, &up, next_count, &now_rfc)?;
                let waived = clear_snatcher_hnr_in_tx(&tx, &ih, &now_rfc)?;

                tx.commit()
                    .map_err(|e| MonarrError::Database(format!("self_retract commit: {e}")))?;
                Ok((out, waived, next_count))
            })
            .await?;

        self.update_catalog_state_monotonic(info_hash_v1, "tombstoned", None, "self_retract")
            .await?;
        let tombstone = tombstone_signer
            .map(|key| {
                sign_tombstone(
                    key,
                    &self.swarm_id_hex,
                    rel_meta.log_seq,
                    info_hash_v1,
                    "tombstoned",
                    "self_retract",
                    now_secs,
                )
            })
            .transpose()?;

        Ok(PersistedSelfRetractOutcome {
            outcome,
            hnr_obligations_waived: hnr_waived,
            self_retract_count_90d: retract_count_90d,
            tombstone,
        })
    }

    /// Assign `3` deterministic cross-subtree, cross-`/24`/`/48` `Sentinel+`/Supernode
    /// arbitrators to an open flag (excluding both uploader and reporter subtrees/subnets).
    pub async fn assign_flag_arbitrators(
        &self,
        flag_id: &str,
        uploader_subtree: &str,
        uploader_subnet: &SubnetPrefix,
        pool: &[ArbitratorCandidate],
    ) -> Result<Vec<MemberId>> {
        validate_id(flag_id, "flag_id")?;
        validate_id(uploader_subtree, "uploader_subtree")?;
        let fid = flag_id.to_string();
        let up_sub = MemberId::new(uploader_subtree);
        let up_net = uploader_subnet.clone();
        let pool_owned = pool.to_vec();

        self.swarm_db
            .call_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(format!("flag arb begin: {e}")))?;
                let (rep_sub, rep_net_str, status): (String, String, String) = tx
                    .query_row(
                        "SELECT reporter_sponsor_id, reporter_subnet, status \
                         FROM swarm_flags WHERE flag_id = ?1",
                        params![fid],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .map_err(|e| MonarrError::Database(format!("flag arb load: {e}")))?;
                if status != "open" {
                    return Err(MonarrError::Policy(
                        "flag is not open for arbitration".into(),
                    ));
                }
                let rep_net = parse_subnet_prefix(&rep_net_str)?;
                let chosen = select_arbitrators(
                    &fid,
                    &up_sub,
                    &up_net,
                    &MemberId::new(rep_sub.as_str()),
                    &rep_net,
                    &pool_owned,
                )
                .map_err(map_econ_err)?;
                let arb_state = PersistedFlagArbitration {
                    arbitrators: chosen.clone(),
                    votes: BTreeMap::new(),
                };
                let arb_json = serde_json::to_string(&arb_state)
                    .map_err(|e| MonarrError::Parse(format!("serialize flag arbitrators: {e}")))?;
                tx.execute(
                    "UPDATE swarm_flags SET arbitrators_json = ?2 WHERE flag_id = ?1",
                    params![fid, arb_json],
                )
                .map_err(|e| MonarrError::Database(format!("flag arb update: {e}")))?;
                tx.commit()
                    .map_err(|e| MonarrError::Database(format!("flag arb commit: {e}")))?;
                Ok(chosen)
            })
            .await
    }

    /// Record an assigned arbitrator's vote; triggers atomic C4-locked resolution once
    /// `2-of-3` arbitrators reach the same verdict.
    pub async fn vote_flag(
        &self,
        flag_id: &str,
        arbitrator_id: &str,
        verdict: FlagVerdict,
        release_bp_earned_mbp: i64,
        now_secs: i64,
        tombstone_signer: Option<&SwarmSigningKey>,
    ) -> Result<FlagVoteOutcome> {
        validate_id(flag_id, "flag_id")?;
        validate_id(arbitrator_id, "arbitrator_id")?;
        if verdict == FlagVerdict::ClosedBySelfRetract {
            return Err(MonarrError::Policy(
                "ClosedBySelfRetract cannot be voted via arbitration".into(),
            ));
        }

        let fid = flag_id.to_string();
        let arb_id = MemberId::new(arbitrator_id);
        let majority = self
            .swarm_db
            .call_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(format!("flag vote begin: {e}")))?;
                let (ih, status, arb_json_opt): (String, String, Option<String>) = tx
                    .query_row(
                        "SELECT info_hash_v1, status, arbitrators_json \
                         FROM swarm_flags WHERE flag_id = ?1",
                        params![fid],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .map_err(|e| MonarrError::Database(format!("flag vote load: {e}")))?;
                if status != "open" {
                    return Err(MonarrError::Policy("flag is already resolved".into()));
                }
                let arb_json = arb_json_opt.ok_or_else(|| {
                    MonarrError::Policy("flag arbitrators have not been assigned".into())
                })?;
                let mut arb_state: PersistedFlagArbitration = serde_json::from_str(&arb_json)
                    .map_err(|e| MonarrError::Parse(format!("decode flag arbitrators: {e}")))?;
                if !arb_state.arbitrators.contains(&arb_id) {
                    return Err(MonarrError::Policy(
                        "not assigned to arbitrate this flag".into(),
                    ));
                }
                arb_state.votes.insert(arb_id, verdict);
                let updated_json = serde_json::to_string(&arb_state)
                    .map_err(|e| MonarrError::Parse(format!("encode flag arbitrators: {e}")))?;
                tx.execute(
                    "UPDATE swarm_flags SET arbitrators_json = ?2 WHERE flag_id = ?1",
                    params![fid, updated_json],
                )
                .map_err(|e| MonarrError::Database(format!("flag vote update: {e}")))?;
                tx.commit()
                    .map_err(|e| MonarrError::Database(format!("flag vote commit: {e}")))?;

                let mut tallies: BTreeMap<String, (usize, FlagVerdict)> = BTreeMap::new();
                for &v in arb_state.votes.values() {
                    let key = verdict_to_str(v).to_string();
                    let entry = tallies.entry(key).or_insert((0, v));
                    entry.0 += 1;
                }
                let won = tallies.into_values().find(|(n, _)| *n >= 2).map(|(_, v)| v);
                Ok((ih, arb_state.votes.len(), won))
            })
            .await?;

        let (info_hash_v1, votes_cast, won) = majority;
        if let Some(winning_verdict) = won {
            let resolved = self
                .resolve_flag_internal(
                    &info_hash_v1,
                    flag_id,
                    winning_verdict,
                    release_bp_earned_mbp,
                    now_secs,
                    tombstone_signer,
                )
                .await?;
            Ok(FlagVoteOutcome::Resolved(Box::new(resolved)))
        } else {
            Ok(FlagVoteOutcome::Pending { votes_cast })
        }
    }

    /// Resolve a flag after a verified `2-of-3` cross-subtree arbitration quorum.
    /// Requires `arbitrators_json` to already hold `>= 2` votes matching `verdict`.
    pub async fn resolve_flag_internal(
        &self,
        info_hash_v1: &str,
        flag_id: &str,
        verdict: FlagVerdict,
        release_bp_earned_mbp: i64,
        now_secs: i64,
        tombstone_signer: Option<&SwarmSigningKey>,
    ) -> Result<PersistedResolveFlagOutcome> {
        validate_hex40(info_hash_v1, "info_hash_v1")?;
        validate_id(flag_id, "flag_id")?;

        let rel_meta = self.load_catalog_release(info_hash_v1).await?;
        let uploader_hashes = self.list_uploader_hashes(&rel_meta.uploader_id).await?;
        let ih = info_hash_v1.to_string();
        let fid = flag_id.to_string();
        let uploader = rel_meta.uploader_id.clone();
        let published_at_secs = rel_meta.published_at_secs;
        let current_cat_state = rel_meta.quarantined_state.clone();
        let now_rfc = secs_to_rfc3339(now_secs)?;

        let (outcome, next_cat_state, hnr_waived, paused_reason) = self
            .swarm_db
            .call_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(format!("flag resolve begin: {e}")))?;

                let (reporter_id, bond_mbp, status, arb_json_opt): (
                    String,
                    i64,
                    String,
                    Option<String>,
                ) = tx
                    .query_row(
                        "SELECT reporter_id, bond_mbp, status, arbitrators_json \
                         FROM swarm_flags WHERE flag_id = ?1 AND info_hash_v1 = ?2",
                        params![fid, ih],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                    )
                    .map_err(|e| MonarrError::Database(format!("flag resolve load: {e}")))?;
                if status != "open" {
                    return Err(MonarrError::Policy("flag already resolved".into()));
                }
                let arb_json = arb_json_opt.ok_or_else(|| {
                    MonarrError::Policy(
                        "cannot resolve flag without 2-of-3 arbitration votes".into(),
                    )
                })?;
                let arb_state: PersistedFlagArbitration = serde_json::from_str(&arb_json)
                    .map_err(|e| MonarrError::Parse(format!("decode flag arbitrators: {e}")))?;
                let agreeing = arb_state.votes.values().filter(|&&v| v == verdict).count();
                if agreeing < 2 {
                    return Err(MonarrError::Policy(
                        "flag resolution requires at least 2 matching arbitrator votes".into(),
                    ));
                }

                let mut engine = hydrate_flag_engine(
                    &tx,
                    &ih,
                    &uploader,
                    published_at_secs,
                    &current_cat_state,
                    &reporter_id,
                    now_secs,
                )?;
                // Hydrate uploader's 90d HonestDefect history across all their releases.
                let defect_cutoff =
                    secs_to_rfc3339(now_secs.saturating_sub(SELF_RETRACT_WINDOW_SECS))?;
                let defect_ts =
                    load_uploader_defect_timestamps(&tx, &uploader_hashes, &defect_cutoff)?;
                engine
                    .member_history
                    .entry(MemberId::new(uploader.as_str()))
                    .or_default()
                    .defect_offenses_at = defect_ts;
                if let Some(rel) = engine.releases.get_mut(&ih) {
                    rel.release_bp_earned_mbp = release_bp_earned_mbp.max(0);
                }

                let mut ledger = Ledger::new();
                let up_bal = account_balance_in_tx(&tx, &format!("USER:{uploader}"))?;
                hydrate_ledger_account(
                    &mut ledger,
                    AccountId::user(uploader.as_str()),
                    up_bal,
                    now_secs,
                )?;
                if bond_mbp > 0 {
                    let esc_bal = account_balance_in_tx(&tx, &format!("ESCROW:FLAG:{fid}"))?;
                    hydrate_ledger_account(
                        &mut ledger,
                        AccountId::EscrowFlag(fid.clone()),
                        esc_bal,
                        now_secs,
                    )?;
                }
                let pre_len = ledger.journal().len();
                let out = engine
                    .resolve_flag(&mut ledger, &ih, &fid, verdict, now_secs)
                    .map_err(map_econ_err)?;

                persist_new_ledger_txs(
                    &tx,
                    &ledger.journal()[pre_len..],
                    epoch_day_from_secs(now_secs),
                    Some(&ih),
                    &now_rfc,
                )?;

                tx.execute(
                    "UPDATE swarm_flags SET status = 'resolved', ruling = ?2, ruled_at = ?3 \
                     WHERE flag_id = ?1",
                    params![fid, verdict_to_str(verdict), now_rfc],
                )
                .map_err(|e| MonarrError::Database(format!("flag resolve update: {e}")))?;

                if out.uploader_shortfall_debt_mbp > 0 {
                    add_unpaid_debt_in_tx(
                        &tx,
                        &uploader,
                        out.uploader_shortfall_debt_mbp,
                        &now_rfc,
                    )?;
                }

                let paused_reason = match verdict {
                    FlagVerdict::HonestDefect => {
                        let r = format!("honest_defect:{ih}:{fid}");
                        set_auto_ingest_paused_reason_in_tx(&tx, &uploader, &r, &now_rfc)?;
                        Some(r)
                    }
                    FlagVerdict::DeceptiveFraud => {
                        let r = format!("deceptive_fraud:{ih}:{fid}");
                        set_auto_ingest_paused_reason_in_tx(&tx, &uploader, &r, &now_rfc)?;
                        Some(r)
                    }
                    FlagVerdict::Malware => {
                        let r = format!("malware:{ih}:{fid}");
                        set_auto_ingest_paused_reason_in_tx(&tx, &uploader, &r, &now_rfc)?;
                        Some(r)
                    }
                    FlagVerdict::Rejected | FlagVerdict::ClosedBySelfRetract => None,
                };

                let waived = if out.hnr_waived {
                    clear_snatcher_hnr_in_tx(&tx, &ih, &now_rfc)?
                } else {
                    0
                };

                tx.commit()
                    .map_err(|e| MonarrError::Database(format!("flag resolve commit: {e}")))?;

                let next_cat_state = release_state_to_str(&out.release_state).to_string();
                Ok((out, next_cat_state, waived, paused_reason))
            })
            .await?;

        // Defense in depth: catalog tombstone transitions are strictly monotonic (`tombstoned` is terminal).
        let reason_str = verdict_to_str(verdict);
        self.update_catalog_state_monotonic(info_hash_v1, &next_cat_state, None, reason_str)
            .await?;
        let final_cat_state = self
            .load_catalog_release(info_hash_v1)
            .await?
            .quarantined_state;

        let tombstone = if matches!(
            outcome.release_state,
            ReleaseFlagState::Tombstoned { .. } | ReleaseFlagState::SoftQuarantined { .. }
        ) {
            tombstone_signer
                .map(|key| {
                    sign_tombstone(
                        key,
                        &self.swarm_id_hex,
                        rel_meta.log_seq,
                        info_hash_v1,
                        &final_cat_state,
                        reason_str,
                        now_secs,
                    )
                })
                .transpose()?
        } else {
            None
        };

        Ok(PersistedResolveFlagOutcome {
            outcome,
            catalog_state: final_cat_state,
            hnr_obligations_waived: hnr_waived,
            auto_ingest_paused_reason: paused_reason,
            tombstone,
        })
    }

    /// Read persisted member flagging/clawback/retract/auto-ingest state.
    pub async fn member_state(
        &self,
        member_id: &str,
        now_secs: i64,
    ) -> Result<MemberFlagStateView> {
        validate_id(member_id, "member_id")?;
        let mid = member_id.to_string();
        self.swarm_db
            .call_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Deferred)
                    .map_err(|e| MonarrError::Database(format!("member state begin: {e}")))?;
                let (debt, paused): (i64, Option<String>) = tx
                    .query_row(
                        "SELECT unpaid_clawback_debt_mbp, auto_ingest_paused_reason \
                         FROM swarm_member_state WHERE member_id = ?1",
                        params![mid],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(format!("member state query: {e}")))?
                    .unwrap_or((0, None));
                let retracts = load_self_retract_count_90d(&tx, &mid, now_secs)?;
                let hist = load_member_flag_history(&tx, &mid, now_secs)?;
                let patrol_used = hist.patrol_used_30d(now_secs).clamp(0, PATROL_CAP_30D_MBP);
                let susp_rfc = hist
                    .exemption_suspended_until
                    .map(secs_to_rfc3339)
                    .transpose()?;
                Ok(MemberFlagStateView {
                    member_id: mid,
                    unpaid_clawback_debt_mbp: debt,
                    self_retract_count_90d: retracts,
                    auto_ingest_paused_reason: paused,
                    open_exempt_flags: hist.open_exempt_flags,
                    rejected_flags_30d: hist.rejected_flags_at.len(),
                    exemption_suspended_until: susp_rfc,
                    patrol_earned_30d_mbp: patrol_used,
                })
            })
            .await
    }

    /// Expose flag bond constant (`100 BP`) for HFE 2-phase confirmation previews.
    pub const fn snatcher_flag_bond_mbp() -> i64 {
        FLAG_BOND_MBP
    }

    async fn load_catalog_release(&self, info_hash_v1: &str) -> Result<CatalogReleaseMeta> {
        let ih = info_hash_v1.to_string();
        self.catalog_db
            .call_conn(move |conn| {
                let row = conn
                    .query_row(
                        "SELECT uploader_id, published_at, quarantined_state, total_bytes, \
                                log_seq, manifest_json \
                         FROM catalog_releases WHERE info_hash_v1 = ?1",
                        params![ih],
                        |r| {
                            Ok((
                                r.get::<_, String>(0)?,
                                r.get::<_, String>(1)?,
                                r.get::<_, String>(2)?,
                                r.get::<_, i64>(3)?,
                                r.get::<_, i64>(4)?,
                                r.get::<_, String>(5)?,
                            ))
                        },
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(format!("catalog release load: {e}")))?
                    .ok_or_else(|| {
                        MonarrError::Policy(format!("catalog release '{ih}' not found"))
                    })?;
                Ok(CatalogReleaseMeta {
                    uploader_id: row.0,
                    published_at_secs: rfc3339_to_secs(&row.1)?,
                    quarantined_state: row.2,
                    total_bytes: u64::try_from(row.3.max(0)).unwrap_or(0),
                    log_seq: u64::try_from(row.4.max(1)).unwrap_or(1),
                    manifest_json: row.5,
                })
            })
            .await
    }

    async fn list_uploader_hashes(&self, uploader_id: &str) -> Result<Vec<String>> {
        let up = uploader_id.to_string();
        self.catalog_db
            .call_conn(move |conn| {
                let mut stmt = conn
                    .prepare("SELECT info_hash_v1 FROM catalog_releases WHERE uploader_id = ?1")
                    .map_err(|e| MonarrError::Database(format!("uploader hashes prep: {e}")))?;
                let rows = stmt
                    .query_map(params![up], |r| r.get::<_, String>(0))
                    .map_err(|e| MonarrError::Database(format!("uploader hashes query: {e}")))?;
                let mut out = Vec::new();
                for r in rows {
                    out.push(r.map_err(|e| MonarrError::Database(format!("hash row: {e}")))?);
                }
                Ok(out)
            })
            .await
    }

    /// Monotonic catalog state update: `tombstoned` is terminal and NEVER reverted.
    async fn update_catalog_state_monotonic(
        &self,
        info_hash_v1: &str,
        next_state: &str,
        tombstoned_by_hash: Option<String>,
        reason_code: &str,
    ) -> Result<()> {
        let ih = info_hash_v1.to_string();
        let state = next_state.to_string();
        let reason = reason_code.to_string();
        self.catalog_db
            .call_conn(move |conn| {
                if state == "tombstoned" {
                    conn.execute(
                        "UPDATE catalog_releases \
                         SET quarantined_state = 'tombstoned', tombstoned_by_hash = ?2, tombstone_reason = ?3 \
                         WHERE info_hash_v1 = ?1",
                        params![ih, tombstoned_by_hash, reason],
                    )
                    .map_err(|e| MonarrError::Database(format!("catalog tombstone update: {e}")))?;
                } else {
                    conn.execute(
                        "UPDATE catalog_releases \
                         SET quarantined_state = ?2, tombstone_reason = ?3 \
                         WHERE info_hash_v1 = ?1 AND quarantined_state != 'tombstoned'",
                        params![ih, state, reason],
                    )
                    .map_err(|e| MonarrError::Database(format!("catalog state update: {e}")))?;
                }
                Ok(())
            })
            .await
    }
}

fn sign_tombstone(
    key: &SwarmSigningKey,
    swarm_id_hex: &str,
    log_seq: u64,
    info_hash_v1: &str,
    quarantined_state: &str,
    reason_code: &str,
    now_secs: i64,
) -> Result<ReleaseTombstone> {
    let issued_at = Utc
        .timestamp_opt(now_secs, 0)
        .single()
        .ok_or_else(|| MonarrError::Policy("tombstone timestamp out of range".into()))?;
    ReleaseTombstone::sign(
        key,
        swarm_id_hex,
        ReleaseTombstonePayload {
            log_seq: log_seq.max(1),
            info_hash_v1: info_hash_v1.to_string(),
            quarantined_state: quarantined_state.to_string(),
            tombstoned_by_hash: None,
            reason_code: reason_code.to_string(),
            issued_at,
        },
    )
}

fn compute_swap_receipt_bps(
    tx: &Transaction<'_>,
    info_hash_v1: &str,
    downloader_id: &str,
    total_bytes: u64,
) -> Result<u32> {
    if total_bytes == 0 {
        return Ok(0);
    }
    let downloaded: i64 = tx
        .query_row(
            "SELECT COALESCE(SUM(max_bytes), 0) FROM (
                SELECT MAX(cumulative_bytes) AS max_bytes
                FROM swarm_swap_receipts
                WHERE info_hash_v1 = ?1 AND downloader_id = ?2
                GROUP BY uploader_id, session_nonce
             )",
            params![info_hash_v1, downloader_id],
            |r| r.get(0),
        )
        .map_err(|e| MonarrError::Database(format!("swap receipt bps query: {e}")))?;
    let dl_u128 = u128::from(u64::try_from(downloaded.max(0)).unwrap_or(0));
    let total_u128 = u128::from(total_bytes);
    let bps = dl_u128
        .saturating_mul(10_000)
        .checked_div(total_u128)
        .unwrap_or(0)
        .min(10_000);
    Ok(bps as u32)
}

fn hydrate_flag_engine(
    tx: &Transaction<'_>,
    info_hash_v1: &str,
    uploader_id: &str,
    published_at_secs: i64,
    current_cat_state: &str,
    active_member_id: &str,
    now_secs: i64,
) -> Result<FlaggingEngine> {
    let mut engine = FlaggingEngine::new();
    let mut stmt = tx
        .prepare(
            "SELECT flag_id, reporter_id, reporter_sponsor_id, reporter_subnet, \
                    severity_class, bond_mbp, created_at, ruling \
             FROM swarm_flags WHERE info_hash_v1 = ?1 ORDER BY created_at ASC, flag_id ASC",
        )
        .map_err(|e| MonarrError::Database(format!("hydrate flags prep: {e}")))?;
    let rows = stmt
        .query_map(params![info_hash_v1], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, i64>(5)?,
                r.get::<_, String>(6)?,
                r.get::<_, Option<String>>(7)?,
            ))
        })
        .map_err(|e| MonarrError::Database(format!("hydrate flags query: {e}")))?;
    let mut flags = Vec::new();
    for r in rows {
        let (fid, rep, sponsor, subnet_s, sev, bond, created_rfc, ruling_opt) =
            r.map_err(|e| MonarrError::Database(format!("hydrate flag row: {e}")))?;
        let evidence = match sev.as_str() {
            "manifest_mismatch" => FlagEvidence::ManifestMismatchProof,
            "malware" => FlagEvidence::MalwareProof,
            _ => FlagEvidence::Subjective,
        };
        let verdict = ruling_opt.as_deref().and_then(str_to_verdict);
        flags.push(FlagRecord {
            flag_id: fid,
            infohash: info_hash_v1.to_string(),
            flagger: MemberId::new(rep),
            flagger_subtree: MemberId::new(sponsor),
            flagger_subnet: parse_subnet_prefix(&subnet_s)?,
            flagger_is_sentinel_plus: bond == 0,
            bond_mbp: bond,
            evidence,
            filed_at: rfc3339_to_secs(&created_rfc)?,
            verdict,
        });
    }
    let state = match current_cat_state {
        "tombstoned" => ReleaseFlagState::Tombstoned {
            at: now_secs,
            hnr_waived: true,
            self_retracted: false,
        },
        "soft_quarantined" => ReleaseFlagState::SoftQuarantined { at: now_secs },
        _ => ReleaseFlagState::Active,
    };
    engine.releases.insert(
        info_hash_v1.to_string(),
        ReleaseFlags {
            infohash: info_hash_v1.to_string(),
            uploader: MemberId::new(uploader_id),
            published_at: published_at_secs,
            release_bp_earned_mbp: 0,
            state,
            flags,
        },
    );
    let hist = load_member_flag_history(tx, active_member_id, now_secs)?;
    engine
        .member_history
        .insert(MemberId::new(active_member_id), hist);
    Ok(engine)
}

fn load_member_flag_history(
    tx: &Transaction<'_>,
    member_id: &str,
    now_secs: i64,
) -> Result<MemberFlagHistory> {
    let open_exempt_flags: i64 = tx
        .query_row(
            "SELECT COUNT(*) FROM swarm_flags \
             WHERE reporter_id = ?1 AND status = 'open' AND bond_mbp = 0",
            params![member_id],
            |r| r.get(0),
        )
        .map_err(|e| MonarrError::Database(format!("open exempt count: {e}")))?;

    let susp_cutoff_rfc =
        secs_to_rfc3339(now_secs.saturating_sub(SENTINEL_EXEMPTION_SUSPEND_SECS))?;
    let rej_cutoff_secs = now_secs.saturating_sub(REJECTED_FLAG_WINDOW_SECS);
    let mut rej_stmt = tx
        .prepare(
            "SELECT ruled_at FROM swarm_flags \
             WHERE reporter_id = ?1 AND ruling = 'rejected' AND ruled_at >= ?2 \
             ORDER BY ruled_at ASC",
        )
        .map_err(|e| MonarrError::Database(format!("rejected flags prep: {e}")))?;
    let rej_rows = rej_stmt
        .query_map(params![member_id, susp_cutoff_rfc], |r| {
            r.get::<_, String>(0)
        })
        .map_err(|e| MonarrError::Database(format!("rejected flags query: {e}")))?;
    let mut rejected_60d = Vec::new();
    for r in rej_rows {
        let ts_s = r.map_err(|e| MonarrError::Database(format!("rejected row: {e}")))?;
        rejected_60d.push(rfc3339_to_secs(&ts_s)?);
    }
    let exemption_suspended_until = if rejected_60d.len() >= 2 {
        rejected_60d
            .last()
            .map(|&t| t.saturating_add(SENTINEL_EXEMPTION_SUSPEND_SECS))
            .filter(|&until| until > now_secs)
    } else {
        None
    };
    let rejected_flags_at: Vec<i64> = rejected_60d
        .into_iter()
        .filter(|&t| t >= rej_cutoff_secs)
        .collect();

    // Compute exact net Patrol rewards (`USER:{member}` sum minus refunded `ESCROW:FLAG` bond) over 30d.
    let patrol_cutoff_rfc = secs_to_rfc3339(now_secs.saturating_sub(30 * SECS_PER_DAY))?;
    let user_acct = format!("USER:{member_id}");
    let mut p_stmt = tx
        .prepare(
            "SELECT t.created_at,
                    COALESCE((SELECT SUM(l1.delta_mbp) FROM swarm_ledger_legs l1
                              WHERE l1.tx_id = t.tx_id AND l1.account_id = ?1 AND l1.delta_mbp > 0), 0),
                    COALESCE((SELECT -SUM(l2.delta_mbp) FROM swarm_ledger_legs l2
                              WHERE l2.tx_id = t.tx_id AND l2.account_id LIKE 'ESCROW:FLAG:%' AND l2.delta_mbp < 0), 0)
             FROM swarm_ledger_tx t
             WHERE t.kind IN ('FlagUpheldDefect', 'FlagUpheldFraud')
               AND t.created_at >= ?2
               AND EXISTS (SELECT 1 FROM swarm_ledger_legs l3
                           WHERE l3.tx_id = t.tx_id AND l3.account_id = ?1 AND l3.delta_mbp > 0)",
        )
        .map_err(|e| MonarrError::Database(format!("patrol 30d prep: {e}")))?;
    let p_rows = p_stmt
        .query_map(params![user_acct, patrol_cutoff_rfc], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })
        .map_err(|e| MonarrError::Database(format!("patrol 30d query: {e}")))?;
    let mut patrol_earned_30d = Vec::new();
    for r in p_rows {
        let (ts_s, gross_in, bond_refund) =
            r.map_err(|e| MonarrError::Database(format!("patrol row: {e}")))?;
        let net_patrol = gross_in.saturating_sub(bond_refund).max(0);
        if net_patrol > 0 {
            patrol_earned_30d.push((rfc3339_to_secs(&ts_s)?, net_patrol));
        }
    }

    Ok(MemberFlagHistory {
        open_exempt_flags: usize::try_from(open_exempt_flags.max(0)).unwrap_or(0),
        rejected_flags_at,
        exemption_suspended_until,
        self_retracts_at: Vec::new(),
        defect_offenses_at: Vec::new(),
        patrol_earned_30d,
    })
}

fn load_uploader_defect_timestamps(
    tx: &Transaction<'_>,
    hashes: &[String],
    cutoff_rfc: &str,
) -> Result<Vec<i64>> {
    if hashes.is_empty() {
        return Ok(Vec::new());
    }
    let hash_set: BTreeSet<&str> = hashes.iter().map(String::as_str).collect();
    let mut stmt = tx
        .prepare(
            "SELECT info_hash_v1, ruled_at FROM swarm_flags \
             WHERE ruling = 'honest_defect' AND ruled_at >= ?1",
        )
        .map_err(|e| MonarrError::Database(format!("defect hist prep: {e}")))?;
    let rows = stmt
        .query_map(params![cutoff_rfc], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })
        .map_err(|e| MonarrError::Database(format!("defect hist query: {e}")))?;
    let mut out = Vec::new();
    for r in rows {
        let (ih, ts_s) = r.map_err(|e| MonarrError::Database(format!("defect hist row: {e}")))?;
        if hash_set.contains(ih.as_str()) {
            out.push(rfc3339_to_secs(&ts_s)?);
        }
    }
    Ok(out)
}

fn load_self_retract_count_90d(
    tx: &Transaction<'_>,
    member_id: &str,
    now_secs: i64,
) -> Result<u32> {
    tx.query_row(
        "SELECT COALESCE(SUM(retract_count), 0) FROM swarm_self_retracts
         WHERE member_id = ?1 AND retracted_at >= ?2",
        params![member_id, now_secs.saturating_sub(SELF_RETRACT_WINDOW_SECS)],
        |r| r.get(0),
    )
    .map_err(|e| MonarrError::Database(format!("load rolling self-retract count: {e}")))
}

fn upsert_self_retract_count(
    tx: &Transaction<'_>,
    member_id: &str,
    count: u32,
    now_rfc: &str,
) -> Result<()> {
    tx.execute(
        "INSERT INTO swarm_member_state \
         (member_id, unpaid_clawback_debt_mbp, activation_proof_claimed, self_retract_count_90d, updated_at) \
         VALUES (?1, 0, 0, ?2, ?3) \
         ON CONFLICT(member_id) DO UPDATE SET \
            self_retract_count_90d = excluded.self_retract_count_90d, \
            updated_at = excluded.updated_at",
        params![member_id, i64::from(count), now_rfc],
    )
    .map_err(|e| MonarrError::Database(format!("upsert retract count: {e}")))?;
    Ok(())
}

fn add_unpaid_debt_in_tx(
    tx: &Transaction<'_>,
    member_id: &str,
    add_mbp: i64,
    now_rfc: &str,
) -> Result<()> {
    tx.execute(
        "INSERT INTO swarm_member_state \
         (member_id, unpaid_clawback_debt_mbp, activation_proof_claimed, self_retract_count_90d, updated_at) \
         VALUES (?1, ?2, 0, 0, ?3) \
         ON CONFLICT(member_id) DO UPDATE SET \
            unpaid_clawback_debt_mbp = unpaid_clawback_debt_mbp + excluded.unpaid_clawback_debt_mbp, \
            updated_at = excluded.updated_at",
        params![member_id, add_mbp, now_rfc],
    )
    .map_err(|e| MonarrError::Database(format!("add unpaid debt: {e}")))?;
    Ok(())
}

fn set_auto_ingest_paused_reason_in_tx(
    tx: &Transaction<'_>,
    member_id: &str,
    reason: &str,
    now_rfc: &str,
) -> Result<()> {
    tx.execute(
        "INSERT INTO swarm_member_state \
         (member_id, unpaid_clawback_debt_mbp, activation_proof_claimed, self_retract_count_90d, auto_ingest_paused_reason, updated_at) \
         VALUES (?1, 0, 0, 0, ?2, ?3) \
         ON CONFLICT(member_id) DO UPDATE SET \
            auto_ingest_paused_reason = excluded.auto_ingest_paused_reason, \
            updated_at = excluded.updated_at",
        params![member_id, reason, now_rfc],
    )
    .map_err(|e| MonarrError::Database(format!("set auto_ingest_paused_reason: {e}")))?;
    Ok(())
}

fn clear_snatcher_hnr_in_tx(
    tx: &Transaction<'_>,
    info_hash_v1: &str,
    now_rfc: &str,
) -> Result<usize> {
    let changed = tx
        .execute(
            "UPDATE swarm_obligations \
             SET status = 'waived_tombstone', updated_at = ?2 \
             WHERE info_hash_v1 = ?1 \
               AND status NOT IN ('cleared', 'completed', 'waived_tombstone')",
            params![info_hash_v1, now_rfc],
        )
        .map_err(|e| MonarrError::Database(format!("clear snatcher hnr failed: {e}")))?;
    Ok(changed)
}

fn parse_subnet_prefix(raw: &str) -> Result<SubnetPrefix> {
    let ip_part = raw.split('/').next().unwrap_or(raw).trim();
    let ip: IpAddr = ip_part
        .parse()
        .map_err(|e| MonarrError::Parse(format!("invalid subnet prefix '{raw}': {e}")))?;
    Ok(SubnetPrefix::from_ip(ip))
}

fn release_state_to_str(state: &ReleaseFlagState) -> &'static str {
    match state {
        ReleaseFlagState::Active => "active",
        ReleaseFlagState::SoftQuarantined { .. } => "soft_quarantined",
        ReleaseFlagState::Tombstoned { .. } => "tombstoned",
    }
}

fn verdict_to_str(verdict: FlagVerdict) -> &'static str {
    match verdict {
        FlagVerdict::HonestDefect => "honest_defect",
        FlagVerdict::DeceptiveFraud => "deceptive_fraud",
        FlagVerdict::Malware => "malware",
        FlagVerdict::Rejected => "rejected",
        FlagVerdict::ClosedBySelfRetract => "self_retracted",
    }
}

fn str_to_verdict(raw: &str) -> Option<FlagVerdict> {
    match raw {
        "honest_defect" => Some(FlagVerdict::HonestDefect),
        "deceptive_fraud" => Some(FlagVerdict::DeceptiveFraud),
        "malware" => Some(FlagVerdict::Malware),
        "rejected" => Some(FlagVerdict::Rejected),
        "self_retracted" => Some(FlagVerdict::ClosedBySelfRetract),
        _ => None,
    }
}

fn validate_safe_rel_path(rel_path: &str) -> Result<()> {
    if rel_path.is_empty()
        || rel_path.len() > 512
        || rel_path.contains('\0')
        || rel_path.contains('\\')
        || rel_path.starts_with('/')
        || rel_path.chars().any(char::is_control)
    {
        return Err(MonarrError::Policy("unsafe relative path in proof".into()));
    }
    let p = Path::new(rel_path);
    if p.is_absolute() || p.components().any(|c| !matches!(c, Component::Normal(_))) {
        return Err(MonarrError::Policy(
            "traversal path rejected in proof".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::{ManifestFileEntry, ManifestMediaInfo, ReleaseManifestPayload};
    use crate::db::{LedgerLegInput, LedgerTxInput};
    use monarr_swarm_econ::ledger::DEFECT_FEE_MBP;
    use monarr_swarm_econ::{ViolationKind, MBP_PER_BP};
    use std::fs;
    use tempfile::TempDir;

    fn open_dbs() -> (TempDir, SwarmDb, SwarmCatalogDb, SwarmSigningKey, String) {
        let dir = TempDir::new().unwrap();
        let sdb = SwarmDb::open(&dir.path().join("swarm.db")).unwrap();
        let cdb = SwarmCatalogDb::open(&dir.path().join("swarm_catalog.db")).unwrap();
        let key = SwarmSigningKey::generate().unwrap();
        let swarm_id = hex::encode([0x11; 32]);
        (dir, sdb, cdb, key, swarm_id)
    }

    fn assert_no_shm(dir: &Path) {
        for entry in fs::read_dir(dir).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().into_owned();
            assert!(!name.ends_with("-shm"), "forbidden -shm file: {name}");
        }
    }

    async fn mint_bp(db: &SwarmDb, member: &str, bp: i64, tag: &str) {
        let amt = bp * MBP_PER_BP;
        db.commit_ledger_tx(LedgerTxInput {
            tx_id: format!("tx-seed-{tag}-{member}"),
            idem_key: format!("seed:{tag}:{member}"),
            epoch_day: 19_600,
            kind: "RewardMint".to_string(),
            ref_id: Some(tag.to_string()),
            quorum_sigs_json: None,
            legs: vec![
                LedgerLegInput {
                    account_id: "SYS:TREASURY_MINT".to_string(),
                    delta_mbp: -amt,
                },
                LedgerLegInput {
                    account_id: format!("USER:{member}"),
                    delta_mbp: amt,
                },
            ],
        })
        .await
        .unwrap();
    }

    #[allow(clippy::too_many_arguments)]
    async fn seed_release(
        cdb: &SwarmCatalogDb,
        key: &SwarmSigningKey,
        swarm_id: &str,
        seq: u64,
        hash_byte: u8,
        uploader: &str,
        total_bytes: u64,
        published_at_secs: i64,
    ) -> ReleaseManifest {
        let ih1 = hex::encode([hash_byte; 20]);
        let ih2 = hex::encode([hash_byte; 32]);
        let raw_sha = hex::encode([hash_byte.wrapping_add(1); 32]);
        let root_hex = hex::encode([hash_byte.wrapping_add(2); 32]);
        let payload = ReleaseManifestPayload {
            log_seq: seq,
            info_hash_v1: ih1,
            info_hash_v2: ih2,
            raw_info_sha256: raw_sha,
            title: format!("Release.{seq}.2160p.HEVC.TrueHD.mkv"),
            clean_title: format!("release {seq}"),
            category: 2040,
            media_kind: "movie".to_string(),
            imdb_id: Some("tt1234567".to_string()),
            tmdb_id: Some(seq),
            tvdb_id: None,
            season: None,
            episode: None,
            year: Some(2025),
            mediainfo: ManifestMediaInfo {
                resolution: Some("2160p".to_string()),
                video_codec: Some("hevc".to_string()),
                hdr_format: Some("dv".to_string()),
                audio_codec: Some("truehd".to_string()),
                audio_channels: Some("7.1".to_string()),
                edition: None,
                release_group: Some("MYC".to_string()),
            },
            tags: vec!["remux".to_string()],
            total_bytes,
            piece_length: 16_384,
            private: 1,
            info_source: "MONARR-SWARM:test".to_string(),
            files: vec![ManifestFileEntry {
                rel_path: "movie.mkv".to_string(),
                length: total_bytes,
                pieces_root: root_hex,
            }],
            uploader_id: uploader.to_string(),
            published_at: Utc.timestamp_opt(published_at_secs, 0).single().unwrap(),
            is_freeleech: false,
            bounty_milli: 1_000,
            fulfills_request_id: None,
            supersedes: None,
        };
        let manifest = ReleaseManifest::sign(key, swarm_id, payload).unwrap();
        let json = String::from_utf8(manifest.to_bounded_json().unwrap()).unwrap();
        let input = manifest
            .payload()
            .to_catalog_release_input(json, manifest.publisher_sig_b64().to_string())
            .unwrap();
        cdb.upsert_release(input).await.unwrap();
        manifest
    }

    async fn insert_swap_receipt(
        db: &SwarmDb,
        ih: &str,
        downloader: &str,
        bytes: i64,
        nonce: &str,
        now_secs: i64,
    ) {
        let ts = secs_to_rfc3339(now_secs).unwrap();
        let ih = ih.to_string();
        let dl = downloader.to_string();
        let nonce = nonce.to_string();
        db.call_conn(move |conn| {
            conn.execute(
                "INSERT INTO swarm_swap_receipts (
                    receipt_id, info_hash_v1, epoch_day, uploader_id, downloader_id,
                    cumulative_bytes, piece_acc_hex, session_nonce, downloader_sig_b64,
                    subnet_bucket, credited_bytes, recorded_at
                 ) VALUES (?1, ?2, 19600, 'uploader', ?3, ?4, 'aa', ?5, 'sig', '10.0.0.0/24', ?4, ?6)",
                params![format!("rcpt-{ih}-{dl}-{nonce}"), ih, dl, bytes, nonce, ts],
            )
            .unwrap();
            Ok(())
        })
        .await
        .unwrap();
    }

    async fn insert_hnr_obligation(db: &SwarmDb, ih: &str, now_secs: i64) {
        let ts = secs_to_rfc3339(now_secs).unwrap();
        let deadline = secs_to_rfc3339(now_secs + 7 * SECS_PER_DAY).unwrap();
        let ih = ih.to_string();
        db.call_conn(move |conn| {
            conn.execute(
                "INSERT INTO swarm_obligations (
                    info_hash_v1, release_title, total_bytes, snatch_activated_at,
                    required_seed_secs, window_deadline_at, status, updated_at
                 ) VALUES (?1, 'Sample', 1000, ?2, 259200, ?3, 'active', ?2)",
                params![ih, ts, deadline],
            )
            .unwrap();
            Ok(())
        })
        .await
        .unwrap();
    }

    async fn obligation_status(db: &SwarmDb, ih: &str) -> String {
        let ih = ih.to_string();
        db.call_conn(move |conn| {
            let s: String = conn
                .query_row(
                    "SELECT status FROM swarm_obligations WHERE info_hash_v1 = ?1",
                    params![ih],
                    |r| r.get(0),
                )
                .unwrap();
            Ok(s)
        })
        .await
        .unwrap()
    }

    async fn ledger_residual(db: &SwarmDb) -> i64 {
        db.call_conn(|conn| {
            let sum: i64 = conn
                .query_row(
                    "SELECT COALESCE(SUM(delta_mbp), 0) FROM swarm_ledger_legs",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            Ok(sum)
        })
        .await
        .unwrap()
    }

    fn flag_arb_pool() -> Vec<ArbitratorCandidate> {
        vec![
            ArbitratorCandidate {
                member_id: MemberId::new("arb1"),
                rank: Rank::Sentinel,
                is_supernode: false,
                subtree_anchor: MemberId::new("st_arb1"),
                subnet: SubnetPrefix::v4(10, 101, 1),
            },
            ArbitratorCandidate {
                member_id: MemberId::new("arb2"),
                rank: Rank::Sentinel,
                is_supernode: false,
                subtree_anchor: MemberId::new("st_arb2"),
                subnet: SubnetPrefix::v4(10, 102, 1),
            },
            ArbitratorCandidate {
                member_id: MemberId::new("arb3"),
                rank: Rank::Sentinel,
                is_supernode: false,
                subtree_anchor: MemberId::new("st_arb3"),
                subnet: SubnetPrefix::v4(10, 103, 1),
            },
        ]
    }

    #[tokio::test]
    async fn flag_swap_floor_anti_brigading_and_manifest_mismatch() {
        let (dir, sdb, cdb, key, swarm_id) = open_dbs();
        let svc = SwarmFlaggingService::new(sdb.clone(), cdb.clone(), swarm_id.clone());
        let t0 = 1_750_000_000_i64;
        mint_bp(&sdb, "poor", 199, "init").await;
        mint_bp(&sdb, "uploader", 1_000, "init").await;
        mint_bp(&sdb, "snatch1", 5_000, "init").await;
        mint_bp(&sdb, "snatch2", 5_000, "init").await;

        assert!(svc.check_upload_preflight("poor").await.is_err());
        assert_eq!(
            svc.check_upload_preflight("uploader").await.unwrap(),
            1_000 * MBP_PER_BP
        );

        let m_brig = seed_release(&cdb, &key, &swarm_id, 1, 0xA1, "uploader", 1_000, t0).await;
        let ih = m_brig.payload().info_hash_v1.clone();

        // 9% SwapReceipt rejected; 10% accepted.
        insert_swap_receipt(&sdb, &ih, "snatch1", 90, "n1", t0 + 1).await;
        assert!(svc
            .submit_flag(
                SubmitFlagInput {
                    flag_id: "f-9pct".to_string(),
                    info_hash_v1: ih.clone(),
                    reporter_id: "snatch1".to_string(),
                    reporter_sponsor_id: "st_same".to_string(),
                    reporter_subnet: SubnetPrefix::v4(10, 50, 1),
                    reporter_rank: Rank::Seeder,
                    reporter_is_supernode: false,
                    reason_code: "bad_audio".to_string(),
                    evidence: FlagEvidence::Subjective,
                    mismatch_proof: None,
                    malware_proof: None,
                },
                t0 + 2,
                Some(&key),
            )
            .await
            .is_err());
        insert_swap_receipt(&sdb, &ih, "snatch1", 10, "n1-b", t0 + 3).await;
        insert_swap_receipt(&sdb, &ih, "snatch2", 100, "n2", t0 + 3).await;

        // 5 flags from 1 sponsor subtree across 5 distinct /24s -> MUST stay active (NO SoftQuarantine).
        for i in 0..5 {
            let res = svc
                .submit_flag(
                    SubmitFlagInput {
                        flag_id: format!("same-{i}"),
                        info_hash_v1: ih.clone(),
                        reporter_id: "snatch1".to_string(),
                        reporter_sponsor_id: "st_same".to_string(),
                        reporter_subnet: SubnetPrefix::v4(10, 50 + i as u8, 1),
                        reporter_rank: Rank::Seeder,
                        reporter_is_supernode: false,
                        reason_code: "subjective".to_string(),
                        evidence: FlagEvidence::Subjective,
                        mismatch_proof: None,
                        malware_proof: None,
                    },
                    t0 + 10 + i,
                    Some(&key),
                )
                .await
                .unwrap();
            assert_eq!(res.catalog_state, "active");
            assert!(res.quarantine_tombstone.is_none());
        }

        // 2nd distinct sponsor subtree + distinct /24 triggers SoftQuarantine!
        let cross = svc
            .submit_flag(
                SubmitFlagInput {
                    flag_id: "cross-1".to_string(),
                    info_hash_v1: ih.clone(),
                    reporter_id: "snatch2".to_string(),
                    reporter_sponsor_id: "st_other".to_string(),
                    reporter_subnet: SubnetPrefix::v4(10, 90, 1),
                    reporter_rank: Rank::Seeder,
                    reporter_is_supernode: false,
                    reason_code: "subjective".to_string(),
                    evidence: FlagEvidence::Subjective,
                    mismatch_proof: None,
                    malware_proof: None,
                },
                t0 + 30,
                Some(&key),
            )
            .await
            .unwrap();
        assert_eq!(cross.catalog_state, "soft_quarantined");
        assert!(cross.quarantine_tombstone.is_some());

        // ManifestMismatchProof: forged proof rejected; valid proof triggers instant SoftQuarantine.
        let m_mm = seed_release(&cdb, &key, &swarm_id, 2, 0xB2, "uploader", 2_000, t0).await;
        let ih_mm = m_mm.payload().info_hash_v1.clone();
        insert_swap_receipt(&sdb, &ih_mm, "snatch1", 200, "m1", t0 + 1).await;
        let manifest_sha = hex::encode(Sha256::digest(m_mm.to_bounded_json().unwrap()));
        let forged = ManifestMismatchProof {
            info_hash_v1: ih_mm.clone(),
            manifest_sha256: manifest_sha.clone(),
            kind: MismatchKind::Container {
                expected: "mp4".to_string(),
                actual: "avi".to_string(),
            },
        };
        assert!(svc
            .submit_flag(
                SubmitFlagInput {
                    flag_id: "mm-bad".to_string(),
                    info_hash_v1: ih_mm.clone(),
                    reporter_id: "snatch1".to_string(),
                    reporter_sponsor_id: "st_mm".to_string(),
                    reporter_subnet: SubnetPrefix::v4(10, 77, 1),
                    reporter_rank: Rank::Seeder,
                    reporter_is_supernode: false,
                    reason_code: "mismatch".to_string(),
                    evidence: FlagEvidence::ManifestMismatchProof,
                    mismatch_proof: Some(forged),
                    malware_proof: None,
                },
                t0 + 40,
                Some(&key),
            )
            .await
            .is_err());

        let valid_proof = ManifestMismatchProof::derive_from_observation(
            &m_mm,
            None,
            &[(
                "movie.mkv".to_string(),
                1_999,
                m_mm.payload().files[0].pieces_root.clone(),
            )],
            None,
        )
        .unwrap()
        .unwrap();
        let mm_out = svc
            .submit_flag(
                SubmitFlagInput {
                    flag_id: "mm-ok".to_string(),
                    info_hash_v1: ih_mm,
                    reporter_id: "snatch1".to_string(),
                    reporter_sponsor_id: "st_mm".to_string(),
                    reporter_subnet: SubnetPrefix::v4(10, 77, 1),
                    reporter_rank: Rank::Seeder,
                    reporter_is_supernode: false,
                    reason_code: "length_mismatch".to_string(),
                    evidence: FlagEvidence::ManifestMismatchProof,
                    mismatch_proof: Some(valid_proof),
                    malware_proof: None,
                },
                t0 + 41,
                Some(&key),
            )
            .await
            .unwrap();
        assert_eq!(mm_out.catalog_state, "soft_quarantined");
        let tb = mm_out.quarantine_tombstone.unwrap();
        tb.verify(&key.public_key_bytes(), &swarm_id).unwrap();
        assert_eq!(ledger_residual(&sdb).await, 0);
        assert_no_shm(dir.path());
    }

    #[tokio::test]
    async fn honest_defect_ev_minus_50_debt_pause_and_hnr_waive() {
        let (dir, sdb, cdb, key, swarm_id) = open_dbs();
        let svc = SwarmFlaggingService::new(sdb.clone(), cdb.clone(), swarm_id.clone());
        let t0 = 1_750_000_000_i64;
        mint_bp(&sdb, "uploader", 1_000, "init").await;
        mint_bp(&sdb, "snatch", 2_000, "init").await;

        let m = seed_release(&cdb, &key, &swarm_id, 1, 0xC3, "uploader", 1_000, t0).await;
        let ih = m.payload().info_hash_v1.clone();
        insert_swap_receipt(&sdb, &ih, "snatch", 200, "s1", t0 + 1).await;
        insert_hnr_obligation(&sdb, &ih, t0 + 1).await;

        let u_start = sdb
            .account_balance_mbp("USER:uploader".into())
            .await
            .unwrap();
        let s_start = sdb.account_balance_mbp("USER:snatch".into()).await.unwrap();
        let mint_start = sdb
            .account_balance_mbp("SYS:TREASURY_MINT".into())
            .await
            .unwrap();

        svc.submit_flag(
            SubmitFlagInput {
                flag_id: "hd-1".to_string(),
                info_hash_v1: ih.clone(),
                reporter_id: "snatch".to_string(),
                reporter_sponsor_id: "st_s".to_string(),
                reporter_subnet: SubnetPrefix::v4(10, 40, 1),
                reporter_rank: Rank::Seeder,
                reporter_is_supernode: false,
                reason_code: "audio_sync".to_string(),
                evidence: FlagEvidence::Subjective,
                mismatch_proof: None,
                malware_proof: None,
            },
            t0 + 10,
            None,
        )
        .await
        .unwrap();

        let arbs = svc
            .assign_flag_arbitrators(
                "hd-1",
                "st_u",
                &SubnetPrefix::v4(10, 10, 1),
                &flag_arb_pool(),
            )
            .await
            .unwrap();
        assert!(matches!(
            svc.vote_flag(
                "hd-1",
                arbs[0].as_str(),
                FlagVerdict::HonestDefect,
                0,
                t0 + 20,
                Some(&key)
            )
            .await
            .unwrap(),
            FlagVoteOutcome::Pending { votes_cast: 1 }
        ));
        let resolved = match svc
            .vote_flag(
                "hd-1",
                arbs[1].as_str(),
                FlagVerdict::HonestDefect,
                0,
                t0 + 21,
                Some(&key),
            )
            .await
            .unwrap()
        {
            FlagVoteOutcome::Resolved(r) => r,
            FlagVoteOutcome::Pending { .. } => panic!("expected resolution on 2-of-3"),
        };

        assert_eq!(resolved.catalog_state, "tombstoned");
        assert_eq!(resolved.hnr_obligations_waived, 1);
        assert_eq!(obligation_status(&sdb, &ih).await, "waived_tombstone");
        assert!(resolved.auto_ingest_paused_reason.is_some());
        let tb = resolved.tombstone.unwrap();
        tb.verify(&key.public_key_bytes(), &swarm_id).unwrap();

        let u_end = sdb
            .account_balance_mbp("USER:uploader".into())
            .await
            .unwrap();
        let s_end = sdb.account_balance_mbp("USER:snatch".into()).await.unwrap();
        let mint_end = sdb
            .account_balance_mbp("SYS:TREASURY_MINT".into())
            .await
            .unwrap();
        // Net pair EV including bond lock/refund == -50 BP; 0 BP minted!
        assert_eq!(mint_end, mint_start);
        assert_eq!((u_end - u_start) + (s_end - s_start), -50 * MBP_PER_BP);
        assert_eq!(
            sdb.account_balance_mbp("SYS:BURN_SINK".into())
                .await
                .unwrap(),
            50 * MBP_PER_BP
        );
        let st_up = svc.member_state("uploader", t0 + 30).await.unwrap();
        assert!(st_up.auto_ingest_paused_reason.is_some());
        let st_sn = svc.member_state("snatch", t0 + 30).await.unwrap();
        assert_eq!(st_sn.patrol_earned_30d_mbp, 150 * MBP_PER_BP);

        // Zero-balance uploader shortfall spills into unpaid_clawback_debt_mbp.
        let m0 = seed_release(&cdb, &key, &swarm_id, 2, 0xC4, "zero_up", 1_000, t0).await;
        let ih0 = m0.payload().info_hash_v1.clone();
        insert_swap_receipt(&sdb, &ih0, "snatch", 200, "z1", t0 + 1).await;
        svc.submit_flag(
            SubmitFlagInput {
                flag_id: "hd-zero".to_string(),
                info_hash_v1: ih0,
                reporter_id: "snatch".to_string(),
                reporter_sponsor_id: "st_s".to_string(),
                reporter_subnet: SubnetPrefix::v4(10, 40, 1),
                reporter_rank: Rank::Seeder,
                reporter_is_supernode: false,
                reason_code: "broken".to_string(),
                evidence: FlagEvidence::Subjective,
                mismatch_proof: None,
                malware_proof: None,
            },
            t0 + 40,
            None,
        )
        .await
        .unwrap();
        let arbs0 = svc
            .assign_flag_arbitrators(
                "hd-zero",
                "st_z",
                &SubnetPrefix::v4(10, 11, 1),
                &flag_arb_pool(),
            )
            .await
            .unwrap();
        let _ = svc
            .vote_flag(
                "hd-zero",
                arbs0[0].as_str(),
                FlagVerdict::HonestDefect,
                0,
                t0 + 41,
                None,
            )
            .await
            .unwrap();
        let _ = svc
            .vote_flag(
                "hd-zero",
                arbs0[1].as_str(),
                FlagVerdict::HonestDefect,
                0,
                t0 + 42,
                None,
            )
            .await
            .unwrap();
        let st_z = svc.member_state("zero_up", t0 + 43).await.unwrap();
        assert_eq!(st_z.unpaid_clawback_debt_mbp, DEFECT_FEE_MBP);
        assert_eq!(ledger_residual(&sdb).await, 0);
        assert_no_shm(dir.path());
    }

    #[tokio::test]
    async fn self_retract_blocked_on_malware_zero_patrol_and_90d_strike() {
        let (dir, sdb, cdb, key, swarm_id) = open_dbs();
        let svc = SwarmFlaggingService::new(sdb.clone(), cdb.clone(), swarm_id.clone());
        let t0 = 1_750_000_000_i64;
        mint_bp(&sdb, "uploader", 1_000, "init").await;
        mint_bp(&sdb, "snatch", 2_000, "init").await;

        let m_mal = seed_release(&cdb, &key, &swarm_id, 1, 0xD1, "uploader", 1_000, t0).await;
        let ih_mal = m_mal.payload().info_hash_v1.clone();
        insert_swap_receipt(&sdb, &ih_mal, "snatch", 500, "m1", t0 + 1).await;
        svc.submit_flag(
            SubmitFlagInput {
                flag_id: "f-mal".to_string(),
                info_hash_v1: ih_mal.clone(),
                reporter_id: "snatch".to_string(),
                reporter_sponsor_id: "st_s".to_string(),
                reporter_subnet: SubnetPrefix::v4(10, 40, 1),
                reporter_rank: Rank::Seeder,
                reporter_is_supernode: false,
                reason_code: "malware_exec".to_string(),
                evidence: FlagEvidence::MalwareProof,
                mismatch_proof: None,
                malware_proof: Some(MalwareProof {
                    info_hash_v1: ih_mal.clone(),
                    detected_rel_path: "payload.bin".to_string(),
                    artifact_sha256: "f".repeat(64),
                    detector_tag: "clamav-test".to_string(),
                }),
            },
            t0 + 10,
            Some(&key),
        )
        .await
        .unwrap();
        assert!(svc
            .self_retract(&ih_mal, "uploader", t0 + 20, Some(&key))
            .await
            .is_err());

        // Clean self-retract refunds open 100 BP bond with 0 BP Patrol reward, clears HnRs; 3rd triggers Tier-1B strike.
        for idx in 0..3u64 {
            let m = seed_release(
                &cdb,
                &key,
                &swarm_id,
                10 + idx,
                0xE0 + idx as u8,
                "uploader",
                1_000,
                t0,
            )
            .await;
            let ih = m.payload().info_hash_v1.clone();
            insert_swap_receipt(&sdb, &ih, "snatch", 200, &format!("r{idx}"), t0 + 1).await;
            insert_hnr_obligation(&sdb, &ih, t0 + 2).await;
            let s_pre = sdb.account_balance_mbp("USER:snatch".into()).await.unwrap();
            svc.submit_flag(
                SubmitFlagInput {
                    flag_id: format!("ret-f-{idx}"),
                    info_hash_v1: ih.clone(),
                    reporter_id: "snatch".to_string(),
                    reporter_sponsor_id: "st_s".to_string(),
                    reporter_subnet: SubnetPrefix::v4(10, 40, 1),
                    reporter_rank: Rank::Seeder,
                    reporter_is_supernode: false,
                    reason_code: "wrong_cut".to_string(),
                    evidence: FlagEvidence::Subjective,
                    mismatch_proof: None,
                    malware_proof: None,
                },
                t0 + 30 + idx as i64,
                None,
            )
            .await
            .unwrap();
            let ret = svc
                .self_retract(&ih, "uploader", t0 + 40 + idx as i64, Some(&key))
                .await
                .unwrap();
            let s_post = sdb.account_balance_mbp("USER:snatch".into()).await.unwrap();
            assert_eq!(s_post, s_pre); // 100 BP refunded, 0 BP Patrol reward.
            assert_eq!(ret.hnr_obligations_waived, 1);
            assert_eq!(obligation_status(&sdb, &ih).await, "waived_tombstone");
            assert!(ret.tombstone.is_some());
            if idx < 2 {
                assert_eq!(ret.outcome.strike_added, None);
            } else {
                assert_eq!(
                    ret.outcome.strike_added,
                    Some(ViolationKind::SpamOrBadUpload)
                );
                assert_eq!(ret.self_retract_count_90d, 3);
            }
        }
        let later = t0 + 43 + SELF_RETRACT_WINDOW_SECS;
        assert_eq!(
            svc.member_state("uploader", later)
                .await
                .unwrap()
                .self_retract_count_90d,
            0
        );
        let fresh = seed_release(&cdb, &key, &swarm_id, 20, 0xEF, "uploader", 1_000, later).await;
        let ret = svc
            .self_retract(&fresh.payload().info_hash_v1, "uploader", later + 1, None)
            .await
            .unwrap();
        assert_eq!(ret.outcome.strike_added, None);
        assert_eq!(ret.self_retract_count_90d, 1);
        assert_eq!(ledger_residual(&sdb).await, 0);
        assert_no_shm(dir.path());
    }

    #[tokio::test]
    async fn terminal_tombstone_fraud_malware_and_flag_brigading_suspension() {
        let (dir, sdb, cdb, key, swarm_id) = open_dbs();
        let svc = SwarmFlaggingService::new(sdb.clone(), cdb.clone(), swarm_id.clone());
        let t0 = 1_750_000_000_i64;
        mint_bp(&sdb, "uploader", 500, "init").await;
        mint_bp(&sdb, "snatch", 2_000, "init").await;

        // Malware verdict mints +300 BP Treasury Patrol and tombstones terminally.
        let m_mal = seed_release(&cdb, &key, &swarm_id, 1, 0xF1, "uploader", 1_000, t0).await;
        let ih_mal = m_mal.payload().info_hash_v1.clone();
        insert_swap_receipt(&sdb, &ih_mal, "snatch", 200, "m1", t0 + 1).await;
        insert_hnr_obligation(&sdb, &ih_mal, t0 + 1).await;
        for fid in ["mal-1", "mal-sib"] {
            svc.submit_flag(
                SubmitFlagInput {
                    flag_id: fid.to_string(),
                    info_hash_v1: ih_mal.clone(),
                    reporter_id: "sentinel1".to_string(),
                    reporter_sponsor_id: "st_sen".to_string(),
                    reporter_subnet: SubnetPrefix::v4(10, 60, 1),
                    reporter_rank: Rank::Sentinel,
                    reporter_is_supernode: false,
                    reason_code: "malware".to_string(),
                    evidence: FlagEvidence::Subjective,
                    mismatch_proof: None,
                    malware_proof: None,
                },
                t0 + 10,
                None,
            )
            .await
            .unwrap();
        }
        let arbs = svc
            .assign_flag_arbitrators(
                "mal-1",
                "st_u",
                &SubnetPrefix::v4(10, 10, 1),
                &flag_arb_pool(),
            )
            .await
            .unwrap();
        let _ = svc
            .vote_flag(
                "mal-1",
                arbs[0].as_str(),
                FlagVerdict::Malware,
                0,
                t0 + 20,
                Some(&key),
            )
            .await
            .unwrap();
        let mal_res = match svc
            .vote_flag(
                "mal-1",
                arbs[1].as_str(),
                FlagVerdict::Malware,
                0,
                t0 + 21,
                Some(&key),
            )
            .await
            .unwrap()
        {
            FlagVoteOutcome::Resolved(r) => r,
            FlagVoteOutcome::Pending { .. } => panic!("expected Malware resolution"),
        };
        assert_eq!(mal_res.catalog_state, "tombstoned");
        assert_eq!(mal_res.hnr_obligations_waived, 1);
        assert_eq!(
            sdb.account_balance_mbp("USER:sentinel1".into())
                .await
                .unwrap(),
            300 * MBP_PER_BP
        );

        // Rejecting sibling flag MUST NOT revert terminal 'tombstoned' state!
        let arbs_sib = svc
            .assign_flag_arbitrators(
                "mal-sib",
                "st_u",
                &SubnetPrefix::v4(10, 10, 1),
                &flag_arb_pool(),
            )
            .await
            .unwrap();
        let _ = svc
            .vote_flag(
                "mal-sib",
                arbs_sib[0].as_str(),
                FlagVerdict::Rejected,
                0,
                t0 + 30,
                None,
            )
            .await
            .unwrap();
        let sib_res = match svc
            .vote_flag(
                "mal-sib",
                arbs_sib[1].as_str(),
                FlagVerdict::Rejected,
                0,
                t0 + 31,
                None,
            )
            .await
            .unwrap()
        {
            FlagVoteOutcome::Resolved(r) => r,
            FlagVoteOutcome::Pending { .. } => panic!("expected Rejected resolution"),
        };
        assert_eq!(sib_res.catalog_state, "tombstoned");

        // 2nd rejected flag in 30d adds FlagBrigading strike & suspends Sentinel+ exemption for 60d!
        let m_ok = seed_release(&cdb, &key, &swarm_id, 2, 0xF2, "uploader", 1_000, t0).await;
        let ih_ok = m_ok.payload().info_hash_v1.clone();
        // Both resolved exempt flags still count toward the five-per-day allowance.
        let report = |i| SubmitFlagInput {
            flag_id: format!("sen-day-{i}"),
            info_hash_v1: ih_ok.clone(),
            reporter_id: "sentinel1".to_string(),
            reporter_sponsor_id: "st_sen".to_string(),
            reporter_subnet: SubnetPrefix::v4(10, 60, 1),
            reporter_rank: Rank::Sentinel,
            reporter_is_supernode: false,
            reason_code: "subjective".into(),
            evidence: FlagEvidence::Subjective,
            mismatch_proof: None,
            malware_proof: None,
        };
        for i in 0..2 {
            svc.submit_flag(report(i), t0 + 35 + i, None).await.unwrap();
        }
        svc.submit_flag(
            SubmitFlagInput {
                flag_id: "sen-rej-2".to_string(),
                info_hash_v1: ih_ok.clone(),
                reporter_id: "sentinel1".to_string(),
                reporter_sponsor_id: "st_sen".to_string(),
                reporter_subnet: SubnetPrefix::v4(10, 60, 1),
                reporter_rank: Rank::Sentinel,
                reporter_is_supernode: false,
                reason_code: "bogus".to_string(),
                evidence: FlagEvidence::Subjective,
                mismatch_proof: None,
                malware_proof: None,
            },
            t0 + 40,
            None,
        )
        .await
        .unwrap();
        assert!(svc.submit_flag(report(3), t0 + 41, None).await.is_err());
        let arbs_r = svc
            .assign_flag_arbitrators(
                "sen-rej-2",
                "st_u",
                &SubnetPrefix::v4(10, 10, 1),
                &flag_arb_pool(),
            )
            .await
            .unwrap();
        let _ = svc
            .vote_flag(
                "sen-rej-2",
                arbs_r[0].as_str(),
                FlagVerdict::Rejected,
                0,
                t0 + 45,
                None,
            )
            .await
            .unwrap();
        let r2 = match svc
            .vote_flag(
                "sen-rej-2",
                arbs_r[1].as_str(),
                FlagVerdict::Rejected,
                0,
                t0 + 46,
                None,
            )
            .await
            .unwrap()
        {
            FlagVoteOutcome::Resolved(r) => r,
            FlagVoteOutcome::Pending { .. } => panic!("expected Rejected resolution"),
        };
        assert_eq!(
            r2.outcome.flagger_strikes_added,
            Some(ViolationKind::FlagBrigading)
        );
        let st_sen = svc.member_state("sentinel1", t0 + 50).await.unwrap();
        assert!(st_sen.exemption_suspended_until.is_some());

        // DeceptiveFraud claws back uploader funds to fund +150 BP Patrol (0 minted) & records debt shortfall.
        let m_fr = seed_release(&cdb, &key, &swarm_id, 3, 0xF3, "uploader", 1_000, t0).await;
        let ih_fr = m_fr.payload().info_hash_v1.clone();
        insert_swap_receipt(&sdb, &ih_fr, "snatch", 200, "fr1", t0 + 1).await;
        let mint_pre = sdb
            .account_balance_mbp("SYS:TREASURY_MINT".into())
            .await
            .unwrap();
        svc.submit_flag(
            SubmitFlagInput {
                flag_id: "fraud-1".to_string(),
                info_hash_v1: ih_fr,
                reporter_id: "snatch".to_string(),
                reporter_sponsor_id: "st_sn".to_string(),
                reporter_subnet: SubnetPrefix::v4(10, 88, 1),
                reporter_rank: Rank::Seeder,
                reporter_is_supernode: false,
                reason_code: "upscale_fraud".to_string(),
                evidence: FlagEvidence::Subjective,
                mismatch_proof: None,
                malware_proof: None,
            },
            t0 + 60,
            None,
        )
        .await
        .unwrap();
        let arbs_f = svc
            .assign_flag_arbitrators(
                "fraud-1",
                "st_u",
                &SubnetPrefix::v4(10, 10, 1),
                &flag_arb_pool(),
            )
            .await
            .unwrap();
        let _ = svc
            .vote_flag(
                "fraud-1",
                arbs_f[0].as_str(),
                FlagVerdict::DeceptiveFraud,
                800 * MBP_PER_BP,
                t0 + 65,
                None,
            )
            .await
            .unwrap();
        let fr_res = match svc
            .vote_flag(
                "fraud-1",
                arbs_f[1].as_str(),
                FlagVerdict::DeceptiveFraud,
                800 * MBP_PER_BP,
                t0 + 66,
                None,
            )
            .await
            .unwrap()
        {
            FlagVoteOutcome::Resolved(r) => r,
            FlagVoteOutcome::Pending { .. } => panic!("expected DeceptiveFraud resolution"),
        };
        assert_eq!(fr_res.outcome.patrol_paid_mbp, 150 * MBP_PER_BP);
        assert_eq!(fr_res.outcome.uploader_shortfall_debt_mbp, 300 * MBP_PER_BP);
        assert_eq!(
            sdb.account_balance_mbp("SYS:TREASURY_MINT".into())
                .await
                .unwrap(),
            mint_pre
        );
        assert_eq!(
            svc.member_state("uploader", t0 + 70)
                .await
                .unwrap()
                .unpaid_clawback_debt_mbp,
            300 * MBP_PER_BP
        );
        assert_eq!(ledger_residual(&sdb).await, 0);
        assert_no_shm(dir.path());
    }
}
