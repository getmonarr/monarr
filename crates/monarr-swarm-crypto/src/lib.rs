#![forbid(unsafe_code)]
//! Pure-`ring` cryptography, identity, stealth governance, recursive tree
//! certificates, and unlinkable billing vouchers for Monarr Mycelium.
//!
//! Zero `openmls` `-rc` crates, zero `ed25519-dalek` duplication, and 100%
//! identical binary parity across Member, Supernode, and offline root tools.

pub mod actions;
pub mod certs;
pub mod genesis;
pub mod governance;
pub mod local_binding;
pub mod replay;
pub mod voucher;

use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64URL, Engine as _};
use ring::rand::SystemRandom;
use ring::signature::{Ed25519KeyPair, KeyPair, UnparsedPublicKey, ED25519};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use zeroize::Zeroizing;

/// Wire prefix for serialized `SwarmStandingLease` tokens.
pub const PREFIX_LEASE: &str = "scap1.";
/// Wire prefix for serialized unlinkable vouchers and launch tickets.
pub const PREFIX_VOUCHER: &str = "svch1.";
/// Maximum serialized byte size accepted for any signed envelope, lease, or voucher (`16 KiB`).
pub const MAX_ENVELOPE_BYTES: usize = 16 * 1024;
/// Active Epoch-1 wire protocol version.
pub const PROTO_EPOCH_V1: u32 = 1;
/// Symmetric clock-skew tolerance (`±120s`) on certificates and leases.
pub const CLOCK_SKEW_SECS: i64 = 120;
/// Hard ceiling on active Supernodes in the pure-`ring` pairwise PSK round.
pub const MAX_SUPERNODES: usize = 64;
/// Hard minimum Genesis Supernode cohort size.
pub const MIN_GENESIS_SUPERNODES: usize = 4;
/// Recommended Genesis Supernode cohort size.
pub const RECOMMENDED_GENESIS_SUPERNODES: usize = 5;
/// Maximum recursive member depth (`tree_depth = 0` Supernode, `1..=4` Members).
pub const MAX_TREE_DEPTH: u8 = 4;

/// Canonical Ed25519 field prime `p = 2^255 - 19` in little-endian bytes.
const ED25519_P_LE: [u8; 32] = [
    0xed, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
    0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x7f,
];
/// `p - 1 = 2^255 - 20` (order-2 point `y = -1`) in little-endian bytes.
const ED25519_P_MINUS_1_LE: [u8; 32] = [
    0xec, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
    0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x7f,
];

static TMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Machine-readable cryptographic, governance, certificate, voucher, and replay errors.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SwarmCryptoError {
    #[error("malformed swarm crypto object: {0}")]
    Malformed(String),
    #[error("serialized payload exceeds limit ({size} > {max} bytes)")]
    PayloadTooLarge { size: usize, max: usize },
    #[error("unsupported or disallowed algorithm '{0}'")]
    UnsupportedAlgorithm(String),
    #[error("invalid key material: {0}")]
    InvalidKey(String),
    #[error("invalid signature: {0}")]
    InvalidSignature(String),
    #[error("domain tag mismatch: expected '{expected}', got '{actual}'")]
    DomainMismatch { expected: String, actual: String },
    #[error("swarm_id mismatch")]
    SwarmIdMismatch,
    #[error("protocol epoch mismatch: expected {expected}, got {actual}")]
    EpochMismatch { expected: u32, actual: u32 },
    #[error("object expired: {0}")]
    Expired(String),
    #[error("object not yet valid: {0}")]
    NotYetValid(String),
    #[error("insufficient quorum signatures: got {got}, need {need}")]
    InsufficientQuorum { got: usize, need: usize },
    #[error("scope denied: {0}")]
    ScopeDenied(String),
    #[error("rate limited: {0}")]
    RateLimited(String),
    #[error("replay detected in slot {slot} shard {shard} ({key_hex})")]
    ReplayDetected {
        slot: u8,
        shard: u8,
        key_hex: String,
    },
    #[error("dead-man switch gate closed: {0}")]
    DeadManGateClosed(String),
    #[error("root key permanently revoked: {0}")]
    RootRevoked(String),
    #[error("equivocation detected: {0}")]
    EquivocationDetected(String),
    #[error("storage error: {0}")]
    StorageError(String),
    #[error("cryptographic failure: {0}")]
    CryptoFailure(String),
}

/// Wire signature algorithm identifier with explicit Epoch-2 post-quantum agility.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum AlgId {
    /// Epoch-1 pure-`ring` Ed25519 signature algorithm.
    #[serde(rename = "ed25519-v1")]
    Ed25519V1,
    /// Reserved Epoch-2 hybrid post-quantum algorithm (fail-closed in Epoch 1).
    #[serde(rename = "ed25519+mldsa44-v2")]
    Ed25519MlDsa44V2,
}

impl AlgId {
    /// Return the canonical wire identifier string.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ed25519V1 => "ed25519-v1",
            Self::Ed25519MlDsa44V2 => "ed25519+mldsa44-v2",
        }
    }
}

/// Persistent or ephemeral Ed25519 signing identity backed by `ring` and zeroized PKCS#8 DER.
pub struct SwarmSigningKey {
    pair: Ed25519KeyPair,
    pkcs8_der: Zeroizing<Vec<u8>>,
}

impl Clone for SwarmSigningKey {
    fn clone(&self) -> Self {
        let pair = Ed25519KeyPair::from_pkcs8(&self.pkcs8_der)
            .expect("SwarmSigningKey holds validated PKCS#8 DER");
        Self {
            pair,
            pkcs8_der: self.pkcs8_der.clone(),
        }
    }
}

impl fmt::Debug for SwarmSigningKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SwarmSigningKey")
            .field("public_key_b64", &self.public_key_b64())
            .field("pkcs8_der", &"[REDACTED]")
            .finish()
    }
}

impl SwarmSigningKey {
    /// Generate a fresh Ed25519 keypair from `ring::rand::SystemRandom`.
    pub fn generate() -> Result<Self, SwarmCryptoError> {
        let rng = SystemRandom::new();
        let doc = Ed25519KeyPair::generate_pkcs8(&rng)
            .map_err(|_| SwarmCryptoError::CryptoFailure("Ed25519 CSPRNG failure".into()))?;
        Self::from_pkcs8_der(Zeroizing::new(doc.as_ref().to_vec()))
    }

    /// Construct from validated PKCS#8 DER bytes.
    pub fn from_pkcs8_der(pkcs8_der: Zeroizing<Vec<u8>>) -> Result<Self, SwarmCryptoError> {
        let pair = Ed25519KeyPair::from_pkcs8(&pkcs8_der).map_err(|e| {
            SwarmCryptoError::InvalidKey(format!("invalid PKCS#8 Ed25519 key: {e}"))
        })?;
        let pk: [u8; 32] =
            pair.public_key().as_ref().try_into().map_err(|_| {
                SwarmCryptoError::InvalidKey("Ed25519 pubkey must be 32 bytes".into())
            })?;
        validate_ed25519_pubkey(&pk)?;
        Ok(Self { pair, pkcs8_der })
    }

    /// Return raw 32-byte Ed25519 public key bytes.
    pub fn public_key_bytes(&self) -> [u8; 32] {
        self.pair
            .public_key()
            .as_ref()
            .try_into()
            .expect("validated 32-byte Ed25519 public key")
    }

    /// Return base64url-unpadded 32-byte Ed25519 public key string.
    pub fn public_key_b64(&self) -> String {
        B64URL.encode(self.public_key_bytes())
    }

    /// Expose zeroized PKCS#8 DER bytes for encrypted vault or `0600` offline custody.
    pub fn pkcs8_der(&self) -> &[u8] {
        &self.pkcs8_der
    }

    /// Deterministically sign `message` with Ed25519.
    pub fn sign(&self, message: &[u8]) -> [u8; 64] {
        self.pair
            .sign(message)
            .as_ref()
            .try_into()
            .expect("Ed25519 signature is 64 bytes")
    }

    /// Sign `message` and encode signature as unpadded base64url.
    pub fn sign_b64(&self, message: &[u8]) -> String {
        B64URL.encode(self.sign(message))
    }
}

/// Reject non-canonical (`y >= p`) and degenerate/small-order Ed25519 compressed public keys
/// (`[0; 32]`, `[0, ..., 0x80]`, `[1, 0, ...]`, `[1, 0, ..., 0x80]`, `y = p - 1`).
pub fn validate_ed25519_pubkey(key: &[u8; 32]) -> Result<(), SwarmCryptoError> {
    let mut y = *key;
    y[31] &= 0x7f;
    let y_ge_p = (0..32)
        .rev()
        .find_map(|i| match y[i].cmp(&ED25519_P_LE[i]) {
            Ordering::Equal => None,
            Ordering::Greater => Some(true),
            Ordering::Less => Some(false),
        })
        .unwrap_or(true);
    if y_ge_p {
        return Err(SwarmCryptoError::InvalidKey(
            "non-canonical Ed25519 public key (y >= p)".into(),
        ));
    }
    let is_y_zero = y.iter().all(|&b| b == 0);
    let is_y_one = y[0] == 1 && y[1..].iter().all(|&b| b == 0);
    let is_y_neg_one = y == ED25519_P_MINUS_1_LE;
    if is_y_zero || is_y_one || is_y_neg_one {
        return Err(SwarmCryptoError::InvalidKey(
            "degenerate or small-order Ed25519 public key".into(),
        ));
    }
    Ok(())
}

/// Decode a strict unpadded base64url 32-byte Ed25519 public key.
pub fn decode_ed25519_pubkey_b64(b64: &str) -> Result<[u8; 32], SwarmCryptoError> {
    let trimmed = b64.trim();
    if trimmed.is_empty() || trimmed != b64 {
        return Err(SwarmCryptoError::InvalidKey(
            "empty or whitespace-padded Ed25519 public key".into(),
        ));
    }
    let bytes = B64URL
        .decode(trimmed.as_bytes())
        .map_err(|e| SwarmCryptoError::InvalidKey(format!("invalid base64url pubkey: {e}")))?;
    let key: [u8; 32] = bytes
        .try_into()
        .map_err(|_| SwarmCryptoError::InvalidKey("Ed25519 public key must be 32 bytes".into()))?;
    validate_ed25519_pubkey(&key)?;
    Ok(key)
}

/// Decode and validate a 32-byte X25519 public key (rejecting all-zero low-order point).
pub fn decode_x25519_pubkey_b64(b64: &str) -> Result<[u8; 32], SwarmCryptoError> {
    let trimmed = b64.trim();
    if trimmed.is_empty() || trimmed != b64 {
        return Err(SwarmCryptoError::InvalidKey(
            "empty or whitespace-padded X25519 public key".into(),
        ));
    }
    let bytes = B64URL
        .decode(trimmed.as_bytes())
        .map_err(|e| SwarmCryptoError::InvalidKey(format!("invalid base64url X25519 key: {e}")))?;
    let mut key: [u8; 32] = bytes
        .try_into()
        .map_err(|_| SwarmCryptoError::InvalidKey("X25519 public key must be 32 bytes".into()))?;
    let mut masked = key;
    masked[31] &= 0x7f;
    if masked.iter().all(|&b| b == 0) {
        key.fill(0);
        return Err(SwarmCryptoError::InvalidKey(
            "all-zero X25519 public key rejected".into(),
        ));
    }
    Ok(key)
}

/// Generate a fresh RFC 7748 X25519 public key string via pure `ring`.
pub fn generate_x25519_pubkey_b64() -> Result<String, SwarmCryptoError> {
    let rng = SystemRandom::new();
    let priv_key = ring::agreement::EphemeralPrivateKey::generate(&ring::agreement::X25519, &rng)
        .map_err(|_| SwarmCryptoError::CryptoFailure("X25519 CSPRNG failure".into()))?;
    let pub_key = priv_key
        .compute_public_key()
        .map_err(|_| SwarmCryptoError::CryptoFailure("X25519 pubkey derivation failed".into()))?;
    Ok(B64URL.encode(pub_key.as_ref()))
}

/// Verify a raw 64-byte Ed25519 signature strictly via `ring`.
pub fn verify_ed25519_strict(
    pubkey: &[u8; 32],
    message: &[u8],
    signature: &[u8; 64],
) -> Result<(), SwarmCryptoError> {
    validate_ed25519_pubkey(pubkey)?;
    UnparsedPublicKey::new(&ED25519, pubkey)
        .verify(message, signature)
        .map_err(|_| SwarmCryptoError::InvalidSignature("Ed25519 verification failed".into()))
}

/// Decode an unpadded base64url 64-byte Ed25519 signature and verify strictly via `ring`.
pub fn verify_ed25519_b64(
    pubkey: &[u8; 32],
    message: &[u8],
    sig_b64: &str,
) -> Result<(), SwarmCryptoError> {
    if sig_b64.is_empty() || sig_b64.trim() != sig_b64 {
        return Err(SwarmCryptoError::InvalidSignature(
            "empty or whitespace-padded signature".into(),
        ));
    }
    let bytes = B64URL
        .decode(sig_b64.as_bytes())
        .map_err(|e| SwarmCryptoError::InvalidSignature(format!("invalid base64url sig: {e}")))?;
    let sig: [u8; 64] = bytes.try_into().map_err(|_| {
        SwarmCryptoError::InvalidSignature("Ed25519 signature must be 64 bytes".into())
    })?;
    verify_ed25519_strict(pubkey, message, &sig)
}

/// Validate that `hex_str` is strictly 64 lowercase ASCII hex characters (32 bytes).
pub fn validate_hex32(hex_str: &str, label: &str) -> Result<[u8; 32], SwarmCryptoError> {
    if hex_str.len() != 64
        || !hex_str
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(SwarmCryptoError::Malformed(format!(
            "{label} must be 64 lowercase hex characters"
        )));
    }
    let raw = hex::decode(hex_str)
        .map_err(|e| SwarmCryptoError::Malformed(format!("invalid hex for {label}: {e}")))?;
    raw.try_into()
        .map_err(|_| SwarmCryptoError::Malformed(format!("{label} must decode to 32 bytes")))
}

/// Compute a privacy-preserving CAPMail mailbox commitment (`BLAKE3`) without exposing raw emails.
pub fn compute_capmail_commitment(
    swarm_id_hex: &str,
    mailbox_email: &str,
) -> Result<String, SwarmCryptoError> {
    let swarm_id = validate_hex32(swarm_id_hex, "swarm_id_hex")?;
    let normalized = mailbox_email.trim().to_ascii_lowercase();
    if normalized.is_empty() || !normalized.contains('@') {
        return Err(SwarmCryptoError::Malformed(
            "mailbox_email must be a non-empty email address".into(),
        ));
    }
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"monarr.swarm.capmail_commit.v1");
    hasher.update(&swarm_id);
    hasher.update(b"\0");
    hasher.update(normalized.as_bytes());
    Ok(hasher.finalize().to_hex().to_string())
}

/// Validate canonical `YYYY-MM` month string (strictly 7 ASCII chars, month `01..=12`).
pub fn validate_year_month(ym: &str) -> Result<(), SwarmCryptoError> {
    let bytes = ym.as_bytes();
    if bytes.len() != 7
        || bytes[4] != b'-'
        || !bytes[..4].iter().all(u8::is_ascii_digit)
        || !bytes[5..].iter().all(u8::is_ascii_digit)
    {
        return Err(SwarmCryptoError::Malformed(format!(
            "invalid year-month '{ym}': expected YYYY-MM"
        )));
    }
    let month: u32 = ym[5..]
        .parse()
        .map_err(|_| SwarmCryptoError::Malformed("invalid month".into()))?;
    if !(1..=12).contains(&month) {
        return Err(SwarmCryptoError::Malformed(format!(
            "month out of range in '{ym}'"
        )));
    }
    Ok(())
}

/// Serialize any `Serialize` value into deterministic JSON with recursively `BTreeMap`-sorted keys.
pub fn canonical_json_bytes<T: Serialize>(value: &T) -> Result<Vec<u8>, SwarmCryptoError> {
    let val = serde_json::to_value(value)
        .map_err(|e| SwarmCryptoError::Malformed(format!("canonical serialize error: {e}")))?;
    let mut out = Vec::with_capacity(256);
    write_canonical_value(&mut out, &val)?;
    Ok(out)
}

fn write_canonical_value(
    buf: &mut Vec<u8>,
    value: &serde_json::Value,
) -> Result<(), SwarmCryptoError> {
    match value {
        serde_json::Value::Null => buf.extend_from_slice(b"null"),
        serde_json::Value::Bool(b) => buf.extend_from_slice(if *b { b"true" } else { b"false" }),
        serde_json::Value::Number(n) => {
            serde_json::to_writer(&mut *buf, n)
                .map_err(|e| SwarmCryptoError::Malformed(e.to_string()))?;
        }
        serde_json::Value::String(s) => {
            serde_json::to_writer(&mut *buf, s)
                .map_err(|e| SwarmCryptoError::Malformed(e.to_string()))?;
        }
        serde_json::Value::Array(arr) => {
            buf.push(b'[');
            for (i, item) in arr.iter().enumerate() {
                if i > 0 {
                    buf.push(b',');
                }
                write_canonical_value(buf, item)?;
            }
            buf.push(b']');
        }
        serde_json::Value::Object(map) => {
            let mut sorted: BTreeMap<&str, &serde_json::Value> = BTreeMap::new();
            for (k, v) in map {
                sorted.insert(k.as_str(), v);
            }
            buf.push(b'{');
            for (i, (k, v)) in sorted.into_iter().enumerate() {
                if i > 0 {
                    buf.push(b',');
                }
                serde_json::to_writer(&mut *buf, k)
                    .map_err(|e| SwarmCryptoError::Malformed(e.to_string()))?;
                buf.push(b':');
                write_canonical_value(buf, v)?;
            }
            buf.push(b'}');
        }
    }
    Ok(())
}

/// Build the canonical `BTreeMap`-sorted signing transcript binding protocol epoch, algorithm ID,
/// domain tag, `swarm_id_hex`, and payload so algorithm stripping or cross-domain replay fails closed.
pub fn envelope_signing_transcript<T: Serialize>(
    proto_epoch: u32,
    alg: AlgId,
    domain_tag: &str,
    swarm_id_hex: &str,
    payload: &T,
) -> Result<Vec<u8>, SwarmCryptoError> {
    if domain_tag.trim().is_empty() || domain_tag != domain_tag.trim() {
        return Err(SwarmCryptoError::Malformed(
            "domain_tag must be non-empty without surrounding whitespace".into(),
        ));
    }
    let _ = validate_hex32(swarm_id_hex, "swarm_id_hex")?;
    canonical_json_bytes(&(
        "monarr.swarm.sig.v1",
        proto_epoch,
        alg.as_str(),
        domain_tag,
        swarm_id_hex,
        payload,
    ))
}

/// Generic domain-separated signed wire envelope (`<= 16 KiB`, `#[serde(deny_unknown_fields)]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SigEnvelope<T> {
    pub proto_epoch: u32,
    pub alg: AlgId,
    pub domain_tag: String,
    pub swarm_id_hex: String,
    pub signer_pubkey_b64: String,
    pub payload: T,
    pub signature_b64: String,
}

impl<T: Serialize + DeserializeOwned> SigEnvelope<T> {
    /// Sign `payload` using Epoch-1 `ed25519-v1`, failing if serialized envelope exceeds `16 KiB`.
    pub fn sign(
        key: &SwarmSigningKey,
        domain_tag: &str,
        swarm_id_hex: &str,
        payload: T,
    ) -> Result<Self, SwarmCryptoError> {
        let transcript = envelope_signing_transcript(
            PROTO_EPOCH_V1,
            AlgId::Ed25519V1,
            domain_tag,
            swarm_id_hex,
            &payload,
        )?;
        let env = Self {
            proto_epoch: PROTO_EPOCH_V1,
            alg: AlgId::Ed25519V1,
            domain_tag: domain_tag.to_string(),
            swarm_id_hex: swarm_id_hex.to_string(),
            signer_pubkey_b64: key.public_key_b64(),
            payload,
            signature_b64: key.sign_b64(&transcript),
        };
        let _ = env.to_bounded_json()?;
        Ok(env)
    }

    /// Serialize to canonical JSON enforcing the `16 KiB` ceiling.
    pub fn to_bounded_json(&self) -> Result<Vec<u8>, SwarmCryptoError> {
        let bytes = canonical_json_bytes(self)?;
        if bytes.len() > MAX_ENVELOPE_BYTES {
            return Err(SwarmCryptoError::PayloadTooLarge {
                size: bytes.len(),
                max: MAX_ENVELOPE_BYTES,
            });
        }
        Ok(bytes)
    }

    /// Parse from JSON enforcing the `16 KiB` ceiling before deserialization and rejecting unknown fields.
    pub fn from_bounded_json(bytes: &[u8]) -> Result<Self, SwarmCryptoError> {
        if bytes.len() > MAX_ENVELOPE_BYTES {
            return Err(SwarmCryptoError::PayloadTooLarge {
                size: bytes.len(),
                max: MAX_ENVELOPE_BYTES,
            });
        }
        serde_json::from_slice(bytes)
            .map_err(|e| SwarmCryptoError::Malformed(format!("invalid SigEnvelope JSON: {e}")))
    }

    /// Verify protocol epoch, algorithm allowlist (Epoch-1 `ed25519-v1` only), domain tag,
    /// `swarm_id_hex`, signer key match, bounded size, and strict canonical Ed25519 signature.
    pub fn verify(
        &self,
        expected_pubkey: &[u8; 32],
        expected_domain_tag: &str,
        expected_swarm_id_hex: &str,
    ) -> Result<(), SwarmCryptoError> {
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
        if self.domain_tag != expected_domain_tag {
            return Err(SwarmCryptoError::DomainMismatch {
                expected: expected_domain_tag.to_string(),
                actual: self.domain_tag.clone(),
            });
        }
        if self.swarm_id_hex != expected_swarm_id_hex {
            return Err(SwarmCryptoError::SwarmIdMismatch);
        }
        let encoded_len = canonical_json_bytes(self)?.len();
        if encoded_len > MAX_ENVELOPE_BYTES {
            return Err(SwarmCryptoError::PayloadTooLarge {
                size: encoded_len,
                max: MAX_ENVELOPE_BYTES,
            });
        }
        let pk = decode_ed25519_pubkey_b64(&self.signer_pubkey_b64)?;
        if pk != *expected_pubkey {
            return Err(SwarmCryptoError::InvalidKey(
                "envelope signer_pubkey_b64 does not match expected key".into(),
            ));
        }
        let transcript = envelope_signing_transcript(
            self.proto_epoch,
            self.alg,
            &self.domain_tag,
            &self.swarm_id_hex,
            &self.payload,
        )?;
        verify_ed25519_b64(&pk, &transcript, &self.signature_b64)
    }
}

/// Ensure parent directory exists with `0o700` permissions, rejecting symlinks along created suffix.
pub fn ensure_dir_0700_nofollow(dir: &Path) -> Result<(), SwarmCryptoError> {
    let mut missing: Vec<PathBuf> = Vec::new();
    let mut cursor = dir.to_path_buf();
    loop {
        match fs::symlink_metadata(&cursor) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(SwarmCryptoError::StorageError(format!(
                        "refusing symlinked directory '{}'",
                        cursor.display()
                    )));
                }
                if !meta.file_type().is_dir() {
                    return Err(SwarmCryptoError::StorageError(format!(
                        "path '{}' is not a directory",
                        cursor.display()
                    )));
                }
                break;
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {
                missing.push(cursor.clone());
                let Some(next) = cursor.parent() else {
                    break;
                };
                if next.as_os_str().is_empty() {
                    break;
                }
                cursor = next.to_path_buf();
            }
            Err(err) => {
                return Err(SwarmCryptoError::StorageError(format!(
                    "inspect directory '{}': {err}",
                    cursor.display()
                )));
            }
        }
    }
    for d in missing.into_iter().rev() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
            match fs::DirBuilder::new().mode(0o700).create(&d) {
                Ok(()) => {
                    fs::set_permissions(&d, fs::Permissions::from_mode(0o700)).map_err(|e| {
                        SwarmCryptoError::StorageError(format!("chmod 0700 '{}': {e}", d.display()))
                    })?;
                }
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                    let meta = fs::symlink_metadata(&d).map_err(|er| {
                        SwarmCryptoError::StorageError(format!("stat '{}': {er}", d.display()))
                    })?;
                    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                        return Err(SwarmCryptoError::StorageError(format!(
                            "refusing symlink or non-dir '{}'",
                            d.display()
                        )));
                    }
                }
                Err(e) => {
                    return Err(SwarmCryptoError::StorageError(format!(
                        "mkdir '{}': {e}",
                        d.display()
                    )));
                }
            }
        }
        #[cfg(not(unix))]
        {
            fs::create_dir_all(&d)
                .map_err(|e| SwarmCryptoError::StorageError(format!("mkdir: {e}")))?;
        }
    }
    Ok(())
}

/// Atomically write sensitive bytes with `0o600` permissions and `O_NOFOLLOW`.
/// When `create_only` is `true`, refuses to overwrite an existing path.
pub fn write_secret_file_0600_nofollow(
    path: &Path,
    bytes: &[u8],
    create_only: bool,
) -> Result<(), SwarmCryptoError> {
    if path.as_os_str().is_empty() {
        return Err(SwarmCryptoError::StorageError("empty file path".into()));
    }
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| SwarmCryptoError::StorageError("invalid file name".into()))?;
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    ensure_dir_0700_nofollow(parent)?;

    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return Err(SwarmCryptoError::StorageError(format!(
                "refusing symlink at '{}'",
                path.display()
            )));
        }
        if create_only {
            return Err(SwarmCryptoError::StorageError(format!(
                "refusing to overwrite existing secret file '{}'",
                path.display()
            )));
        }
    }

    let seq = TMP_FILE_SEQ.fetch_add(1, AtomicOrdering::Relaxed);
    let tmp_path = parent.join(format!(".{file_name}.{}.{seq}.tmp", std::process::id()));
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
        opts.custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
    }
    let mut file = opts.open(&tmp_path).map_err(|e| {
        SwarmCryptoError::StorageError(format!("create temp '{}': {e}", tmp_path.display()))
    })?;
    let write_res: Result<(), std::io::Error> = (|| {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    drop(file);
    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(SwarmCryptoError::StorageError(format!(
            "write temp '{}': {e}",
            tmp_path.display()
        )));
    }
    if create_only {
        if let Err(e) = fs::hard_link(&tmp_path, path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(SwarmCryptoError::StorageError(format!(
                "publish secret file '{}': {e}",
                path.display()
            )));
        }
        let _ = fs::remove_file(&tmp_path);
    } else if let Err(e) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(SwarmCryptoError::StorageError(format!(
            "rename secret file '{}': {e}",
            path.display()
        )));
    }
    sync_dir_nofollow(parent)?;
    Ok(())
}

/// Read a secret file with `O_NOFOLLOW`, rejecting symlinks, non-regular files, and oversized input.
pub fn read_secret_file_nofollow(
    path: &Path,
    max_bytes: usize,
) -> Result<Zeroizing<Vec<u8>>, SwarmCryptoError> {
    let link_meta = fs::symlink_metadata(path)
        .map_err(|e| SwarmCryptoError::StorageError(format!("stat '{}': {e}", path.display())))?;
    if link_meta.file_type().is_symlink() || !link_meta.file_type().is_file() {
        return Err(SwarmCryptoError::StorageError(format!(
            "refusing symlink or non-regular file '{}'",
            path.display()
        )));
    }
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
    }
    let file = opts
        .open(path)
        .map_err(|e| SwarmCryptoError::StorageError(format!("open '{}': {e}", path.display())))?;
    let meta = file
        .metadata()
        .map_err(|e| SwarmCryptoError::StorageError(format!("fstat '{}': {e}", path.display())))?;
    if meta.len() > max_bytes as u64 {
        return Err(SwarmCryptoError::PayloadTooLarge {
            size: meta.len() as usize,
            max: max_bytes,
        });
    }
    let mut buf = Zeroizing::new(Vec::with_capacity(meta.len() as usize));
    file.take((max_bytes + 1) as u64)
        .read_to_end(&mut buf)
        .map_err(|e| SwarmCryptoError::StorageError(format!("read '{}': {e}", path.display())))?;
    if buf.len() > max_bytes {
        return Err(SwarmCryptoError::PayloadTooLarge {
            size: buf.len(),
            max: max_bytes,
        });
    }
    Ok(buf)
}

fn sync_dir_nofollow(parent: &Path) -> Result<(), SwarmCryptoError> {
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
    }
    let dir = opts.open(parent).map_err(|e| {
        SwarmCryptoError::StorageError(format!("open dir '{}': {e}", parent.display()))
    })?;
    match dir.sync_all() {
        Ok(()) => Ok(()),
        #[cfg(unix)]
        Err(err) if err.raw_os_error() == Some(rustix::io::Errno::INVAL.raw_os_error()) => Ok(()),
        Err(err) => Err(SwarmCryptoError::StorageError(format!(
            "fsync dir '{}': {err}",
            parent.display()
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::actions::*;
    use crate::certs::*;
    use crate::genesis::*;
    use crate::governance::*;
    use crate::replay::*;
    use crate::voucher::*;
    use chrono::{DateTime, Duration, TimeZone, Utc};
    use uuid::Uuid;

    fn make_supernode_fixture(
        count: usize,
        issued_at: DateTime<Utc>,
    ) -> (
        SwarmSigningKey,
        SwarmSigningKey,
        SigEnvelope<SwarmGenesis>,
        String,
        Vec<(SwarmSigningKey, SwarmSupernodeCert)>,
    ) {
        let root_key = SwarmSigningKey::generate().unwrap();
        let recovery_key = SwarmSigningKey::generate().unwrap();
        let mut sn_keys = Vec::new();
        let mut gen_sns = Vec::new();
        for i in 0..count {
            let sk = SwarmSigningKey::generate().unwrap();
            let cert_id = Uuid::new_v4();
            let x25519_pk = generate_x25519_pubkey_b64().unwrap();
            let commit = blake3::hash(format!("sn-email-{i}").as_bytes())
                .to_hex()
                .to_string();
            gen_sns.push(GenesisSupernode {
                cert_id,
                ed25519_pubkey_b64: sk.public_key_b64(),
                x25519_pubkey_b64: x25519_pk,
                capmail_commitment: commit,
                invite_quota: 50,
            });
            sn_keys.push((cert_id, sk));
        }
        let not_before = Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap();
        let genesis = SwarmGenesis::new(
            root_key.public_key_b64(),
            SwarmGenesis::recovery_root_pk_hash_of(&recovery_key.public_key_bytes()),
            not_before,
            gen_sns,
            vec!["relay.example.org".into()],
        )
        .unwrap();
        let swarm_id_hex = genesis.swarm_id_hex().unwrap();
        let gen_env = genesis.sign_genesis(&root_key).unwrap();
        let mut certs = Vec::new();
        for gsn in &genesis.supernodes {
            let (_, sk) = sn_keys.iter().find(|(id, _)| *id == gsn.cert_id).unwrap();
            let cert = SwarmSupernodeCert::new_uniform(
                gsn.cert_id,
                gsn.ed25519_pubkey_b64.clone(),
                gsn.x25519_pubkey_b64.clone(),
                gsn.capmail_commitment.clone(),
                gsn.invite_quota,
                issued_at,
            );
            certs.push((sk.clone(), cert));
        }
        (root_key, recovery_key, gen_env, swarm_id_hex, certs)
    }

    #[test]
    fn sig_envelope_blocks_alg_downgrade_unknown_fields_and_oversized_payload() {
        let key = SwarmSigningKey::generate().unwrap();
        let swarm_id = "ab".repeat(32);
        let env = SigEnvelope::sign(
            &key,
            "monarr.swarm.test.v1",
            &swarm_id,
            serde_json::json!({"b": 1, "a": 2}),
        )
        .unwrap();
        let json = env.to_bounded_json().unwrap();
        let decoded: SigEnvelope<serde_json::Value> =
            SigEnvelope::from_bounded_json(&json).unwrap();
        assert!(decoded
            .verify(&key.public_key_bytes(), "monarr.swarm.test.v1", &swarm_id)
            .is_ok());

        // Algorithm downgrade / Epoch-2 reserved alg rejected fail-closed.
        let mut downgraded = decoded.clone();
        downgraded.alg = AlgId::Ed25519MlDsa44V2;
        assert!(matches!(
            downgraded.verify(&key.public_key_bytes(), "monarr.swarm.test.v1", &swarm_id),
            Err(SwarmCryptoError::UnsupportedAlgorithm(_))
        ));

        // Domain mismatch rejected.
        assert!(matches!(
            decoded.verify(&key.public_key_bytes(), "monarr.swarm.other.v1", &swarm_id),
            Err(SwarmCryptoError::DomainMismatch { .. })
        ));

        // Unknown field rejected.
        let mut raw_val: serde_json::Value = serde_json::from_slice(&json).unwrap();
        raw_val["extra"] = serde_json::json!(true);
        let bad_bytes = serde_json::to_vec(&raw_val).unwrap();
        assert!(SigEnvelope::<serde_json::Value>::from_bounded_json(&bad_bytes).is_err());

        // Oversized (> 16 KiB) rejected.
        let big_payload = "x".repeat(MAX_ENVELOPE_BYTES + 128);
        assert!(matches!(
            SigEnvelope::sign(&key, "monarr.swarm.test.v1", &swarm_id, big_payload),
            Err(SwarmCryptoError::PayloadTooLarge { .. })
        ));

        // Degenerate Ed25519 key rejected.
        assert!(decode_ed25519_pubkey_b64(&B64URL.encode([0u8; 32])).is_err());
        let mut id = [0u8; 32];
        id[0] = 1;
        assert!(decode_ed25519_pubkey_b64(&B64URL.encode(id)).is_err());
    }

    #[test]
    fn dead_man_switch_day89_reject_day95_veto_equivocation_and_permanent_tombstone() {
        let t0 = Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap();
        let (root_key, recovery_key, gen_env, swarm_id, sns) = make_supernode_fixture(5, t0);
        let verified_id = SwarmGenesis::verify_genesis_envelope(&gen_env).unwrap();
        assert_eq!(hex::encode(verified_id), swarm_id);

        let sn_certs: Vec<_> = sns.iter().map(|(_, c)| c.clone()).collect();
        let mut state =
            RootState::from_genesis(&gen_env.payload, &swarm_id, "1.0.0".into(), t0).unwrap();

        let new_root = SwarmSigningKey::generate().unwrap();
        let alt_root = SwarmSigningKey::generate().unwrap();

        // Day 89: premature SuccessionIntent rejected by Gate 1 local clock.
        let d89 = t0 + Duration::days(89);
        let early_intent = SuccessionIntent::sign_quorum(
            Uuid::new_v4(),
            1,
            new_root.public_key_b64(),
            t0,
            d89,
            &swarm_id,
            &sns[..4],
        )
        .unwrap();
        assert!(matches!(
            state.open_succession_intent(&early_intent, &sn_certs, d89),
            Err(SwarmCryptoError::DeadManGateClosed(_))
        ));

        // Day 91: valid SuccessionIntent opens 14d contest window.
        let d91 = t0 + Duration::days(91);
        let valid_intent = SuccessionIntent::sign_quorum(
            Uuid::new_v4(),
            1,
            new_root.public_key_b64(),
            t0,
            d91,
            &swarm_id,
            &sns[..4],
        )
        .unwrap();
        state
            .open_succession_intent(&valid_intent, &sn_certs, d91)
            .unwrap();
        assert!(state.pending_contest.is_some());

        // Day 95: single-packet Founder veto cancels succession globally.
        let d95 = t0 + Duration::days(95);
        let veto_cp = GovernanceEpochCheckpoint {
            generation: 0,
            epoch_month: "2027-03".into(),
            issued_at: d95,
            active_root_pubkey_b64: root_key.public_key_b64(),
            active_supernode_cert_ids: sn_certs.iter().map(|c| c.cert_id).collect(),
            min_alg: AlgId::Ed25519V1,
            min_protocol_version: "1.0.0".into(),
            previous_min_protocol_version: Some("1.0.0".into()),
            announced_utc: None,
            sunset_utc: None,
            urgent_cve: false,
            urgent_cve_cosigs: Vec::new(),
            trusted_zk_relay_domains: vec!["relay.example.org".into()],
        };
        let veto_env =
            SigEnvelope::sign(&root_key, DOMAIN_GOV_CHECKPOINT, &swarm_id, veto_cp).unwrap();
        assert!(state.apply_checkpoint(&veto_env, &sn_certs, d95).unwrap());
        assert!(state.pending_contest.is_none());

        // Stale same-generation checkpoint replay and stale recovery veto MUST fail closed.
        let d186 = d95 + Duration::days(91);
        assert!(matches!(
            state.apply_checkpoint(&veto_env, &sn_certs, d186),
            Err(SwarmCryptoError::RootRevoked(_))
        ));
        let stale_rec_env = SigEnvelope::sign(
            &recovery_key,
            DOMAIN_GOV_CHECKPOINT,
            &swarm_id,
            veto_env.payload.clone(),
        )
        .unwrap();
        assert!(matches!(
            state.apply_veto_with_recovery_key(
                &stale_rec_env,
                &recovery_key.public_key_bytes(),
                d186,
            ),
            Err(SwarmCryptoError::RootRevoked(_))
        ));

        // Replaying the previously vetoed d91 SuccessionIntent past d185 MUST fail closed.
        assert!(matches!(
            state.open_succession_intent(&valid_intent, &sn_certs, d186),
            Err(SwarmCryptoError::DeadManGateClosed(_))
        ));

        // Equivocation slashing proof demotes offending Supernode.
        let offender = &sns[0];
        let vote_a = SuccessionVote::sign(
            offender.1.cert_id,
            &offender.0,
            1,
            new_root.public_key_b64(),
            d95 + Duration::days(91),
            &swarm_id,
        )
        .unwrap();
        let vote_b = SuccessionVote::sign(
            offender.1.cert_id,
            &offender.0,
            1,
            alt_root.public_key_b64(),
            d95 + Duration::days(91),
            &swarm_id,
        )
        .unwrap();
        let slash = EquivocationSlashingProof {
            offender_cert_id: offender.1.cert_id,
            target_generation: 1,
            vote_a,
            vote_b,
        };
        assert_eq!(
            state.apply_equivocation_slash(&slash, &sn_certs).unwrap(),
            offender.1.cert_id
        );
        assert!(state.demoted_supernodes.contains(&offender.1.cert_id));

        // Re-open with remaining 4 healthy Supernodes (Q_succ = floor(2*5/3)+1 = 4).
        let d_open = d95 + Duration::days(91);
        let intent2 = SuccessionIntent::sign_quorum(
            Uuid::new_v4(),
            1,
            new_root.public_key_b64(),
            d95,
            d_open,
            &swarm_id,
            &sns[1..5],
        )
        .unwrap();
        state
            .open_succession_intent(&intent2, &sn_certs, d_open)
            .unwrap();

        // Day 13 inside contest -> finalize rejected.
        let d_early_fin = d_open + Duration::days(13);
        let fin_early = SuccessionFinal::sign_quorum(
            intent2.intent_id,
            root_key.public_key_b64(),
            new_root.public_key_b64(),
            1,
            d_early_fin,
            &swarm_id,
            &sns[1..5],
        )
        .unwrap();
        assert!(matches!(
            state.finalize_succession(&fin_early, &sn_certs, d_early_fin),
            Err(SwarmCryptoError::DeadManGateClosed(_))
        ));

        // Day 14 -> finalize succeeds and permanently tombstones old root key.
        let d_fin = d_open + Duration::days(14);
        let fin = SuccessionFinal::sign_quorum(
            intent2.intent_id,
            root_key.public_key_b64(),
            new_root.public_key_b64(),
            1,
            d_fin,
            &swarm_id,
            &sns[1..5],
        )
        .unwrap();
        state.finalize_succession(&fin, &sn_certs, d_fin).unwrap();
        assert_eq!(state.generation, 1);
        assert!(state.revoked_root_pks.contains(&root_key.public_key_b64()));

        // Replay of old generation-0 checkpoint signed by old root key fails forever.
        assert!(matches!(
            state.apply_checkpoint(&veto_env, &sn_certs, d_fin + Duration::days(1)),
            Err(SwarmCryptoError::RootRevoked(_))
        ));

        // Recovery key hash matches genesis commitment.
        assert_eq!(
            SwarmGenesis::recovery_root_pk_hash_of(&recovery_key.public_key_bytes()),
            state.recovery_root_pk_hash
        );
    }

    #[test]
    fn tree_depth_0_to_4_cross_cluster_freeze_and_individual_adoption() {
        let now = Utc.with_ymd_and_hms(2026, 12, 10, 12, 0, 0).unwrap();
        let (_, _, _, swarm_id, sns) = make_supernode_fixture(5, now);
        let sn_certs: Vec<_> = sns.iter().map(|(_, c)| c.clone()).collect();
        let sn_a = &sns[0];
        let sn_b = &sns[1];

        let member_key = SwarmSigningKey::generate().unwrap();
        let p1 = Uuid::new_v4();
        let p2 = Uuid::new_v4();
        let p3 = Uuid::new_v4();

        // depth=4 member with can_invite=false verifies with non-cluster Witnesses.
        let mut depth4 = SwarmMemberCert {
            cert_id: Uuid::new_v4(),
            tree_depth: 4,
            cluster_anchor_cert_id: sn_a.1.cert_id,
            parent_id: p3,
            lineage_path: vec![sn_a.1.cert_id, p1, p2, p3],
            member_ed25519_pubkey_b64: member_key.public_key_b64(),
            capmail_commitment: "cd".repeat(32),
            can_invite: false,
            invite_quota: 0,
            issued_at: now,
            expires_at: now + Duration::days(90),
            witness_sigs: Vec::new(),
        };
        depth4.sign_witnesses(&swarm_id, &sns[1..4]).unwrap();
        assert!(depth4.verify(&swarm_id, &sn_certs, now).is_ok());

        // depth=4 with can_invite=true MUST fail closed.
        let mut bad_depth4 = depth4.clone();
        bad_depth4.can_invite = true;
        bad_depth4.sign_witnesses(&swarm_id, &sns[1..4]).unwrap();
        assert!(bad_depth4.verify(&swarm_id, &sn_certs, now).is_err());

        // depth=4 invite token MUST fail closed.
        let invite_d4 = SwarmInviteToken {
            slot_ticket: Uuid::new_v4(),
            inviter_cert_id: depth4.cert_id,
            inviter_tree_depth: 4,
            cluster_anchor_cert_id: sn_a.1.cert_id,
            issued_at: now,
            expires_at: now + Duration::hours(72),
        };
        let env_d4 =
            SigEnvelope::sign(&member_key, DOMAIN_INVITE_TOKEN, &swarm_id, invite_d4).unwrap();
        assert!(env_d4
            .payload
            .verify(&env_d4, &member_key.public_key_bytes(), &swarm_id, now)
            .is_err());

        // Cross-cluster SubtreeFreezeOrder (Supernode B freezing Supernode A's cluster) MUST fail.
        let cross_freeze = SubtreeFreezeOrder {
            order_id: Uuid::new_v4(),
            signer_cert_id: sn_b.1.cert_id,
            target_cert_id: depth4.cert_id,
            target_cluster_anchor_cert_id: sn_a.1.cert_id,
            webauthn_verified: true,
            reason_code: "risk_threshold_exceeded".into(),
            risk_ratio_bp: Some(7500),
            witness_audit_pending: false,
            issued_at: now,
            expires_at: now + Duration::hours(72),
            invites_only: true,
            renewed_by_witnesses: false,
            witness_renewal_sigs: Vec::new(),
        };
        let cross_env =
            SigEnvelope::sign(&sn_b.0, DOMAIN_SUBTREE_FREEZE, &swarm_id, cross_freeze).unwrap();
        assert!(matches!(
            cross_env
                .payload
                .verify(&cross_env, &swarm_id, sn_a.1.cert_id, &sn_certs, 0, now),
            Err(SwarmCryptoError::ScopeDenied(_))
        ));

        // Same-cluster invites-only freeze succeeds, cross-swarm replay rejected, 3rd in 30d rate-limited.
        let ok_freeze = SubtreeFreezeOrder {
            order_id: Uuid::new_v4(),
            signer_cert_id: sn_a.1.cert_id,
            target_cert_id: depth4.cert_id,
            target_cluster_anchor_cert_id: sn_a.1.cert_id,
            webauthn_verified: true,
            reason_code: "risk_threshold_exceeded".into(),
            risk_ratio_bp: Some(7200),
            witness_audit_pending: false,
            issued_at: now,
            expires_at: now + Duration::hours(72),
            invites_only: true,
            renewed_by_witnesses: false,
            witness_renewal_sigs: Vec::new(),
        };
        let ok_env =
            SigEnvelope::sign(&sn_a.0, DOMAIN_SUBTREE_FREEZE, &swarm_id, ok_freeze).unwrap();
        assert!(ok_env
            .payload
            .verify(&ok_env, &swarm_id, sn_a.1.cert_id, &sn_certs, 1, now)
            .is_ok());
        let other_swarm = "ff".repeat(32);
        assert!(matches!(
            ok_env
                .payload
                .verify(&ok_env, &other_swarm, sn_a.1.cert_id, &sn_certs, 0, now),
            Err(SwarmCryptoError::SwarmIdMismatch)
        ));
        assert!(matches!(
            ok_env
                .payload
                .verify(&ok_env, &swarm_id, sn_a.1.cert_id, &sn_certs, 2, now),
            Err(SwarmCryptoError::RateLimited(_))
        ));

        // Individual leaf-level SwarmAdoptionCert re-anchors to tree_depth=1 only.
        let mut adopt = SwarmAdoptionCert {
            adopted_member_cert_id: depth4.cert_id,
            adopted_member_pubkey_b64: member_key.public_key_b64(),
            new_supernode_cert_id: sn_b.1.cert_id,
            new_tree_depth: 1,
            new_lineage_path: vec![sn_b.1.cert_id],
            issued_at: now,
            witness_sigs: Vec::new(),
        };
        adopt
            .sign_witnesses(&swarm_id, &[&sns[0], &sns[2], &sns[3]])
            .unwrap();
        assert!(adopt.verify(&swarm_id, &sn_certs, now).is_ok());

        // Standing lease sponsor exclusion & 72h partition fallback.
        let mut lease = SwarmStandingLease {
            proto_epoch: PROTO_EPOCH_V1,
            alg: AlgId::Ed25519V1,
            swarm_id_hex: swarm_id.clone(),
            lease_id: Uuid::new_v4(),
            member_cert_id: depth4.cert_id,
            cluster_anchor_cert_id: sn_a.1.cert_id,
            sponsor_cert_id: Some(sn_b.1.cert_id),
            standing_state: StandingState::Active,
            issued_at: now,
            expires_at: now + Duration::hours(6),
            operational_epoch_day: 20_800,
            operational_epoch_rev: 0,
            sealed_epoch_psk_b64: None,
            witness_sigs: Vec::new(),
        };
        // Including sponsor sn_b plus 2 others leaves only 2 eligible Witness sigs -> fails 3-of-5.
        lease.sign_witnesses(&[&sns[1], &sns[2], &sns[3]]).unwrap();
        assert!(lease.verify(&swarm_id, &sn_certs, now).is_err());

        lease.sign_witnesses(&[&sns[2], &sns[3], &sns[4]]).unwrap();
        assert_eq!(
            lease.verify(&swarm_id, &sn_certs, now).unwrap(),
            LeaseValidity::Active
        );
        assert!(lease.needs_renewal(now + Duration::hours(3)));
        assert_eq!(
            lease
                .verify(&swarm_id, &sn_certs, now + Duration::hours(12))
                .unwrap(),
            LeaseValidity::SeedOnlyPartitionFallback
        );
        assert!(matches!(
            lease.verify(&swarm_id, &sn_certs, now + Duration::hours(80)),
            Err(SwarmCryptoError::Expired(_))
        ));
    }

    #[test]
    fn x25519_psk_rollover_handles_mid_round_crash_and_eviction_pcs() {
        let now = Utc.with_ymd_and_hms(2026, 12, 10, 0, 0, 0).unwrap();
        let (_, _, _, swarm_id, sns) = make_supernode_fixture(5, now);
        let sn_certs: Vec<_> = sns.iter().map(|(_, c)| c.clone()).collect();
        let day = 20_800u64;

        // Round 1: all 5 active Supernodes commit.
        let mut sessions: Vec<PskEpochSession> = sns
            .iter()
            .map(|(sk, cert)| {
                PskEpochSession::start_round1(
                    &swarm_id,
                    day,
                    0,
                    cert.clone(),
                    sk.clone(),
                    &sn_certs,
                )
                .unwrap()
            })
            .collect();
        let commits: Vec<PskRound1Commit> =
            sessions.iter().map(|s| s.round1_commit().clone()).collect();

        // Simulate 1 Supernode crashing before Round 2 (only index 0..4 seal).
        let active_certs_4: Vec<_> = sn_certs[..4].to_vec();
        let mut round2_msgs = Vec::new();
        for sess in &sessions[..4] {
            round2_msgs.push(sess.produce_round2_seal(&commits, &sn_certs).unwrap());
        }
        let revealed_ids: Vec<Uuid> = sessions[..4].iter().map(|s| s.cert_id()).collect();
        let summary = SwarmOperationalEpochSummary::sign_quorum(
            &swarm_id,
            day,
            0,
            commits.iter().map(|c| c.cert_id).collect(),
            revealed_ids,
            &commits,
            &sns[..4],
            now,
        )
        .unwrap();
        assert!(summary.verify(&swarm_id, &sn_certs).is_ok());

        let mut derived_psks = Vec::new();
        for sess in sessions.drain(..4) {
            let psk = sess
                .finalize_psk(&commits, &round2_msgs, &summary, &sn_certs)
                .unwrap();
            derived_psks.push(*psk);
        }
        for psk in &derived_psks[1..] {
            assert_eq!(psk, &derived_psks[0]);
        }

        // Unsorted revealed_cert_ids and forged epoch_beacon_hex MUST fail closed.
        let mut unsorted_summary = summary.clone();
        unsorted_summary.revealed_cert_ids.reverse();
        assert!(unsorted_summary.verify(&swarm_id, &sn_certs).is_err());

        let mut bad_beacon_summary = summary.clone();
        bad_beacon_summary.epoch_beacon_hex = "00".repeat(32);
        let msg = canonical_json_bytes(&(
            "monarr.swarm.sig.v1",
            PROTO_EPOCH_V1,
            AlgId::Ed25519V1.as_str(),
            DOMAIN_EPOCH_SUMMARY,
            &bad_beacon_summary.swarm_id_hex,
            bad_beacon_summary.day,
            bad_beacon_summary.rev,
            &bad_beacon_summary.committed_cert_ids,
            &bad_beacon_summary.revealed_cert_ids,
            &bad_beacon_summary.epoch_beacon_hex,
            bad_beacon_summary.issued_at,
        ))
        .unwrap();
        bad_beacon_summary.quorum_sigs = sns[..4]
            .iter()
            .map(|(sk, cert)| WitnessSignature {
                signer_cert_id: cert.cert_id,
                alg: AlgId::Ed25519V1,
                signature_b64: sk.sign_b64(&msg),
            })
            .collect();
        let probe_sess = PskEpochSession::start_round1(
            &swarm_id,
            day,
            0,
            sns[0].1.clone(),
            sns[0].0.clone(),
            &sn_certs,
        )
        .unwrap();
        assert!(matches!(
            probe_sess.finalize_psk(&commits, &round2_msgs, &bad_beacon_summary, &sn_certs),
            Err(SwarmCryptoError::InvalidSignature(_))
        ));

        // Eviction PCS: revoke Supernode 4, re-run (day, rev=1) strictly across 0..4.
        let mut rev1_sessions: Vec<PskEpochSession> = sns[..4]
            .iter()
            .map(|(sk, cert)| {
                PskEpochSession::start_round1(
                    &swarm_id,
                    day,
                    1,
                    cert.clone(),
                    sk.clone(),
                    &active_certs_4,
                )
                .unwrap()
            })
            .collect();
        let evicted_session = PskEpochSession::start_round1(
            &swarm_id,
            day,
            1,
            sns[4].1.clone(),
            sns[4].0.clone(),
            &sn_certs,
        )
        .unwrap();
        let rev1_commits: Vec<_> = rev1_sessions
            .iter()
            .map(|s| s.round1_commit().clone())
            .collect();
        let rev1_r2: Vec<_> = rev1_sessions
            .iter()
            .map(|s| {
                s.produce_round2_seal(&rev1_commits, &active_certs_4)
                    .unwrap()
            })
            .collect();
        let rev1_summary = SwarmOperationalEpochSummary::sign_quorum(
            &swarm_id,
            day,
            1,
            rev1_commits.iter().map(|c| c.cert_id).collect(),
            rev1_commits.iter().map(|c| c.cert_id).collect(),
            &rev1_commits,
            &sns[..4],
            now,
        )
        .unwrap();
        assert!(evicted_session
            .finalize_psk(&rev1_commits, &rev1_r2, &rev1_summary, &active_certs_4)
            .is_err());

        let rev1_psk_0 = rev1_sessions
            .remove(0)
            .finalize_psk(&rev1_commits, &rev1_r2, &rev1_summary, &active_certs_4)
            .unwrap();
        assert_ne!(*rev1_psk_0, derived_psks[0]);
    }

    #[test]
    fn vouchers_replay_tampering_min_protocol_sunset_and_sqlite_replay_guard() {
        let now = Utc.with_ymd_and_hms(2026, 12, 15, 0, 0, 0).unwrap();
        let (root_key, _, _, swarm_id, sns) = make_supernode_fixture(5, now);
        let sn_certs: Vec<_> = sns.iter().map(|(_, c)| c.clone()).collect();

        // svch1. EarnedFreeYear voucher round-trip + tamper + replay rejection.
        let mut voucher = SwarmVoucher::new(
            swarm_id.clone(),
            VoucherKind::EarnedFreeYear,
            "2026-12".into(),
            now + Duration::days(180),
        )
        .unwrap();
        voucher.sign_witnesses(&sns[..3]).unwrap();
        let encoded = voucher.encode().unwrap();
        assert!(encoded.starts_with(PREFIX_VOUCHER));
        let decoded = SwarmVoucher::decode(&encoded).unwrap();
        assert!(decoded.verify(&swarm_id, &sn_certs, now).is_ok());

        let mut nullifier = InMemoryVoucherNullifier::default();
        assert!(nullifier
            .redeem(&decoded, &swarm_id, &sn_certs, now)
            .is_ok());
        assert!(matches!(
            nullifier.redeem(&decoded, &swarm_id, &sn_certs, now),
            Err(SwarmCryptoError::ReplayDetected { .. })
        ));

        let mut tampered = decoded;
        tampered.kind = VoucherKind::GiftASeat;
        assert!(tampered.verify(&swarm_id, &sn_certs, now).is_err());

        // Atomic 1-time ActivationProofClaimStore.
        let mut claim_store = InMemoryActivationClaimStore::default();
        let member_id = Uuid::new_v4();
        assert!(claim_store.try_claim_activation_proof(member_id).unwrap());
        assert!(!claim_store.try_claim_activation_proof(member_id).unwrap());

        // min_protocol_version < 30d sunset rejected without urgent_cve + K-of-M co-sigs.
        let mut state = RootState {
            swarm_id_hex: swarm_id.clone(),
            generation: 0,
            current_root_pubkey_b64: root_key.public_key_b64(),
            recovery_root_pk_hash: "00".repeat(32),
            last_checkpoint_utc: now,
            revoked_root_pks: std::collections::BTreeSet::new(),
            demoted_supernodes: std::collections::BTreeSet::new(),
            pending_contest: None,
            min_protocol_version: "1.0.0".into(),
        };
        let short_cp = GovernanceEpochCheckpoint {
            generation: 0,
            epoch_month: "2026-12".into(),
            issued_at: now,
            active_root_pubkey_b64: root_key.public_key_b64(),
            active_supernode_cert_ids: sn_certs.iter().map(|c| c.cert_id).collect(),
            min_alg: AlgId::Ed25519V1,
            min_protocol_version: "1.1.0".into(),
            previous_min_protocol_version: Some("1.0.0".into()),
            announced_utc: Some(now),
            sunset_utc: Some(now + Duration::days(15)),
            urgent_cve: false,
            urgent_cve_cosigs: Vec::new(),
            trusted_zk_relay_domains: vec![],
        };
        let short_env =
            SigEnvelope::sign(&root_key, DOMAIN_GOV_CHECKPOINT, &swarm_id, short_cp).unwrap();
        assert!(state.apply_checkpoint(&short_env, &sn_certs, now).is_err());

        // Persistent 2-slot x 64-shard SQLite replay guard survives restart with no -shm sidecar.
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("replay.db");
        {
            let guard = SqliteReplayGuard::open(&db_path).unwrap();
            guard
                .check_and_insert("lease", b"nonce-1", 10, now.timestamp(), 3600)
                .unwrap();
            assert!(matches!(
                guard.check_and_insert("lease", b"nonce-1", 10, now.timestamp(), 3600),
                Err(SwarmCryptoError::ReplayDetected { .. })
            ));
            guard.flush_and_close().unwrap();
        }
        assert!(!dir.path().join("replay.db-shm").exists());
        {
            let guard = SqliteReplayGuard::open(&db_path).unwrap();
            assert!(matches!(
                guard.check_and_insert("lease", b"nonce-1", 10, now.timestamp(), 3600),
                Err(SwarmCryptoError::ReplayDetected { .. })
            ));
            guard
                .check_and_insert("lease", b"nonce-2", 11, now.timestamp(), 3600)
                .unwrap();
            guard
                .check_and_insert("lease", b"nonce-3", 12, now.timestamp(), 3600)
                .unwrap();
            // Epoch 11 still inside active 2-slot window (11, 12) -> replay rejected.
            assert!(matches!(
                guard.check_and_insert("lease", b"nonce-2", 11, now.timestamp(), 3600),
                Err(SwarmCryptoError::ReplayDetected { .. })
            ));
            // Epoch 10 fell behind window -> MUST fail closed (not re-insert cleanly!).
            assert!(matches!(
                guard.check_and_insert("lease", b"nonce-1", 10, now.timestamp(), 3600),
                Err(SwarmCryptoError::ReplayDetected { .. })
            ));
            // Jump +3 epochs to 15 -> purges everything < 14 cleanly (including 11 and 12).
            guard
                .check_and_insert("lease", b"nonce-4", 15, now.timestamp(), 3600)
                .unwrap();
            assert_eq!(guard.count_entries().unwrap(), 1);
            assert!(matches!(
                guard.check_and_insert("lease", b"nonce-2", 11, now.timestamp(), 3600),
                Err(SwarmCryptoError::ReplayDetected { .. })
            ));
        }
    }
}
