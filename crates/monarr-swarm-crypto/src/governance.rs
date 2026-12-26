//! Stealth governance: monthly `GovernanceEpochCheckpoint`, `min_protocol_version` 30-day
//! sunset enforcement, `ReleaseFeedManifest`, triple-signed `RootRotationStatement`, and the
//! 90-day Dead-Man's Switch succession state machine with permanent `revoked_root_pks` tombstone.

use crate::certs::{
    adaptive_witness_quorum, verify_witness_multisig, SwarmSupernodeCert, WitnessSignature,
};
use crate::genesis::SwarmGenesis;
use crate::{
    canonical_json_bytes, decode_ed25519_pubkey_b64, validate_hex32, validate_year_month,
    verify_ed25519_b64, AlgId, SigEnvelope, SwarmCryptoError, SwarmSigningKey, CLOCK_SKEW_SECS,
    MIN_GENESIS_SUPERNODES, PROTO_EPOCH_V1,
};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

pub const DOMAIN_GOV_CHECKPOINT: &str = "monarr.swarm.gov_checkpoint.v1";
pub const DOMAIN_GOV_CHECKPOINT_CVE_COSIG: &str = "monarr.swarm.gov_checkpoint_cve.v1";
pub const DOMAIN_RELEASE_MANIFEST: &str = "monarr.swarm.release_manifest.v1";
pub const DOMAIN_ROOT_ROTATION: &str = "monarr.swarm.root_rotation.v1";
pub const DOMAIN_SUCCESSION_VOTE: &str = "monarr.swarm.succession_vote.v1";
pub const DOMAIN_SUCCESSION_INTENT: &str = "monarr.swarm.succession_intent.v1";
pub const DOMAIN_SUCCESSION_FINAL: &str = "monarr.swarm.succession_final.v1";

/// Minimum protocol sunset notice period (`30d`).
pub const MIN_SUNSET_LEAD_SECS: i64 = 30 * 86_400;
/// Emergency CVE sunset floor (`72h`) requiring `K`-of-`M` Supernode co-signatures.
pub const URGENT_CVE_MIN_LEAD_SECS: i64 = 72 * 3600;
/// Dead-Man's Switch silence period (`90d` on local clock).
pub const DEAD_MAN_SILENCE_SECS: i64 = 90 * 86_400;
/// Mandatory public contest window (`14d`) after `SuccessionIntent`.
pub const CONTEST_WINDOW_SECS: i64 = 14 * 86_400;
/// Post-sunset `SEED_ONLY` grace window before optional hard cut (`30d`).
pub const POST_SUNSET_SEED_ONLY_GRACE_DAYS: i64 = 30;

/// Strict BFT succession quorum: `floor(2 * |S| / 3) + 1`, requiring `|S| >= 4`.
pub fn succession_quorum(active_supernode_count: usize) -> Result<usize, SwarmCryptoError> {
    if active_supernode_count < MIN_GENESIS_SUPERNODES {
        return Err(SwarmCryptoError::InsufficientQuorum {
            got: active_supernode_count,
            need: MIN_GENESIS_SUPERNODES,
        });
    }
    Ok((2 * active_supernode_count) / 3 + 1)
}

/// Strict `MAJOR.MINOR.PATCH` semver parser.
pub fn parse_semver(raw: &str) -> Option<(u64, u64, u64)> {
    let core = raw.trim().split('+').next()?.split('-').next()?;
    let mut parts = core.split('.');
    let maj = parts.next()?.parse::<u64>().ok()?;
    let min = parts.next()?.parse::<u64>().ok()?;
    let pat = parts.next()?.parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((maj, min, pat))
}

/// Post-sunset client operational mode preserving `SEED_ONLY` with zero false HnR strikes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProtocolAccessMode {
    Full,
    SeedOnlyUpgradeRequired {
        sunset_utc: DateTime<Utc>,
        grace_until: DateTime<Utc>,
    },
    HardCutUpgradeRequired {
        urgent_cve: bool,
    },
}

/// Monthly UTC governance checkpoint signed offline by `Swarm_Root_SK`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GovernanceEpochCheckpoint {
    pub generation: u64,
    pub epoch_month: String,
    pub issued_at: DateTime<Utc>,
    pub active_root_pubkey_b64: String,
    pub active_supernode_cert_ids: Vec<Uuid>,
    pub min_alg: AlgId,
    pub min_protocol_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_min_protocol_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub announced_utc: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sunset_utc: Option<DateTime<Utc>>,
    #[serde(default)]
    pub urgent_cve: bool,
    #[serde(default)]
    pub urgent_cve_cosigs: Vec<WitnessSignature>,
    pub trusted_zk_relay_domains: Vec<String>,
}

impl GovernanceEpochCheckpoint {
    /// Canonical bytes covered by `urgent_cve_cosigs` (excluding the cosig vec itself).
    pub fn cve_cosig_bytes(&self, swarm_id_hex: &str) -> Result<Vec<u8>, SwarmCryptoError> {
        #[derive(Serialize)]
        struct CveCosigTranscript<'a> {
            schema: &'static str,
            proto_epoch: u32,
            alg: &'static str,
            domain_tag: &'static str,
            swarm_id_hex: &'a str,
            generation: u64,
            epoch_month: &'a str,
            issued_at: DateTime<Utc>,
            active_root_pubkey_b64: &'a str,
            active_supernode_cert_ids: &'a [Uuid],
            min_alg: &'static str,
            min_protocol_version: &'a str,
            previous_min_protocol_version: &'a Option<String>,
            announced_utc: Option<DateTime<Utc>>,
            sunset_utc: Option<DateTime<Utc>>,
            urgent_cve: bool,
            trusted_zk_relay_domains: &'a [String],
        }
        canonical_json_bytes(&CveCosigTranscript {
            schema: "monarr.swarm.sig.v1",
            proto_epoch: PROTO_EPOCH_V1,
            alg: AlgId::Ed25519V1.as_str(),
            domain_tag: DOMAIN_GOV_CHECKPOINT_CVE_COSIG,
            swarm_id_hex,
            generation: self.generation,
            epoch_month: &self.epoch_month,
            issued_at: self.issued_at,
            active_root_pubkey_b64: &self.active_root_pubkey_b64,
            active_supernode_cert_ids: &self.active_supernode_cert_ids,
            min_alg: self.min_alg.as_str(),
            min_protocol_version: &self.min_protocol_version,
            previous_min_protocol_version: &self.previous_min_protocol_version,
            announced_utc: self.announced_utc,
            sunset_utc: self.sunset_utc,
            urgent_cve: self.urgent_cve,
            trusted_zk_relay_domains: &self.trusted_zk_relay_domains,
        })
    }

    /// Evaluate local node access mode relative to this checkpoint's `min_protocol_version`.
    pub fn access_mode_for(&self, local_version: &str, now: DateTime<Utc>) -> ProtocolAccessMode {
        let (Some(local_sem), Some(floor_sem)) = (
            parse_semver(local_version),
            parse_semver(&self.min_protocol_version),
        ) else {
            return ProtocolAccessMode::HardCutUpgradeRequired {
                urgent_cve: self.urgent_cve,
            };
        };
        if local_sem >= floor_sem {
            return ProtocolAccessMode::Full;
        }
        let Some(sunset) = self.sunset_utc else {
            return ProtocolAccessMode::Full;
        };
        if now < sunset {
            return ProtocolAccessMode::Full;
        }
        if self.urgent_cve {
            return ProtocolAccessMode::HardCutUpgradeRequired { urgent_cve: true };
        }
        let grace_until = sunset + Duration::days(POST_SUNSET_SEED_ONLY_GRACE_DAYS);
        if now < grace_until {
            ProtocolAccessMode::SeedOnlyUpgradeRequired {
                sunset_utc: sunset,
                grace_until,
            }
        } else {
            ProtocolAccessMode::HardCutUpgradeRequired { urgent_cve: false }
        }
    }

    /// Validate structural invariants, `>= 30d` sunset notice (or `>= 72h` + `K`-of-`M` co-sigs on
    /// `urgent_cve`), and non-revoked root key signature.
    pub fn validate_sunset_and_fields(
        &self,
        swarm_id_hex: &str,
        prior_min_version: &str,
        active_supernodes: &[SwarmSupernodeCert],
    ) -> Result<(), SwarmCryptoError> {
        validate_year_month(&self.epoch_month)?;
        if self.min_alg != AlgId::Ed25519V1 {
            return Err(SwarmCryptoError::UnsupportedAlgorithm(
                self.min_alg.as_str().into(),
            ));
        }
        let floor_sem = parse_semver(&self.min_protocol_version).ok_or_else(|| {
            SwarmCryptoError::Malformed("invalid min_protocol_version semver".into())
        })?;
        let prior_sem = parse_semver(prior_min_version).ok_or_else(|| {
            SwarmCryptoError::Malformed("invalid prior min_protocol_version semver".into())
        })?;
        if floor_sem > prior_sem {
            let (Some(announced), Some(sunset)) = (self.announced_utc, self.sunset_utc) else {
                return Err(SwarmCryptoError::Malformed(
                    "min_protocol_version bump requires announced_utc and sunset_utc".into(),
                ));
            };
            let lead = (sunset - announced).num_seconds();
            if self.urgent_cve {
                if lead < URGENT_CVE_MIN_LEAD_SECS {
                    return Err(SwarmCryptoError::Malformed(format!(
                        "urgent_cve sunset lead ({lead}s) must be >= {URGENT_CVE_MIN_LEAD_SECS}s (72h)"
                    )));
                }
                let policy = adaptive_witness_quorum(active_supernodes.len())?;
                let empty = BTreeSet::new();
                let _ = verify_witness_multisig(
                    &self.cve_cosig_bytes(swarm_id_hex)?,
                    &self.urgent_cve_cosigs,
                    active_supernodes,
                    &empty,
                    policy.threshold,
                )?;
            } else if lead < MIN_SUNSET_LEAD_SECS {
                return Err(SwarmCryptoError::Malformed(format!(
                    "min_protocol_version sunset lead ({lead}s) must be >= {MIN_SUNSET_LEAD_SECS}s (30d)"
                )));
            }
        }
        Ok(())
    }
}

/// Signed software release manifest verified offline/online against `Swarm_Root_PK`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseFeedManifest {
    pub manifest_id: Uuid,
    pub version: String,
    pub published_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    pub min_protocol_version: String,
    pub artifacts: BTreeMap<String, String>,
    pub notes_sha256: String,
}

impl ReleaseFeedManifest {
    /// Verify release manifest signature, non-revoked root key, semver, and artifact digests.
    pub fn verify(
        &self,
        env: &SigEnvelope<Self>,
        root_state: &RootState,
        now: DateTime<Utc>,
    ) -> Result<(), SwarmCryptoError> {
        if &env.payload != self {
            return Err(SwarmCryptoError::Malformed(
                "release manifest envelope mismatch".into(),
            ));
        }
        if root_state.revoked_root_pks.contains(&env.signer_pubkey_b64) {
            return Err(SwarmCryptoError::RootRevoked(
                "release manifest signed by revoked root key".into(),
            ));
        }
        let root_pk = decode_ed25519_pubkey_b64(&root_state.current_root_pubkey_b64)?;
        env.verify(&root_pk, DOMAIN_RELEASE_MANIFEST, &root_state.swarm_id_hex)?;
        if parse_semver(&self.version).is_none()
            || parse_semver(&self.min_protocol_version).is_none()
        {
            return Err(SwarmCryptoError::Malformed(
                "invalid manifest semver".into(),
            ));
        }
        let _ = validate_hex32(&self.notes_sha256, "notes_sha256")?;
        for (triple, digest) in &self.artifacts {
            if triple.trim().is_empty() {
                return Err(SwarmCryptoError::Malformed(
                    "empty artifact target triple".into(),
                ));
            }
            let _ = validate_hex32(digest, "artifact sha256")?;
        }
        if now > self.expires_at + Duration::seconds(CLOCK_SKEW_SECS) {
            return Err(SwarmCryptoError::Expired("release manifest expired".into()));
        }
        Ok(())
    }
}

/// Triple-signed root key rotation statement requiring `old_root`, `new_root`, and cold
/// genesis-committed `Recovery_Root_SK`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RootRotationStatement {
    pub new_generation: u64,
    pub old_root_pubkey_b64: String,
    pub new_root_pubkey_b64: String,
    pub recovery_root_pubkey_b64: String,
    pub issued_at: DateTime<Utc>,
    pub grace_until: DateTime<Utc>,
    pub old_root_sig_b64: String,
    pub new_root_sig_b64: String,
    pub recovery_root_sig_b64: String,
}

impl RootRotationStatement {
    fn signing_bytes(&self, swarm_id_hex: &str) -> Result<Vec<u8>, SwarmCryptoError> {
        let _ = validate_hex32(swarm_id_hex, "swarm_id_hex")?;
        canonical_json_bytes(&(
            "monarr.swarm.sig.v1",
            PROTO_EPOCH_V1,
            AlgId::Ed25519V1.as_str(),
            DOMAIN_ROOT_ROTATION,
            swarm_id_hex,
            self.new_generation,
            &self.old_root_pubkey_b64,
            &self.new_root_pubkey_b64,
            &self.recovery_root_pubkey_b64,
            self.issued_at,
            self.grace_until,
        ))
    }

    /// Sign a root rotation statement with old, new, and cold recovery Ed25519 keys (`7d` grace).
    pub fn sign(
        swarm_id_hex: &str,
        new_generation: u64,
        old_key: &SwarmSigningKey,
        new_key: &SwarmSigningKey,
        recovery_key: &SwarmSigningKey,
        issued_at: DateTime<Utc>,
    ) -> Result<Self, SwarmCryptoError> {
        let mut stmt = Self {
            new_generation,
            old_root_pubkey_b64: old_key.public_key_b64(),
            new_root_pubkey_b64: new_key.public_key_b64(),
            recovery_root_pubkey_b64: recovery_key.public_key_b64(),
            issued_at,
            grace_until: issued_at + Duration::days(7),
            old_root_sig_b64: String::new(),
            new_root_sig_b64: String::new(),
            recovery_root_sig_b64: String::new(),
        };
        let msg = stmt.signing_bytes(swarm_id_hex)?;
        stmt.old_root_sig_b64 = old_key.sign_b64(&msg);
        stmt.new_root_sig_b64 = new_key.sign_b64(&msg);
        stmt.recovery_root_sig_b64 = recovery_key.sign_b64(&msg);
        Ok(stmt)
    }

    /// Verify triple signatures, recovery hash commitment, and non-revoked keys.
    pub fn verify(&self, root_state: &RootState) -> Result<(), SwarmCryptoError> {
        if self.new_generation != root_state.generation.saturating_add(1) {
            return Err(SwarmCryptoError::Malformed(
                "root rotation new_generation must equal current_generation + 1".into(),
            ));
        }
        if self.old_root_pubkey_b64 != root_state.current_root_pubkey_b64 {
            return Err(SwarmCryptoError::InvalidKey(
                "old_root_pubkey_b64 does not match current root key".into(),
            ));
        }
        if root_state
            .revoked_root_pks
            .contains(&self.new_root_pubkey_b64)
        {
            return Err(SwarmCryptoError::RootRevoked(
                "cannot rotate back to a permanently revoked root key".into(),
            ));
        }
        if self.grace_until < self.issued_at + Duration::days(7) {
            return Err(SwarmCryptoError::Malformed(
                "root rotation grace_until must be at least 7d".into(),
            ));
        }
        let old_pk = decode_ed25519_pubkey_b64(&self.old_root_pubkey_b64)?;
        let new_pk = decode_ed25519_pubkey_b64(&self.new_root_pubkey_b64)?;
        let rec_pk = decode_ed25519_pubkey_b64(&self.recovery_root_pubkey_b64)?;
        if SwarmGenesis::recovery_root_pk_hash_of(&rec_pk) != root_state.recovery_root_pk_hash {
            return Err(SwarmCryptoError::InvalidKey(
                "recovery_root_pubkey_b64 does not match genesis commitment".into(),
            ));
        }
        let msg = self.signing_bytes(&root_state.swarm_id_hex)?;
        verify_ed25519_b64(&old_pk, &msg, &self.old_root_sig_b64)?;
        verify_ed25519_b64(&new_pk, &msg, &self.new_root_sig_b64)?;
        verify_ed25519_b64(&rec_pk, &msg, &self.recovery_root_sig_b64)?;
        Ok(())
    }
}

/// Active unvetoed contest opened by `SuccessionIntent`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PendingContest {
    pub intent_id: Uuid,
    pub target_generation: u64,
    pub proposed_root_pubkey_b64: String,
    pub opened_at: DateTime<Utc>,
    pub contest_ends_at: DateTime<Utc>,
}

/// Supernode succession intent opening the mandatory `14d` contest window.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SuccessionIntent {
    pub intent_id: Uuid,
    pub target_generation: u64,
    pub proposed_root_pubkey_b64: String,
    pub last_checkpoint_utc: DateTime<Utc>,
    pub opened_at: DateTime<Utc>,
    pub contest_ends_at: DateTime<Utc>,
    pub quorum_sigs: Vec<WitnessSignature>,
}

impl SuccessionIntent {
    fn signing_bytes(&self, swarm_id_hex: &str) -> Result<Vec<u8>, SwarmCryptoError> {
        canonical_json_bytes(&(
            "monarr.swarm.sig.v1",
            PROTO_EPOCH_V1,
            AlgId::Ed25519V1.as_str(),
            DOMAIN_SUCCESSION_INTENT,
            swarm_id_hex,
            self.intent_id,
            self.target_generation,
            &self.proposed_root_pubkey_b64,
            self.last_checkpoint_utc,
            self.opened_at,
            self.contest_ends_at,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn sign_quorum(
        intent_id: Uuid,
        target_generation: u64,
        proposed_root_pubkey_b64: String,
        last_checkpoint_utc: DateTime<Utc>,
        opened_at: DateTime<Utc>,
        swarm_id_hex: &str,
        signers: &[(SwarmSigningKey, SwarmSupernodeCert)],
    ) -> Result<Self, SwarmCryptoError> {
        let mut intent = Self {
            intent_id,
            target_generation,
            proposed_root_pubkey_b64,
            last_checkpoint_utc,
            opened_at,
            contest_ends_at: opened_at + Duration::seconds(CONTEST_WINDOW_SECS),
            quorum_sigs: Vec::new(),
        };
        let msg = intent.signing_bytes(swarm_id_hex)?;
        intent.quorum_sigs = signers
            .iter()
            .map(|(sk, cert)| WitnessSignature {
                signer_cert_id: cert.cert_id,
                alg: AlgId::Ed25519V1,
                signature_b64: sk.sign_b64(&msg),
            })
            .collect();
        Ok(intent)
    }
}

/// Individual Supernode succession vote used to prove split-brain equivocation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SuccessionVote {
    pub signer_cert_id: Uuid,
    pub target_generation: u64,
    pub proposed_root_pubkey_b64: String,
    pub voted_at: DateTime<Utc>,
    pub signature_b64: String,
}

impl SuccessionVote {
    fn signing_bytes(&self, swarm_id_hex: &str) -> Result<Vec<u8>, SwarmCryptoError> {
        canonical_json_bytes(&(
            "monarr.swarm.sig.v1",
            PROTO_EPOCH_V1,
            AlgId::Ed25519V1.as_str(),
            DOMAIN_SUCCESSION_VOTE,
            swarm_id_hex,
            self.signer_cert_id,
            self.target_generation,
            &self.proposed_root_pubkey_b64,
            self.voted_at,
        ))
    }

    pub fn sign(
        signer_cert_id: Uuid,
        key: &SwarmSigningKey,
        target_generation: u64,
        proposed_root_pubkey_b64: String,
        voted_at: DateTime<Utc>,
        swarm_id_hex: &str,
    ) -> Result<Self, SwarmCryptoError> {
        let mut vote = Self {
            signer_cert_id,
            target_generation,
            proposed_root_pubkey_b64,
            voted_at,
            signature_b64: String::new(),
        };
        vote.signature_b64 = key.sign_b64(&vote.signing_bytes(swarm_id_hex)?);
        Ok(vote)
    }
}

/// Slashing proof demonstrating a Supernode signed two conflicting `proposed_root_pubkey_b64`
/// values for the same succession `target_generation`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EquivocationSlashingProof {
    pub offender_cert_id: Uuid,
    pub target_generation: u64,
    pub vote_a: SuccessionVote,
    pub vote_b: SuccessionVote,
}

impl EquivocationSlashingProof {
    pub fn verify(
        &self,
        swarm_id_hex: &str,
        active_supernodes: &[SwarmSupernodeCert],
    ) -> Result<Uuid, SwarmCryptoError> {
        if self.vote_a.signer_cert_id != self.offender_cert_id
            || self.vote_b.signer_cert_id != self.offender_cert_id
            || self.vote_a.target_generation != self.target_generation
            || self.vote_b.target_generation != self.target_generation
        {
            return Err(SwarmCryptoError::Malformed(
                "equivocation proof votes do not match offender or generation".into(),
            ));
        }
        if self.vote_a.proposed_root_pubkey_b64 == self.vote_b.proposed_root_pubkey_b64 {
            return Err(SwarmCryptoError::Malformed(
                "equivocation proof requires two distinct proposed_root_pubkey_b64 values".into(),
            ));
        }
        let sn = active_supernodes
            .iter()
            .find(|c| c.cert_id == self.offender_cert_id && c.tree_depth == 0)
            .ok_or_else(|| {
                SwarmCryptoError::InvalidKey(
                    "equivocation offender is not an active Supernode".into(),
                )
            })?;
        let pk = decode_ed25519_pubkey_b64(&sn.ed25519_pubkey_b64)?;
        verify_ed25519_b64(
            &pk,
            &self.vote_a.signing_bytes(swarm_id_hex)?,
            &self.vote_a.signature_b64,
        )?;
        verify_ed25519_b64(
            &pk,
            &self.vote_b.signing_bytes(swarm_id_hex)?,
            &self.vote_b.signature_b64,
        )?;
        Ok(self.offender_cert_id)
    }
}

/// Final succession commit permanently tombstoning `old_root_pubkey_b64` and advancing to `g + 1`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SuccessionFinal {
    pub intent_id: Uuid,
    pub old_root_pubkey_b64: String,
    pub new_root_pubkey_b64: String,
    pub new_generation: u64,
    pub finalized_at: DateTime<Utc>,
    pub quorum_sigs: Vec<WitnessSignature>,
}

impl SuccessionFinal {
    fn signing_bytes(&self, swarm_id_hex: &str) -> Result<Vec<u8>, SwarmCryptoError> {
        canonical_json_bytes(&(
            "monarr.swarm.sig.v1",
            PROTO_EPOCH_V1,
            AlgId::Ed25519V1.as_str(),
            DOMAIN_SUCCESSION_FINAL,
            swarm_id_hex,
            self.intent_id,
            &self.old_root_pubkey_b64,
            &self.new_root_pubkey_b64,
            self.new_generation,
            self.finalized_at,
        ))
    }

    pub fn sign_quorum(
        intent_id: Uuid,
        old_root_pubkey_b64: String,
        new_root_pubkey_b64: String,
        new_generation: u64,
        finalized_at: DateTime<Utc>,
        swarm_id_hex: &str,
        signers: &[(SwarmSigningKey, SwarmSupernodeCert)],
    ) -> Result<Self, SwarmCryptoError> {
        let mut fin = Self {
            intent_id,
            old_root_pubkey_b64,
            new_root_pubkey_b64,
            new_generation,
            finalized_at,
            quorum_sigs: Vec::new(),
        };
        let msg = fin.signing_bytes(swarm_id_hex)?;
        fin.quorum_sigs = signers
            .iter()
            .map(|(sk, cert)| WitnessSignature {
                signer_cert_id: cert.cert_id,
                alg: AlgId::Ed25519V1,
                signature_b64: sk.sign_b64(&msg),
            })
            .collect();
        Ok(fin)
    }
}

/// Persistent root-governance state machine enforcing the 90-day Dead-Man's Switch and permanent
/// `revoked_root_pks` tombstones.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RootState {
    pub swarm_id_hex: String,
    pub generation: u64,
    pub current_root_pubkey_b64: String,
    pub recovery_root_pk_hash: String,
    pub last_checkpoint_utc: DateTime<Utc>,
    pub revoked_root_pks: BTreeSet<String>,
    pub demoted_supernodes: BTreeSet<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_contest: Option<PendingContest>,
    pub min_protocol_version: String,
}

impl RootState {
    /// Initialize [`RootState`] from a verified [`SwarmGenesis`].
    pub fn from_genesis(
        genesis: &SwarmGenesis,
        swarm_id_hex: &str,
        initial_protocol_version: String,
        last_checkpoint_utc: DateTime<Utc>,
    ) -> Result<Self, SwarmCryptoError> {
        genesis.validate()?;
        if parse_semver(&initial_protocol_version).is_none() {
            return Err(SwarmCryptoError::Malformed(
                "invalid initial protocol version".into(),
            ));
        }
        Ok(Self {
            swarm_id_hex: swarm_id_hex.to_string(),
            generation: 0,
            current_root_pubkey_b64: genesis.root_pubkey_b64.clone(),
            recovery_root_pk_hash: genesis.recovery_root_pk_hash.clone(),
            last_checkpoint_utc,
            revoked_root_pks: BTreeSet::new(),
            demoted_supernodes: BTreeSet::new(),
            pending_contest: None,
            min_protocol_version: initial_protocol_version,
        })
    }

    /// Apply a signed checkpoint (also serves as single-packet Founder veto cancelling an active
    /// `14d` contest window). Returns `Ok(true)` if an active contest was vetoed.
    pub fn apply_checkpoint(
        &mut self,
        env: &SigEnvelope<GovernanceEpochCheckpoint>,
        active_supernodes: &[SwarmSupernodeCert],
        now_local: DateTime<Utc>,
    ) -> Result<bool, SwarmCryptoError> {
        if self.revoked_root_pks.contains(&env.signer_pubkey_b64)
            || self
                .revoked_root_pks
                .contains(&env.payload.active_root_pubkey_b64)
        {
            return Err(SwarmCryptoError::RootRevoked(
                "checkpoint references a permanently revoked root key".into(),
            ));
        }
        let current_pk = decode_ed25519_pubkey_b64(&self.current_root_pubkey_b64)?;
        env.verify(&current_pk, DOMAIN_GOV_CHECKPOINT, &self.swarm_id_hex)?;
        if env.payload.generation < self.generation {
            return Err(SwarmCryptoError::RootRevoked(
                "stale checkpoint generation rejected".into(),
            ));
        }
        if env.payload.active_root_pubkey_b64 != self.current_root_pubkey_b64 {
            return Err(SwarmCryptoError::InvalidKey(
                "checkpoint active_root_pubkey_b64 does not match current root key".into(),
            ));
        }
        if env.payload.issued_at > now_local + Duration::seconds(CLOCK_SKEW_SECS) {
            return Err(SwarmCryptoError::NotYetValid(
                "checkpoint issued_at is in the future".into(),
            ));
        }
        if env.payload.issued_at <= self.last_checkpoint_utc {
            return Err(SwarmCryptoError::RootRevoked(
                "stale checkpoint issued_at replay rejected".into(),
            ));
        }
        if let Some(ref pending) = self.pending_contest {
            if env.payload.issued_at < pending.opened_at {
                return Err(SwarmCryptoError::RootRevoked(
                    "pre-contest checkpoint cannot veto an active succession contest".into(),
                ));
            }
        }
        env.payload.validate_sunset_and_fields(
            &self.swarm_id_hex,
            &self.min_protocol_version,
            active_supernodes,
        )?;
        let vetoed = self.pending_contest.take().is_some();
        self.generation = env.payload.generation;
        self.last_checkpoint_utc = env.payload.issued_at;
        self.min_protocol_version = env.payload.min_protocol_version.clone();
        Ok(vetoed)
    }

    /// Allow the cold genesis-committed `Recovery_Root_SK` to veto an open contest in one packet.
    pub fn apply_veto_with_recovery_key(
        &mut self,
        env: &SigEnvelope<GovernanceEpochCheckpoint>,
        recovery_pk: &[u8; 32],
        now_local: DateTime<Utc>,
    ) -> Result<bool, SwarmCryptoError> {
        if SwarmGenesis::recovery_root_pk_hash_of(recovery_pk) != self.recovery_root_pk_hash {
            return Err(SwarmCryptoError::InvalidKey(
                "recovery key does not match genesis commitment".into(),
            ));
        }
        env.verify(recovery_pk, DOMAIN_GOV_CHECKPOINT, &self.swarm_id_hex)?;
        if env.payload.generation < self.generation {
            return Err(SwarmCryptoError::RootRevoked(
                "stale recovery veto generation rejected".into(),
            ));
        }
        if env.payload.issued_at > now_local + Duration::seconds(CLOCK_SKEW_SECS) {
            return Err(SwarmCryptoError::NotYetValid(
                "recovery veto issued_at is in the future".into(),
            ));
        }
        if env.payload.issued_at <= self.last_checkpoint_utc {
            return Err(SwarmCryptoError::RootRevoked(
                "stale recovery veto issued_at replay rejected".into(),
            ));
        }
        if let Some(ref pending) = self.pending_contest {
            if env.payload.issued_at < pending.opened_at {
                return Err(SwarmCryptoError::RootRevoked(
                    "pre-contest recovery checkpoint cannot veto an active succession contest"
                        .into(),
                ));
            }
        }
        let vetoed = self.pending_contest.take().is_some();
        self.generation = env.payload.generation;
        self.last_checkpoint_utc = env.payload.issued_at;
        Ok(vetoed)
    }

    /// Apply a verified triple-signed [`RootRotationStatement`], tombstoning the old root key.
    pub fn apply_root_rotation(
        &mut self,
        stmt: &RootRotationStatement,
        now_local: DateTime<Utc>,
    ) -> Result<(), SwarmCryptoError> {
        stmt.verify(self)?;
        self.revoked_root_pks
            .insert(self.current_root_pubkey_b64.clone());
        self.generation = stmt.new_generation;
        self.current_root_pubkey_b64 = stmt.new_root_pubkey_b64.clone();
        self.pending_contest = None;
        self.last_checkpoint_utc = stmt
            .issued_at
            .min(now_local + Duration::seconds(CLOCK_SKEW_SECS));
        Ok(())
    }

    /// Gate 1 + BFT quorum opening the mandatory `14d` `SuccessionIntent` contest window.
    pub fn open_succession_intent(
        &mut self,
        intent: &SuccessionIntent,
        active_supernodes: &[SwarmSupernodeCert],
        now_local: DateTime<Utc>,
    ) -> Result<(), SwarmCryptoError> {
        let earliest = self.last_checkpoint_utc + Duration::seconds(DEAD_MAN_SILENCE_SECS);
        if now_local < earliest {
            return Err(SwarmCryptoError::DeadManGateClosed(format!(
                "local clock before 90d silence threshold ({now_local} < {earliest})"
            )));
        }
        if intent.last_checkpoint_utc != self.last_checkpoint_utc {
            return Err(SwarmCryptoError::DeadManGateClosed(
                "SuccessionIntent last_checkpoint_utc does not match current root checkpoint"
                    .into(),
            ));
        }
        if intent.opened_at < earliest {
            return Err(SwarmCryptoError::DeadManGateClosed(format!(
                "SuccessionIntent opened_at ({}) precedes 90d silence threshold ({earliest})",
                intent.opened_at
            )));
        }
        if intent.target_generation != self.generation.saturating_add(1) {
            return Err(SwarmCryptoError::Malformed(
                "SuccessionIntent target_generation must equal current_generation + 1".into(),
            ));
        }
        let _ = decode_ed25519_pubkey_b64(&intent.proposed_root_pubkey_b64)?;
        if self
            .revoked_root_pks
            .contains(&intent.proposed_root_pubkey_b64)
        {
            return Err(SwarmCryptoError::RootRevoked(
                "proposed_root_pubkey_b64 is permanently revoked".into(),
            ));
        }
        if intent.opened_at > now_local + Duration::seconds(CLOCK_SKEW_SECS) {
            return Err(SwarmCryptoError::NotYetValid(
                "SuccessionIntent opened_at is in the future".into(),
            ));
        }
        if intent.contest_ends_at < intent.opened_at + Duration::seconds(CONTEST_WINDOW_SECS) {
            return Err(SwarmCryptoError::DeadManGateClosed(
                "contest window must be at least 14 days".into(),
            ));
        }
        let q_succ = succession_quorum(active_supernodes.len())?;
        let _ = verify_witness_multisig(
            &intent.signing_bytes(&self.swarm_id_hex)?,
            &intent.quorum_sigs,
            active_supernodes,
            &self.demoted_supernodes,
            q_succ,
        )?;
        self.pending_contest = Some(PendingContest {
            intent_id: intent.intent_id,
            target_generation: intent.target_generation,
            proposed_root_pubkey_b64: intent.proposed_root_pubkey_b64.clone(),
            opened_at: intent.opened_at,
            contest_ends_at: intent.contest_ends_at,
        });
        Ok(())
    }

    /// Gate 3: apply verified [`EquivocationSlashingProof`] to permanently demote equivocator.
    pub fn apply_equivocation_slash(
        &mut self,
        proof: &EquivocationSlashingProof,
        active_supernodes: &[SwarmSupernodeCert],
    ) -> Result<Uuid, SwarmCryptoError> {
        let offender = proof.verify(&self.swarm_id_hex, active_supernodes)?;
        self.demoted_supernodes.insert(offender);
        Ok(offender)
    }

    /// Gate 2 + Gate 3 + Gate 4: finalize succession after full `14d` unvetoed window and
    /// permanently tombstone `old_root_pubkey_b64` in `revoked_root_pks`.
    pub fn finalize_succession(
        &mut self,
        fin: &SuccessionFinal,
        active_supernodes: &[SwarmSupernodeCert],
        now_local: DateTime<Utc>,
    ) -> Result<(), SwarmCryptoError> {
        let Some(pending) = self.pending_contest.clone() else {
            return Err(SwarmCryptoError::DeadManGateClosed(
                "no active SuccessionIntent contest".into(),
            ));
        };
        if fin.intent_id != pending.intent_id
            || fin.new_generation != pending.target_generation
            || fin.new_root_pubkey_b64 != pending.proposed_root_pubkey_b64
            || fin.old_root_pubkey_b64 != self.current_root_pubkey_b64
        {
            return Err(SwarmCryptoError::Malformed(
                "SuccessionFinal does not match pending contest".into(),
            ));
        }
        let required_end = pending
            .contest_ends_at
            .max(pending.opened_at + Duration::seconds(CONTEST_WINDOW_SECS));
        if now_local < required_end {
            return Err(SwarmCryptoError::DeadManGateClosed(format!(
                "14d contest window has not elapsed ({now_local} < {required_end})"
            )));
        }
        let q_succ = succession_quorum(active_supernodes.len())?;
        let _ = verify_witness_multisig(
            &fin.signing_bytes(&self.swarm_id_hex)?,
            &fin.quorum_sigs,
            active_supernodes,
            &self.demoted_supernodes,
            q_succ,
        )?;
        self.revoked_root_pks
            .insert(fin.old_root_pubkey_b64.clone());
        self.generation = fin.new_generation;
        self.current_root_pubkey_b64 = fin.new_root_pubkey_b64.clone();
        self.pending_contest = None;
        self.last_checkpoint_utc = fin
            .finalized_at
            .min(now_local + Duration::seconds(CLOCK_SKEW_SECS));
        Ok(())
    }
}
