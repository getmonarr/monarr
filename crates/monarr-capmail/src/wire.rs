//! Muddle Box CAPMail v0.1 wire types, cryptographic signatures, PoW, and version negotiation.

use crate::keys::{decode_ed25519_pubkey_b64, verify_ed25519_bytes, DaemonEd25519Key};
use crate::CAPMAIL_PROTOCOL_EPOCH;
use anyhow::{anyhow, Result};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::collections::BTreeMap;

/// Minimum Muddle Box version accepted under the default `"epoch_floor"` federation policy.
pub const MIN_SUPPORTED_MUDDLE_VERSION: &str = "0.4.0";

/// Default Muddle-compatible protocol version advertised by this client.
pub const DEFAULT_MUDDLE_VERSION: &str = "1.0.0";

/// Advisory response header stamped when a wire-compatible peer runs an older patch/minor version.
pub const HEADER_MUDDLE_UPGRADE_RECOMMENDED: &str = "x-muddle-upgrade-recommended";

const RECEIPT_FRESHNESS_WINDOW_SECS: u64 = 600;

// These public wire values carry addresses, signed capabilities or untrusted
// peer fields. Keep Serde intact while keeping diagnostic formatting opaque.
macro_rules! private_debug {
    ($($name:ident),+ $(,)?) => {
        $(
            impl std::fmt::Debug for $name {
                fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    f.write_str(concat!(stringify!($name), "([REDACTED])"))
                }
            }
        )+
    };
}
pub(crate) use private_debug;

private_debug!(
    VersionCheck,
    VersionCompatibility,
    VersionMismatchResponse,
    DiscoveryDocument,
    CapabilityClaims,
    SignedCapabilityToken,
    CapMailErrorResponse,
    SemanticCard,
    DeliveryRequest,
    FrontPorchKnockProof,
    DeliveryReceipt,
    VouchAttestation,
    PairingBundle,
);

/// Federation version enforcement mode for CAPMail peers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CapMailVersionPolicy {
    /// Rolling-upgrade safe: allow peers on the same [`CAPMAIL_PROTOCOL_EPOCH`] at or above
    /// [`MIN_SUPPORTED_MUDDLE_VERSION`].
    #[default]
    EpochFloor,
    /// Strict lockstep: refuse any peer whose `MAJOR.MINOR.PATCH` differs from local.
    StrictExact,
}

impl CapMailVersionPolicy {
    pub fn from_policy_str(raw: &str) -> Self {
        if raw.trim().eq_ignore_ascii_case("strict_exact") {
            Self::StrictExact
        } else {
            Self::EpochFloor
        }
    }
}

/// Parse a strict `MAJOR.MINOR.PATCH` semantic version (stripping optional `-pre` / `+build`).
pub fn parse_muddle_semver(raw: &str) -> Option<(u64, u64, u64)> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 64
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+'))
    {
        return None;
    }
    let core = trimmed.split('+').next()?.split('-').next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch = parts.next()?.parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

#[derive(Clone, PartialEq, Eq)]
pub enum VersionCheck {
    Match,
    PeerBehind { local: String, peer: String },
    LocalBehind { local: String, peer: String },
}

/// Three-state protocol compatibility verdict separating wire compatibility from advisory lag.
#[derive(Clone, PartialEq, Eq)]
pub enum VersionCompatibility {
    /// Exact same Muddle version and compatible protocol epoch.
    Exact,
    /// Wire-compatible (same epoch, above floor), so traffic proceeds without downtime.
    CompatibleBehind {
        local: String,
        peer: String,
        local_is_behind: bool,
    },
    /// Wire-incompatible (different epoch, below security floor, legacy unversioned, or
    /// mismatched under `StrictExact`).
    Incompatible {
        local: String,
        peer: String,
        local_is_behind: bool,
        reason: String,
    },
}

/// Compare local Muddle version against a remote peer's advertised Muddle version.
pub fn compare_muddle_versions(local: &str, peer: Option<&str>) -> VersionCheck {
    let local_trimmed = local.trim().to_string();
    let Some(local_ver) = parse_muddle_semver(&local_trimmed) else {
        return VersionCheck::PeerBehind {
            local: local_trimmed,
            peer: peer.unwrap_or("unknown (legacy)").trim().to_string(),
        };
    };
    let peer_clean = peer.map(str::trim).filter(|s| !s.is_empty());
    let Some(peer_str) = peer_clean else {
        return VersionCheck::PeerBehind {
            local: local_trimmed,
            peer: "unknown (legacy)".into(),
        };
    };
    let Some(peer_ver) = parse_muddle_semver(peer_str) else {
        return VersionCheck::PeerBehind {
            local: local_trimmed,
            peer: peer_str.to_string(),
        };
    };
    match peer_ver.cmp(&local_ver) {
        std::cmp::Ordering::Equal => VersionCheck::Match,
        std::cmp::Ordering::Less => VersionCheck::PeerBehind {
            local: local_trimmed,
            peer: peer_str.to_string(),
        },
        std::cmp::Ordering::Greater => VersionCheck::LocalBehind {
            local: local_trimmed,
            peer: peer_str.to_string(),
        },
    }
}

/// Evaluate CAPMail compatibility using protocol epoch + minimum supported security floor
/// (or strict exact matching when configured).
pub fn evaluate_version_compatibility(
    local_version: &str,
    local_epoch: u32,
    min_supported_version: &str,
    policy: CapMailVersionPolicy,
    peer_version: Option<&str>,
    peer_epoch: Option<u32>,
    peer_min_supported: Option<&str>,
) -> VersionCompatibility {
    let local_trimmed = local_version.trim().to_string();
    let peer_str = peer_version
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("unknown (legacy)")
        .to_string();

    let (Some(local_sem), Some(peer_sem)) = (
        parse_muddle_semver(&local_trimmed),
        parse_muddle_semver(&peer_str),
    ) else {
        return VersionCompatibility::Incompatible {
            local: local_trimmed,
            peer: peer_str,
            local_is_behind: false,
            reason: "missing or legacy unversioned peer".into(),
        };
    };

    let floor_sem = parse_muddle_semver(min_supported_version);
    if let Some(pe) = peer_epoch {
        if pe != local_epoch {
            return VersionCompatibility::Incompatible {
                local: local_trimmed,
                peer: peer_str,
                local_is_behind: pe > local_epoch,
                reason: format!(
                    "CAPMail protocol epoch mismatch (local epoch {local_epoch}, peer epoch {pe})"
                ),
            };
        }
    } else if local_epoch > 0 && floor_sem.is_some_and(|fs| peer_sem >= fs) {
        return VersionCompatibility::Incompatible {
            local: local_trimmed,
            peer: peer_str,
            local_is_behind: false,
            reason: "missing required x-capmail-epoch header".into(),
        };
    }

    if policy == CapMailVersionPolicy::StrictExact {
        return match peer_sem.cmp(&local_sem) {
            std::cmp::Ordering::Equal => VersionCompatibility::Exact,
            std::cmp::Ordering::Less => VersionCompatibility::Incompatible {
                local: local_trimmed,
                peer: peer_str,
                local_is_behind: false,
                reason: "strict_exact policy requires matching Muddle versions".into(),
            },
            std::cmp::Ordering::Greater => VersionCompatibility::Incompatible {
                local: local_trimmed,
                peer: peer_str,
                local_is_behind: true,
                reason: "strict_exact policy requires matching Muddle versions".into(),
            },
        };
    }

    if let Some(floor_sem) = floor_sem {
        if peer_sem < floor_sem {
            return VersionCompatibility::Incompatible {
                local: local_trimmed,
                peer: peer_str,
                local_is_behind: false,
                reason: format!(
                    "peer is below minimum supported Muddle v{}",
                    min_supported_version.trim()
                ),
            };
        }
    }

    if let Some(peer_floor_raw) = peer_min_supported.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(peer_floor_sem) = parse_muddle_semver(peer_floor_raw) {
            if local_sem < peer_floor_sem {
                return VersionCompatibility::Incompatible {
                    local: local_trimmed,
                    peer: peer_str,
                    local_is_behind: true,
                    reason: format!(
                        "this box is below peer minimum supported Muddle v{}.{}.{}",
                        peer_floor_sem.0, peer_floor_sem.1, peer_floor_sem.2
                    ),
                };
            }
        }
    }

    match peer_sem.cmp(&local_sem) {
        std::cmp::Ordering::Equal => VersionCompatibility::Exact,
        std::cmp::Ordering::Less => VersionCompatibility::CompatibleBehind {
            local: local_trimmed,
            peer: peer_str,
            local_is_behind: false,
        },
        std::cmp::Ordering::Greater => VersionCompatibility::CompatibleBehind {
            local: local_trimmed,
            peer: peer_str,
            local_is_behind: true,
        },
    }
}

/// Structured HTTP `426 Upgrade Required` response returned when CAPMail peers are incompatible.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VersionMismatchResponse {
    pub error: String,
    pub message: String,
    pub server_muddle_version: String,
    pub peer_muddle_version: String,
    /// Either `"peer"` or `"server"`.
    pub upgrade_required_by: String,
    #[serde(default)]
    pub server_protocol_epoch: u32,
    #[serde(default)]
    pub min_supported_muddle_version: String,
}

/// Dual-signed key rollover statement published in `/.well-known/capmail.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct KeyRotationStatement {
    pub domain: String,
    pub old_public_key: String,
    pub new_public_key: String,
    pub new_dkim_selector: String,
    pub effective_at: String,
    pub retire_old_at: String,
    pub sig_by_old_key_b64: String,
    pub sig_by_new_key_b64: String,
}

fn key_rotation_signing_bytes(
    domain: &str,
    old_public_key: &str,
    new_public_key: &str,
    new_dkim_selector: &str,
    effective_at: &str,
    retire_old_at: &str,
) -> Result<Vec<u8>> {
    Ok(serde_json::to_vec(&(
        "capmail.key_rotation.v1",
        domain.trim().to_ascii_lowercase(),
        old_public_key.trim(),
        new_public_key.trim(),
        new_dkim_selector.trim().to_ascii_lowercase(),
        effective_at.trim(),
        retire_old_at.trim(),
    ))?)
}

/// Sign a dual-signed [`KeyRotationStatement`] binding old and new Ed25519 keys.
pub fn sign_key_rotation_statement(
    old_signing_key: &DaemonEd25519Key,
    new_signing_key: &DaemonEd25519Key,
    domain: &str,
    new_dkim_selector: &str,
    effective_at: &str,
    retire_old_at: &str,
) -> Result<KeyRotationStatement> {
    let dom = domain.trim().to_ascii_lowercase();
    let old_pub = old_signing_key.public_key_b64();
    let new_pub = new_signing_key.public_key_b64();
    if old_pub == new_pub {
        return Err(anyhow!("key rotation requires a distinct new Ed25519 key"));
    }
    let sel = new_dkim_selector.trim().to_ascii_lowercase();
    let msg =
        key_rotation_signing_bytes(&dom, &old_pub, &new_pub, &sel, effective_at, retire_old_at)?;
    Ok(KeyRotationStatement {
        domain: dom,
        old_public_key: old_pub,
        new_public_key: new_pub,
        new_dkim_selector: sel,
        effective_at: effective_at.to_string(),
        retire_old_at: retire_old_at.to_string(),
        sig_by_old_key_b64: old_signing_key.sign_b64(&msg),
        sig_by_new_key_b64: new_signing_key.sign_b64(&msg),
    })
}

/// Verify a [`KeyRotationStatement`] against expected domain, pinned old key, grace window,
/// chain-of-custody signature (old key), and proof-of-possession signature (new key).
pub fn verify_key_rotation_statement(
    statement: &KeyRotationStatement,
    expected_domain: &str,
    expected_old_pubkey_b64: &str,
) -> Result<[u8; 32]> {
    if !statement
        .domain
        .trim()
        .eq_ignore_ascii_case(expected_domain.trim())
    {
        return Err(anyhow!("key rotation domain mismatch"));
    }
    let expected_old_pk = decode_ed25519_pubkey_b64(expected_old_pubkey_b64)?;
    let stmt_old_pk = decode_ed25519_pubkey_b64(&statement.old_public_key)?;
    if expected_old_pk != stmt_old_pk {
        return Err(anyhow!(
            "key rotation old_public_key does not match currently pinned peer key"
        ));
    }
    let new_pk = decode_ed25519_pubkey_b64(&statement.new_public_key)?;
    if new_pk == stmt_old_pk {
        return Err(anyhow!("key rotation new_public_key equals old_public_key"));
    }
    let retire_dt = DateTime::parse_from_rfc3339(statement.retire_old_at.trim())
        .map_err(|_| anyhow!("invalid key rotation retire_old_at timestamp"))?
        .with_timezone(&Utc);
    if Utc::now() > retire_dt {
        return Err(anyhow!("key rotation grace window has expired"));
    }
    let msg = key_rotation_signing_bytes(
        &statement.domain,
        &statement.old_public_key,
        &statement.new_public_key,
        &statement.new_dkim_selector,
        &statement.effective_at,
        &statement.retire_old_at,
    )?;
    verify_ed25519_bytes(&stmt_old_pk, &msg, &statement.sig_by_old_key_b64)
        .map_err(|_| anyhow!("key rotation chain-of-custody signature (old key) invalid"))?;
    verify_ed25519_bytes(&new_pk, &msg, &statement.sig_by_new_key_b64)
        .map_err(|_| anyhow!("key rotation proof-of-possession signature (new key) invalid"))?;
    Ok(new_pk)
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DiscoveryDocument {
    pub protocol: String,
    pub version: String,
    #[serde(default)]
    pub muddle_version: String,
    #[serde(default)]
    pub protocol_epoch: u32,
    #[serde(default)]
    pub min_supported_muddle_version: String,
    pub domain: String,
    pub identity_public_key: String,
    pub deliver_endpoint: String,
    pub keypackages_endpoint: String,
    #[serde(default)]
    pub renew_endpoint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_rotation: Option<KeyRotationStatement>,
    pub mls_ciphersuite: String,
    pub zero_knowledge_mode: bool,
    pub cold_knock_pow_bits: u32,
    pub a2a_agent_card: A2aAgentCard,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct A2aAgentCard {
    pub supported_cards: Vec<String>,
    pub async_store_and_forward: bool,
    pub capability_required: bool,
}

/// Muddle Box mailbox delivery capability claims (wire-compatible with `muddle_capmail::CapabilityClaims`).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityClaims {
    pub token_id: String,
    pub issuer: String,
    pub recipient_mailbox: String,
    pub subject: String,
    pub on_behalf_of: Option<String>,
    pub allowed_cards: Vec<String>,
    pub max_amount_usd: Option<u64>,
    pub expires_at: DateTime<Utc>,
    #[serde(default)]
    pub renewable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_renew_until: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_mcp_token_id: Option<String>,
}

/// Muddle Box mailbox capability attenuation entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attenuation {
    pub restrict_cards: Option<Vec<String>>,
    pub max_amount_usd: Option<u64>,
    pub expires_at: Option<DateTime<Utc>>,
}

/// Muddle Box signed mailbox delivery capability token.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedCapabilityToken {
    pub claims: CapabilityClaims,
    pub signature_b64: String,
    #[serde(default)]
    pub attenuations: Vec<Attenuation>,
}

/// Structured machine-readable CAPMail error payload returned on `403` capability rejections.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CapMailErrorResponse {
    pub error: String,
    pub message: String,
}

/// Mint a Muddle-wire-compatible mailbox [`SignedCapabilityToken`].
pub fn mint_mail_capability(
    signing_key: &DaemonEd25519Key,
    claims: CapabilityClaims,
) -> Result<SignedCapabilityToken> {
    let canonical = serde_json::to_vec(&claims)?;
    Ok(SignedCapabilityToken {
        claims,
        signature_b64: signing_key.sign_b64(&canonical),
        attenuations: Vec::new(),
    })
}

/// Typed CAPMail semantic card envelope matching `muddle-capmail` tag/field layout byte-for-byte.
#[derive(Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SemanticCard {
    MlsCiphertext {
        group_id: String,
        epoch: u64,
        ciphertext_b64: String,
    },
    MlsWelcome {
        group_id: String,
        epoch: u64,
        welcome_b64: String,
    },
    MlsCommit {
        group_id: String,
        epoch: u64,
        commit_b64: String,
    },
    Markdown {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        subject: Option<String>,
        text: String,
    },
    Invoice {
        vendor: String,
        amount_usd: u64,
        due_date: String,
        reference: String,
    },
    CalendarEvent {
        title: String,
        starts_at: String,
        ends_at: String,
        rsvp_required: bool,
    },
    AuthCode {
        service: String,
        code: String,
        expires_in_secs: u32,
    },
    A2aTask {
        task_id: String,
        action: String,
        params: serde_json::Value,
    },
    A2aApprovalRequest {
        task_id: String,
        summary: String,
        requested_scope: String,
    },
    CapabilityGrant {
        token: SignedCapabilityToken,
        #[serde(default)]
        note: Option<String>,
    },
    A2aApprovalDecision {
        approval_id: String,
        target_domain: String,
        requesting_token_id: String,
        args_sha256: String,
        /// `"approve"`, `"deny"`, or `"deny_and_revoke"`
        decision: String,
        approver_email: String,
        #[serde(default)]
        note: Option<String>,
        issued_at: String,
        expires_at: String,
        server_signature_b64: String,
        #[serde(default)]
        webauthn_verified: bool,
    },
    FederationProbe {
        probe_id: String,
        from_domain: String,
    },
    FederationProbeResult {
        probe_id: String,
        responder_domain: String,
        ok: bool,
        summary: String,
    },
}

impl SemanticCard {
    pub fn card_type(&self) -> &'static str {
        match self {
            Self::MlsCiphertext { .. } => "mls_ciphertext",
            Self::MlsWelcome { .. } => "mls_welcome",
            Self::MlsCommit { .. } => "mls_commit",
            Self::Markdown { .. } => "markdown",
            Self::Invoice { .. } => "invoice",
            Self::CalendarEvent { .. } => "calendar_event",
            Self::AuthCode { .. } => "auth_code",
            Self::A2aTask { .. } => "a2a_task",
            Self::A2aApprovalRequest { .. } => "a2a_approval_request",
            Self::CapabilityGrant { .. } => "capability_grant",
            Self::A2aApprovalDecision { .. } => "a2a_approval_decision",
            Self::FederationProbe { .. } => "federation_probe",
            Self::FederationProbeResult { .. } => "federation_probe_result",
        }
    }

    pub fn is_mls(&self) -> bool {
        matches!(
            self,
            Self::MlsCiphertext { .. } | Self::MlsWelcome { .. } | Self::MlsCommit { .. }
        )
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct DeliveryRequest {
    pub recipient: String,
    pub sender: String,
    pub card_type: String,
    pub payload_b64: String,
    pub capability: Option<SignedCapabilityToken>,
    pub knock: Option<FrontPorchKnockProof>,
    #[serde(default)]
    pub sender_muddle_version: Option<String>,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FrontPorchKnockProof {
    pub reason: String,
    pub nonce: u64,
    pub vouch_by: Option<String>,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DeliveryReceipt {
    pub status: String,
    pub disposition: String,
    pub payload_blake3: String,
    pub timestamp: String,
    pub server_signature_b64: String,
    #[serde(default)]
    pub server_muddle_version: String,
    #[serde(default)]
    pub domain: String,
    #[serde(default)]
    pub recipient: String,
}

/// Compute lowercase hex BLAKE3 digest of raw payload bytes.
pub fn payload_blake3_hex(payload: &[u8]) -> String {
    blake3::hash(payload).to_hex().to_string()
}

/// Solve a Front Porch BLAKE3 Proof-of-Work challenge for `(sender, recipient, payload_hash)`.
pub fn mint_knock_pow(sender: &str, recipient: &str, payload_hash: &str, bits: u32) -> u64 {
    let mut nonce: u64 = 0;
    loop {
        if verify_knock_pow(sender, recipient, payload_hash, nonce, bits) {
            return nonce;
        }
        nonce = nonce.wrapping_add(1);
    }
}

/// Verify a Front Porch BLAKE3 Proof-of-Work nonce against `required_bits` leading zero bits.
///
/// Matches `muddle_capmail::verify_knock_pow` byte-for-byte:
/// `BLAKE3(sender || "|" || recipient || "|" || payload_hash || nonce.to_le_bytes())`.
pub fn verify_knock_pow(
    sender: &str,
    recipient: &str,
    payload_hash: &str,
    nonce: u64,
    required_bits: u32,
) -> bool {
    let mut hasher = blake3::Hasher::new();
    hasher.update(sender.as_bytes());
    hasher.update(b"|");
    hasher.update(recipient.as_bytes());
    hasher.update(b"|");
    hasher.update(payload_hash.as_bytes());
    hasher.update(&nonce.to_le_bytes());
    let digest = hasher.finalize();
    leading_zero_bits(digest.as_bytes()) >= required_bits
}

fn leading_zero_bits(bytes: &[u8]) -> u32 {
    let mut count = 0;
    for &b in bytes {
        if b == 0 {
            count += 8;
        } else {
            count += b.leading_zeros();
            break;
        }
    }
    count
}

fn receipt_signing_bytes_v2(
    domain: &str,
    recipient: &str,
    disposition: &str,
    payload_hash: &str,
    timestamp: &str,
    server_muddle_version: &str,
) -> Vec<u8> {
    serde_json::to_vec(&(
        "capmail.receipt.v2",
        domain.to_ascii_lowercase(),
        recipient.to_ascii_lowercase(),
        disposition,
        payload_hash,
        timestamp,
        server_muddle_version,
    ))
    .unwrap_or_default()
}

/// Sign a Muddle-compatible v2 [`DeliveryReceipt`] using the local domain Ed25519 key.
pub fn sign_receipt(
    key: &DaemonEd25519Key,
    domain: &str,
    recipient: &str,
    disposition: &str,
    payload_hash: &str,
    server_muddle_version: &str,
) -> DeliveryReceipt {
    let timestamp = Utc::now().to_rfc3339();
    let domain_lc = domain.to_ascii_lowercase();
    let rcpt_lc = recipient.to_ascii_lowercase();
    let msg = receipt_signing_bytes_v2(
        &domain_lc,
        &rcpt_lc,
        disposition,
        payload_hash,
        &timestamp,
        server_muddle_version,
    );
    DeliveryReceipt {
        status: "ok".into(),
        disposition: disposition.into(),
        payload_blake3: payload_hash.into(),
        timestamp,
        server_signature_b64: key.sign_b64(&msg),
        server_muddle_version: server_muddle_version.to_string(),
        domain: domain_lc,
        recipient: rcpt_lc,
    }
}

/// Verify a remote peer's [`DeliveryReceipt`] Ed25519 signature, `±600s` timestamp freshness,
/// and payload BLAKE3 digest.
pub fn verify_receipt(
    verifying_pubkey: &[u8; 32],
    receipt: &DeliveryReceipt,
    expected_payload_blake3: &str,
) -> Result<()> {
    if receipt.status != "ok" {
        return Err(anyhow!("delivery receipt status must be ok"));
    }
    if receipt.payload_blake3 != expected_payload_blake3 {
        return Err(anyhow!("delivery receipt payload_blake3 mismatch"));
    }
    let ts = DateTime::parse_from_rfc3339(&receipt.timestamp)
        .map_err(|_| anyhow!("invalid delivery receipt timestamp"))?
        .with_timezone(&Utc);
    if (Utc::now() - ts).num_seconds().unsigned_abs() > RECEIPT_FRESHNESS_WINDOW_SECS {
        return Err(anyhow!(
            "delivery receipt timestamp outside ±10m freshness window"
        ));
    }
    let msg = receipt_signing_bytes_v2(
        &receipt.domain,
        &receipt.recipient,
        &receipt.disposition,
        &receipt.payload_blake3,
        &receipt.timestamp,
        &receipt.server_muddle_version,
    );
    verify_ed25519_bytes(verifying_pubkey, &msg, &receipt.server_signature_b64)
        .map_err(|_| anyhow!("delivery receipt signature verification failed"))
}

/// Strictly verify a [`DeliveryReceipt`] against expected peer domain, recipient, disposition,
/// payload digest, freshness window, and Ed25519 signature.
pub fn verify_receipt_for(
    verifying_pubkey: &[u8; 32],
    receipt: &DeliveryReceipt,
    expected_domain: &str,
    expected_recipient: &str,
    expected_disposition: &str,
    expected_payload_blake3: &str,
) -> Result<()> {
    if !receipt.domain.eq_ignore_ascii_case(expected_domain) {
        return Err(anyhow!("delivery receipt domain mismatch"));
    }
    if !receipt.recipient.eq_ignore_ascii_case(expected_recipient) {
        return Err(anyhow!("delivery receipt recipient mismatch"));
    }
    if receipt.disposition != expected_disposition {
        return Err(anyhow!("delivery receipt disposition mismatch"));
    }
    verify_receipt(verifying_pubkey, receipt, expected_payload_blake3)
}

struct ApprovalDecisionSigningFields<'a> {
    approval_id: &'a str,
    target_domain: &'a str,
    requesting_token_id: &'a str,
    args_sha256: &'a str,
    decision: &'a str,
    approver_email: &'a str,
    note: Option<&'a str>,
    issued_at: &'a str,
    expires_at: &'a str,
    webauthn_verified: bool,
}

fn approval_decision_signing_bytes(fields: ApprovalDecisionSigningFields<'_>) -> Result<Vec<u8>> {
    let signed_note = fields.note.map(|n| (n.len(), n));
    Ok(serde_json::to_vec(&(
        "capmail.approval_decision.v1",
        fields.approval_id,
        fields.target_domain.to_ascii_lowercase(),
        fields.requesting_token_id,
        fields.args_sha256,
        fields.decision,
        fields.approver_email.to_ascii_lowercase(),
        signed_note,
        fields.issued_at,
        fields.expires_at,
        fields.webauthn_verified,
    ))?)
}

fn is_valid_approval_decision_str(decision: &str) -> bool {
    matches!(decision, "approve" | "deny" | "deny_and_revoke")
}

/// Mint a signed [`SemanticCard::A2aApprovalDecision`] bound to an approval ID, target domain,
/// requesting capability token ID, and canonical `args_sha256`.
#[allow(clippy::too_many_arguments)]
pub fn sign_approval_decision(
    signing_key: &DaemonEd25519Key,
    approval_id: &str,
    target_domain: &str,
    requesting_token_id: &str,
    args_sha256: &str,
    decision: &str,
    approver_email: &str,
    note: Option<String>,
    ttl_secs: i64,
    webauthn_verified: bool,
) -> Result<SemanticCard> {
    if !is_valid_approval_decision_str(decision) {
        return Err(anyhow!(
            "expected approval decision approve, deny, or deny_and_revoke"
        ));
    }
    if approval_id.trim().is_empty()
        || target_domain.trim().is_empty()
        || requesting_token_id.trim().is_empty()
        || args_sha256.trim().is_empty()
        || approver_email.trim().is_empty()
    {
        return Err(anyhow!(
            "approval decision requires non-empty binding fields"
        ));
    }
    let now = Utc::now();
    let issued_at = now.to_rfc3339();
    let expires_at = (now + Duration::seconds(ttl_secs.clamp(60, 900))).to_rfc3339();
    let bytes = approval_decision_signing_bytes(ApprovalDecisionSigningFields {
        approval_id,
        target_domain,
        requesting_token_id,
        args_sha256,
        decision,
        approver_email,
        note: note.as_deref(),
        issued_at: &issued_at,
        expires_at: &expires_at,
        webauthn_verified,
    })?;
    Ok(SemanticCard::A2aApprovalDecision {
        approval_id: approval_id.to_string(),
        target_domain: target_domain.to_ascii_lowercase(),
        requesting_token_id: requesting_token_id.to_string(),
        args_sha256: args_sha256.to_string(),
        decision: decision.to_string(),
        approver_email: approver_email.to_ascii_lowercase(),
        note,
        issued_at,
        expires_at,
        server_signature_b64: signing_key.sign_b64(&bytes),
        webauthn_verified,
    })
}

/// Strictly verify an incoming [`SemanticCard::A2aApprovalDecision`] against a pinned Ed25519
/// key, target domain, approval ID, requesting token ID, canonical `args_sha256`, decision
/// allowlist (`approve | deny | deny_and_revoke`), future `expires_at`, and `require_webauthn`.
pub fn verify_approval_decision(
    pinned_pubkey: &[u8; 32],
    card: &SemanticCard,
    expected_target_domain: &str,
    expected_approval_id: &str,
    expected_token_id: &str,
    expected_args_sha256: &str,
    require_webauthn: bool,
) -> Result<()> {
    let SemanticCard::A2aApprovalDecision {
        approval_id,
        target_domain,
        requesting_token_id,
        args_sha256,
        decision,
        approver_email,
        note,
        issued_at,
        expires_at,
        server_signature_b64,
        webauthn_verified,
    } = card
    else {
        return Err(anyhow!("expected A2aApprovalDecision card"));
    };
    if approval_id != expected_approval_id
        || !target_domain.eq_ignore_ascii_case(expected_target_domain)
        || requesting_token_id != expected_token_id
        || args_sha256 != expected_args_sha256
    {
        return Err(anyhow!("approval decision binding fields do not match"));
    }
    if approver_email.trim().is_empty() {
        return Err(anyhow!("approval decision missing approver_email"));
    }
    if !is_valid_approval_decision_str(decision) {
        return Err(anyhow!(
            "expected approval decision approve, deny, or deny_and_revoke"
        ));
    }
    if require_webauthn && !*webauthn_verified {
        return Err(anyhow!(
            "trusted approver policy requires WebAuthn verification"
        ));
    }
    let issued_dt = DateTime::parse_from_rfc3339(issued_at)
        .map_err(|_| anyhow!("invalid approval decision issued_at"))?;
    let exp = DateTime::parse_from_rfc3339(expires_at)
        .map_err(|_| anyhow!("invalid approval decision expires_at"))?;
    if exp <= Utc::now() {
        return Err(anyhow!("approval decision has expired"));
    }
    if issued_dt > exp {
        return Err(anyhow!("approval decision issued_at is after expires_at"));
    }
    let bytes = approval_decision_signing_bytes(ApprovalDecisionSigningFields {
        approval_id,
        target_domain,
        requesting_token_id,
        args_sha256,
        decision,
        approver_email,
        note: note.as_deref(),
        issued_at,
        expires_at,
        webauthn_verified: *webauthn_verified,
    })?;
    verify_ed25519_bytes(pinned_pubkey, &bytes, server_signature_b64)
        .map_err(|_| anyhow!("approval decision Ed25519 signature invalid"))
}

/// Compute a deterministic lowercase SHA-256 hex digest over `(tool, args)` after stripping
/// top-level `"confirm_token"` and `"approval_decision"` and recursively sorting object keys via
/// `BTreeMap`.
pub fn canonical_args_sha256(tool: &str, args: &serde_json::Value) -> String {
    let stripped = match args {
        serde_json::Value::Object(map) => {
            let mut out = serde_json::Map::with_capacity(map.len());
            for (k, v) in map {
                if k != "confirm_token" && k != "approval_decision" {
                    out.insert(k.clone(), v.clone());
                }
            }
            serde_json::Value::Object(out)
        }
        other => other.clone(),
    };

    let mut root: BTreeMap<&str, serde_json::Value> = BTreeMap::new();
    root.insert("args", stripped);
    root.insert("tool", serde_json::Value::String(tool.to_string()));

    let mut canonical_bytes = Vec::with_capacity(256);
    write_canonical_map(&mut canonical_bytes, &root);

    let digest = Sha256::digest(&canonical_bytes);
    hex::encode(digest)
}

fn write_canonical_map(buf: &mut Vec<u8>, map: &BTreeMap<&str, serde_json::Value>) {
    buf.push(b'{');
    for (i, (k, v)) in map.iter().enumerate() {
        if i > 0 {
            buf.push(b',');
        }
        let _ = serde_json::to_writer(&mut *buf, k);
        buf.push(b':');
        write_canonical_value(buf, v);
    }
    buf.push(b'}');
}

fn write_canonical_value(buf: &mut Vec<u8>, value: &serde_json::Value) {
    match value {
        serde_json::Value::Null => buf.extend_from_slice(b"null"),
        serde_json::Value::Bool(b) => {
            buf.extend_from_slice(if *b { b"true" } else { b"false" });
        }
        serde_json::Value::Number(n) => {
            let _ = serde_json::to_writer(&mut *buf, n);
        }
        serde_json::Value::String(s) => {
            let _ = serde_json::to_writer(&mut *buf, s);
        }
        serde_json::Value::Array(arr) => {
            buf.push(b'[');
            for (i, item) in arr.iter().enumerate() {
                if i > 0 {
                    buf.push(b',');
                }
                write_canonical_value(buf, item);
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
                let _ = serde_json::to_writer(&mut *buf, k);
                buf.push(b':');
                write_canonical_value(buf, v);
            }
            buf.push(b'}');
        }
    }
}

/// Validate a discovery/request protocol epoch matches [`CAPMAIL_PROTOCOL_EPOCH`].
pub fn is_supported_epoch(epoch: u32) -> bool {
    epoch == CAPMAIL_PROTOCOL_EPOCH
}

/// Cryptographically signed vouch attestation for Front Porch introductions (`capmail.vouch.v1`).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VouchAttestation {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pq: Option<serde_json::Value>,
    pub voucher_email: String,
    pub sender: String,
    pub recipient: String,
    pub note: String,
    pub expires_at: String,
    pub signature_b64: String,
}

fn vouch_signing_bytes(
    voucher_email: &str,
    sender: &str,
    recipient: &str,
    note: &str,
    expires_at: &str,
) -> Result<Vec<u8>> {
    Ok(serde_json::to_vec(&(
        "capmail.vouch.v1",
        voucher_email.to_ascii_lowercase(),
        sender.to_ascii_lowercase(),
        recipient.to_ascii_lowercase(),
        note,
        expires_at,
    ))?)
}

/// Sign a [`VouchAttestation`] binding `(voucher_email, sender, recipient, note, expires_at)`.
pub fn sign_vouch(
    signing_key: &DaemonEd25519Key,
    voucher_email: &str,
    sender: &str,
    recipient: &str,
    note: &str,
    ttl_hours: i64,
) -> Result<VouchAttestation> {
    if voucher_email.trim().is_empty() || sender.trim().is_empty() || recipient.trim().is_empty() {
        return Err(anyhow!("vouch attestation requires non-empty identities"));
    }
    let voucher_lc = voucher_email.trim().to_ascii_lowercase();
    let sender_lc = sender.trim().to_ascii_lowercase();
    let recipient_lc = recipient.trim().to_ascii_lowercase();
    let expires_at = (Utc::now() + Duration::hours(ttl_hours.clamp(1, 24 * 30))).to_rfc3339();
    let payload = vouch_signing_bytes(&voucher_lc, &sender_lc, &recipient_lc, note, &expires_at)?;
    Ok(VouchAttestation {
        pq: None,
        voucher_email: voucher_lc,
        sender: sender_lc,
        recipient: recipient_lc,
        note: note.to_string(),
        expires_at,
        signature_b64: signing_key.sign_b64(&payload),
    })
}

/// Verify a [`VouchAttestation`] expiry and strict Ed25519 signature.
pub fn verify_vouch(verifying_pubkey: &[u8; 32], vouch: &VouchAttestation) -> Result<()> {
    let exp = DateTime::parse_from_rfc3339(&vouch.expires_at)
        .map_err(|_| anyhow!("invalid vouch expiry"))?
        .with_timezone(&Utc);
    if exp <= Utc::now() {
        return Err(anyhow!("vouch attestation expired"));
    }
    if vouch.voucher_email.trim().is_empty()
        || vouch.sender.trim().is_empty()
        || vouch.recipient.trim().is_empty()
    {
        return Err(anyhow!("vouch attestation missing required identity field"));
    }
    let payload = vouch_signing_bytes(
        &vouch.voucher_email,
        &vouch.sender,
        &vouch.recipient,
        &vouch.note,
        &vouch.expires_at,
    )?;
    verify_ed25519_bytes(verifying_pubkey, &payload, &vouch.signature_b64)
        .map_err(|_| anyhow!("vouch signature verification failed"))
}

/// Verify a [`VouchAttestation`] and enforce `(sender, recipient)` binding (`K7-CAP-004`).
pub fn verify_vouch_for(
    verifying_pubkey: &[u8; 32],
    vouch: &VouchAttestation,
    expected_sender: &str,
    expected_recipient: &str,
) -> Result<()> {
    if !vouch.sender.eq_ignore_ascii_case(expected_sender.trim())
        || !vouch
            .recipient
            .eq_ignore_ascii_case(expected_recipient.trim())
    {
        return Err(anyhow!(
            "vouch attestation is not bound to this sender/recipient pair"
        ));
    }
    verify_vouch(verifying_pubkey, vouch)
}

/// Signed pairing pin bundle (`capmail.pairing.pin.v1`) pinning a CAPMail peer identity key
/// and scoped VIP capability token.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PairingBundle {
    pub version: String,
    #[serde(default)]
    pub muddle_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_id: Option<String>,
    pub domain: String,
    pub base_url: String,
    pub mailbox: String,
    pub identity_public_key: String,
    pub vip_capability: SignedCapabilityToken,
    pub expires_at: String,
    pub signature_b64: String,
}

struct PairingPinSigningFields<'a> {
    muddle_version: &'a str,
    build_id: &'a Option<String>,
    domain: &'a str,
    base_url: &'a str,
    mailbox: &'a str,
    identity_public_key: &'a str,
    vip_capability: &'a SignedCapabilityToken,
    expires_at: &'a str,
}

fn pairing_pin_signing_bytes(fields: PairingPinSigningFields<'_>) -> Result<Vec<u8>> {
    Ok(serde_json::to_vec(&(
        "capmail.pairing.pin.v1",
        fields.muddle_version,
        fields.build_id,
        fields.domain.to_ascii_lowercase(),
        fields.base_url.trim_end_matches('/'),
        fields.mailbox.to_ascii_lowercase(),
        fields.identity_public_key,
        fields.vip_capability,
        fields.expires_at,
    ))?)
}

/// Sign a [`PairingBundle`] under the `"capmail.pairing.pin.v1"` domain tag.
#[allow(clippy::too_many_arguments)]
pub fn create_pairing_bundle(
    signing_key: &DaemonEd25519Key,
    domain: &str,
    base_url: &str,
    mailbox: &str,
    vip_capability: SignedCapabilityToken,
    ttl_hours: i64,
    build_id: Option<String>,
) -> Result<PairingBundle> {
    if domain.trim().is_empty() || base_url.trim().is_empty() || mailbox.trim().is_empty() {
        return Err(anyhow!(
            "pairing bundle requires domain, base_url, and mailbox"
        ));
    }
    let identity_public_key = signing_key.public_key_b64();
    let domain_lc = domain.trim().to_ascii_lowercase();
    let base_url_clean = base_url.trim().trim_end_matches('/').to_string();
    let mailbox_lc = mailbox.trim().to_ascii_lowercase();
    let muddle_version = DEFAULT_MUDDLE_VERSION.to_string();
    let expires_at = (Utc::now() + Duration::hours(ttl_hours.clamp(1, 168))).to_rfc3339();
    let msg = pairing_pin_signing_bytes(PairingPinSigningFields {
        muddle_version: &muddle_version,
        build_id: &build_id,
        domain: &domain_lc,
        base_url: &base_url_clean,
        mailbox: &mailbox_lc,
        identity_public_key: &identity_public_key,
        vip_capability: &vip_capability,
        expires_at: &expires_at,
    })?;
    Ok(PairingBundle {
        version: "pin-v1".into(),
        muddle_version,
        build_id,
        domain: domain_lc,
        base_url: base_url_clean,
        mailbox: mailbox_lc,
        identity_public_key,
        vip_capability,
        expires_at,
        signature_b64: signing_key.sign_b64(&msg),
    })
}

/// Verify a [`PairingBundle`]'s expiry, canonical Ed25519 public key, and signature, returning
/// the verified 32-byte verifying key.
pub fn verify_pairing_bundle(bundle: &PairingBundle) -> Result<[u8; 32]> {
    if bundle.version != "pin-v1" {
        return Err(anyhow!(
            "unsupported pairing bundle version, expected pin-v1"
        ));
    }
    let exp = DateTime::parse_from_rfc3339(&bundle.expires_at)
        .map_err(|_| anyhow!("invalid pairing bundle expiry"))?
        .with_timezone(&Utc);
    if exp <= Utc::now() {
        return Err(anyhow!("pairing bundle expired"));
    }
    let pk = decode_ed25519_pubkey_b64(&bundle.identity_public_key)?;
    let msg = pairing_pin_signing_bytes(PairingPinSigningFields {
        muddle_version: &bundle.muddle_version,
        build_id: &bundle.build_id,
        domain: &bundle.domain,
        base_url: &bundle.base_url,
        mailbox: &bundle.mailbox,
        identity_public_key: &bundle.identity_public_key,
        vip_capability: &bundle.vip_capability,
        expires_at: &bundle.expires_at,
    })?;
    verify_ed25519_bytes(&pk, &msg, &bundle.signature_b64)
        .map_err(|_| anyhow!("pairing bundle signature verification failed"))?;
    Ok(pk)
}

/// Compute a deterministic BLAKE3 hex pin fingerprint for a verified [`PairingBundle`].
pub fn pairing_pin_fingerprint(bundle: &PairingBundle) -> Result<String> {
    let pk = verify_pairing_bundle(bundle)?;
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"capmail.pairing.pin.v1\0");
    hasher.update(bundle.domain.to_ascii_lowercase().as_bytes());
    hasher.update(b"\0");
    hasher.update(bundle.mailbox.to_ascii_lowercase().as_bytes());
    hasher.update(b"\0");
    hasher.update(&pk);
    Ok(hasher.finalize().to_hex().to_string())
}
