//! Signed swarm actions: `SwarmInviteToken`, `DeviceBindProof`, `SwarmReauthDecision`,
//! individual leaf-level `SwarmAdoptionCert`, invites-only `SubtreeFreezeOrder`, global
//! `FreezeOrder`, and `CapmailMigrateStatement`.

use crate::certs::{
    adaptive_witness_quorum, verify_witness_multisig, SwarmSupernodeCert, WitnessSignature,
};
use crate::{
    canonical_json_bytes, decode_ed25519_pubkey_b64, validate_hex32, AlgId, SigEnvelope,
    SwarmCryptoError, SwarmSigningKey, CLOCK_SKEW_SECS, MAX_TREE_DEPTH, PROTO_EPOCH_V1,
};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use uuid::Uuid;

pub const DOMAIN_INVITE_TOKEN: &str = "monarr.swarm.invite.v1";
pub const DOMAIN_DEVICE_BIND: &str = "monarr.swarm.device_bind.v1";
pub const DOMAIN_REAUTH_DECISION: &str = "monarr.swarm.reauth.v1";
pub const DOMAIN_ADOPTION_CERT: &str = "monarr.swarm.adoption.v1";
pub const DOMAIN_SUBTREE_FREEZE: &str = "monarr.swarm.subtree_freeze.v1";
pub const DOMAIN_FREEZE_ORDER: &str = "monarr.swarm.freeze_order.v1";
pub const DOMAIN_CAPMAIL_MIGRATE: &str = "monarr.swarm.capmail_migrate.v1";

pub const INVITE_TTL_HOURS: i64 = 72;
pub const REAUTH_MIN_TTL_SECS: i64 = 60;
pub const REAUTH_MAX_TTL_SECS: i64 = 900;
pub const SUBTREE_FREEZE_INITIAL_HOURS: i64 = 72;
pub const SUBTREE_FREEZE_MAX_DAYS: i64 = 14;
pub const SUBTREE_FREEZE_MAX_PER_30D: usize = 2;
pub const SUBTREE_FREEZE_RISK_THRESHOLD_BP: u32 = 7000;

/// Single-use `72h` invite token requiring inviter `tree_depth <= 3`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SwarmInviteToken {
    pub slot_ticket: Uuid,
    pub inviter_cert_id: Uuid,
    pub inviter_tree_depth: u8,
    pub cluster_anchor_cert_id: Uuid,
    pub issued_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}

impl SwarmInviteToken {
    pub fn verify(
        &self,
        env: &SigEnvelope<Self>,
        inviter_pubkey: &[u8; 32],
        swarm_id_hex: &str,
        now: DateTime<Utc>,
    ) -> Result<(), SwarmCryptoError> {
        if &env.payload != self {
            return Err(SwarmCryptoError::Malformed(
                "invite token envelope payload mismatch".into(),
            ));
        }
        if self.inviter_tree_depth >= MAX_TREE_DEPTH {
            return Err(SwarmCryptoError::ScopeDenied(format!(
                "inviter at tree_depth {} cannot mint invites (max {})",
                self.inviter_tree_depth,
                MAX_TREE_DEPTH - 1
            )));
        }
        let ttl = (self.expires_at - self.issued_at).num_seconds();
        if ttl <= 0 || ttl > INVITE_TTL_HOURS * 3600 {
            return Err(SwarmCryptoError::Malformed(
                "invite token TTL must be within 1..=72h".into(),
            ));
        }
        env.verify(inviter_pubkey, DOMAIN_INVITE_TOKEN, swarm_id_hex)?;
        if now + Duration::seconds(CLOCK_SKEW_SECS) < self.issued_at {
            return Err(SwarmCryptoError::NotYetValid("invite not yet valid".into()));
        }
        if now > self.expires_at + Duration::seconds(CLOCK_SKEW_SECS) {
            return Err(SwarmCryptoError::Expired("invite expired".into()));
        }
        Ok(())
    }
}

/// Device-binding attestation linking a member cert to a local node Ed25519 device key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceBindProof {
    pub member_cert_id: Uuid,
    pub device_id: Uuid,
    pub device_pubkey_b64: String,
    pub nonce_hex: String,
    pub issued_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}

impl DeviceBindProof {
    pub fn verify(
        &self,
        env: &SigEnvelope<Self>,
        member_pubkey: &[u8; 32],
        swarm_id_hex: &str,
        now: DateTime<Utc>,
    ) -> Result<(), SwarmCryptoError> {
        if &env.payload != self {
            return Err(SwarmCryptoError::Malformed(
                "device bind envelope mismatch".into(),
            ));
        }
        let _ = decode_ed25519_pubkey_b64(&self.device_pubkey_b64)?;
        let _ = validate_hex32(&self.nonce_hex, "nonce_hex")?;
        if self.expires_at <= self.issued_at {
            return Err(SwarmCryptoError::Malformed(
                "device bind invalid TTL".into(),
            ));
        }
        env.verify(member_pubkey, DOMAIN_DEVICE_BIND, swarm_id_hex)?;
        if now > self.expires_at + Duration::seconds(CLOCK_SKEW_SECS) {
            return Err(SwarmCryptoError::Expired(
                "device bind proof expired".into(),
            ));
        }
        Ok(())
    }
}

/// Step-up re-authentication decision (`60..=900s`, WebAuthn flag, bound `strike_epoch_hash`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SwarmReauthDecision {
    pub actor_cert_id: Uuid,
    pub action_hash_hex: String,
    pub strike_epoch_hash: String,
    pub decision: String,
    pub webauthn_verified: bool,
    pub issued_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}

impl SwarmReauthDecision {
    pub fn verify(
        &self,
        env: &SigEnvelope<Self>,
        actor_pubkey: &[u8; 32],
        swarm_id_hex: &str,
        require_webauthn: bool,
        now: DateTime<Utc>,
    ) -> Result<(), SwarmCryptoError> {
        if &env.payload != self {
            return Err(SwarmCryptoError::Malformed(
                "reauth decision envelope mismatch".into(),
            ));
        }
        if !matches!(
            self.decision.as_str(),
            "approve" | "deny" | "deny_and_revoke"
        ) {
            return Err(SwarmCryptoError::Malformed(
                "invalid reauth decision".into(),
            ));
        }
        let _ = validate_hex32(&self.action_hash_hex, "action_hash_hex")?;
        let _ = validate_hex32(&self.strike_epoch_hash, "strike_epoch_hash")?;
        let ttl = (self.expires_at - self.issued_at).num_seconds();
        if !(REAUTH_MIN_TTL_SECS..=REAUTH_MAX_TTL_SECS).contains(&ttl) {
            return Err(SwarmCryptoError::Malformed(format!(
                "reauth TTL ({ttl}s) must be in {REAUTH_MIN_TTL_SECS}..={REAUTH_MAX_TTL_SECS}s"
            )));
        }
        if require_webauthn && !self.webauthn_verified {
            return Err(SwarmCryptoError::ScopeDenied(
                "action requires webauthn_verified = true".into(),
            ));
        }
        env.verify(actor_pubkey, DOMAIN_REAUTH_DECISION, swarm_id_hex)?;
        if now > self.expires_at {
            return Err(SwarmCryptoError::Expired("reauth decision expired".into()));
        }
        Ok(())
    }
}

/// Strictly individual leaf-level adoption certificate resetting ONE member to `tree_depth = 1`
/// under a new Cluster Supernode (`new_lineage_path == [new_supernode_cert_id]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SwarmAdoptionCert {
    pub adopted_member_cert_id: Uuid,
    pub adopted_member_pubkey_b64: String,
    pub new_supernode_cert_id: Uuid,
    pub new_tree_depth: u8,
    pub new_lineage_path: Vec<Uuid>,
    pub issued_at: DateTime<Utc>,
    pub witness_sigs: Vec<WitnessSignature>,
}

impl SwarmAdoptionCert {
    pub fn signing_bytes(&self, swarm_id_hex: &str) -> Result<Vec<u8>, SwarmCryptoError> {
        let _ = validate_hex32(swarm_id_hex, "swarm_id_hex")?;
        canonical_json_bytes(&(
            "monarr.swarm.sig.v1",
            PROTO_EPOCH_V1,
            AlgId::Ed25519V1.as_str(),
            DOMAIN_ADOPTION_CERT,
            swarm_id_hex,
            self.adopted_member_cert_id,
            &self.adopted_member_pubkey_b64,
            self.new_supernode_cert_id,
            self.new_tree_depth,
            &self.new_lineage_path,
            self.issued_at,
        ))
    }

    pub fn sign_witnesses(
        &mut self,
        swarm_id_hex: &str,
        witnesses: &[&(SwarmSigningKey, SwarmSupernodeCert)],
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

    pub fn verify(
        &self,
        swarm_id_hex: &str,
        active_supernodes: &[SwarmSupernodeCert],
        _now: DateTime<Utc>,
    ) -> Result<(), SwarmCryptoError> {
        if self.new_tree_depth != 1 || self.new_lineage_path != [self.new_supernode_cert_id] {
            return Err(SwarmCryptoError::Malformed(
                "SwarmAdoptionCert must re-anchor a single leaf to tree_depth = 1".into(),
            ));
        }
        let _ = decode_ed25519_pubkey_b64(&self.adopted_member_pubkey_b64)?;
        if !active_supernodes
            .iter()
            .any(|s| s.cert_id == self.new_supernode_cert_id && s.tree_depth == 0)
        {
            return Err(SwarmCryptoError::InvalidKey(
                "adoption target Supernode is not active".into(),
            ));
        }
        let policy = adaptive_witness_quorum(active_supernodes.len())?;
        let mut excluded = BTreeSet::new();
        excluded.insert(self.new_supernode_cert_id);
        let _ = verify_witness_multisig(
            &self.signing_bytes(swarm_id_hex)?,
            &self.witness_sigs,
            active_supernodes,
            &excluded,
            policy.threshold,
        )?;
        Ok(())
    }
}

/// Invites-only subtree freeze order issued strictly by the target's `tree_depth == 0` Cluster
/// Supernode (`webauthn_verified == true`, `<= 2 / 30d`, `72h` initial hold renewable once up to
/// `14d` max by non-cluster Witness Quorum). Never downgrades `S = 0` grabs or seeding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubtreeFreezeOrder {
    pub order_id: Uuid,
    pub signer_cert_id: Uuid,
    pub target_cert_id: Uuid,
    pub target_cluster_anchor_cert_id: Uuid,
    pub webauthn_verified: bool,
    pub reason_code: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub risk_ratio_bp: Option<u32>,
    pub witness_audit_pending: bool,
    pub issued_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    pub invites_only: bool,
    pub renewed_by_witnesses: bool,
    #[serde(default)]
    pub witness_renewal_sigs: Vec<WitnessSignature>,
}

impl SubtreeFreezeOrder {
    fn renewal_signing_bytes(&self, swarm_id_hex: &str) -> Result<Vec<u8>, SwarmCryptoError> {
        canonical_json_bytes(&(
            "monarr.swarm.sig.v1",
            PROTO_EPOCH_V1,
            AlgId::Ed25519V1.as_str(),
            "monarr.swarm.subtree_freeze_renew.v1",
            swarm_id_hex,
            self.order_id,
            self.signer_cert_id,
            self.target_cert_id,
            self.expires_at,
        ))
    }

    pub fn verify(
        &self,
        env: &SigEnvelope<Self>,
        expected_swarm_id_hex: &str,
        expected_target_cluster_anchor: Uuid,
        active_supernodes: &[SwarmSupernodeCert],
        recent_orders_last_30d: usize,
        now: DateTime<Utc>,
    ) -> Result<(), SwarmCryptoError> {
        if &env.payload != self {
            return Err(SwarmCryptoError::Malformed(
                "SubtreeFreezeOrder envelope payload mismatch".into(),
            ));
        }
        let signer = active_supernodes
            .iter()
            .find(|s| s.cert_id == self.signer_cert_id && s.tree_depth == 0)
            .ok_or_else(|| {
                SwarmCryptoError::ScopeDenied(
                    "SubtreeFreezeOrder signer must be an active tree_depth == 0 Supernode".into(),
                )
            })?;
        if self.signer_cert_id != expected_target_cluster_anchor
            || self.target_cluster_anchor_cert_id != expected_target_cluster_anchor
        {
            return Err(SwarmCryptoError::ScopeDenied(
                "cross-cluster SubtreeFreezeOrder rejected".into(),
            ));
        }
        if !self.webauthn_verified {
            return Err(SwarmCryptoError::ScopeDenied(
                "SubtreeFreezeOrder requires webauthn_verified = true".into(),
            ));
        }
        if !self.invites_only {
            return Err(SwarmCryptoError::ScopeDenied(
                "SubtreeFreezeOrder must set invites_only = true".into(),
            ));
        }
        if recent_orders_last_30d >= SUBTREE_FREEZE_MAX_PER_30D {
            return Err(SwarmCryptoError::RateLimited(format!(
                "SubtreeFreezeOrder limit reached ({SUBTREE_FREEZE_MAX_PER_30D} per 30d)"
            )));
        }
        if !self.witness_audit_pending
            && self
                .risk_ratio_bp
                .is_none_or(|bp| bp < SUBTREE_FREEZE_RISK_THRESHOLD_BP)
        {
            return Err(SwarmCryptoError::ScopeDenied(
                "SubtreeFreezeOrder requires E_u >= 0.70 B_u or pending Witness audit".into(),
            ));
        }
        let ttl = (self.expires_at - self.issued_at).num_seconds();
        if ttl <= 0 {
            return Err(SwarmCryptoError::Malformed(
                "SubtreeFreezeOrder expires_at must be after issued_at".into(),
            ));
        }
        let signer_pk = decode_ed25519_pubkey_b64(&signer.ed25519_pubkey_b64)?;
        env.verify(&signer_pk, DOMAIN_SUBTREE_FREEZE, expected_swarm_id_hex)?;

        if self.renewed_by_witnesses {
            if ttl > SUBTREE_FREEZE_MAX_DAYS * 86_400 {
                return Err(SwarmCryptoError::Malformed(
                    "renewed SubtreeFreezeOrder exceeds 14d ceiling".into(),
                ));
            }
            let policy = adaptive_witness_quorum(active_supernodes.len())?;
            let mut excluded = BTreeSet::new();
            excluded.insert(self.signer_cert_id);
            let _ = verify_witness_multisig(
                &self.renewal_signing_bytes(expected_swarm_id_hex)?,
                &self.witness_renewal_sigs,
                active_supernodes,
                &excluded,
                policy.threshold,
            )?;
        } else if ttl > SUBTREE_FREEZE_INITIAL_HOURS * 3600 {
            return Err(SwarmCryptoError::Malformed(
                "initial SubtreeFreezeOrder hold exceeds 72h".into(),
            ));
        }
        if now > self.expires_at + Duration::seconds(CLOCK_SKEW_SECS) {
            return Err(SwarmCryptoError::Expired(
                "SubtreeFreezeOrder expired".into(),
            ));
        }
        Ok(())
    }
}

/// Severity kind for quorum-signed swarm-wide freeze orders.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum FreezeKind {
    Freeze,
    EmergencyFreeze,
}

/// Quorum-signed global freeze / emergency freeze order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FreezeOrder {
    pub order_id: Uuid,
    pub kind: FreezeKind,
    pub reason_code: String,
    pub issued_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    pub witness_sigs: Vec<WitnessSignature>,
}

impl FreezeOrder {
    pub fn signing_bytes(&self, swarm_id_hex: &str) -> Result<Vec<u8>, SwarmCryptoError> {
        canonical_json_bytes(&(
            "monarr.swarm.sig.v1",
            PROTO_EPOCH_V1,
            AlgId::Ed25519V1.as_str(),
            DOMAIN_FREEZE_ORDER,
            swarm_id_hex,
            self.order_id,
            self.kind,
            &self.reason_code,
            self.issued_at,
            self.expires_at,
        ))
    }

    pub fn verify(
        &self,
        swarm_id_hex: &str,
        active_supernodes: &[SwarmSupernodeCert],
        now: DateTime<Utc>,
    ) -> Result<(), SwarmCryptoError> {
        if self.expires_at <= self.issued_at {
            return Err(SwarmCryptoError::Malformed(
                "FreezeOrder invalid TTL".into(),
            ));
        }
        let policy = adaptive_witness_quorum(active_supernodes.len())?;
        let empty = BTreeSet::new();
        let _ = verify_witness_multisig(
            &self.signing_bytes(swarm_id_hex)?,
            &self.witness_sigs,
            active_supernodes,
            &empty,
            policy.threshold,
        )?;
        if now > self.expires_at + Duration::seconds(CLOCK_SKEW_SECS) {
            return Err(SwarmCryptoError::Expired("FreezeOrder expired".into()));
        }
        Ok(())
    }
}

/// Signed escape-hatch statement migrating a member's mailbox commitment to another (e.g.
/// self-hosted) MuddleMail CAPMail server (`"monarr.swarm.capmail_migrate.v1"`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CapmailMigrateStatement {
    pub member_cert_id: Uuid,
    pub old_capmail_commitment: String,
    pub new_capmail_commitment: String,
    pub new_server_domain: String,
    pub issued_at: DateTime<Utc>,
}

impl CapmailMigrateStatement {
    pub fn verify(
        &self,
        env: &SigEnvelope<Self>,
        member_pubkey: &[u8; 32],
        swarm_id_hex: &str,
    ) -> Result<(), SwarmCryptoError> {
        if &env.payload != self {
            return Err(SwarmCryptoError::Malformed(
                "CapmailMigrateStatement envelope mismatch".into(),
            ));
        }
        let _ = validate_hex32(&self.old_capmail_commitment, "old_capmail_commitment")?;
        let _ = validate_hex32(&self.new_capmail_commitment, "new_capmail_commitment")?;
        if self.new_server_domain.trim().is_empty()
            || self.new_server_domain.contains('/')
            || self.new_server_domain.contains('@')
        {
            return Err(SwarmCryptoError::Malformed(
                "invalid new_server_domain".into(),
            ));
        }
        env.verify(member_pubkey, DOMAIN_CAPMAIL_MIGRATE, swarm_id_hex)
    }
}
