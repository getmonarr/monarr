//! Recursive tree certificates (`tree_depth = 0..=4`), adaptive Witness quorums,
//! standing leases (`scap1.*`), Supernode key rotations, and pure-`ring` pairwise-sealed
//! X25519 + HKDF-SHA256 `SwarmEpochPSK_e` quorum rollover.

use crate::{
    canonical_json_bytes, decode_ed25519_pubkey_b64, decode_x25519_pubkey_b64, validate_hex32,
    verify_ed25519_b64, AlgId, SigEnvelope, SwarmCryptoError, SwarmSigningKey, CLOCK_SKEW_SECS,
    MAX_ENVELOPE_BYTES, MAX_SUPERNODES, MAX_TREE_DEPTH, PREFIX_LEASE, PROTO_EPOCH_V1,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64URL, Engine as _};
use chrono::{DateTime, Duration, Utc};
use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_256_GCM, NONCE_LEN};
use ring::agreement::{agree_ephemeral, EphemeralPrivateKey, UnparsedPublicKey, X25519};
use ring::hkdf::{KeyType, Salt, HKDF_SHA256};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use uuid::{Uuid, Version};
use zeroize::Zeroizing;

/// Canonical domain tag for signed [`SwarmSupernodeCert`] envelopes.
pub const DOMAIN_SUPERNODE_CERT: &str = "monarr.swarm.supernode_cert.v1";
/// Canonical domain tag for signed [`SwarmMemberCert`] Witness signatures.
pub const DOMAIN_MEMBER_CERT: &str = "monarr.swarm.member_cert.v1";
/// Canonical domain tag for signed [`SwarmStandingLease`] Witness signatures.
pub const DOMAIN_STANDING_LEASE: &str = "monarr.swarm.standing_lease.v1";
/// Canonical domain tag for [`SupernodeRotationStatement`].
pub const DOMAIN_SUPERNODE_ROTATION: &str = "monarr.swarm.supernode_rotation.v1";
/// Canonical domain tag for Round-1 PSK commitments.
pub const DOMAIN_PSK_ROUND1: &str = "monarr.swarm.psk_round1.v1";
/// Canonical domain tag for Round-2 PSK pairwise seals.
pub const DOMAIN_PSK_ROUND2: &str = "monarr.swarm.psk_round2.v1";
/// Canonical domain tag for `SwarmOperationalEpochSummary` Witness quorum agreement.
pub const DOMAIN_EPOCH_SUMMARY: &str = "monarr.swarm.epoch_summary.v1";

/// Uniform Supernode certificate TTL (`180d`).
pub const SUPERNODE_TTL_DAYS: i64 = 180;
/// Normal `SwarmStandingLease` TTL (`6h`).
pub const LEASE_TTL_SECS: i64 = 6 * 3600;
/// Degraded (`|S| == 3`) `SwarmStandingLease` TTL (`2h`).
pub const DEGRADED_LEASE_TTL_SECS: i64 = 2 * 3600;
/// `SEED_ONLY` offline partition fallback window past lease expiry (`72h`).
pub const PARTITION_SEED_ONLY_FALLBACK_SECS: i64 = 72 * 3600;
/// Dual-key rotation grace window (`7d`).
pub const ROTATION_GRACE_DAYS: i64 = 7;

/// Adaptive Witness quorum policy derived strictly from active unrevoked Supernode count `|S|`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WitnessQuorumPolicy {
    pub threshold: usize,
    pub panel_size: usize,
    pub degraded_seed_only_strikes_paused: bool,
    pub lease_ttl_secs: i64,
}

/// Compute adaptive Witness quorum threshold from active Supernode count `|S|`.
///
/// - `|S| >= 5` -> `3-of-5`, `6h` leases
/// - `|S| == 4` -> `2-of-3`, `6h` leases
/// - `|S| == 3` -> `1-of-2`, degraded `2h` leases only with strikes paused fail-closed
/// - `|S| < 3`  -> fail closed (`InsufficientQuorum`)
pub fn adaptive_witness_quorum(
    active_supernodes: usize,
) -> Result<WitnessQuorumPolicy, SwarmCryptoError> {
    match active_supernodes {
        n if n >= 5 => Ok(WitnessQuorumPolicy {
            threshold: 3,
            panel_size: 5,
            degraded_seed_only_strikes_paused: false,
            lease_ttl_secs: LEASE_TTL_SECS,
        }),
        4 => Ok(WitnessQuorumPolicy {
            threshold: 2,
            panel_size: 3,
            degraded_seed_only_strikes_paused: false,
            lease_ttl_secs: LEASE_TTL_SECS,
        }),
        3 => Ok(WitnessQuorumPolicy {
            threshold: 1,
            panel_size: 2,
            degraded_seed_only_strikes_paused: true,
            lease_ttl_secs: DEGRADED_LEASE_TTL_SECS,
        }),
        n => Err(SwarmCryptoError::InsufficientQuorum { got: n, need: 3 }),
    }
}

/// Single Supernode Witness signature referencing its random UUIDv4 `cert_id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WitnessSignature {
    pub signer_cert_id: Uuid,
    pub alg: AlgId,
    pub signature_b64: String,
}

/// Verify deduplicated active Supernode Witness signatures excluding optional disallowed `cert_id`s.
pub(crate) fn verify_witness_multisig(
    signing_bytes: &[u8],
    sigs: &[WitnessSignature],
    active_supernodes: &[SwarmSupernodeCert],
    excluded_cert_ids: &BTreeSet<Uuid>,
    required_threshold: usize,
) -> Result<BTreeSet<Uuid>, SwarmCryptoError> {
    let by_id: BTreeMap<Uuid, &SwarmSupernodeCert> = active_supernodes
        .iter()
        .filter(|sn| sn.tree_depth == 0)
        .map(|sn| (sn.cert_id, sn))
        .collect();
    let mut valid_signers = BTreeSet::new();
    for ws in sigs {
        if ws.alg != AlgId::Ed25519V1 {
            return Err(SwarmCryptoError::UnsupportedAlgorithm(
                ws.alg.as_str().into(),
            ));
        }
        if excluded_cert_ids.contains(&ws.signer_cert_id) {
            continue;
        }
        if valid_signers.contains(&ws.signer_cert_id) {
            continue;
        }
        let Some(sn) = by_id.get(&ws.signer_cert_id) else {
            continue;
        };
        let pk = decode_ed25519_pubkey_b64(&sn.ed25519_pubkey_b64)?;
        if verify_ed25519_b64(&pk, signing_bytes, &ws.signature_b64).is_ok() {
            valid_signers.insert(ws.signer_cert_id);
        }
    }
    if valid_signers.len() < required_threshold {
        return Err(SwarmCryptoError::InsufficientQuorum {
            got: valid_signers.len(),
            need: required_threshold,
        });
    }
    Ok(valid_signers)
}

/// Cluster Supernode certificate (`tree_depth = 0`, `cluster_anchor_cert_id == cert_id`,
/// `lineage_path == []`, uniform `180d` TTL).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SwarmSupernodeCert {
    pub cert_id: Uuid,
    pub tree_depth: u8,
    pub cluster_anchor_cert_id: Uuid,
    pub lineage_path: Vec<Uuid>,
    pub ed25519_pubkey_b64: String,
    pub sn_x25519_pubkey_b64: String,
    pub capmail_commitment: String,
    pub invite_quota: u32,
    pub issued_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}

impl SwarmSupernodeCert {
    /// Construct a canonical `tree_depth = 0` Supernode certificate with uniform `180d` TTL.
    pub fn new_uniform(
        cert_id: Uuid,
        ed25519_pubkey_b64: String,
        sn_x25519_pubkey_b64: String,
        capmail_commitment: String,
        invite_quota: u32,
        issued_at: DateTime<Utc>,
    ) -> Self {
        Self {
            cert_id,
            tree_depth: 0,
            cluster_anchor_cert_id: cert_id,
            lineage_path: Vec::new(),
            ed25519_pubkey_b64,
            sn_x25519_pubkey_b64,
            capmail_commitment,
            invite_quota,
            issued_at,
            expires_at: issued_at + Duration::days(SUPERNODE_TTL_DAYS),
        }
    }

    /// Validate structural invariants for a `tree_depth = 0` Supernode cert.
    pub fn validate(&self, now: DateTime<Utc>) -> Result<(), SwarmCryptoError> {
        if self.cert_id.get_version() != Some(Version::Random) {
            return Err(SwarmCryptoError::Malformed(
                "Supernode cert_id must be UUIDv4".into(),
            ));
        }
        if self.tree_depth != 0 {
            return Err(SwarmCryptoError::Malformed(
                "SwarmSupernodeCert tree_depth must be 0".into(),
            ));
        }
        if self.cluster_anchor_cert_id != self.cert_id {
            return Err(SwarmCryptoError::Malformed(
                "SwarmSupernodeCert cluster_anchor_cert_id must equal cert_id".into(),
            ));
        }
        if !self.lineage_path.is_empty() {
            return Err(SwarmCryptoError::Malformed(
                "SwarmSupernodeCert lineage_path must be empty".into(),
            ));
        }
        let _ = decode_ed25519_pubkey_b64(&self.ed25519_pubkey_b64)?;
        let _ = decode_x25519_pubkey_b64(&self.sn_x25519_pubkey_b64)?;
        let _ = validate_hex32(&self.capmail_commitment, "capmail_commitment")?;
        if self.expires_at - self.issued_at != Duration::days(SUPERNODE_TTL_DAYS) {
            return Err(SwarmCryptoError::Malformed(
                "SwarmSupernodeCert must use uniform 180d TTL".into(),
            ));
        }
        if now + Duration::seconds(CLOCK_SKEW_SECS) < self.issued_at {
            return Err(SwarmCryptoError::NotYetValid(
                "Supernode cert not yet valid".into(),
            ));
        }
        if now > self.expires_at + Duration::seconds(CLOCK_SKEW_SECS) {
            return Err(SwarmCryptoError::Expired("Supernode cert expired".into()));
        }
        Ok(())
    }

    /// Verify a root-signed [`SwarmSupernodeCert`] envelope.
    pub fn verify(
        &self,
        env: &SigEnvelope<Self>,
        root_pk: &[u8; 32],
        swarm_id_hex: &str,
        now: DateTime<Utc>,
    ) -> Result<(), SwarmCryptoError> {
        if &env.payload != self {
            return Err(SwarmCryptoError::Malformed(
                "Supernode cert envelope payload mismatch".into(),
            ));
        }
        env.verify(root_pk, DOMAIN_SUPERNODE_CERT, swarm_id_hex)?;
        self.validate(now)
    }
}

/// Recursive Member certificate (`tree_depth = 1..=4`, `lineage_path.len() == tree_depth`,
/// `tree_depth == 4` hard-codes `can_invite = false`, Witness co-signed).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SwarmMemberCert {
    pub cert_id: Uuid,
    pub tree_depth: u8,
    pub cluster_anchor_cert_id: Uuid,
    pub parent_id: Uuid,
    pub lineage_path: Vec<Uuid>,
    pub member_ed25519_pubkey_b64: String,
    pub capmail_commitment: String,
    pub can_invite: bool,
    pub invite_quota: u32,
    pub issued_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    pub witness_sigs: Vec<WitnessSignature>,
}

impl SwarmMemberCert {
    /// Canonical signing bytes excluding `witness_sigs` so multiple Witnesses sign the same payload.
    pub fn signing_bytes(&self, swarm_id_hex: &str) -> Result<Vec<u8>, SwarmCryptoError> {
        let _ = validate_hex32(swarm_id_hex, "swarm_id_hex")?;
        canonical_json_bytes(&(
            "monarr.swarm.sig.v1",
            PROTO_EPOCH_V1,
            AlgId::Ed25519V1.as_str(),
            DOMAIN_MEMBER_CERT,
            swarm_id_hex,
            self.cert_id,
            self.tree_depth,
            self.cluster_anchor_cert_id,
            self.parent_id,
            &self.lineage_path,
            &self.member_ed25519_pubkey_b64,
            &self.capmail_commitment,
            self.can_invite,
            self.invite_quota,
            self.issued_at,
            self.expires_at,
        ))
    }

    /// Sign this member certificate with the provided Witness `(key, cert)` pairs.
    pub fn sign_witnesses(
        &mut self,
        swarm_id_hex: &str,
        witnesses: &[(SwarmSigningKey, SwarmSupernodeCert)],
    ) -> Result<(), SwarmCryptoError> {
        let msg = self.signing_bytes(swarm_id_hex)?;
        self.witness_sigs = witnesses
            .iter()
            .map(|(sk, cert)| WitnessSignature {
                signer_cert_id: cert.cert_id,
                alg: AlgId::Ed25519V1,
                signature_b64: sk.sign_b64(&msg),
            })
            .collect();
        Ok(())
    }

    /// Validate tree depth invariants, `can_invite` ceiling at depth 4, expiry, and `K`-of-`M`
    /// non-cluster Witness co-signatures.
    pub fn verify(
        &self,
        swarm_id_hex: &str,
        active_supernodes: &[SwarmSupernodeCert],
        now: DateTime<Utc>,
    ) -> Result<(), SwarmCryptoError> {
        if self.cert_id.get_version() != Some(Version::Random) {
            return Err(SwarmCryptoError::Malformed(
                "member cert_id must be UUIDv4".into(),
            ));
        }
        if !(1..=MAX_TREE_DEPTH).contains(&self.tree_depth) {
            return Err(SwarmCryptoError::Malformed(format!(
                "SwarmMemberCert tree_depth ({}) must be in 1..={MAX_TREE_DEPTH}",
                self.tree_depth
            )));
        }
        if self.lineage_path.len() != self.tree_depth as usize {
            return Err(SwarmCryptoError::Malformed(
                "lineage_path length must equal tree_depth".into(),
            ));
        }
        if self.lineage_path.first() != Some(&self.cluster_anchor_cert_id) {
            return Err(SwarmCryptoError::Malformed(
                "lineage_path[0] must equal cluster_anchor_cert_id".into(),
            ));
        }
        if self.lineage_path.last() != Some(&self.parent_id) {
            return Err(SwarmCryptoError::Malformed(
                "lineage_path.last() must equal parent_id".into(),
            ));
        }
        let mut unique_lineage = BTreeSet::new();
        for &node_id in &self.lineage_path {
            if node_id == self.cert_id || !unique_lineage.insert(node_id) {
                return Err(SwarmCryptoError::Malformed(
                    "lineage_path contains cycle or self-reference".into(),
                ));
            }
        }
        if self.tree_depth == MAX_TREE_DEPTH && (self.can_invite || self.invite_quota != 0) {
            return Err(SwarmCryptoError::ScopeDenied(
                "tree_depth == 4 hard-codes can_invite = false and invite_quota = 0".into(),
            ));
        }
        let _ = decode_ed25519_pubkey_b64(&self.member_ed25519_pubkey_b64)?;
        let _ = validate_hex32(&self.capmail_commitment, "capmail_commitment")?;
        if self.expires_at <= self.issued_at {
            return Err(SwarmCryptoError::Malformed(
                "member cert expires_at must be after issued_at".into(),
            ));
        }
        if now + Duration::seconds(CLOCK_SKEW_SECS) < self.issued_at {
            return Err(SwarmCryptoError::NotYetValid(
                "member cert not yet valid".into(),
            ));
        }
        if now > self.expires_at + Duration::seconds(CLOCK_SKEW_SECS) {
            return Err(SwarmCryptoError::Expired("member cert expired".into()));
        }

        let policy = adaptive_witness_quorum(active_supernodes.len())?;
        let mut excluded = BTreeSet::new();
        excluded.insert(self.cluster_anchor_cert_id);
        let msg = self.signing_bytes(swarm_id_hex)?;
        let _ = verify_witness_multisig(
            &msg,
            &self.witness_sigs,
            active_supernodes,
            &excluded,
            policy.threshold,
        )?;
        Ok(())
    }
}

/// Dual-signed Supernode Ed25519 + X25519 rotation statement with `7d` grace overlap.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SupernodeRotationStatement {
    pub cert_id: Uuid,
    pub old_ed25519_pubkey_b64: String,
    pub new_ed25519_pubkey_b64: String,
    pub new_x25519_pubkey_b64: String,
    pub issued_at: DateTime<Utc>,
    pub grace_until: DateTime<Utc>,
    pub old_sig_b64: String,
    pub new_sig_b64: String,
}

impl SupernodeRotationStatement {
    fn signing_bytes(&self, swarm_id_hex: &str) -> Result<Vec<u8>, SwarmCryptoError> {
        let _ = validate_hex32(swarm_id_hex, "swarm_id_hex")?;
        canonical_json_bytes(&(
            "monarr.swarm.sig.v1",
            PROTO_EPOCH_V1,
            AlgId::Ed25519V1.as_str(),
            DOMAIN_SUPERNODE_ROTATION,
            swarm_id_hex,
            self.cert_id,
            &self.old_ed25519_pubkey_b64,
            &self.new_ed25519_pubkey_b64,
            &self.new_x25519_pubkey_b64,
            self.issued_at,
            self.grace_until,
        ))
    }

    /// Dual-sign rotation with both old and new Ed25519 keys.
    pub fn sign(
        swarm_id_hex: &str,
        cert_id: Uuid,
        old_key: &SwarmSigningKey,
        new_key: &SwarmSigningKey,
        new_x25519_pubkey_b64: String,
        issued_at: DateTime<Utc>,
    ) -> Result<Self, SwarmCryptoError> {
        let _ = decode_x25519_pubkey_b64(&new_x25519_pubkey_b64)?;
        let mut stmt = Self {
            cert_id,
            old_ed25519_pubkey_b64: old_key.public_key_b64(),
            new_ed25519_pubkey_b64: new_key.public_key_b64(),
            new_x25519_pubkey_b64,
            issued_at,
            grace_until: issued_at + Duration::days(ROTATION_GRACE_DAYS),
            old_sig_b64: String::new(),
            new_sig_b64: String::new(),
        };
        let msg = stmt.signing_bytes(swarm_id_hex)?;
        stmt.old_sig_b64 = old_key.sign_b64(&msg);
        stmt.new_sig_b64 = new_key.sign_b64(&msg);
        Ok(stmt)
    }

    /// Verify dual signatures and canonical key material.
    pub fn verify(
        &self,
        swarm_id_hex: &str,
        expected_old_pk: &[u8; 32],
    ) -> Result<(), SwarmCryptoError> {
        let old_pk = decode_ed25519_pubkey_b64(&self.old_ed25519_pubkey_b64)?;
        if old_pk != *expected_old_pk {
            return Err(SwarmCryptoError::InvalidKey(
                "old Supernode pubkey mismatch".into(),
            ));
        }
        let new_pk = decode_ed25519_pubkey_b64(&self.new_ed25519_pubkey_b64)?;
        let _ = decode_x25519_pubkey_b64(&self.new_x25519_pubkey_b64)?;
        if self.grace_until < self.issued_at + Duration::days(ROTATION_GRACE_DAYS) {
            return Err(SwarmCryptoError::Malformed(
                "Supernode rotation grace period must be at least 7d".into(),
            ));
        }
        let msg = self.signing_bytes(swarm_id_hex)?;
        verify_ed25519_b64(&old_pk, &msg, &self.old_sig_b64)?;
        verify_ed25519_b64(&new_pk, &msg, &self.new_sig_b64)?;
        Ok(())
    }
}

/// Standing access state embedded in a [`SwarmStandingLease`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum StandingState {
    Active,
    SeedOnly,
    RestrictedAccess,
    Frozen,
}

/// Lease verification outcome distinguishing active vs `72h` `SEED_ONLY` partition fallback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeaseValidity {
    Active,
    SeedOnlyPartitionFallback,
}

/// Unified `6h` Witness multi-sig standing lease (`scap1.<b64url>`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SwarmStandingLease {
    pub proto_epoch: u32,
    pub alg: AlgId,
    pub swarm_id_hex: String,
    pub lease_id: Uuid,
    pub member_cert_id: Uuid,
    pub cluster_anchor_cert_id: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sponsor_cert_id: Option<Uuid>,
    pub standing_state: StandingState,
    pub issued_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    pub operational_epoch_day: u64,
    pub operational_epoch_rev: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sealed_epoch_psk_b64: Option<String>,
    pub witness_sigs: Vec<WitnessSignature>,
}

impl SwarmStandingLease {
    /// Canonical signing transcript excluding `witness_sigs`.
    pub fn signing_bytes(&self) -> Result<Vec<u8>, SwarmCryptoError> {
        let _ = validate_hex32(&self.swarm_id_hex, "swarm_id_hex")?;
        canonical_json_bytes(&(
            "monarr.swarm.sig.v1",
            self.proto_epoch,
            self.alg.as_str(),
            DOMAIN_STANDING_LEASE,
            &self.swarm_id_hex,
            self.lease_id,
            self.member_cert_id,
            self.cluster_anchor_cert_id,
            self.sponsor_cert_id,
            self.standing_state,
            self.issued_at,
            self.expires_at,
            self.operational_epoch_day,
            self.operational_epoch_rev,
            &self.sealed_epoch_psk_b64,
        ))
    }

    /// Sign lease with Witness `(key, cert)` references.
    pub fn sign_witnesses(
        &mut self,
        witnesses: &[&(SwarmSigningKey, SwarmSupernodeCert)],
    ) -> Result<(), SwarmCryptoError> {
        let msg = self.signing_bytes()?;
        self.witness_sigs = witnesses
            .iter()
            .map(|(sk, cert)| WitnessSignature {
                signer_cert_id: cert.cert_id,
                alg: AlgId::Ed25519V1,
                signature_b64: sk.sign_b64(&msg),
            })
            .collect();
        Ok(())
    }

    /// Encode into `scap1.<b64url>` enforcing `<= 16 KiB`.
    pub fn encode(&self) -> Result<String, SwarmCryptoError> {
        let json = canonical_json_bytes(self)?;
        let out = format!("{PREFIX_LEASE}{}", B64URL.encode(&json));
        if out.len() > MAX_ENVELOPE_BYTES {
            return Err(SwarmCryptoError::PayloadTooLarge {
                size: out.len(),
                max: MAX_ENVELOPE_BYTES,
            });
        }
        Ok(out)
    }

    /// Decode `scap1.<b64url>` enforcing prefix, no whitespace, `<= 16 KiB`, and `deny_unknown_fields`.
    pub fn decode(raw: &str) -> Result<Self, SwarmCryptoError> {
        if raw.len() > MAX_ENVELOPE_BYTES {
            return Err(SwarmCryptoError::PayloadTooLarge {
                size: raw.len(),
                max: MAX_ENVELOPE_BYTES,
            });
        }
        if raw.chars().any(char::is_whitespace) {
            return Err(SwarmCryptoError::Malformed(
                "standing lease contains whitespace".into(),
            ));
        }
        let b64 = raw.strip_prefix(PREFIX_LEASE).ok_or_else(|| {
            SwarmCryptoError::Malformed("standing lease missing 'scap1.' prefix".into())
        })?;
        let bytes = B64URL
            .decode(b64.as_bytes())
            .map_err(|e| SwarmCryptoError::Malformed(format!("invalid lease base64url: {e}")))?;
        serde_json::from_slice(&bytes)
            .map_err(|e| SwarmCryptoError::Malformed(format!("invalid lease JSON: {e}")))
    }

    /// Return `true` when proactive renewal threshold (`50%` TTL, i.e., `3h` on a `6h` lease) is reached.
    pub fn needs_renewal(&self, now: DateTime<Utc>) -> bool {
        let ttl_secs = (self.expires_at - self.issued_at).num_seconds();
        now >= self.issued_at + Duration::seconds(ttl_secs / 2)
    }

    /// Verify Witness multi-sig (deduplicated, excluding `cluster_anchor_cert_id` and
    /// `sponsor_cert_id`), adaptive quorum TTL, `±120s` clock skew, and `72h` `SEED_ONLY` fallback.
    pub fn verify(
        &self,
        expected_swarm_id_hex: &str,
        active_supernodes: &[SwarmSupernodeCert],
        now: DateTime<Utc>,
    ) -> Result<LeaseValidity, SwarmCryptoError> {
        if self.proto_epoch != PROTO_EPOCH_V1 {
            return Err(SwarmCryptoError::EpochMismatch {
                expected: PROTO_EPOCH_V1,
                actual: self.proto_epoch,
            });
        }
        if self.alg != AlgId::Ed25519V1 {
            return Err(SwarmCryptoError::UnsupportedAlgorithm(
                self.alg.as_str().into(),
            ));
        }
        if self.swarm_id_hex != expected_swarm_id_hex {
            return Err(SwarmCryptoError::SwarmIdMismatch);
        }
        let policy = adaptive_witness_quorum(active_supernodes.len())?;
        let ttl_secs = (self.expires_at - self.issued_at).num_seconds();
        if ttl_secs <= 0 || ttl_secs > policy.lease_ttl_secs {
            return Err(SwarmCryptoError::Malformed(format!(
                "standing lease TTL ({ttl_secs}s) outside allowed 1..={}s",
                policy.lease_ttl_secs
            )));
        }
        if now + Duration::seconds(CLOCK_SKEW_SECS) < self.issued_at {
            return Err(SwarmCryptoError::NotYetValid(
                "standing lease not yet valid".into(),
            ));
        }

        let mut excluded = BTreeSet::new();
        excluded.insert(self.cluster_anchor_cert_id);
        if let Some(sponsor) = self.sponsor_cert_id {
            excluded.insert(sponsor);
        }
        let msg = self.signing_bytes()?;
        let _ = verify_witness_multisig(
            &msg,
            &self.witness_sigs,
            active_supernodes,
            &excluded,
            policy.threshold,
        )?;

        if now <= self.expires_at + Duration::seconds(CLOCK_SKEW_SECS) {
            Ok(LeaseValidity::Active)
        } else if now <= self.expires_at + Duration::seconds(PARTITION_SEED_ONLY_FALLBACK_SECS) {
            Ok(LeaseValidity::SeedOnlyPartitionFallback)
        } else {
            Err(SwarmCryptoError::Expired(
                "standing lease exceeded 72h partition fallback window".into(),
            ))
        }
    }
}

/// Round-1 commitment published by an active Supernode during daily or eviction PSK rollover.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PskRound1Commit {
    pub swarm_id_hex: String,
    pub day: u64,
    pub rev: u32,
    pub cert_id: Uuid,
    pub commit_hash_hex: String,
    /// Per-sender single-use X25519 ephemeral receiving public key (pure `ring` forward secrecy).
    pub peer_ephem_pks_b64: BTreeMap<Uuid, String>,
    pub signature_b64: String,
}

impl PskRound1Commit {
    fn signing_bytes(&self) -> Result<Vec<u8>, SwarmCryptoError> {
        canonical_json_bytes(&(
            "monarr.swarm.sig.v1",
            PROTO_EPOCH_V1,
            AlgId::Ed25519V1.as_str(),
            DOMAIN_PSK_ROUND1,
            &self.swarm_id_hex,
            self.day,
            self.rev,
            self.cert_id,
            &self.commit_hash_hex,
            &self.peer_ephem_pks_b64,
        ))
    }

    /// Verify this Round-1 commitment against the issuing active Supernode cert.
    pub fn verify(
        &self,
        expected_swarm_id_hex: &str,
        expected_day: u64,
        expected_rev: u32,
        active_supernodes: &[SwarmSupernodeCert],
    ) -> Result<(), SwarmCryptoError> {
        if self.swarm_id_hex != expected_swarm_id_hex {
            return Err(SwarmCryptoError::SwarmIdMismatch);
        }
        if self.day != expected_day || self.rev != expected_rev {
            return Err(SwarmCryptoError::Malformed(
                "PSK round-1 epoch (day, rev) mismatch".into(),
            ));
        }
        let _ = validate_hex32(&self.commit_hash_hex, "commit_hash_hex")?;
        for pk_b64 in self.peer_ephem_pks_b64.values() {
            let _ = decode_x25519_pubkey_b64(pk_b64)?;
        }
        let sn = active_supernodes
            .iter()
            .find(|c| c.cert_id == self.cert_id && c.tree_depth == 0)
            .ok_or_else(|| {
                SwarmCryptoError::InvalidKey("round-1 signer is not an active Supernode".into())
            })?;
        let pk = decode_ed25519_pubkey_b64(&sn.ed25519_pubkey_b64)?;
        verify_ed25519_b64(&pk, &self.signing_bytes()?, &self.signature_b64)
    }
}

/// Pairwise AES-256-GCM sealed entropy share sent from `sender_cert_id` to `recipient_cert_id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PskSealedShare {
    pub recipient_cert_id: Uuid,
    pub sender_ephem_pubkey_b64: String,
    pub nonce_b64: String,
    pub ciphertext_b64: String,
}

/// Round-2 pairwise-sealed shares broadcast by an active Supernode.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PskRound2Seal {
    pub swarm_id_hex: String,
    pub day: u64,
    pub rev: u32,
    pub sender_cert_id: Uuid,
    pub sealed_shares: BTreeMap<Uuid, PskSealedShare>,
    pub signature_b64: String,
}

impl PskRound2Seal {
    fn signing_bytes(&self) -> Result<Vec<u8>, SwarmCryptoError> {
        canonical_json_bytes(&(
            "monarr.swarm.sig.v1",
            PROTO_EPOCH_V1,
            AlgId::Ed25519V1.as_str(),
            DOMAIN_PSK_ROUND2,
            &self.swarm_id_hex,
            self.day,
            self.rev,
            self.sender_cert_id,
            &self.sealed_shares,
        ))
    }

    /// Verify Round-2 envelope signature and epoch match.
    pub fn verify(
        &self,
        expected_swarm_id_hex: &str,
        expected_day: u64,
        expected_rev: u32,
        active_supernodes: &[SwarmSupernodeCert],
    ) -> Result<(), SwarmCryptoError> {
        if self.swarm_id_hex != expected_swarm_id_hex {
            return Err(SwarmCryptoError::SwarmIdMismatch);
        }
        if self.day != expected_day || self.rev != expected_rev {
            return Err(SwarmCryptoError::Malformed(
                "PSK round-2 epoch (day, rev) mismatch".into(),
            ));
        }
        let sn = active_supernodes
            .iter()
            .find(|c| c.cert_id == self.sender_cert_id && c.tree_depth == 0)
            .ok_or_else(|| {
                SwarmCryptoError::InvalidKey("round-2 signer is not an active Supernode".into())
            })?;
        let pk = decode_ed25519_pubkey_b64(&sn.ed25519_pubkey_b64)?;
        verify_ed25519_b64(&pk, &self.signing_bytes()?, &self.signature_b64)
    }
}

/// Quorum-signed operational epoch summary locking the canonical `revealed_cert_ids` subset
/// (`|revealed| >= K`) so one mid-round crashing Supernode never stalls PSK rollover.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SwarmOperationalEpochSummary {
    pub swarm_id_hex: String,
    pub day: u64,
    pub rev: u32,
    pub committed_cert_ids: Vec<Uuid>,
    pub revealed_cert_ids: Vec<Uuid>,
    pub epoch_beacon_hex: String,
    pub issued_at: DateTime<Utc>,
    pub quorum_sigs: Vec<WitnessSignature>,
}

impl SwarmOperationalEpochSummary {
    fn signing_bytes(&self) -> Result<Vec<u8>, SwarmCryptoError> {
        canonical_json_bytes(&(
            "monarr.swarm.sig.v1",
            PROTO_EPOCH_V1,
            AlgId::Ed25519V1.as_str(),
            DOMAIN_EPOCH_SUMMARY,
            &self.swarm_id_hex,
            self.day,
            self.rev,
            &self.committed_cert_ids,
            &self.revealed_cert_ids,
            &self.epoch_beacon_hex,
            self.issued_at,
        ))
    }

    /// Compute the public PoS beacon from sorted Round-1 commitments.
    pub fn compute_beacon(
        swarm_id_hex: &str,
        day: u64,
        rev: u32,
        commits: &[PskRound1Commit],
    ) -> Result<[u8; 32], SwarmCryptoError> {
        let swarm_id = validate_hex32(swarm_id_hex, "swarm_id_hex")?;
        let mut sorted: BTreeMap<Uuid, [u8; 32]> = BTreeMap::new();
        for c in commits {
            sorted.insert(
                c.cert_id,
                validate_hex32(&c.commit_hash_hex, "commit_hash_hex")?,
            );
        }
        let mut hasher = blake3::Hasher::new();
        hasher.update(b"monarr.swarm.pos_beacon.v1");
        hasher.update(&swarm_id);
        hasher.update(&day.to_le_bytes());
        hasher.update(&rev.to_le_bytes());
        for (_, h) in sorted {
            hasher.update(&h);
        }
        Ok(*hasher.finalize().as_bytes())
    }

    /// Build and quorum-sign an operational epoch summary.
    #[allow(clippy::too_many_arguments)]
    pub fn sign_quorum(
        swarm_id_hex: &str,
        day: u64,
        rev: u32,
        mut committed_cert_ids: Vec<Uuid>,
        mut revealed_cert_ids: Vec<Uuid>,
        commits: &[PskRound1Commit],
        signers: &[(SwarmSigningKey, SwarmSupernodeCert)],
        issued_at: DateTime<Utc>,
    ) -> Result<Self, SwarmCryptoError> {
        committed_cert_ids.sort();
        committed_cert_ids.dedup();
        revealed_cert_ids.sort();
        revealed_cert_ids.dedup();
        let beacon = Self::compute_beacon(swarm_id_hex, day, rev, commits)?;
        let mut summary = Self {
            swarm_id_hex: swarm_id_hex.to_string(),
            day,
            rev,
            committed_cert_ids,
            revealed_cert_ids,
            epoch_beacon_hex: hex::encode(beacon),
            issued_at,
            quorum_sigs: Vec::new(),
        };
        let msg = summary.signing_bytes()?;
        summary.quorum_sigs = signers
            .iter()
            .map(|(sk, cert)| WitnessSignature {
                signer_cert_id: cert.cert_id,
                alg: AlgId::Ed25519V1,
                signature_b64: sk.sign_b64(&msg),
            })
            .collect();
        Ok(summary)
    }

    /// Verify quorum signatures and `|revealed| >= K` liveness/safety subset invariants.
    pub fn verify(
        &self,
        expected_swarm_id_hex: &str,
        active_supernodes: &[SwarmSupernodeCert],
    ) -> Result<(), SwarmCryptoError> {
        if self.swarm_id_hex != expected_swarm_id_hex {
            return Err(SwarmCryptoError::SwarmIdMismatch);
        }
        let _ = validate_hex32(&self.epoch_beacon_hex, "epoch_beacon_hex")?;
        let policy = adaptive_witness_quorum(active_supernodes.len())?;
        let committed_sorted = self.committed_cert_ids.windows(2).all(|w| w[0] < w[1]);
        let revealed_sorted = self.revealed_cert_ids.windows(2).all(|w| w[0] < w[1]);
        if !committed_sorted || !revealed_sorted {
            return Err(SwarmCryptoError::Malformed(
                "summary committed_cert_ids and revealed_cert_ids must be strictly sorted ascending and unique"
                    .into(),
            ));
        }
        let committed_set: BTreeSet<Uuid> = self.committed_cert_ids.iter().copied().collect();
        let revealed_set: BTreeSet<Uuid> = self.revealed_cert_ids.iter().copied().collect();
        if !revealed_set.is_subset(&committed_set) {
            return Err(SwarmCryptoError::Malformed(
                "summary revealed_cert_ids must be a subset of committed_cert_ids".into(),
            ));
        }
        if revealed_set.len() < policy.threshold {
            return Err(SwarmCryptoError::InsufficientQuorum {
                got: revealed_set.len(),
                need: policy.threshold,
            });
        }
        let empty = BTreeSet::new();
        let _ = verify_witness_multisig(
            &self.signing_bytes()?,
            &self.quorum_sigs,
            active_supernodes,
            &empty,
            policy.threshold,
        )?;
        Ok(())
    }
}

struct Len32;
impl KeyType for Len32 {
    fn len(&self) -> usize {
        32
    }
}

fn psk_commit_hash(
    swarm_id: &[u8; 32],
    day: u64,
    rev: u32,
    cert_id: Uuid,
    secret_share: &[u8; 32],
) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"monarr.swarm.psk_commit.v1");
    hasher.update(swarm_id);
    hasher.update(&day.to_le_bytes());
    hasher.update(&rev.to_le_bytes());
    hasher.update(cert_id.as_bytes());
    hasher.update(secret_share);
    *hasher.finalize().as_bytes()
}

fn derive_pairwise_aead_key(
    swarm_id: &[u8; 32],
    day: u64,
    rev: u32,
    shared_secret: &[u8],
) -> Result<[u8; 32], SwarmCryptoError> {
    let mut salt_bytes = [0u8; 44];
    salt_bytes[..32].copy_from_slice(swarm_id);
    salt_bytes[32..40].copy_from_slice(&day.to_le_bytes());
    salt_bytes[40..44].copy_from_slice(&rev.to_le_bytes());
    let prk = Salt::new(HKDF_SHA256, &salt_bytes).extract(shared_secret);
    let okm = prk
        .expand(&[b"monarr.swarm.psk_seal_kdf.v1"], Len32)
        .map_err(|_| SwarmCryptoError::CryptoFailure("HKDF expand failed".into()))?;
    let mut out = [0u8; 32];
    okm.fill(&mut out)
        .map_err(|_| SwarmCryptoError::CryptoFailure("HKDF fill failed".into()))?;
    Ok(out)
}

fn pairwise_aad(
    swarm_id_hex: &str,
    day: u64,
    rev: u32,
    sender_cert_id: Uuid,
    recipient: &SwarmSupernodeCert,
) -> Result<Vec<u8>, SwarmCryptoError> {
    canonical_json_bytes(&(
        "monarr.swarm.psk_seal.v1",
        swarm_id_hex,
        day,
        rev,
        sender_cert_id,
        recipient.cert_id,
        &recipient.sn_x25519_pubkey_b64,
    ))
}

/// Active Supernode in-memory session state for one pure-`ring` X25519 PSK rollover round.
pub struct PskEpochSession {
    swarm_id_hex: String,
    swarm_id: [u8; 32],
    day: u64,
    rev: u32,
    self_cert: SwarmSupernodeCert,
    self_key: SwarmSigningKey,
    secret_share: Zeroizing<[u8; 32]>,
    recv_ephem_privs: BTreeMap<Uuid, EphemeralPrivateKey>,
    round1: PskRound1Commit,
}

impl PskEpochSession {
    /// Start Round 1 by generating 32B CSPRNG share + per-peer single-use X25519 ephemeral keys.
    pub fn start_round1(
        swarm_id_hex: &str,
        day: u64,
        rev: u32,
        self_cert: SwarmSupernodeCert,
        self_key: SwarmSigningKey,
        active_supernodes: &[SwarmSupernodeCert],
    ) -> Result<Self, SwarmCryptoError> {
        if active_supernodes.len() > MAX_SUPERNODES {
            return Err(SwarmCryptoError::Malformed(format!(
                "active supernodes exceed {MAX_SUPERNODES}"
            )));
        }
        let swarm_id = validate_hex32(swarm_id_hex, "swarm_id_hex")?;
        let rng = SystemRandom::new();
        let mut share = Zeroizing::new([0u8; 32]);
        rng.fill(&mut *share)
            .map_err(|_| SwarmCryptoError::CryptoFailure("CSPRNG failed".into()))?;
        let commit = psk_commit_hash(&swarm_id, day, rev, self_cert.cert_id, &share);

        let mut recv_ephem_privs = BTreeMap::new();
        let mut peer_ephem_pks_b64 = BTreeMap::new();
        for peer in active_supernodes {
            if peer.cert_id == self_cert.cert_id || peer.tree_depth != 0 {
                continue;
            }
            let ephem = EphemeralPrivateKey::generate(&X25519, &rng)
                .map_err(|_| SwarmCryptoError::CryptoFailure("X25519 keygen failed".into()))?;
            let pk = ephem
                .compute_public_key()
                .map_err(|_| SwarmCryptoError::CryptoFailure("X25519 pubkey failed".into()))?;
            peer_ephem_pks_b64.insert(peer.cert_id, B64URL.encode(pk.as_ref()));
            recv_ephem_privs.insert(peer.cert_id, ephem);
        }

        let mut round1 = PskRound1Commit {
            swarm_id_hex: swarm_id_hex.to_string(),
            day,
            rev,
            cert_id: self_cert.cert_id,
            commit_hash_hex: hex::encode(commit),
            peer_ephem_pks_b64,
            signature_b64: String::new(),
        };
        round1.signature_b64 = self_key.sign_b64(&round1.signing_bytes()?);
        Ok(Self {
            swarm_id_hex: swarm_id_hex.to_string(),
            swarm_id,
            day,
            rev,
            self_cert,
            self_key,
            secret_share: share,
            recv_ephem_privs,
            round1,
        })
    }

    pub fn cert_id(&self) -> Uuid {
        self.self_cert.cert_id
    }

    pub fn round1_commit(&self) -> &PskRound1Commit {
        &self.round1
    }

    /// Execute Round 2: pairwise-seal `x_{i,e}` strictly to active unrevoked Supernodes present
    /// in `commits` and `active_supernodes`.
    pub fn produce_round2_seal(
        &self,
        commits: &[PskRound1Commit],
        active_supernodes: &[SwarmSupernodeCert],
    ) -> Result<PskRound2Seal, SwarmCryptoError> {
        let policy = adaptive_witness_quorum(active_supernodes.len())?;
        let mut valid_commits = BTreeMap::new();
        for c in commits {
            c.verify(&self.swarm_id_hex, self.day, self.rev, active_supernodes)?;
            valid_commits.insert(c.cert_id, c);
        }
        if valid_commits.len() < policy.threshold {
            return Err(SwarmCryptoError::InsufficientQuorum {
                got: valid_commits.len(),
                need: policy.threshold,
            });
        }

        let rng = SystemRandom::new();
        let mut sealed_shares = BTreeMap::new();
        for recipient in active_supernodes {
            if recipient.cert_id == self.self_cert.cert_id || recipient.tree_depth != 0 {
                continue;
            }
            let Some(recip_commit) = valid_commits.get(&recipient.cert_id) else {
                continue;
            };
            let Some(recip_ephem_b64) =
                recip_commit.peer_ephem_pks_b64.get(&self.self_cert.cert_id)
            else {
                continue;
            };
            let recip_ephem_bytes = decode_x25519_pubkey_b64(recip_ephem_b64)?;
            let sender_ephem = EphemeralPrivateKey::generate(&X25519, &rng)
                .map_err(|_| SwarmCryptoError::CryptoFailure("X25519 sender keygen".into()))?;
            let sender_ephem_pk = sender_ephem
                .compute_public_key()
                .map_err(|_| SwarmCryptoError::CryptoFailure("X25519 sender pubkey".into()))?;
            let aead_key_bytes = agree_ephemeral(
                sender_ephem,
                &UnparsedPublicKey::new(&X25519, &recip_ephem_bytes),
                |shared| derive_pairwise_aead_key(&self.swarm_id, self.day, self.rev, shared),
            )
            .map_err(|_| {
                SwarmCryptoError::CryptoFailure("X25519 agree_ephemeral failed".into())
            })??;

            let mut nonce_bytes = [0u8; NONCE_LEN];
            rng.fill(&mut nonce_bytes)
                .map_err(|_| SwarmCryptoError::CryptoFailure("nonce CSPRNG failed".into()))?;
            let aad = pairwise_aad(
                &self.swarm_id_hex,
                self.day,
                self.rev,
                self.self_cert.cert_id,
                recipient,
            )?;
            let unbound = UnboundKey::new(&AES_256_GCM, &aead_key_bytes)
                .map_err(|_| SwarmCryptoError::CryptoFailure("AES-256-GCM key init".into()))?;
            let mut buf = Zeroizing::new(self.secret_share.to_vec());
            LessSafeKey::new(unbound)
                .seal_in_place_append_tag(
                    Nonce::assume_unique_for_key(nonce_bytes),
                    Aad::from(&aad),
                    &mut *buf,
                )
                .map_err(|_| SwarmCryptoError::CryptoFailure("AES-256-GCM seal failed".into()))?;

            sealed_shares.insert(
                recipient.cert_id,
                PskSealedShare {
                    recipient_cert_id: recipient.cert_id,
                    sender_ephem_pubkey_b64: B64URL.encode(sender_ephem_pk.as_ref()),
                    nonce_b64: B64URL.encode(nonce_bytes),
                    ciphertext_b64: B64URL.encode(&*buf),
                },
            );
        }

        let mut seal = PskRound2Seal {
            swarm_id_hex: self.swarm_id_hex.clone(),
            day: self.day,
            rev: self.rev,
            sender_cert_id: self.self_cert.cert_id,
            sealed_shares,
            signature_b64: String::new(),
        };
        seal.signature_b64 = self.self_key.sign_b64(&seal.signing_bytes()?);
        Ok(seal)
    }

    /// Consume ephemeral receive keys, verify every share against its Round-1 commitment, and
    /// derive `SwarmEpochPSK_e` strictly over `summary.revealed_cert_ids`.
    pub fn finalize_psk(
        mut self,
        commits: &[PskRound1Commit],
        seals: &[PskRound2Seal],
        summary: &SwarmOperationalEpochSummary,
        active_supernodes: &[SwarmSupernodeCert],
    ) -> Result<Zeroizing<[u8; 32]>, SwarmCryptoError> {
        summary.verify(&self.swarm_id_hex, active_supernodes)?;
        if summary.day != self.day || summary.rev != self.rev {
            return Err(SwarmCryptoError::Malformed(
                "summary (day, rev) mismatch".into(),
            ));
        }
        if !active_supernodes
            .iter()
            .any(|c| c.cert_id == self.self_cert.cert_id)
        {
            return Err(SwarmCryptoError::ScopeDenied(
                "excluded/evicted Supernode cannot derive epoch PSK".into(),
            ));
        }

        let mut commit_map = BTreeMap::new();
        for c in commits {
            c.verify(&self.swarm_id_hex, self.day, self.rev, active_supernodes)?;
            commit_map.insert(c.cert_id, c);
        }
        let mut committed_commits = Vec::with_capacity(summary.committed_cert_ids.len());
        for cid in &summary.committed_cert_ids {
            let r1 = commit_map.get(cid).ok_or_else(|| {
                SwarmCryptoError::Malformed("missing Round-1 commit for committed cert_id".into())
            })?;
            committed_commits.push((*r1).clone());
        }
        let expected_beacon = SwarmOperationalEpochSummary::compute_beacon(
            &self.swarm_id_hex,
            self.day,
            self.rev,
            &committed_commits,
        )?;
        if summary.epoch_beacon_hex != hex::encode(expected_beacon) {
            return Err(SwarmCryptoError::InvalidSignature(
                "summary epoch_beacon_hex does not match Round-1 commitments".into(),
            ));
        }
        let mut seal_map = BTreeMap::new();
        for s in seals {
            s.verify(&self.swarm_id_hex, self.day, self.rev, active_supernodes)?;
            seal_map.insert(s.sender_cert_id, s);
        }

        let mut ikm = Zeroizing::new(Vec::with_capacity(summary.revealed_cert_ids.len() * 32));
        for &cid in &summary.revealed_cert_ids {
            if cid == self.self_cert.cert_id {
                ikm.extend_from_slice(&*self.secret_share);
                continue;
            }
            let r1 = commit_map.get(&cid).ok_or_else(|| {
                SwarmCryptoError::Malformed("missing Round-1 commit for revealed cert_id".into())
            })?;
            let r2 = seal_map.get(&cid).ok_or_else(|| {
                SwarmCryptoError::Malformed("missing Round-2 seal for revealed cert_id".into())
            })?;
            let share = r2
                .sealed_shares
                .get(&self.self_cert.cert_id)
                .ok_or_else(|| {
                    SwarmCryptoError::ScopeDenied(
                        "no sealed share addressed to this Supernode".into(),
                    )
                })?;
            let recv_priv = self.recv_ephem_privs.remove(&cid).ok_or_else(|| {
                SwarmCryptoError::CryptoFailure("missing ephemeral key for sender".into())
            })?;
            let sender_ephem_pk = decode_x25519_pubkey_b64(&share.sender_ephem_pubkey_b64)?;
            let aead_key_bytes = agree_ephemeral(
                recv_priv,
                &UnparsedPublicKey::new(&X25519, &sender_ephem_pk),
                |shared| derive_pairwise_aead_key(&self.swarm_id, self.day, self.rev, shared),
            )
            .map_err(|_| SwarmCryptoError::CryptoFailure("X25519 decrypt agree failed".into()))??;

            let nonce_vec = B64URL
                .decode(share.nonce_b64.as_bytes())
                .map_err(|_| SwarmCryptoError::Malformed("invalid share nonce".into()))?;
            let nonce_arr: [u8; NONCE_LEN] = nonce_vec
                .try_into()
                .map_err(|_| SwarmCryptoError::Malformed("share nonce must be 12 bytes".into()))?;
            let mut ct = Zeroizing::new(
                B64URL
                    .decode(share.ciphertext_b64.as_bytes())
                    .map_err(|_| SwarmCryptoError::Malformed("invalid share ciphertext".into()))?,
            );
            let aad = pairwise_aad(&self.swarm_id_hex, self.day, self.rev, cid, &self.self_cert)?;
            let unbound = UnboundKey::new(&AES_256_GCM, &aead_key_bytes)
                .map_err(|_| SwarmCryptoError::CryptoFailure("AES-256-GCM key init".into()))?;
            let plain = LessSafeKey::new(unbound)
                .open_in_place(
                    Nonce::assume_unique_for_key(nonce_arr),
                    Aad::from(&aad),
                    &mut ct,
                )
                .map_err(|_| SwarmCryptoError::InvalidSignature("share AEAD open failed".into()))?;
            let share_arr: [u8; 32] = plain.try_into().map_err(|_| {
                SwarmCryptoError::Malformed("decrypted share must be 32 bytes".into())
            })?;
            let expected_hash = validate_hex32(&r1.commit_hash_hex, "commit_hash_hex")?;
            let actual_hash = psk_commit_hash(&self.swarm_id, self.day, self.rev, cid, &share_arr);
            if actual_hash != expected_hash {
                return Err(SwarmCryptoError::InvalidSignature(
                    "revealed PSK share does not match Round-1 commitment".into(),
                ));
            }
            ikm.extend_from_slice(&share_arr);
        }

        let mut salt_bytes = [0u8; 44];
        salt_bytes[..32].copy_from_slice(&self.swarm_id);
        salt_bytes[32..40].copy_from_slice(&self.day.to_le_bytes());
        salt_bytes[40..44].copy_from_slice(&self.rev.to_le_bytes());
        let prk = Salt::new(HKDF_SHA256, &salt_bytes).extract(&ikm);
        let okm = prk
            .expand(&[b"monarr.swarm.epoch_psk.v1"], Len32)
            .map_err(|_| SwarmCryptoError::CryptoFailure("HKDF PSK expand failed".into()))?;
        let mut out = Zeroizing::new([0u8; 32]);
        okm.fill(&mut *out)
            .map_err(|_| SwarmCryptoError::CryptoFailure("HKDF PSK fill failed".into()))?;
        Ok(out)
    }
}
