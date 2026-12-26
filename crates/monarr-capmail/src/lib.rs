#![forbid(unsafe_code)]

//! Pure-Rust Muddle Box CAPMail v0.1 interoperability, Ed25519 key custody,
//! scoped attenuable control-plane capabilities (`cap1.<b64url>`), and SSRF-safe
//! outbound HTTPS client.

pub mod capability;
pub mod client;
pub mod keys;
pub mod wire;

/// Monotonic CAPMail wire-compatibility epoch.
pub const CAPMAIL_PROTOCOL_EPOCH: u32 = 1;
/// HTTP header carrying the peer's Muddle Box version on CAPMail requests and responses.
pub const HEADER_MUDDLE_VERSION: &str = "x-muddle-version";
/// HTTP header carrying the peer's CAPMail protocol compatibility epoch.
pub const HEADER_CAPMAIL_EPOCH: &str = "x-capmail-epoch";
/// Maximum attenuation chain length accepted on capability tokens.
pub const MAX_ATTENUATIONS: usize = 32;
/// Hard ceiling on outbound Front Porch PoW difficulty bits.
pub const MAX_OUTBOUND_POW_BITS: u32 = 22;

pub use capability::{
    attenuate_capability, decode_and_verify_cap_token, decode_cap_token, encode_cap_token,
    mint_capability, verify_control_capability, CapabilityError, CapabilityPreset,
    ControlAttenuation, ControlCapabilityClaims, EffectiveControlScope, InMemoryRevocationChecker,
    NoopRevocationChecker, RevocationChecker, SignedControlCapability, CAP_TOKEN_PREFIX,
    MAX_CAP_TOKEN_BYTES,
};
pub use client::{
    is_restricted_hostname, is_restricted_ip, parse_optional_strict_epoch_typed,
    CapMailBridgeClient, CapMailBridgeConfig, CapMailClientError, DiscoveredCapMailPeer,
    PinnedCapMailPeer, PublicOnlyDnsResolver, MAX_DELIVER_BYTES, MAX_DISCOVERY_BYTES,
};
pub use keys::{
    decode_ed25519_pubkey_b64, load_or_create_key_0600, validate_ed25519_pubkey_bytes,
    verify_ed25519_b64, verify_ed25519_bytes, DaemonEd25519Key,
};
pub use wire::{
    canonical_args_sha256, compare_muddle_versions, create_pairing_bundle,
    evaluate_version_compatibility, is_supported_epoch, mint_knock_pow, mint_mail_capability,
    pairing_pin_fingerprint, parse_muddle_semver, payload_blake3_hex, sign_approval_decision,
    sign_key_rotation_statement, sign_receipt, sign_vouch, verify_approval_decision,
    verify_key_rotation_statement, verify_knock_pow, verify_pairing_bundle, verify_receipt,
    verify_receipt_for, verify_vouch, verify_vouch_for, A2aAgentCard, Attenuation,
    CapMailErrorResponse, CapMailVersionPolicy, CapabilityClaims, DeliveryReceipt, DeliveryRequest,
    DiscoveryDocument, FrontPorchKnockProof, KeyRotationStatement, PairingBundle, SemanticCard,
    SignedCapabilityToken, VersionCheck, VersionCompatibility, VersionMismatchResponse,
    VouchAttestation, DEFAULT_MUDDLE_VERSION, HEADER_MUDDLE_UPGRADE_RECOMMENDED,
    MIN_SUPPORTED_MUDDLE_VERSION,
};
