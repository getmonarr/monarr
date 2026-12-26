//! Supernode quorum leases, pairwise X25519 PSK rollover, and signed warning push-attempt logs.
//!
//! # Zero CAPMail Runtime Dependency
//! Lease issuance, lease verification, `72h` `SEED_ONLY` partition fallback evaluation, and
//! pure-`ring` pairwise X25519 + HKDF-SHA256 `SwarmEpochPSK_e` rollover execute **100% locally**
//! over Witness federation without contacting CAPMail relays. Even a `48h` CAPMail blackhole
//! leaves P2P, catalog search, standing leases, and PSK rotation fully operational.
//!
//! # Signed Outbound Pre-Strike Warning Push-Attempt Log
//! Strike finalization requires all three canonical pre-strike warnings (`T-24h`, `T-12h`,
//! `T-2h`) backed by Witness-signed [`WarningAttemptRecord`]s carrying either a
//! [`WarningAttemptOutcome::DeliveryReceipt`] or a signed
//! [`WarningAttemptOutcome::DeliveryAttemptFailed`] (timestamp + error code + retry count).
//! This closes the hostile-CAPMail-shutdown immunity exploit while blocking unwarned strikes.

use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64URL, Engine as _};
use chrono::{DateTime, Duration, Utc};
use monarr_bt::swarm_noise::{PeerStandingAccess, SeedOnlyReason, SwarmEpochPskSchedule};
use monarr_swarm_crypto::certs::{
    adaptive_witness_quorum, LeaseValidity, PskEpochSession, PskRound1Commit, PskRound2Seal,
    StandingState, SwarmOperationalEpochSummary, SwarmStandingLease, SwarmSupernodeCert,
    WitnessQuorumPolicy, DEGRADED_LEASE_TTL_SECS, PARTITION_SEED_ONLY_FALLBACK_SECS,
};
use monarr_swarm_crypto::{
    canonical_json_bytes, decode_ed25519_pubkey_b64, validate_hex32, verify_ed25519_b64, AlgId,
    SwarmCryptoError, SwarmSigningKey, CLOCK_SKEW_SECS, PROTO_EPOCH_V1,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use uuid::Uuid;
use zeroize::Zeroizing;

/// Canonical domain tag for signed outbound pre-strike warning push-attempt logs.
pub const DOMAIN_WARNING_ATTEMPT: &str = "monarr.swarm.warning_attempt.v1";

/// Maximum clock-skew tolerance applied to warning lead-time validation (`120s`).
pub const WARNING_CLOCK_SKEW_SECS: i64 = CLOCK_SKEW_SECS;

/// Errors returned by the Witness quorum lease, PSK rollover, and warning-log subsystem.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum QuorumError {
    #[error("cryptographic quorum error: {0}")]
    Crypto(#[from] SwarmCryptoError),
    #[error("insufficient active supernodes for quorum: got {got}, need {need}")]
    InsufficientSupernodes { got: usize, need: usize },
    #[error("insufficient non-sponsor witness signatures: got {got}, need {need}")]
    InsufficientNonSponsorWitnesses { got: usize, need: usize },
    #[error("strikes and slashing are paused in degraded |S|={active_supernodes} mode")]
    StrikesAndSlashingPaused { active_supernodes: usize },
    #[error("standing lease TTL {ttl_secs}s out of allowed range 1..={max_secs}s")]
    InvalidLeaseTtl { ttl_secs: i64, max_secs: i64 },
    #[error("target member or lease is revoked")]
    Revoked,
    #[error("standing lease expired beyond 72h SEED_ONLY partition fallback")]
    LeaseExpiredBeyondGrace,
    #[error(
        "non-monotonic operational epoch ({day}, rev={rev}) vs current ({cur_day}, rev={cur_rev})"
    )]
    NonMonotonicEpoch {
        day: u64,
        rev: u32,
        cur_day: u64,
        cur_rev: u32,
    },
    #[error("supernode {0} is not an active unrevoked supernode")]
    UnknownSupernode(Uuid),
    #[error("cannot finalize HnR strike before obligation deadline ({deadline})")]
    DeadlineNotReached { deadline: DateTime<Utc> },
    #[error("cannot finalize HnR strike during active grace period: {0}")]
    GraceSuppressesStrike(&'static str),
    #[error("missing valid signed outbound warning push attempts: {0:?}")]
    MissingWarningStages(Vec<WarningStage>),
    #[error("invalid warning attempt record: {0}")]
    InvalidWarningAttempt(String),
    #[error("missing online witness participants for PSK rollover: got {got}, need {need}")]
    InsufficientRolloverParticipants { got: usize, need: usize },
    #[error("PSK rollover participants produced divergent keys")]
    DivergentEpochPsk,
}

/// Signed Witness identity bundle used when this node or test harness signs quorum artifacts.
#[derive(Clone)]
pub struct SupernodeSigner {
    pub cert: SwarmSupernodeCert,
    pub key: SwarmSigningKey,
}

impl fmt::Debug for SupernodeSigner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SupernodeSigner")
            .field("cert_id", &self.cert.cert_id)
            .field("key", &self.key)
            .finish()
    }
}

/// Result of issuing a `SwarmStandingLease` through the adaptive Witness quorum coordinator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssuedLease {
    pub lease: SwarmStandingLease,
    pub token: String,
    pub policy: WitnessQuorumPolicy,
    pub strikes_and_slashing_paused: bool,
    pub degraded_clamped_to_seed_only: bool,
}

/// Evaluated runtime access posture for a verified or `72h`-fallback `SwarmStandingLease`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaseAccessOutcome {
    pub validity: LeaseValidity,
    pub access: PeerStandingAccess,
    pub allow_new_grabs: bool,
    pub hnr_strikes_suppressed: bool,
    pub partition_grace_remaining_secs: Option<i64>,
}

/// Adaptive `K`-of-`M` non-sponsor Witness lease & revocation-aware standing coordinator.
///
/// - `|S| >= 5` -> `3-of-5`, `6h` leases, strikes/slashing active
/// - `|S| == 4` -> `2-of-3`, `6h` leases, strikes/slashing active
/// - `|S| == 3` -> `1-of-2`, degraded `2h` leases (`Active` clamped to `SeedOnly`),
///   `strikes_and_slashing_paused() == true`
/// - `|S| < 3`  -> fail-closed (`InsufficientSupernodes`), `strikes_and_slashing_paused() == true`
#[derive(Debug, Clone)]
pub struct WitnessQuorumCoordinator {
    swarm_id_hex: String,
    supernodes: BTreeMap<Uuid, SwarmSupernodeCert>,
    revoked_supernodes: BTreeSet<Uuid>,
    revoked_members: BTreeSet<Uuid>,
    revoked_leases: BTreeSet<Uuid>,
}

impl WitnessQuorumCoordinator {
    /// Construct a new coordinator bound to `swarm_id_hex`.
    pub fn new(
        swarm_id_hex: impl Into<String>,
        initial_supernodes: Vec<SwarmSupernodeCert>,
    ) -> Result<Self, QuorumError> {
        let swarm_id_hex = swarm_id_hex.into();
        let _ = validate_hex32(&swarm_id_hex, "swarm_id_hex")?;
        let mut supernodes = BTreeMap::new();
        for cert in initial_supernodes {
            if cert.tree_depth == 0 {
                supernodes.insert(cert.cert_id, cert);
            }
        }
        Ok(Self {
            swarm_id_hex,
            supernodes,
            revoked_supernodes: BTreeSet::new(),
            revoked_members: BTreeSet::new(),
            revoked_leases: BTreeSet::new(),
        })
    }

    pub fn swarm_id_hex(&self) -> &str {
        &self.swarm_id_hex
    }

    /// Add or replace an active `tree_depth == 0` Supernode certificate (ignored if revoked).
    pub fn upsert_supernode(&mut self, cert: SwarmSupernodeCert) {
        if cert.tree_depth == 0 && !self.revoked_supernodes.contains(&cert.cert_id) {
            self.supernodes.insert(cert.cert_id, cert);
        }
    }

    /// Permanently evict/revoke a Supernode certificate ID from future quorums.
    pub fn revoke_supernode(&mut self, cert_id: Uuid) {
        self.revoked_supernodes.insert(cert_id);
        self.supernodes.remove(&cert_id);
    }

    /// Record a member revocation delta (`0` partition grace granted to revoked members).
    pub fn revoke_member(&mut self, member_cert_id: Uuid) {
        self.revoked_members.insert(member_cert_id);
    }

    /// Record a lease revocation delta (`0` partition grace granted to revoked leases).
    pub fn revoke_lease(&mut self, lease_id: Uuid) {
        self.revoked_leases.insert(lease_id);
    }

    /// Return all currently active, unrevoked, non-expired `tree_depth == 0` Supernodes sorted by `cert_id`.
    pub fn active_supernodes(&self, now: DateTime<Utc>) -> Vec<SwarmSupernodeCert> {
        self.supernodes
            .values()
            .filter(|cert| {
                !self.revoked_supernodes.contains(&cert.cert_id) && cert.validate(now).is_ok()
            })
            .cloned()
            .collect()
    }

    /// Compute the adaptive Witness quorum policy at `now`.
    pub fn quorum_policy(&self, now: DateTime<Utc>) -> Result<WitnessQuorumPolicy, QuorumError> {
        let active = self.active_supernodes(now);
        adaptive_witness_quorum(active.len()).map_err(|_| QuorumError::InsufficientSupernodes {
            got: active.len(),
            need: 3,
        })
    }

    /// Fail-closed check: returns `true` whenever `|S| <= 3` (degraded `1-of-2` or halted `< 3`).
    pub fn strikes_and_slashing_paused(&self, now: DateTime<Utc>) -> bool {
        match self.quorum_policy(now) {
            Ok(policy) => policy.degraded_seed_only_strikes_paused,
            Err(_) => true,
        }
    }

    /// Guard helper failing closed whenever strikes or slashing are paused.
    pub fn assert_strikes_enabled(&self, now: DateTime<Utc>) -> Result<(), QuorumError> {
        let active_count = self.active_supernodes(now).len();
        if self.strikes_and_slashing_paused(now) {
            return Err(QuorumError::StrikesAndSlashingPaused {
                active_supernodes: active_count,
            });
        }
        Ok(())
    }

    /// Deterministically select up to `policy.panel_size` eligible non-cluster, non-sponsor
    /// Witnesses from the active unrevoked Supernode set.
    pub fn select_witness_panel(
        &self,
        cluster_anchor_cert_id: Uuid,
        sponsor_cert_id: Option<Uuid>,
        now: DateTime<Utc>,
    ) -> Result<(WitnessQuorumPolicy, Vec<SwarmSupernodeCert>), QuorumError> {
        let active = self.active_supernodes(now);
        let policy = adaptive_witness_quorum(active.len()).map_err(|_| {
            QuorumError::InsufficientSupernodes {
                got: active.len(),
                need: 3,
            }
        })?;
        let eligible: Vec<SwarmSupernodeCert> = active
            .into_iter()
            .filter(|sn| {
                sn.cert_id != cluster_anchor_cert_id && Some(sn.cert_id) != sponsor_cert_id
            })
            .take(policy.panel_size)
            .collect();
        if eligible.len() < policy.threshold {
            return Err(QuorumError::InsufficientNonSponsorWitnesses {
                got: eligible.len(),
                need: policy.threshold,
            });
        }
        Ok((policy, eligible))
    }

    /// Issue a `SwarmStandingLease` signed purely by active non-cluster, non-sponsor Witnesses
    /// (zero CAPMail relay dependency).
    ///
    /// On degraded `|S| == 3`, enforces `2h` (`DEGRADED_LEASE_TTL_SECS`) TTL and clamps
    /// `StandingState::Active` to `StandingState::SeedOnly` fail-closed.
    #[allow(clippy::too_many_arguments)]
    pub fn issue_lease(
        &self,
        member_cert_id: Uuid,
        cluster_anchor_cert_id: Uuid,
        sponsor_cert_id: Option<Uuid>,
        requested_standing: StandingState,
        operational_epoch_day: u64,
        operational_epoch_rev: u32,
        sealed_epoch_psk_b64: Option<String>,
        ttl_override_secs: Option<i64>,
        available_witnesses: &[&SupernodeSigner],
        now: DateTime<Utc>,
    ) -> Result<IssuedLease, QuorumError> {
        if self.revoked_members.contains(&member_cert_id) {
            return Err(QuorumError::Revoked);
        }
        let (policy, _panel) =
            self.select_witness_panel(cluster_anchor_cert_id, sponsor_cert_id, now)?;

        let ttl_secs = ttl_override_secs.unwrap_or(policy.lease_ttl_secs);
        if ttl_secs <= 0 || ttl_secs > policy.lease_ttl_secs {
            return Err(QuorumError::InvalidLeaseTtl {
                ttl_secs,
                max_secs: policy.lease_ttl_secs,
            });
        }

        let active_ids: BTreeSet<Uuid> = self
            .active_supernodes(now)
            .into_iter()
            .map(|c| c.cert_id)
            .collect();
        let mut chosen: Vec<(SwarmSigningKey, SwarmSupernodeCert)> = Vec::new();
        let mut seen = BTreeSet::new();
        for signer in available_witnesses {
            let cid = signer.cert.cert_id;
            if !active_ids.contains(&cid)
                || cid == cluster_anchor_cert_id
                || Some(cid) == sponsor_cert_id
                || !seen.insert(cid)
            {
                continue;
            }
            chosen.push((signer.key.clone(), signer.cert.clone()));
            if chosen.len() == policy.panel_size {
                break;
            }
        }
        if chosen.len() < policy.threshold {
            return Err(QuorumError::InsufficientNonSponsorWitnesses {
                got: chosen.len(),
                need: policy.threshold,
            });
        }

        let effective_ttl = if policy.degraded_seed_only_strikes_paused {
            ttl_secs.min(DEGRADED_LEASE_TTL_SECS)
        } else {
            ttl_secs
        };
        let (standing_state, degraded_clamped) = if policy.degraded_seed_only_strikes_paused
            && requested_standing == StandingState::Active
        {
            (StandingState::SeedOnly, true)
        } else {
            (requested_standing, false)
        };

        let mut lease = SwarmStandingLease {
            proto_epoch: PROTO_EPOCH_V1,
            alg: AlgId::Ed25519V1,
            swarm_id_hex: self.swarm_id_hex.clone(),
            lease_id: Uuid::new_v4(),
            member_cert_id,
            cluster_anchor_cert_id,
            sponsor_cert_id,
            standing_state,
            issued_at: now,
            expires_at: now + Duration::seconds(effective_ttl),
            operational_epoch_day,
            operational_epoch_rev,
            sealed_epoch_psk_b64,
            witness_sigs: Vec::new(),
        };
        let refs: Vec<&(SwarmSigningKey, SwarmSupernodeCert)> = chosen.iter().collect();
        lease.sign_witnesses(&refs)?;
        let token = lease.encode()?;

        Ok(IssuedLease {
            lease,
            token,
            policy,
            strikes_and_slashing_paused: policy.degraded_seed_only_strikes_paused,
            degraded_clamped_to_seed_only: degraded_clamped,
        })
    }

    /// Verify a `SwarmStandingLease` locally (zero CAPMail dependency) and evaluate
    /// `72h` `SEED_ONLY` partition fallback for unrevoked expired leases.
    pub fn evaluate_lease_access(
        &self,
        lease: &SwarmStandingLease,
        now: DateTime<Utc>,
    ) -> Result<LeaseAccessOutcome, QuorumError> {
        if self.revoked_leases.contains(&lease.lease_id)
            || self.revoked_members.contains(&lease.member_cert_id)
        {
            return Err(QuorumError::Revoked);
        }
        let active = self.active_supernodes(now);
        let validity = match lease.verify(&self.swarm_id_hex, &active, now) {
            Ok(v) => v,
            Err(SwarmCryptoError::Expired(_)) => {
                return Err(QuorumError::LeaseExpiredBeyondGrace);
            }
            Err(e) => return Err(QuorumError::Crypto(e)),
        };

        let strikes_paused = self.strikes_and_slashing_paused(now);
        match validity {
            LeaseValidity::Active => {
                let (access, allow_new_grabs) = match lease.standing_state {
                    StandingState::Active => (PeerStandingAccess::Full, true),
                    StandingState::SeedOnly => (
                        PeerStandingAccess::SeedOnly(SeedOnlyReason::Quarantined3Strikes),
                        false,
                    ),
                    StandingState::RestrictedAccess => (
                        PeerStandingAccess::SeedOnly(SeedOnlyReason::RestrictedCollateral),
                        false,
                    ),
                    StandingState::Frozen => {
                        (PeerStandingAccess::SeedOnly(SeedOnlyReason::Frozen), false)
                    }
                };
                Ok(LeaseAccessOutcome {
                    validity,
                    access,
                    allow_new_grabs,
                    hnr_strikes_suppressed: strikes_paused,
                    partition_grace_remaining_secs: None,
                })
            }
            LeaseValidity::SeedOnlyPartitionFallback => {
                let grace_end =
                    lease.expires_at + Duration::seconds(PARTITION_SEED_ONLY_FALLBACK_SECS);
                let remaining = (grace_end - now).num_seconds().max(0);
                Ok(LeaseAccessOutcome {
                    validity,
                    access: PeerStandingAccess::SeedOnly(SeedOnlyReason::PartitionGrace72h),
                    allow_new_grabs: false,
                    hnr_strikes_suppressed: true,
                    partition_grace_remaining_secs: Some(remaining),
                })
            }
        }
    }

    /// Decode a `scap1.*` standing lease token and run [`Self::evaluate_lease_access`].
    pub fn evaluate_lease_token(
        &self,
        token: &str,
        now: DateTime<Utc>,
    ) -> Result<LeaseAccessOutcome, QuorumError> {
        let lease = SwarmStandingLease::decode(token)?;
        self.evaluate_lease_access(&lease, now)
    }

    /// Verify whether an HnR strike may be finalized for `obligation` at `now`.
    ///
    /// Enforces ALL invariants fail-closed:
    /// 1. `|S| >= 4` (`!strikes_and_slashing_paused(now)`).
    /// 2. Obligation is NOT in `72h` partition fallback or `30d` post-sunset grace.
    /// 3. `now >= obligation.window_deadline_at`.
    /// 4. ALL 3 canonical stages (`T-24h`, `T-12h`, `T-2h`) possess a valid Witness-signed
    ///    outbound push-attempt log ([`WarningAttemptOutcome::DeliveryReceipt`] OR signed
    ///    [`WarningAttemptOutcome::DeliveryAttemptFailed`]).
    pub fn can_finalize_hnr_strike(
        &self,
        obligation: &HnrObligationSnapshot,
        attempts: &[WarningAttemptRecord],
        now: DateTime<Utc>,
    ) -> Result<(), QuorumError> {
        self.assert_strikes_enabled(now)?;
        if obligation.partition_grace_active {
            return Err(QuorumError::GraceSuppressesStrike("partition_grace_72h"));
        }
        if obligation.post_sunset_grace_active {
            return Err(QuorumError::GraceSuppressesStrike("post_sunset_grace_30d"));
        }
        if now < obligation.window_deadline_at {
            return Err(QuorumError::DeadlineNotReached {
                deadline: obligation.window_deadline_at,
            });
        }

        let active = self.active_supernodes(now);
        let mut satisfied = BTreeSet::new();
        for rec in attempts {
            if rec.matches_obligation(obligation, &self.swarm_id_hex)
                && rec.verify(&self.swarm_id_hex, &active, now).is_ok()
            {
                satisfied.insert(rec.stage);
            }
        }

        let missing: Vec<WarningStage> = WarningStage::ALL
            .into_iter()
            .filter(|s| !satisfied.contains(s))
            .collect();
        if !missing.is_empty() {
            return Err(QuorumError::MissingWarningStages(missing));
        }
        Ok(())
    }
}

/// Canonical pre-strike warning push-attempt cadence (`T-24h / T-12h / T-2h`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WarningStage {
    TMinus24h,
    TMinus12h,
    TMinus2h,
}

impl WarningStage {
    pub const ALL: [Self; 3] = [Self::TMinus24h, Self::TMinus12h, Self::TMinus2h];

    /// Minimum required lead time before `window_deadline_at` for this stage.
    pub const fn min_lead_secs(self) -> i64 {
        match self {
            Self::TMinus24h => 24 * 3600,
            Self::TMinus12h => 12 * 3600,
            Self::TMinus2h => 2 * 3600,
        }
    }
}

/// Signed outcome of an outbound pre-strike warning push attempt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum WarningAttemptOutcome {
    DeliveryReceipt {
        receipt_id: String,
        delivered_at: DateTime<Utc>,
    },
    DeliveryAttemptFailed {
        error_code: String,
        retry_count: u32,
        failed_at: DateTime<Utc>,
    },
}

/// Minimal HnR obligation view checked by [`WitnessQuorumCoordinator::can_finalize_hnr_strike`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HnrObligationSnapshot {
    pub info_hash_v1: String,
    pub member_cert_id: Uuid,
    pub window_deadline_at: DateTime<Utc>,
    pub partition_grace_active: bool,
    pub post_sunset_grace_active: bool,
}

/// Witness-signed outbound pre-strike warning push-attempt log record.
///
/// Mirrors `swarm_obligations.warn_{24h,12h,2h}_attempt_id` so strike finalization verifies
/// signed proof of attempted notification even during a hostile CAPMail relay shutdown.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WarningAttemptRecord {
    pub attempt_id: Uuid,
    pub swarm_id_hex: String,
    pub info_hash_v1: String,
    pub member_cert_id: Uuid,
    pub stage: WarningStage,
    pub attempted_at: DateTime<Utc>,
    pub window_deadline_at: DateTime<Utc>,
    pub outcome: WarningAttemptOutcome,
    pub signer_cert_id: Uuid,
    pub alg: AlgId,
    pub signature_b64: String,
}

impl WarningAttemptRecord {
    /// Canonical signing bytes excluding `signature_b64`.
    pub fn signing_bytes(&self) -> Result<Vec<u8>, QuorumError> {
        let _ = validate_hex32(&self.swarm_id_hex, "swarm_id_hex")?;
        canonical_json_bytes(&(
            "monarr.swarm.sig.v1",
            PROTO_EPOCH_V1,
            self.alg.as_str(),
            DOMAIN_WARNING_ATTEMPT,
            &self.swarm_id_hex,
            self.attempt_id,
            &self.info_hash_v1,
            self.member_cert_id,
            self.stage,
            self.attempted_at,
            self.window_deadline_at,
            &self.outcome,
            self.signer_cert_id,
        ))
        .map_err(QuorumError::Crypto)
    }

    /// Construct and sign a new warning push-attempt record with an active Supernode key.
    #[allow(clippy::too_many_arguments)]
    pub fn sign(
        swarm_id_hex: impl Into<String>,
        info_hash_v1: impl Into<String>,
        member_cert_id: Uuid,
        stage: WarningStage,
        attempted_at: DateTime<Utc>,
        window_deadline_at: DateTime<Utc>,
        outcome: WarningAttemptOutcome,
        signer: &SupernodeSigner,
    ) -> Result<Self, QuorumError> {
        let mut rec = Self {
            attempt_id: Uuid::new_v4(),
            swarm_id_hex: swarm_id_hex.into(),
            info_hash_v1: info_hash_v1.into().to_ascii_lowercase(),
            member_cert_id,
            stage,
            attempted_at,
            window_deadline_at,
            outcome,
            signer_cert_id: signer.cert.cert_id,
            alg: AlgId::Ed25519V1,
            signature_b64: String::new(),
        };
        rec.validate_fields()?;
        let msg = rec.signing_bytes()?;
        rec.signature_b64 = signer.key.sign_b64(&msg);
        Ok(rec)
    }

    fn validate_fields(&self) -> Result<(), QuorumError> {
        if self.info_hash_v1.len() != 40
            || !self
                .info_hash_v1
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(QuorumError::InvalidWarningAttempt(
                "info_hash_v1 must be 40 lowercase hex characters".into(),
            ));
        }
        let max_attempt_time = self.window_deadline_at
            - Duration::seconds(self.stage.min_lead_secs())
            + Duration::seconds(WARNING_CLOCK_SKEW_SECS);
        if self.attempted_at > max_attempt_time {
            return Err(QuorumError::InvalidWarningAttempt(format!(
                "stage {:?} attempted_at ({}) violates minimum lead time before deadline ({})",
                self.stage, self.attempted_at, self.window_deadline_at
            )));
        }
        match &self.outcome {
            WarningAttemptOutcome::DeliveryReceipt {
                receipt_id,
                delivered_at,
            } => {
                if receipt_id.trim().is_empty() {
                    return Err(QuorumError::InvalidWarningAttempt(
                        "DeliveryReceipt receipt_id must be non-empty".into(),
                    ));
                }
                if *delivered_at < self.attempted_at - Duration::seconds(WARNING_CLOCK_SKEW_SECS) {
                    return Err(QuorumError::InvalidWarningAttempt(
                        "delivered_at precedes attempted_at".into(),
                    ));
                }
            }
            WarningAttemptOutcome::DeliveryAttemptFailed {
                error_code,
                retry_count,
                failed_at,
            } => {
                if error_code.trim().is_empty() {
                    return Err(QuorumError::InvalidWarningAttempt(
                        "DeliveryAttemptFailed error_code must be non-empty".into(),
                    ));
                }
                if *retry_count == 0 {
                    return Err(QuorumError::InvalidWarningAttempt(
                        "DeliveryAttemptFailed requires retry_count >= 1".into(),
                    ));
                }
                if *failed_at < self.attempted_at - Duration::seconds(WARNING_CLOCK_SKEW_SECS) {
                    return Err(QuorumError::InvalidWarningAttempt(
                        "failed_at precedes attempted_at".into(),
                    ));
                }
            }
        }
        Ok(())
    }

    /// Check whether this record targets the exact `(swarm_id_hex, info_hash_v1, member_cert_id, window_deadline_at)`.
    pub fn matches_obligation(&self, ob: &HnrObligationSnapshot, swarm_id_hex: &str) -> bool {
        self.swarm_id_hex == swarm_id_hex
            && self.info_hash_v1 == ob.info_hash_v1.to_ascii_lowercase()
            && self.member_cert_id == ob.member_cert_id
            && self.window_deadline_at == ob.window_deadline_at
    }

    /// Verify fields, active Supernode signer authority, and strict Ed25519 signature.
    pub fn verify(
        &self,
        expected_swarm_id_hex: &str,
        active_supernodes: &[SwarmSupernodeCert],
        now: DateTime<Utc>,
    ) -> Result<(), QuorumError> {
        if self.alg != AlgId::Ed25519V1 {
            return Err(QuorumError::InvalidWarningAttempt(format!(
                "unsupported warning signature alg '{}'",
                self.alg.as_str()
            )));
        }
        if self.swarm_id_hex != expected_swarm_id_hex {
            return Err(QuorumError::InvalidWarningAttempt(
                "swarm_id_hex mismatch".into(),
            ));
        }
        if self.attempted_at > now + Duration::seconds(WARNING_CLOCK_SKEW_SECS) {
            return Err(QuorumError::InvalidWarningAttempt(
                "attempted_at is in the future".into(),
            ));
        }
        self.validate_fields()?;
        let signer = active_supernodes
            .iter()
            .find(|sn| sn.cert_id == self.signer_cert_id && sn.tree_depth == 0)
            .ok_or(QuorumError::UnknownSupernode(self.signer_cert_id))?;
        let pk = decode_ed25519_pubkey_b64(&signer.ed25519_pubkey_b64)?;
        let msg = self.signing_bytes()?;
        verify_ed25519_b64(&pk, &msg, &self.signature_b64)?;
        Ok(())
    }
}

/// Output of a completed pure-`ring` pairwise X25519 + HKDF-SHA256 `SwarmEpochPSK_e` rollover.
pub struct EpochPskRolloverOutput {
    pub day: u64,
    pub rev: u32,
    pub psk: Zeroizing<[u8; 32]>,
    pub epoch_beacon_hex: String,
    pub summary: SwarmOperationalEpochSummary,
    pub derived_by: Vec<Uuid>,
    pub schedule: SwarmEpochPskSchedule,
}

impl fmt::Debug for EpochPskRolloverOutput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EpochPskRolloverOutput")
            .field("day", &self.day)
            .field("rev", &self.rev)
            .field("psk", &"[REDACTED]")
            .field("epoch_beacon_hex", &self.epoch_beacon_hex)
            .field("derived_by", &self.derived_by)
            .finish()
    }
}

impl EpochPskRolloverOutput {
    /// Encode the derived `SwarmEpochPSK` for transport inside an encrypted lease envelope.
    pub fn psk_b64(&self) -> String {
        B64URL.encode(*self.psk)
    }
}

/// Orchestrator tracking monotonic `(day, rev)` operational epochs and pure-`ring` PSK rollover.
///
/// Enforces:
/// - Canonical quorum-agreed `revealed_cert_ids` subset (`|revealed| >= K`, `revealed ⊆ committed`)
///   so one Supernode crashing between Round 1 and Round 2 never stalls rollover.
/// - `±1h` UTC midnight dual-PSK overlap on normal daily rotation (`day == prev_day + 1`).
/// - Immediate `(day, rev + 1)` PCS rollover on Supernode eviction, **dropping `prev_psk`** so
///   the evicted Supernode cannot connect with the pre-eviction key.
/// - Zero CAPMail runtime dependency.
pub struct PskRolloverOrchestrator {
    swarm_id_hex: String,
    current_epoch: Option<(u64, u32, Zeroizing<[u8; 32]>)>,
    prev_day_psk: Option<(u64, Zeroizing<[u8; 32]>)>,
    last_summary: Option<SwarmOperationalEpochSummary>,
}

impl fmt::Debug for PskRolloverOrchestrator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PskRolloverOrchestrator")
            .field("swarm_id_hex", &self.swarm_id_hex)
            .field(
                "current_epoch",
                &self.current_epoch.as_ref().map(|(d, r, _)| (*d, *r)),
            )
            .field("has_prev_day_psk", &self.prev_day_psk.is_some())
            .finish()
    }
}

impl PskRolloverOrchestrator {
    pub fn new(swarm_id_hex: impl Into<String>) -> Result<Self, QuorumError> {
        let swarm_id_hex = swarm_id_hex.into();
        let _ = validate_hex32(&swarm_id_hex, "swarm_id_hex")?;
        Ok(Self {
            swarm_id_hex,
            current_epoch: None,
            prev_day_psk: None,
            last_summary: None,
        })
    }

    pub fn current_day_rev(&self) -> Option<(u64, u32)> {
        self.current_epoch.as_ref().map(|(d, r, _)| (*d, *r))
    }

    pub fn last_summary(&self) -> Option<&SwarmOperationalEpochSummary> {
        self.last_summary.as_ref()
    }

    /// Build the active [`SwarmEpochPskSchedule`] (with `±1h` overlap only across daily midnight
    /// boundaries, never across same-day eviction revocations).
    pub fn current_schedule(&self) -> Option<SwarmEpochPskSchedule> {
        let (day, _rev, ref psk) = self.current_epoch.as_ref()?;
        let prev = self.prev_day_psk.as_ref().map(|(pd, pk)| (*pd, **pk));
        Some(SwarmEpochPskSchedule::new(*day, **psk, prev))
    }

    /// Execute a full pure-`ring` Round-1 / Round-2 X25519 + HKDF-SHA256 PSK rollover wrapping
    /// [`PskEpochSession`].
    ///
    /// `dropped_after_round1` allows testing/modeling a Supernode that publishes its Round-1
    /// commitment and crashes before Round 2 without stalling rollover (provided `|revealed| >= K`).
    pub fn execute_rollover(
        &mut self,
        day: u64,
        rev: u32,
        active_supernodes: &[SwarmSupernodeCert],
        participants: &[SupernodeSigner],
        dropped_after_round1: &BTreeSet<Uuid>,
        issued_at: DateTime<Utc>,
    ) -> Result<EpochPskRolloverOutput, QuorumError> {
        let is_same_day_eviction = if let Some((cur_day, cur_rev, _)) = &self.current_epoch {
            if day < *cur_day || (day == *cur_day && rev <= *cur_rev) {
                return Err(QuorumError::NonMonotonicEpoch {
                    day,
                    rev,
                    cur_day: *cur_day,
                    cur_rev: *cur_rev,
                });
            }
            day == *cur_day
        } else {
            false
        };

        let active_filtered: Vec<SwarmSupernodeCert> = active_supernodes
            .iter()
            .filter(|c| c.tree_depth == 0)
            .cloned()
            .collect();
        let policy = adaptive_witness_quorum(active_filtered.len()).map_err(|_| {
            QuorumError::InsufficientSupernodes {
                got: active_filtered.len(),
                need: 3,
            }
        })?;
        let active_ids: BTreeSet<Uuid> = active_filtered.iter().map(|c| c.cert_id).collect();

        let mut sessions: Vec<(SupernodeSigner, PskEpochSession)> = Vec::new();
        let mut seen = BTreeSet::new();
        for p in participants {
            if !active_ids.contains(&p.cert.cert_id) || !seen.insert(p.cert.cert_id) {
                continue;
            }
            let session = PskEpochSession::start_round1(
                &self.swarm_id_hex,
                day,
                rev,
                p.cert.clone(),
                p.key.clone(),
                &active_filtered,
            )?;
            sessions.push((p.clone(), session));
        }
        if sessions.len() < policy.threshold {
            return Err(QuorumError::InsufficientRolloverParticipants {
                got: sessions.len(),
                need: policy.threshold,
            });
        }

        let commits: Vec<PskRound1Commit> = sessions
            .iter()
            .map(|(_, s)| s.round1_commit().clone())
            .collect();
        let committed_cert_ids: Vec<Uuid> = commits.iter().map(|c| c.cert_id).collect();

        // Keep only participants still online for Round 2.
        let online_sessions: Vec<(SupernodeSigner, PskEpochSession)> = sessions
            .into_iter()
            .filter(|(p, _)| !dropped_after_round1.contains(&p.cert.cert_id))
            .collect();
        if online_sessions.len() < policy.threshold {
            return Err(QuorumError::InsufficientRolloverParticipants {
                got: online_sessions.len(),
                need: policy.threshold,
            });
        }

        let mut seals: Vec<PskRound2Seal> = Vec::with_capacity(online_sessions.len());
        let mut revealed_cert_ids: Vec<Uuid> = Vec::with_capacity(online_sessions.len());
        for (_, session) in &online_sessions {
            let seal = session.produce_round2_seal(&commits, &active_filtered)?;
            revealed_cert_ids.push(session.cert_id());
            seals.push(seal);
        }

        let signers: Vec<(SwarmSigningKey, SwarmSupernodeCert)> = online_sessions
            .iter()
            .map(|(p, _)| (p.key.clone(), p.cert.clone()))
            .collect();
        let summary = SwarmOperationalEpochSummary::sign_quorum(
            &self.swarm_id_hex,
            day,
            rev,
            committed_cert_ids,
            revealed_cert_ids,
            &commits,
            &signers,
            issued_at,
        )?;
        summary.verify(&self.swarm_id_hex, &active_filtered)?;

        let mut derived_by = Vec::with_capacity(online_sessions.len());
        let mut agreed_psk: Option<Zeroizing<[u8; 32]>> = None;
        for (_, session) in online_sessions {
            let cid = session.cert_id();
            let psk = session.finalize_psk(&commits, &seals, &summary, &active_filtered)?;
            if let Some(ref expected) = agreed_psk {
                if **expected != *psk {
                    return Err(QuorumError::DivergentEpochPsk);
                }
            } else {
                agreed_psk = Some(psk);
            }
            derived_by.push(cid);
        }
        let psk = agreed_psk.ok_or(QuorumError::InsufficientRolloverParticipants {
            got: 0,
            need: policy.threshold,
        })?;

        // Update schedule state:
        // - Normal midnight advance (`day == cur_day + 1`): retain previous day's PSK for ±1h overlap.
        // - Same-day eviction (`rev + 1`): purge `prev_day_psk` immediately for instant PCS.
        if is_same_day_eviction {
            self.prev_day_psk = None;
        } else if let Some((cur_day, _cur_rev, cur_psk)) = self.current_epoch.take() {
            if day == cur_day + 1 {
                self.prev_day_psk = Some((cur_day, cur_psk));
            } else {
                self.prev_day_psk = None;
            }
        }
        self.current_epoch = Some((day, rev, psk.clone()));
        self.last_summary = Some(summary.clone());

        let schedule = self
            .current_schedule()
            .expect("current_epoch was just populated");
        let epoch_beacon_hex = summary.epoch_beacon_hex.clone();

        Ok(EpochPskRolloverOutput {
            day,
            rev,
            psk,
            epoch_beacon_hex,
            summary,
            derived_by,
            schedule,
        })
    }

    /// Execute an immediate same-day `(day, rev + 1)` PCS rollover excluding `evicted_cert_id`
    /// from both `active_supernodes` and `participants`, dropping any pre-eviction `prev_psk`.
    pub fn trigger_eviction_pcs_rollover(
        &mut self,
        quorum: &mut WitnessQuorumCoordinator,
        evicted_cert_id: Uuid,
        participants: &[SupernodeSigner],
        now: DateTime<Utc>,
    ) -> Result<EpochPskRolloverOutput, QuorumError> {
        let (day, next_rev) = match self.current_epoch {
            Some((cur_day, cur_rev, _)) => (cur_day, cur_rev.saturating_add(1)),
            None => (now.timestamp().div_euclid(86_400) as u64, 1),
        };
        quorum.revoke_supernode(evicted_cert_id);
        let remaining_active = quorum.active_supernodes(now);
        let remaining_participants: Vec<SupernodeSigner> = participants
            .iter()
            .filter(|p| p.cert.cert_id != evicted_cert_id)
            .cloned()
            .collect();
        self.execute_rollover(
            day,
            next_rev,
            &remaining_active,
            &remaining_participants,
            &BTreeSet::new(),
            now,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use monarr_swarm_crypto::generate_x25519_pubkey_b64;

    fn make_supernodes(count: usize, now: DateTime<Utc>) -> Vec<SupernodeSigner> {
        (0..count)
            .map(|i| {
                let key = SwarmSigningKey::generate().unwrap();
                let x_pk = generate_x25519_pubkey_b64().unwrap();
                let cert = SwarmSupernodeCert::new_uniform(
                    Uuid::new_v4(),
                    key.public_key_b64(),
                    x_pk,
                    hex::encode([(i as u8).wrapping_add(1); 32]),
                    10,
                    now - Duration::hours(1),
                );
                SupernodeSigner { cert, key }
            })
            .collect()
    }

    fn swarm_id() -> String {
        hex::encode([0x5A; 32])
    }

    #[test]
    fn adaptive_quorum_m5_m4_with_one_down_and_degraded_m3_pauses_strikes() {
        let now = Utc.with_ymd_and_hms(2026, 12, 26, 12, 0, 0).unwrap();
        let member_id = Uuid::new_v4();

        // |S| = 5 -> 3-of-5, 6h lease, strikes enabled.
        let sns5 = make_supernodes(5, now);
        let q5 = WitnessQuorumCoordinator::new(
            swarm_id(),
            sns5.iter().map(|s| s.cert.clone()).collect(),
        )
        .unwrap();
        assert!(!q5.strikes_and_slashing_paused(now));
        let refs5: Vec<&SupernodeSigner> = sns5[1..].iter().collect();
        let issued5 = q5
            .issue_lease(
                member_id,
                sns5[0].cert.cert_id,
                None,
                StandingState::Active,
                20_813,
                0,
                None,
                None,
                &refs5,
                now,
            )
            .unwrap();
        assert_eq!(issued5.policy.threshold, 3);
        assert_eq!(issued5.policy.panel_size, 5);
        assert!(!issued5.strikes_and_slashing_paused);
        assert_eq!(issued5.lease.standing_state, StandingState::Active);
        assert_eq!(
            (issued5.lease.expires_at - issued5.lease.issued_at).num_seconds(),
            6 * 3600
        );
        let access5 = q5.evaluate_lease_token(&issued5.token, now).unwrap();
        assert_eq!(access5.access, PeerStandingAccess::Full);
        assert!(access5.allow_new_grabs);

        // |S| = 4 with 1 down -> 2-of-3 non-sponsor leases, strikes enabled.
        let sns4 = make_supernodes(4, now);
        let q4 = WitnessQuorumCoordinator::new(
            swarm_id(),
            sns4.iter().map(|s| s.cert.clone()).collect(),
        )
        .unwrap();
        assert!(!q4.strikes_and_slashing_paused(now));
        // Cluster anchor is sns4[0]; sns4[3] is offline -> only 2 non-sponsor Witnesses online.
        let online_two: Vec<&SupernodeSigner> = vec![&sns4[1], &sns4[2]];
        let issued4 = q4
            .issue_lease(
                member_id,
                sns4[0].cert.cert_id,
                Some(sns4[0].cert.cert_id),
                StandingState::Active,
                20_813,
                0,
                None,
                None,
                &online_two,
                now,
            )
            .unwrap();
        assert_eq!(issued4.policy.threshold, 2);
        assert_eq!(issued4.policy.panel_size, 3);
        assert!(!issued4.strikes_and_slashing_paused);
        assert_eq!(issued4.lease.witness_sigs.len(), 2);
        assert_eq!(
            q4.evaluate_lease_token(&issued4.token, now).unwrap().access,
            PeerStandingAccess::Full
        );

        // Non-sponsor exclusion enforced when sponsor != cluster anchor and 1 remaining is down.
        let sponsor_blocks = vec![&sns4[1], &sns4[2]];
        let err = q4.issue_lease(
            member_id,
            sns4[0].cert.cert_id,
            Some(sns4[1].cert.cert_id),
            StandingState::Active,
            20_813,
            0,
            None,
            None,
            &sponsor_blocks,
            now,
        );
        assert!(matches!(
            err,
            Err(QuorumError::InsufficientNonSponsorWitnesses { got: 1, need: 2 })
        ));

        // |S| = 3 -> degraded 1-of-2, 2h lease, Active clamped to SeedOnly, strikes paused fail-closed!
        let sns3 = make_supernodes(3, now);
        let q3 = WitnessQuorumCoordinator::new(
            swarm_id(),
            sns3.iter().map(|s| s.cert.clone()).collect(),
        )
        .unwrap();
        assert!(q3.strikes_and_slashing_paused(now));
        assert!(matches!(
            q3.assert_strikes_enabled(now),
            Err(QuorumError::StrikesAndSlashingPaused {
                active_supernodes: 3
            })
        ));
        let refs3: Vec<&SupernodeSigner> = vec![&sns3[1]];
        let issued3 = q3
            .issue_lease(
                member_id,
                sns3[0].cert.cert_id,
                None,
                StandingState::Active,
                20_813,
                0,
                None,
                None,
                &refs3,
                now,
            )
            .unwrap();
        assert_eq!(issued3.policy.threshold, 1);
        assert_eq!(issued3.policy.panel_size, 2);
        assert!(issued3.strikes_and_slashing_paused);
        assert!(issued3.degraded_clamped_to_seed_only);
        assert_eq!(issued3.lease.standing_state, StandingState::SeedOnly);
        assert_eq!(
            (issued3.lease.expires_at - issued3.lease.issued_at).num_seconds(),
            DEGRADED_LEASE_TTL_SECS
        );
        let access3 = q3.evaluate_lease_token(&issued3.token, now).unwrap();
        assert!(!access3.allow_new_grabs);
        assert!(access3.hnr_strikes_suppressed);

        // |S| = 2 -> fail closed completely.
        let sns2 = make_supernodes(2, now);
        let q2 = WitnessQuorumCoordinator::new(
            swarm_id(),
            sns2.iter().map(|s| s.cert.clone()).collect(),
        )
        .unwrap();
        assert!(q2.strikes_and_slashing_paused(now));
        assert!(matches!(
            q2.quorum_policy(now),
            Err(QuorumError::InsufficientSupernodes { got: 2, need: 3 })
        ));
    }

    #[test]
    fn partition_72h_seed_only_fallback_zero_grabs_zero_false_strikes_and_revoked_rejected() {
        let now = Utc.with_ymd_and_hms(2026, 12, 26, 12, 0, 0).unwrap();
        let sns = make_supernodes(5, now);
        let mut q =
            WitnessQuorumCoordinator::new(swarm_id(), sns.iter().map(|s| s.cert.clone()).collect())
                .unwrap();
        let member_id = Uuid::new_v4();
        let refs: Vec<&SupernodeSigner> = sns[1..].iter().collect();
        let issued = q
            .issue_lease(
                member_id,
                sns[0].cert.cert_id,
                None,
                StandingState::Active,
                20_813,
                0,
                None,
                None,
                &refs,
                now,
            )
            .unwrap();

        // 1h past expiry -> SeedOnly(PartitionGrace72h), 0 new grabs, 0 strikes.
        let t_grace = issued.lease.expires_at + Duration::hours(1);
        let grace = q.evaluate_lease_access(&issued.lease, t_grace).unwrap();
        assert_eq!(grace.validity, LeaseValidity::SeedOnlyPartitionFallback);
        assert_eq!(
            grace.access,
            PeerStandingAccess::SeedOnly(SeedOnlyReason::PartitionGrace72h)
        );
        assert!(!grace.allow_new_grabs);
        assert!(grace.hnr_strikes_suppressed);
        assert!(grace.partition_grace_remaining_secs.unwrap() > 70 * 3600);

        // Exactly at 72h -> still within fallback grace.
        let t_edge = issued.lease.expires_at + Duration::hours(72);
        assert_eq!(
            q.evaluate_lease_access(&issued.lease, t_edge)
                .unwrap()
                .validity,
            LeaseValidity::SeedOnlyPartitionFallback
        );

        // 72h + 1s -> expired beyond grace, fails closed.
        let t_over = issued.lease.expires_at + Duration::hours(72) + Duration::seconds(1);
        assert!(matches!(
            q.evaluate_lease_access(&issued.lease, t_over),
            Err(QuorumError::LeaseExpiredBeyondGrace)
        ));

        // Revoked lease gets 0 partition grace.
        q.revoke_lease(issued.lease.lease_id);
        assert!(matches!(
            q.evaluate_lease_access(&issued.lease, t_grace),
            Err(QuorumError::Revoked)
        ));
    }

    #[test]
    fn capmail_48h_blackhole_leaves_leases_and_psk_rotation_live_and_warning_log_rules() {
        let t0 = Utc.with_ymd_and_hms(2026, 12, 26, 0, 0, 0).unwrap();
        let sns = make_supernodes(5, t0);
        let q =
            WitnessQuorumCoordinator::new(swarm_id(), sns.iter().map(|s| s.cert.clone()).collect())
                .unwrap();
        let mut psk_orch = PskRolloverOrchestrator::new(swarm_id()).unwrap();
        let member_id = Uuid::new_v4();
        let info_hash = hex::encode([0xAB; 20]);
        let deadline = t0 + Duration::hours(48);

        // Simulate 48h CAPMail blackhole: every hour, lease renewals & PSK rotations succeed locally!
        let active_certs: Vec<SwarmSupernodeCert> = sns.iter().map(|s| s.cert.clone()).collect();
        let base_day = t0.timestamp().div_euclid(86_400) as u64;
        for day_offset in 0..=2u64 {
            let now = t0 + Duration::hours((day_offset * 24) as i64);
            let out = psk_orch
                .execute_rollover(
                    base_day + day_offset,
                    0,
                    &active_certs,
                    &sns,
                    &BTreeSet::new(),
                    now,
                )
                .unwrap();
            assert_eq!(out.derived_by.len(), 5);
            let refs: Vec<&SupernodeSigner> = sns[1..].iter().collect();
            let lease = q
                .issue_lease(
                    member_id,
                    sns[0].cert.cert_id,
                    None,
                    StandingState::Active,
                    base_day + day_offset,
                    0,
                    Some(out.psk_b64()),
                    None,
                    &refs,
                    now,
                )
                .unwrap();
            assert_eq!(
                q.evaluate_lease_token(&lease.token, now).unwrap().access,
                PeerStandingAccess::Full
            );
        }

        // Verify ±1h UTC midnight dual-PSK overlap works on normal daily rollover.
        let day2_midnight = t0 + Duration::hours(48);
        let sched = psk_orch.current_schedule().unwrap();
        assert!(sched
            .acceptable_prev_psk(day2_midnight + Duration::minutes(30))
            .is_some());
        assert!(sched
            .acceptable_prev_psk(day2_midnight + Duration::minutes(61))
            .is_none());

        // Pre-strike warning push-attempt logs during 48h CAPMail blackhole:
        let ob = HnrObligationSnapshot {
            info_hash_v1: info_hash.clone(),
            member_cert_id: member_id,
            window_deadline_at: deadline,
            partition_grace_active: false,
            post_sunset_grace_active: false,
        };
        let w24 = WarningAttemptRecord::sign(
            swarm_id(),
            &info_hash,
            member_id,
            WarningStage::TMinus24h,
            deadline - Duration::hours(24),
            deadline,
            WarningAttemptOutcome::DeliveryReceipt {
                receipt_id: "rcpt-24h".into(),
                delivered_at: deadline - Duration::hours(24) + Duration::seconds(2),
            },
            &sns[1],
        )
        .unwrap();
        let w12_failed = WarningAttemptRecord::sign(
            swarm_id(),
            &info_hash,
            member_id,
            WarningStage::TMinus12h,
            deadline - Duration::hours(12),
            deadline,
            WarningAttemptOutcome::DeliveryAttemptFailed {
                error_code: "CAPMAIL_RELAY_TIMEOUT".into(),
                retry_count: 3,
                failed_at: deadline - Duration::hours(12) + Duration::seconds(30),
            },
            &sns[2],
        )
        .unwrap();
        let w2_failed = WarningAttemptRecord::sign(
            swarm_id(),
            &info_hash,
            member_id,
            WarningStage::TMinus2h,
            deadline - Duration::hours(2),
            deadline,
            WarningAttemptOutcome::DeliveryAttemptFailed {
                error_code: "CAPMAIL_RELAY_BLACKHOLE".into(),
                retry_count: 5,
                failed_at: deadline - Duration::hours(2) + Duration::seconds(45),
            },
            &sns[3],
        )
        .unwrap();

        // Missing T-2h warning BLOCKS strike finalization!
        let err = q.can_finalize_hnr_strike(&ob, &[w24.clone(), w12_failed.clone()], deadline);
        assert_eq!(
            err,
            Err(QuorumError::MissingWarningStages(vec![
                WarningStage::TMinus2h
            ]))
        );

        // Tampered T-2h signature also BLOCKS strike finalization!
        let mut tampered_w2 = w2_failed.clone();
        tampered_w2.signature_b64 = "AAAA".into();
        let err_tampered = q.can_finalize_hnr_strike(
            &ob,
            &[w24.clone(), w12_failed.clone(), tampered_w2],
            deadline,
        );
        assert_eq!(
            err_tampered,
            Err(QuorumError::MissingWarningStages(vec![
                WarningStage::TMinus2h
            ]))
        );

        // Signed DeliveryAttemptFailed on T-12h and T-2h STILL permits strike finalization!
        assert!(q
            .can_finalize_hnr_strike(&ob, &[w24, w12_failed, w2_failed.clone()], deadline)
            .is_ok());

        // Partition grace suppresses false HnR strike even with all 3 signed warnings.
        let mut ob_grace = ob;
        ob_grace.partition_grace_active = true;
        assert_eq!(
            q.can_finalize_hnr_strike(&ob_grace, &[w2_failed], deadline),
            Err(QuorumError::GraceSuppressesStrike("partition_grace_72h"))
        );
    }

    #[test]
    fn eviction_pcs_rollover_excludes_evicted_supernode_and_drops_prev_psk() {
        let now = Utc.with_ymd_and_hms(2026, 12, 26, 0, 10, 0).unwrap();
        let day = now.timestamp().div_euclid(86_400) as u64;
        let sns = make_supernodes(5, now);
        let mut q =
            WitnessQuorumCoordinator::new(swarm_id(), sns.iter().map(|s| s.cert.clone()).collect())
                .unwrap();
        let mut orch = PskRolloverOrchestrator::new(swarm_id()).unwrap();
        let active_certs: Vec<SwarmSupernodeCert> = sns.iter().map(|s| s.cert.clone()).collect();

        // Day rollover with 1 node dropping between Round 1 and Round 2 still succeeds (4 >= K=3).
        let mut dropped = BTreeSet::new();
        dropped.insert(sns[4].cert.cert_id);
        let r0 = orch
            .execute_rollover(day, 0, &active_certs, &sns, &dropped, now)
            .unwrap();
        assert_eq!(r0.summary.committed_cert_ids.len(), 5);
        assert_eq!(r0.summary.revealed_cert_ids.len(), 4);
        assert_eq!(r0.derived_by.len(), 4);

        // Midnight advance next day would keep prev_day_psk; eviction on SAME day drops it!
        let r_next_day = orch
            .execute_rollover(day + 1, 0, &active_certs, &sns, &BTreeSet::new(), now)
            .unwrap();
        assert!(r_next_day
            .schedule
            .acceptable_prev_psk(now + Duration::hours(24))
            .is_some());

        // Evict sns[4] mid-day -> (day + 1, rev = 1), completely new PSK, prev_psk wiped immediately!
        let evicted_id = sns[4].cert.cert_id;
        let r_evict = orch
            .trigger_eviction_pcs_rollover(&mut q, evicted_id, &sns, now + Duration::hours(25))
            .unwrap();
        assert_eq!(r_evict.day, day + 1);
        assert_eq!(r_evict.rev, 1);
        assert_ne!(*r_evict.psk, *r_next_day.psk);
        assert!(!r_evict.derived_by.contains(&evicted_id));
        assert!(!r_evict.summary.committed_cert_ids.contains(&evicted_id));
        assert!(r_evict
            .schedule
            .acceptable_prev_psk(now + Duration::hours(24))
            .is_none());

        // Verify evicted Supernode attempting to run finalize_psk directly is rejected fail-closed.
        let remaining_certs = q.active_supernodes(now + Duration::hours(25));
        let evicted_session = PskEpochSession::start_round1(
            &swarm_id(),
            r_evict.day,
            r_evict.rev,
            sns[4].cert.clone(),
            sns[4].key.clone(),
            &remaining_certs,
        )
        .unwrap();
        assert!(evicted_session
            .finalize_psk(&[], &[], &r_evict.summary, &remaining_certs)
            .is_err());

        // Replay of old (day + 1, rev = 0) rejected.
        assert!(matches!(
            orch.execute_rollover(
                day + 1,
                0,
                &remaining_certs,
                &sns[..4],
                &BTreeSet::new(),
                now
            ),
            Err(QuorumError::NonMonotonicEpoch { .. })
        ));
    }
}
