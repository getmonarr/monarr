//! Unlinkable `svch1.` Cohort launch tickets, atomic single-claim activation proof tokens, and
//! month-quantized `EarnedFreeYear` / `GiftASeat` vouchers (`witness-multisig-v1`).
//!
//! Zero `member_id` or sequential seat index fields exist in any wire schema here.

use crate::certs::{
    adaptive_witness_quorum, verify_witness_multisig, SwarmSupernodeCert, WitnessSignature,
};
use crate::{
    canonical_json_bytes, validate_hex32, validate_year_month, AlgId, SwarmCryptoError,
    SwarmSigningKey, CLOCK_SKEW_SECS, MAX_ENVELOPE_BYTES, PREFIX_VOUCHER, PROTO_EPOCH_V1,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64URL, Engine as _};
use chrono::{DateTime, Duration, Utc};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use uuid::{Uuid, Version};

pub const DOMAIN_COHORT_TICKET: &str = "monarr.swarm.cohort_ticket.v1";
pub const DOMAIN_ACTIVATION_PROOF: &str = "monarr.swarm.activation_proof.v1";
pub const DOMAIN_VOUCHER: &str = "monarr.swarm.voucher.v1";
/// Maximum voucher expiry horizon (`180d`).
pub const VOUCHER_TTL_DAYS: i64 = 180;

/// Epoch-1 voucher signature scheme (Epoch 2 upgrades via version agility to RFC 9474 RSABSSA).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum VoucherAlg {
    #[serde(rename = "witness-multisig-v1")]
    WitnessMultisigV1,
}

/// Detached `svch1.` voucher subtype (zero `member_id`, zero seat index).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VoucherKind {
    EarnedFreeYear,
    GiftASeat,
}

fn encode_svch1<T: Serialize>(value: &T) -> Result<String, SwarmCryptoError> {
    let json = canonical_json_bytes(value)?;
    let out = format!("{PREFIX_VOUCHER}{}", B64URL.encode(&json));
    if out.len() > MAX_ENVELOPE_BYTES {
        return Err(SwarmCryptoError::PayloadTooLarge {
            size: out.len(),
            max: MAX_ENVELOPE_BYTES,
        });
    }
    Ok(out)
}

fn decode_svch1<T: DeserializeOwned>(raw: &str) -> Result<T, SwarmCryptoError> {
    if raw.len() > MAX_ENVELOPE_BYTES {
        return Err(SwarmCryptoError::PayloadTooLarge {
            size: raw.len(),
            max: MAX_ENVELOPE_BYTES,
        });
    }
    if raw.chars().any(char::is_whitespace) {
        return Err(SwarmCryptoError::Malformed(
            "svch1 token contains whitespace".into(),
        ));
    }
    let b64 = raw
        .strip_prefix(PREFIX_VOUCHER)
        .ok_or_else(|| SwarmCryptoError::Malformed("token missing 'svch1.' prefix".into()))?;
    let json = B64URL
        .decode(b64.as_bytes())
        .map_err(|e| SwarmCryptoError::Malformed(format!("invalid svch1 base64url: {e}")))?;
    serde_json::from_slice(&json)
        .map_err(|e| SwarmCryptoError::Malformed(format!("invalid svch1 JSON: {e}")))
}

/// Detached Cohort 1–4 launch ticket (`svch1.*`, zero `member_id`, zero sequential seat index).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CohortLaunchTicket {
    pub ticket_id: Uuid,
    pub swarm_id_hex: String,
    pub voucher_alg: VoucherAlg,
    pub cohort_tier: u8,
    pub issued_month: String,
    pub expires_at: DateTime<Utc>,
    pub witness_sigs: Vec<WitnessSignature>,
}

impl CohortLaunchTicket {
    pub fn new(
        swarm_id_hex: String,
        cohort_tier: u8,
        issued_month: String,
        expires_at: DateTime<Utc>,
    ) -> Result<Self, SwarmCryptoError> {
        let _ = validate_hex32(&swarm_id_hex, "swarm_id_hex")?;
        validate_year_month(&issued_month)?;
        if !(1..=4).contains(&cohort_tier) {
            return Err(SwarmCryptoError::Malformed(
                "cohort_tier must be in 1..=4".into(),
            ));
        }
        Ok(Self {
            ticket_id: Uuid::new_v4(),
            swarm_id_hex,
            voucher_alg: VoucherAlg::WitnessMultisigV1,
            cohort_tier,
            issued_month,
            expires_at,
            witness_sigs: Vec::new(),
        })
    }

    fn signing_bytes(&self) -> Result<Vec<u8>, SwarmCryptoError> {
        canonical_json_bytes(&(
            "monarr.swarm.sig.v1",
            PROTO_EPOCH_V1,
            "witness-multisig-v1",
            DOMAIN_COHORT_TICKET,
            &self.swarm_id_hex,
            self.ticket_id,
            self.cohort_tier,
            &self.issued_month,
            self.expires_at,
        ))
    }

    pub fn sign_witnesses(
        &mut self,
        witnesses: &[(SwarmSigningKey, SwarmSupernodeCert)],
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

    pub fn encode(&self) -> Result<String, SwarmCryptoError> {
        encode_svch1(self)
    }

    pub fn decode(raw: &str) -> Result<Self, SwarmCryptoError> {
        decode_svch1(raw)
    }

    pub fn verify(
        &self,
        expected_swarm_id_hex: &str,
        active_supernodes: &[SwarmSupernodeCert],
        now: DateTime<Utc>,
    ) -> Result<(), SwarmCryptoError> {
        if self.ticket_id.get_version() != Some(Version::Random) {
            return Err(SwarmCryptoError::Malformed(
                "ticket_id must be UUIDv4".into(),
            ));
        }
        if self.swarm_id_hex != expected_swarm_id_hex {
            return Err(SwarmCryptoError::SwarmIdMismatch);
        }
        if !(1..=4).contains(&self.cohort_tier) {
            return Err(SwarmCryptoError::Malformed(
                "cohort_tier must be in 1..=4".into(),
            ));
        }
        validate_year_month(&self.issued_month)?;
        if now > self.expires_at + Duration::seconds(CLOCK_SKEW_SECS) {
            return Err(SwarmCryptoError::Expired(
                "cohort launch ticket expired".into(),
            ));
        }
        let policy = adaptive_witness_quorum(active_supernodes.len())?;
        let empty = BTreeSet::new();
        let _ = verify_witness_multisig(
            &self.signing_bytes()?,
            &self.witness_sigs,
            active_supernodes,
            &empty,
            policy.threshold,
        )?;
        Ok(())
    }
}

/// Atomic single-claim store contract for `swarm_member_state.activation_proof_claimed` (`0 -> 1`).
///
/// Implementations MUST atomically flip a boolean flag keyed solely on `member_cert_id` and MUST
/// NOT persist any `ticket_id` or `proof_id` alongside `member_cert_id`, preserving billing
/// unlinkability while limiting each member to at most 1 [`ActivationProofToken`] per lifetime.
pub trait ActivationProofClaimStore {
    /// Atomically claim the one-time activation proof flag; returns `Ok(true)` once, `Ok(false)` thereafter.
    fn try_claim_activation_proof(
        &mut self,
        member_cert_id: Uuid,
    ) -> Result<bool, SwarmCryptoError>;
}

/// In-memory reference implementation of [`ActivationProofClaimStore`] for tests.
#[derive(Debug, Default)]
pub struct InMemoryActivationClaimStore {
    claimed: BTreeSet<Uuid>,
}

impl ActivationProofClaimStore for InMemoryActivationClaimStore {
    fn try_claim_activation_proof(
        &mut self,
        member_cert_id: Uuid,
    ) -> Result<bool, SwarmCryptoError> {
        Ok(self.claimed.insert(member_cert_id))
    }
}

/// Unlinkable `svch1.` proof that a member satisfied Cohort activation (`>= 1` cleared HnR OR
/// `>= 72h` verified PoS within `30d`). Contains zero `member_id` or `ticket_id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActivationProofToken {
    pub proof_id: Uuid,
    pub swarm_id_hex: String,
    pub voucher_alg: VoucherAlg,
    pub issued_month: String,
    pub expires_at: DateTime<Utc>,
    pub witness_sigs: Vec<WitnessSignature>,
}

impl ActivationProofToken {
    /// Mint an unlinkable [`ActivationProofToken`] after atomically consuming the member's
    /// single-claim `activation_proof_claimed` boolean.
    pub fn mint_once(
        claim_store: &mut dyn ActivationProofClaimStore,
        member_cert_id: Uuid,
        swarm_id_hex: String,
        issued_month: String,
        expires_at: DateTime<Utc>,
        witnesses: &[(SwarmSigningKey, SwarmSupernodeCert)],
    ) -> Result<Self, SwarmCryptoError> {
        let _ = validate_hex32(&swarm_id_hex, "swarm_id_hex")?;
        validate_year_month(&issued_month)?;
        if !claim_store.try_claim_activation_proof(member_cert_id)? {
            return Err(SwarmCryptoError::ScopeDenied(
                "activation_proof_claimed already set for this member".into(),
            ));
        }
        let mut tok = Self {
            proof_id: Uuid::new_v4(),
            swarm_id_hex,
            voucher_alg: VoucherAlg::WitnessMultisigV1,
            issued_month,
            expires_at,
            witness_sigs: Vec::new(),
        };
        let msg = tok.signing_bytes()?;
        tok.witness_sigs = witnesses
            .iter()
            .map(|(sk, cert)| WitnessSignature {
                signer_cert_id: cert.cert_id,
                alg: AlgId::Ed25519V1,
                signature_b64: sk.sign_b64(&msg),
            })
            .collect();
        Ok(tok)
    }

    fn signing_bytes(&self) -> Result<Vec<u8>, SwarmCryptoError> {
        canonical_json_bytes(&(
            "monarr.swarm.sig.v1",
            PROTO_EPOCH_V1,
            "witness-multisig-v1",
            DOMAIN_ACTIVATION_PROOF,
            &self.swarm_id_hex,
            self.proof_id,
            &self.issued_month,
            self.expires_at,
        ))
    }

    pub fn encode(&self) -> Result<String, SwarmCryptoError> {
        encode_svch1(self)
    }

    pub fn decode(raw: &str) -> Result<Self, SwarmCryptoError> {
        decode_svch1(raw)
    }

    pub fn verify(
        &self,
        expected_swarm_id_hex: &str,
        active_supernodes: &[SwarmSupernodeCert],
        now: DateTime<Utc>,
    ) -> Result<(), SwarmCryptoError> {
        if self.proof_id.get_version() != Some(Version::Random) {
            return Err(SwarmCryptoError::Malformed(
                "proof_id must be UUIDv4".into(),
            ));
        }
        if self.swarm_id_hex != expected_swarm_id_hex {
            return Err(SwarmCryptoError::SwarmIdMismatch);
        }
        validate_year_month(&self.issued_month)?;
        if now > self.expires_at + Duration::seconds(CLOCK_SKEW_SECS) {
            return Err(SwarmCryptoError::Expired("activation proof expired".into()));
        }
        let policy = adaptive_witness_quorum(active_supernodes.len())?;
        let empty = BTreeSet::new();
        let _ = verify_witness_multisig(
            &self.signing_bytes()?,
            &self.witness_sigs,
            active_supernodes,
            &empty,
            policy.threshold,
        )?;
        Ok(())
    }
}

/// Detached unlinkable voucher (`svch1.*`, `EarnedFreeYear | GiftASeat`, month-quantized,
/// `180d` expiry, zero `member_id`, `witness-multisig-v1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SwarmVoucher {
    pub voucher_id: Uuid,
    pub swarm_id_hex: String,
    pub voucher_alg: VoucherAlg,
    pub kind: VoucherKind,
    pub issued_month: String,
    pub expires_at: DateTime<Utc>,
    pub witness_sigs: Vec<WitnessSignature>,
}

impl SwarmVoucher {
    pub fn new(
        swarm_id_hex: String,
        kind: VoucherKind,
        issued_month: String,
        expires_at: DateTime<Utc>,
    ) -> Result<Self, SwarmCryptoError> {
        let _ = validate_hex32(&swarm_id_hex, "swarm_id_hex")?;
        validate_year_month(&issued_month)?;
        Ok(Self {
            voucher_id: Uuid::new_v4(),
            swarm_id_hex,
            voucher_alg: VoucherAlg::WitnessMultisigV1,
            kind,
            issued_month,
            expires_at,
            witness_sigs: Vec::new(),
        })
    }

    fn signing_bytes(&self) -> Result<Vec<u8>, SwarmCryptoError> {
        canonical_json_bytes(&(
            "monarr.swarm.sig.v1",
            PROTO_EPOCH_V1,
            "witness-multisig-v1",
            DOMAIN_VOUCHER,
            &self.swarm_id_hex,
            self.voucher_id,
            self.kind,
            &self.issued_month,
            self.expires_at,
        ))
    }

    pub fn sign_witnesses(
        &mut self,
        witnesses: &[(SwarmSigningKey, SwarmSupernodeCert)],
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

    pub fn encode(&self) -> Result<String, SwarmCryptoError> {
        encode_svch1(self)
    }

    pub fn decode(raw: &str) -> Result<Self, SwarmCryptoError> {
        decode_svch1(raw)
    }

    pub fn verify(
        &self,
        expected_swarm_id_hex: &str,
        active_supernodes: &[SwarmSupernodeCert],
        now: DateTime<Utc>,
    ) -> Result<(), SwarmCryptoError> {
        if self.voucher_id.get_version() != Some(Version::Random) {
            return Err(SwarmCryptoError::Malformed(
                "voucher_id must be UUIDv4".into(),
            ));
        }
        if self.swarm_id_hex != expected_swarm_id_hex {
            return Err(SwarmCryptoError::SwarmIdMismatch);
        }
        validate_year_month(&self.issued_month)?;
        if now > self.expires_at + Duration::seconds(CLOCK_SKEW_SECS) {
            return Err(SwarmCryptoError::Expired("voucher expired".into()));
        }
        let policy = adaptive_witness_quorum(active_supernodes.len())?;
        let empty = BTreeSet::new();
        let _ = verify_witness_multisig(
            &self.signing_bytes()?,
            &self.witness_sigs,
            active_supernodes,
            &empty,
            policy.threshold,
        )?;
        Ok(())
    }
}

/// In-memory voucher nullifier checking `K`-of-`M` Witness signature and rejecting replays.
#[derive(Debug, Default)]
pub struct InMemoryVoucherNullifier {
    redeemed: BTreeSet<Uuid>,
}

impl InMemoryVoucherNullifier {
    pub fn redeem(
        &mut self,
        voucher: &SwarmVoucher,
        expected_swarm_id_hex: &str,
        active_supernodes: &[SwarmSupernodeCert],
        now: DateTime<Utc>,
    ) -> Result<(), SwarmCryptoError> {
        voucher.verify(expected_swarm_id_hex, active_supernodes, now)?;
        if !self.redeemed.insert(voucher.voucher_id) {
            return Err(SwarmCryptoError::ReplayDetected {
                slot: 0,
                shard: 0,
                key_hex: voucher.voucher_id.to_string(),
            });
        }
        Ok(())
    }
}
