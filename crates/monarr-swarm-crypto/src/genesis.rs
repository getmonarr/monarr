//! Genesis anchor (`SwarmGenesis`) binding cohort `m >= 4`, uniform epoch-aligned
//! `not_before_utc`, random UUIDv4 `cert_id`s, and pre-committed `recovery_root_pk_hash`.

use crate::{
    canonical_json_bytes, decode_ed25519_pubkey_b64, decode_x25519_pubkey_b64, validate_hex32,
    SigEnvelope, SwarmCryptoError, SwarmSigningKey, MAX_SUPERNODES, MIN_GENESIS_SUPERNODES,
    PROTO_EPOCH_V1,
};
use chrono::{DateTime, Timelike, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use uuid::{Uuid, Version};

/// Canonical domain separation tag for signed [`SwarmGenesis`] envelopes.
pub const DOMAIN_GENESIS: &str = "monarr.swarm.genesis.v1";

/// Supernode entry embedded in [`SwarmGenesis`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GenesisSupernode {
    pub cert_id: Uuid,
    pub ed25519_pubkey_b64: String,
    pub x25519_pubkey_b64: String,
    pub capmail_commitment: String,
    pub invite_quota: u32,
}

/// Immutable genesis document signed by the offline root key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SwarmGenesis {
    pub proto_epoch: u32,
    pub root_pubkey_b64: String,
    pub recovery_root_pk_hash: String,
    pub not_before_utc: DateTime<Utc>,
    pub supernodes: Vec<GenesisSupernode>,
    pub trusted_zk_relay_domains: Vec<String>,
}

impl SwarmGenesis {
    /// Compute the genesis-committed hash of the cold recovery root Ed25519 public key:
    /// `hex(BLAKE3("monarr.swarm.recovery.v1" || recovery_root_pk))`.
    pub fn recovery_root_pk_hash_of(recovery_root_pk: &[u8; 32]) -> String {
        let mut hasher = blake3::Hasher::new();
        hasher.update(b"monarr.swarm.recovery.v1");
        hasher.update(recovery_root_pk);
        hasher.finalize().to_hex().to_string()
    }

    /// Construct and validate a [`SwarmGenesis`], lexicographically sorting Supernodes by `cert_id`.
    pub fn new(
        root_pubkey_b64: String,
        recovery_root_pk_hash: String,
        not_before_utc: DateTime<Utc>,
        mut supernodes: Vec<GenesisSupernode>,
        mut trusted_zk_relay_domains: Vec<String>,
    ) -> Result<Self, SwarmCryptoError> {
        supernodes.sort_by_key(|s| s.cert_id);
        trusted_zk_relay_domains = trusted_zk_relay_domains
            .into_iter()
            .map(|d| d.trim().trim_end_matches('.').to_ascii_lowercase())
            .filter(|d| !d.is_empty())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let genesis = Self {
            proto_epoch: PROTO_EPOCH_V1,
            root_pubkey_b64,
            recovery_root_pk_hash,
            not_before_utc,
            supernodes,
            trusted_zk_relay_domains,
        };
        genesis.validate()?;
        Ok(genesis)
    }

    /// Validate all immutable genesis invariants fail-closed.
    pub fn validate(&self) -> Result<(), SwarmCryptoError> {
        if self.proto_epoch != PROTO_EPOCH_V1 {
            return Err(SwarmCryptoError::EpochMismatch {
                expected: PROTO_EPOCH_V1,
                actual: self.proto_epoch,
            });
        }
        let root_pk = decode_ed25519_pubkey_b64(&self.root_pubkey_b64)?;
        let _ = validate_hex32(&self.recovery_root_pk_hash, "recovery_root_pk_hash")?;

        if self.not_before_utc.minute() != 0
            || self.not_before_utc.second() != 0
            || self.not_before_utc.nanosecond() != 0
        {
            return Err(SwarmCryptoError::Malformed(
                "genesis not_before_utc must be uniformly aligned to a UTC hour boundary".into(),
            ));
        }

        if self.supernodes.len() < MIN_GENESIS_SUPERNODES {
            return Err(SwarmCryptoError::InsufficientQuorum {
                got: self.supernodes.len(),
                need: MIN_GENESIS_SUPERNODES,
            });
        }
        if self.supernodes.len() > MAX_SUPERNODES {
            return Err(SwarmCryptoError::Malformed(format!(
                "genesis supernodes ({}) exceed maximum ({MAX_SUPERNODES})",
                self.supernodes.len()
            )));
        }

        let mut seen_ids = BTreeSet::new();
        let mut seen_ed_keys = BTreeSet::new();
        let mut seen_x_keys = BTreeSet::new();
        seen_ed_keys.insert(root_pk);
        let mut prev_id: Option<String> = None;

        for sn in &self.supernodes {
            if sn.cert_id.get_version() != Some(Version::Random) {
                return Err(SwarmCryptoError::Malformed(format!(
                    "genesis supernode cert_id '{}' must be UUIDv4",
                    sn.cert_id
                )));
            }
            let id_str = sn.cert_id.to_string();
            if let Some(ref prev) = prev_id {
                if id_str <= *prev {
                    return Err(SwarmCryptoError::Malformed(
                        "genesis supernodes must be strictly sorted lexicographically by cert_id"
                            .into(),
                    ));
                }
            }
            prev_id = Some(id_str);
            if !seen_ids.insert(sn.cert_id) {
                return Err(SwarmCryptoError::Malformed(
                    "duplicate genesis supernode cert_id".into(),
                ));
            }
            let ed_pk = decode_ed25519_pubkey_b64(&sn.ed25519_pubkey_b64)?;
            if !seen_ed_keys.insert(ed_pk) {
                return Err(SwarmCryptoError::InvalidKey(
                    "duplicate Ed25519 public key in genesis cohort or reusing root key".into(),
                ));
            }
            let x_pk = decode_x25519_pubkey_b64(&sn.x25519_pubkey_b64)?;
            if !seen_x_keys.insert(x_pk) {
                return Err(SwarmCryptoError::InvalidKey(
                    "duplicate X25519 public key in genesis cohort".into(),
                ));
            }
            let _ = validate_hex32(&sn.capmail_commitment, "capmail_commitment")?;
        }
        Ok(())
    }

    /// Derive deterministic 32-byte `swarm_id = BLAKE3("monarr.swarm.genesis.v1" || canonical_genesis)`.
    pub fn swarm_id(&self) -> Result<[u8; 32], SwarmCryptoError> {
        self.validate()?;
        let canonical = canonical_json_bytes(self)?;
        let mut hasher = blake3::Hasher::new();
        hasher.update(b"monarr.swarm.genesis.v1");
        hasher.update(&canonical);
        Ok(*hasher.finalize().as_bytes())
    }

    /// Lowercase 64-hex representation of [`Self::swarm_id`].
    pub fn swarm_id_hex(&self) -> Result<String, SwarmCryptoError> {
        Ok(hex::encode(self.swarm_id()?))
    }

    /// Sign this genesis document with the matching offline root signing key.
    pub fn sign_genesis(
        &self,
        root_key: &SwarmSigningKey,
    ) -> Result<SigEnvelope<Self>, SwarmCryptoError> {
        let pk = decode_ed25519_pubkey_b64(&self.root_pubkey_b64)?;
        if pk != root_key.public_key_bytes() {
            return Err(SwarmCryptoError::InvalidKey(
                "root signing key does not match genesis.root_pubkey_b64".into(),
            ));
        }
        let swarm_id_hex = self.swarm_id_hex()?;
        SigEnvelope::sign(root_key, DOMAIN_GENESIS, &swarm_id_hex, self.clone())
    }

    /// Verify a signed genesis envelope and return the verified 32-byte `swarm_id`.
    pub fn verify_genesis_envelope(env: &SigEnvelope<Self>) -> Result<[u8; 32], SwarmCryptoError> {
        let root_pk = decode_ed25519_pubkey_b64(&env.payload.root_pubkey_b64)?;
        let swarm_id = env.payload.swarm_id()?;
        let swarm_id_hex = hex::encode(swarm_id);
        env.verify(&root_pk, DOMAIN_GENESIS, &swarm_id_hex)?;
        Ok(swarm_id)
    }
}

/// Return the first 16 lowercase hex chars of `swarm_id_hex` for `MONARR-SWARM:<short_id>` tags.
pub fn short_swarm_id_hex(swarm_id_hex: &str) -> &str {
    &swarm_id_hex[..swarm_id_hex.len().min(16)]
}
