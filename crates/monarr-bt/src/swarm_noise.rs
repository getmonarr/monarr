//! Authenticated, active-probing-resistant transport for Monarr Mycelium (`MonarrSwarm`).
//!
//! # Cryptography Note (Pure `ring 0.17`, Zero Hand-Rolled ECC)
//! `ring 0.17` intentionally exposes only single-use `agreement::EphemeralPrivateKey` for X25519
//! (no static X25519 DH API, and this workspace excludes `x25519-dalek` / `-rc` crates). To stay
//! 100% pure-`ring` with zero custom elliptic-curve arithmetic and zero `unsafe`, this transport
//! implements the exact Noise Protocol Framework (rev 34)
//! **`Noise_NNpsk0_25519_ChaChaPoly_SHA256`** handshake (`-> psk, e`, `<- e, ee`) **paired with**
//! mutual persistent Ed25519 static identity signatures inside the AEAD tunnel
//! (`SwarmPeerAuthFrame.binding_sig_b64` covering `(role, handshake_hash, protocol_version,
//! swarm_id, member_id, node_pubkey, blake3(lease_token), revocation_delta_seq)`).
//!
//! Security properties match the `Noise_XXpsk0` design contract:
//! - Active-probing resistance: message 1 mixes `SwarmEpochPSK_e` + prologue (`swarm_id`) + `e`
//!   and emits an AEAD tag; any invalid probe (including stock qBittorrent sending a BitTorrent
//!   handshake with a leaked `.torrent`) fails authentication and drops silently with **0 bytes
//!   written** and zero oracle.
//! - Forward secrecy: fresh per-session ephemeral X25519 keys via `ring::rand::SystemRandom`.
//! - Mutual static authentication & anti-reflection: both peers verify `SwarmStandingLease`
//!   (`K`-of-`M` non-cluster, non-sponsor Witness sigs, `swarm_id`, `72h` `SEED_ONLY` fallback),
//!   bound node Ed25519 key ownership, role-separated `handshake_hash` signature, and
//!   `revocation_delta` lookup. Initiator authenticates first so a revoked peer holding a stale
//!   daily PSK never learns the responder's identity or lease.
//! - `±1h` UTC midnight dual-PSK overlap: accepts `current_psk` or `prev_psk` strictly inside the
//!   configured UTC midnight overlap window.
//! - `min_protocol_version` sunset gate & piece-layer `SEED_ONLY` enforcement.
//! - Extended Mycelium opcodes `0x80..=0x85` permitted strictly inside `SwarmNoise`.

use crate::mse::SplitStream;
use crate::wire::{PeerMessage, BLOCK_SIZE};
use chrono::{DateTime, Duration, Utc};
use monarr_core::{MonarrError, Result};
use monarr_swarm_crypto::certs::{
    LeaseValidity, StandingState, SwarmStandingLease, SwarmSupernodeCert,
};
use monarr_swarm_crypto::{validate_ed25519_pubkey, verify_ed25519_b64, SwarmSigningKey};
use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, CHACHA20_POLY1305, NONCE_LEN};
use ring::agreement::{agree_ephemeral, EphemeralPrivateKey, UnparsedPublicKey, X25519};
use ring::digest::{digest, SHA256};
use ring::hmac::{sign as hmac_sign, Key as HmacKey, HMAC_SHA256};
use ring::rand::SystemRandom;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::io::{self, ErrorKind};
use std::net::SocketAddr;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration as StdDuration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

/// Exact Noise Protocol Framework (rev 34) handshake name executed with pure `ring 0.17`.
pub const NOISE_PROTOCOL_NAME: &str = "Noise_NNpsk0_25519_ChaChaPoly_SHA256";
/// Domain prologue mixed into Noise handshake hash alongside `swarm_id`.
pub const NOISE_PROLOGUE_PREFIX: &[u8] = b"MONARR-SWARM-NOISE-V1\0";
/// Active Mycelium wire protocol version.
pub const SWARM_NOISE_PROTOCOL_VERSION: u32 = 1;
/// UTC midnight dual-PSK overlap half-window (`±1h`).
pub const PSK_OVERLAP_WINDOW_SECS: i64 = 3600;
/// Post-sunset `SEED_ONLY` grace period (`30d`) when `urgent_cve_hard_cut == false`.
pub const POST_SUNSET_GRACE_SECS: i64 = 30 * 86_400;
/// Bounded handshake read/write timeout.
pub const HANDSHAKE_TIMEOUT: StdDuration = StdDuration::from_secs(5);
/// Fixed wire payload length of Message 1 and Message 2 (`32B X25519 pubkey + 16B Poly1305 tag`).
const HANDSHAKE_MSG_LEN: usize = 32 + 16;
/// Poly1305 AEAD tag length in bytes.
const AEAD_TAG_LEN: usize = 16;
/// Maximum plaintext bytes carried in a single encrypted transport frame (`256 KiB`).
pub const MAX_NOISE_FRAME_LEN: usize = 256 * 1024;
/// Maximum serialized byte size of `SwarmPeerAuthFrame` (`24 KiB`, accommodating a `<=16 KiB` lease).
pub const MAX_AUTH_FRAME_BYTES: usize = 24 * 1024;
/// Maximum serialized byte size of any Mycelium extended frame (`0x80..=0x85`).
/// Sized at `512 KiB` so `K = 8` `PosBurstProof` blocks with deep BEP-52 Merkle uncle paths fit safely.
pub const MAX_MYCELIUM_FRAME_BYTES: usize = 512 * 1024;
/// Maximum number of blocks permitted in a single `0x82`/`0x83` PoS burst message.
pub const MAX_POS_BURST_BLOCKS: usize = 16;
/// Maximum Merkle proof sibling hashes permitted per block in `0x83 PosBurstProof`.
pub const MAX_POS_MERKLE_PROOF_LEN: usize = 64;
/// Maximum string length for peer IDs / tokens in Mycelium frames.
const MAX_MYCELIUM_STR_LEN: usize = 256;

/// Structured reason code surfaced for non-urgent post-sunset `SEED_ONLY` downgrade.
pub const SWARM_UPGRADE_REQUIRED_CODE: &str = "SWARM_UPGRADE_REQUIRED";
/// Structured reason code surfaced for hard-cut / urgent-CVE disconnects.
pub const UPGRADE_REQUIRED_CODE: &str = "UPGRADE_REQUIRED";

const AUTH_ROLE_INITIATOR: u8 = 0x01;
const AUTH_ROLE_RESPONDER: u8 = 0x02;

/// Extended Mycelium wire opcode: PoS Phase-1 cold-HDD wake notification.
pub const OPCODE_POS_WAKE: u8 = 0x80;
/// Extended Mycelium wire opcode: PoS Phase-1 ready acknowledgment.
pub const OPCODE_POS_READY: u8 = 0x81;
/// Extended Mycelium wire opcode: PoS Phase-2 random block burst challenge.
pub const OPCODE_POS_BURST_CHALLENGE: u8 = 0x82;
/// Extended Mycelium wire opcode: PoS Phase-2 block burst proof response.
pub const OPCODE_POS_BURST_PROOF: u8 = 0x83;
/// Extended Mycelium wire opcode: bilateral signed transfer swap receipt.
pub const OPCODE_SWAP_RECEIPT: u8 = 0x84;
/// Extended Mycelium wire opcode: authenticated BEP-55-style uTP hole-punch signal.
pub const OPCODE_UTP_PUNCH_SIGNAL: u8 = 0x85;

/// Returns `true` if `opcode` is a Mycelium extended wire opcode (`0x80..=0x85`).
pub const fn is_mycelium_opcode(opcode: u8) -> bool {
    opcode >= OPCODE_POS_WAKE && opcode <= OPCODE_UTP_PUNCH_SIGNAL
}

/// Daily `SwarmEpochPSK_e` schedule supporting `±1h` UTC midnight dual-PSK overlap.
#[derive(Clone)]
pub struct SwarmEpochPskSchedule {
    pub current_epoch_day: u64,
    current_psk: Zeroizing<[u8; 32]>,
    prev_psk: Option<(u64, Zeroizing<[u8; 32]>)>,
    pub overlap_window_secs: i64,
}

impl fmt::Debug for SwarmEpochPskSchedule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SwarmEpochPskSchedule")
            .field("current_epoch_day", &self.current_epoch_day)
            .field("current_psk", &"[REDACTED]")
            .field("has_prev_psk", &self.prev_psk.is_some())
            .field("overlap_window_secs", &self.overlap_window_secs)
            .finish()
    }
}

impl SwarmEpochPskSchedule {
    /// Construct a schedule with `current_psk` and optional `prev_psk` (`current_epoch_day - 1`).
    pub fn new(
        current_epoch_day: u64,
        current_psk: [u8; 32],
        prev_psk: Option<(u64, [u8; 32])>,
    ) -> Self {
        Self {
            current_epoch_day,
            current_psk: Zeroizing::new(current_psk),
            prev_psk: prev_psk.map(|(day, key)| (day, Zeroizing::new(key))),
            overlap_window_secs: PSK_OVERLAP_WINDOW_SECS,
        }
    }

    /// Current epoch PSK bytes used for outbound handshakes.
    pub fn current_psk(&self) -> &[u8; 32] {
        &self.current_psk
    }

    /// Returns `true` when `now` falls within `±overlap_window_secs` of `current_epoch_day` UTC midnight.
    pub fn in_overlap_window(&self, now: DateTime<Utc>) -> bool {
        let Some(midnight_secs) = (self.current_epoch_day as i64).checked_mul(86_400) else {
            return false;
        };
        let window = self.overlap_window_secs.max(0);
        let delta = now.timestamp().saturating_sub(midnight_secs);
        delta.unsigned_abs() <= window as u64
    }

    /// Returns `prev_psk` iff it is strictly for `current_epoch_day - 1` and `now` is inside
    /// the UTC midnight `±1h` overlap window.
    pub fn acceptable_prev_psk(&self, now: DateTime<Utc>) -> Option<&[u8; 32]> {
        let (prev_day, ref key) = self.prev_psk.as_ref()?;
        if self.current_epoch_day == 0 || *prev_day != self.current_epoch_day - 1 {
            return None;
        }
        if self.in_overlap_window(now) {
            Some(key)
        } else {
            None
        }
    }
}

/// Protocol version sunset policy enforcing non-urgent `30d` `SEED_ONLY` grace vs urgent CVE cut.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProtocolSunsetPolicy {
    pub min_protocol_version: u32,
    pub sunset_at: DateTime<Utc>,
    pub urgent_cve_hard_cut: bool,
}

impl ProtocolSunsetPolicy {
    /// Evaluate peer `protocol_version` at timestamp `now`.
    pub fn evaluate(&self, peer_version: u32, now: DateTime<Utc>) -> PeerStandingAccess {
        if peer_version == 0 {
            return PeerStandingAccess::Drop(DropReason::ProtocolVersionInvalid);
        }
        if peer_version >= self.min_protocol_version || now < self.sunset_at {
            return PeerStandingAccess::Full;
        }
        if self.urgent_cve_hard_cut {
            return PeerStandingAccess::Drop(DropReason::UrgentCveUpgradeRequired);
        }
        let grace_until = self.sunset_at + Duration::seconds(POST_SUNSET_GRACE_SECS);
        if now < grace_until {
            PeerStandingAccess::SeedOnly(SeedOnlyReason::PostSunsetGrace30d)
        } else {
            PeerStandingAccess::Drop(DropReason::PostSunsetHardCut)
        }
    }
}

/// Specific reason a peer is restricted to `SEED_ONLY` (uploads allowed, downloads choked/rejected).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SeedOnlyReason {
    Frozen,
    Quarantined3Strikes,
    RestrictedCollateral,
    PartitionGrace72h,
    PostSunsetGrace30d,
}

impl SeedOnlyReason {
    /// Structured operator-facing code emitted for this `SEED_ONLY` state.
    pub const fn code(self) -> &'static str {
        match self {
            Self::Frozen => "FROZEN_SEED_ONLY",
            Self::Quarantined3Strikes => "QUARANTINED_3_STRIKES",
            Self::RestrictedCollateral => "RESTRICTED_COLLATERAL",
            Self::PartitionGrace72h => "PARTITION_GRACE_72H",
            Self::PostSunsetGrace30d => SWARM_UPGRADE_REQUIRED_CODE,
        }
    }
}

/// Specific fail-closed reason a peer connection is dropped immediately (`0` protocol bytes exchanged).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DropReason {
    Unauthenticated,
    Revoked,
    InvalidLease,
    KeyBindingMismatch,
    ProtocolVersionInvalid,
    UrgentCveUpgradeRequired,
    PostSunsetHardCut,
}

impl DropReason {
    /// Structured code emitted for this disconnect decision.
    pub const fn code(self) -> &'static str {
        match self {
            Self::Unauthenticated => "UNAUTHENTICATED",
            Self::Revoked => "REVOKED",
            Self::InvalidLease => "INVALID_LEASE",
            Self::KeyBindingMismatch => "KEY_BINDING_MISMATCH",
            Self::ProtocolVersionInvalid => "PROTOCOL_VERSION_INVALID",
            Self::UrgentCveUpgradeRequired | Self::PostSunsetHardCut => UPGRADE_REQUIRED_CODE,
        }
    }
}

/// Piece-layer access policy derived from mutual `SwarmStandingLease`, revocation delta, and sunset gate.
///
/// - `Full` (`Active`, `Strike1`, `Strike2`): normal bidirectional download + upload.
/// - `SeedOnly`: peer permanently chokes & emits BEP-6 `RejectRequest` on incoming `Request`s
///   (`0` bytes downloaded) while still issuing `Request`s and accepting `Piece`s uploaded BY that peer.
/// - `Drop`: immediate fail-closed disconnect (`0` bytes exchanged).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", content = "reason", rename_all = "snake_case")]
pub enum PeerStandingAccess {
    Full,
    SeedOnly(SeedOnlyReason),
    Drop(DropReason),
}

impl PeerStandingAccess {
    /// Combine two standing decisions keeping the most restrictive outcome (`Full < SeedOnly < Drop`).
    pub const fn combine(self, other: Self) -> Self {
        match (self, other) {
            (Self::Drop(r), _) | (_, Self::Drop(r)) => Self::Drop(r),
            (Self::SeedOnly(r), _) | (_, Self::SeedOnly(r)) => Self::SeedOnly(r),
            (Self::Full, Self::Full) => Self::Full,
        }
    }

    /// Returns `true` if we may serve `Piece` blocks TO this peer (`Full` only).
    pub const fn can_serve_download_to_peer(self) -> bool {
        matches!(self, Self::Full)
    }

    /// Returns `true` if we may request and accept `Piece` blocks uploaded BY this peer.
    pub const fn can_request_upload_from_peer(self) -> bool {
        matches!(self, Self::Full | Self::SeedOnly(_))
    }

    /// Optional structured reason code when degraded or dropped.
    pub const fn reason_code(self) -> Option<&'static str> {
        match self {
            Self::Full => None,
            Self::SeedOnly(r) => Some(r.code()),
            Self::Drop(r) => Some(r.code()),
        }
    }
}

/// Result of piece-layer standing enforcement on an incoming BitTorrent `PeerMessage`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StandingMessageAction {
    /// Permit normal handling (including incoming `Piece` uploads from `SEED_ONLY` peers).
    Allow,
    /// `SEED_ONLY` peer requested data: stay choked and emit BEP-6 `RejectRequest` (`0` bytes sent).
    RejectWithBep6 { index: u32, begin: u32, length: u32 },
    /// Keep remote peer choked (ignore `Interested` from `SEED_ONLY` peer).
    KeepChoked,
    /// Immediate fail-closed disconnect (`0` bytes exchanged).
    Disconnect(DropReason),
}

/// Enforce `PeerStandingAccess` on an incoming BEP-3/BEP-6/BEP-52 message.
pub fn enforce_standing_on_incoming(
    standing: PeerStandingAccess,
    msg: &PeerMessage,
) -> StandingMessageAction {
    match standing {
        PeerStandingAccess::Drop(reason) => StandingMessageAction::Disconnect(reason),
        PeerStandingAccess::Full => StandingMessageAction::Allow,
        PeerStandingAccess::SeedOnly(_) => match msg {
            PeerMessage::Request {
                index,
                begin,
                length,
            } => StandingMessageAction::RejectWithBep6 {
                index: *index,
                begin: *begin,
                length: *length,
            },
            PeerMessage::Interested => StandingMessageAction::KeepChoked,
            _ => StandingMessageAction::Allow,
        },
    }
}

/// Result of consulting local `revocation_delta` state for an authenticating peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerRevocationState {
    NotRevoked,
    Downgraded(SeedOnlyReason),
    Revoked,
}

/// Trust context queried during mutual `SwarmPeerAuthFrame` verification.
pub trait SwarmTrustVerifier: Send + Sync {
    /// Managed transports pin the signed lease to the exact active epoch.
    /// Static users retain the existing dual-PSK handshake policy.
    fn required_operational_epoch(&self) -> Option<(u64, u32)> {
        None
    }

    /// Earliest signed lease issuance accepted after a governance update.
    /// Static registries and swarms still at genesis have no additional floor.
    fn required_lease_start(&self) -> Option<DateTime<Utc>> {
        None
    }

    /// Active unrevoked Supernode certificates (`tree_depth == 0`) used to verify Witness sigs.
    fn active_supernodes(&self) -> &[SwarmSupernodeCert];
    /// Return the expected Ed25519 node public key bound to `member_id` (fail-closed if `None`).
    fn expected_node_pubkey(&self, member_id: &str) -> Option<[u8; 32]>;
    /// Check local `revocation_delta` records for `member_id` / `lease_id`.
    fn check_revocation(
        &self,
        member_id: &str,
        lease_id: &str,
        peer_revocation_delta_seq: u64,
    ) -> PeerRevocationState;
}

/// Simple in-memory [`SwarmTrustVerifier`] implementation for tests and static peer registries.
#[derive(Debug, Clone)]
pub struct StaticSwarmTrustVerifier {
    pub active_supernodes: Vec<SwarmSupernodeCert>,
    pub member_pubkeys: BTreeMap<String, [u8; 32]>,
    pub revoked_members: BTreeMap<String, PeerRevocationState>,
    pub revoked_leases: BTreeMap<String, PeerRevocationState>,
}

impl StaticSwarmTrustVerifier {
    pub fn new(active_supernodes: Vec<SwarmSupernodeCert>) -> Self {
        Self {
            active_supernodes,
            member_pubkeys: BTreeMap::new(),
            revoked_members: BTreeMap::new(),
            revoked_leases: BTreeMap::new(),
        }
    }

    pub fn bind_member(&mut self, member_id: impl Into<String>, node_pubkey: [u8; 32]) {
        self.member_pubkeys
            .insert(member_id.into().trim().to_ascii_lowercase(), node_pubkey);
    }

    pub fn set_member_revocation(
        &mut self,
        member_id: impl Into<String>,
        state: PeerRevocationState,
    ) {
        self.revoked_members
            .insert(member_id.into().trim().to_ascii_lowercase(), state);
    }

    pub fn set_lease_revocation(
        &mut self,
        lease_id: impl Into<String>,
        state: PeerRevocationState,
    ) {
        self.revoked_leases
            .insert(lease_id.into().trim().to_ascii_lowercase(), state);
    }
}

impl SwarmTrustVerifier for StaticSwarmTrustVerifier {
    fn active_supernodes(&self) -> &[SwarmSupernodeCert] {
        &self.active_supernodes
    }

    fn expected_node_pubkey(&self, member_id: &str) -> Option<[u8; 32]> {
        self.member_pubkeys
            .get(&member_id.trim().to_ascii_lowercase())
            .copied()
    }

    fn check_revocation(
        &self,
        member_id: &str,
        lease_id: &str,
        _peer_revocation_delta_seq: u64,
    ) -> PeerRevocationState {
        let member_state = self
            .revoked_members
            .get(&member_id.trim().to_ascii_lowercase())
            .copied()
            .unwrap_or(PeerRevocationState::NotRevoked);
        let lease_state = self
            .revoked_leases
            .get(&lease_id.trim().to_ascii_lowercase())
            .copied()
            .unwrap_or(PeerRevocationState::NotRevoked);
        match (member_state, lease_state) {
            (PeerRevocationState::Revoked, _) | (_, PeerRevocationState::Revoked) => {
                PeerRevocationState::Revoked
            }
            (PeerRevocationState::Downgraded(r), _) | (_, PeerRevocationState::Downgraded(r)) => {
                PeerRevocationState::Downgraded(r)
            }
            _ => PeerRevocationState::NotRevoked,
        }
    }
}

/// Mutual authentication frame exchanged inside the encrypted `SwarmNoise` tunnel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SwarmPeerAuthFrame {
    pub protocol_version: u32,
    pub swarm_id: [u8; 32],
    pub member_id: String,
    pub node_pubkey: [u8; 32],
    pub lease_token: String,
    pub revocation_delta_seq: u64,
    pub binding_sig_b64: String,
}

impl SwarmPeerAuthFrame {
    fn signing_bytes(&self, role: u8, handshake_hash: &[u8; 32]) -> Result<Vec<u8>> {
        let lease_hash = *blake3::hash(self.lease_token.as_bytes()).as_bytes();
        serde_json::to_vec(&(
            "monarr.swarm.noise_auth.v1",
            role,
            handshake_hash,
            self.protocol_version,
            self.swarm_id,
            self.member_id.trim().to_ascii_lowercase(),
            self.node_pubkey,
            lease_hash,
            self.revocation_delta_seq,
        ))
        .map_err(|e| MonarrError::Internal(format!("serialize auth transcript: {e}")))
    }

    /// Build and sign a `SwarmPeerAuthFrame` bound to `handshake_hash` and handshake `role`.
    #[allow(clippy::too_many_arguments)]
    pub fn sign(
        protocol_version: u32,
        swarm_id: [u8; 32],
        member_id: impl Into<String>,
        node_key: &SwarmSigningKey,
        lease_token: impl Into<String>,
        revocation_delta_seq: u64,
        role: u8,
        handshake_hash: &[u8; 32],
    ) -> Result<Self> {
        let mut frame = Self {
            protocol_version,
            swarm_id,
            member_id: member_id.into().trim().to_ascii_lowercase(),
            node_pubkey: node_key.public_key_bytes(),
            lease_token: lease_token.into(),
            revocation_delta_seq,
            binding_sig_b64: String::new(),
        };
        let transcript = frame.signing_bytes(role, handshake_hash)?;
        frame.binding_sig_b64 = node_key.sign_b64(&transcript);
        Ok(frame)
    }

    /// Verify peer auth frame against `SwarmStandingLease`, trust registry, revocation deltas,
    /// node key binding, `handshake_hash`, and `ProtocolSunsetPolicy`.
    pub fn verify_peer(
        &self,
        expected_swarm_id: &[u8; 32],
        expected_role: u8,
        handshake_hash: &[u8; 32],
        trust: &dyn SwarmTrustVerifier,
        sunset: Option<&ProtocolSunsetPolicy>,
        now: DateTime<Utc>,
    ) -> std::result::Result<VerifiedSwarmPeer, DropReason> {
        if self.protocol_version == 0 {
            return Err(DropReason::ProtocolVersionInvalid);
        }
        if &self.swarm_id != expected_swarm_id {
            return Err(DropReason::InvalidLease);
        }
        if self.member_id.trim().is_empty() || self.member_id.len() > MAX_MYCELIUM_STR_LEN {
            return Err(DropReason::InvalidLease);
        }
        let mut standing = PeerStandingAccess::Full;
        if let Some(policy) = sunset {
            standing = standing.combine(policy.evaluate(self.protocol_version, now));
            if matches!(standing, PeerStandingAccess::Drop(_)) {
                if let PeerStandingAccess::Drop(r) = standing {
                    return Err(r);
                }
            }
        }

        let lease =
            SwarmStandingLease::decode(&self.lease_token).map_err(|_| DropReason::InvalidLease)?;
        let normalized_member = self.member_id.trim().to_ascii_lowercase();
        let lease_member = lease.member_cert_id.to_string().to_ascii_lowercase();
        if lease_member != normalized_member {
            return Err(DropReason::InvalidLease);
        }
        let swarm_id_hex = hex::encode(expected_swarm_id);
        let validity = lease
            .verify(&swarm_id_hex, trust.active_supernodes(), now)
            .map_err(|_| DropReason::InvalidLease)?;
        // A surviving quorum can still validate a grant from before a removal,
        // even in the same operational epoch. Check before granting seed-only access.
        if let Some(start) = trust.required_lease_start() {
            if lease.issued_at < start
                || !trust
                    .active_supernodes()
                    .iter()
                    .any(|sn| sn.cert_id == lease.cluster_anchor_cert_id)
            {
                return Err(DropReason::InvalidLease);
            }
        }
        if let Some(epoch) = trust.required_operational_epoch() {
            if epoch != (lease.operational_epoch_day, lease.operational_epoch_rev)
                || lease.issued_at > now
            {
                return Err(DropReason::InvalidLease);
            }
            // Clock skew tolerance cannot grant a managed download after expiry.
            if now >= lease.expires_at {
                standing = standing.combine(PeerStandingAccess::SeedOnly(
                    SeedOnlyReason::PartitionGrace72h,
                ));
            }
        }

        // Node key binding: registry lookup + canonical key check + role-bound session signature.
        validate_ed25519_pubkey(&self.node_pubkey).map_err(|_| DropReason::KeyBindingMismatch)?;
        let expected_pk = trust
            .expected_node_pubkey(&normalized_member)
            .ok_or(DropReason::KeyBindingMismatch)?;
        if expected_pk != self.node_pubkey {
            return Err(DropReason::KeyBindingMismatch);
        }
        let transcript = self
            .signing_bytes(expected_role, handshake_hash)
            .map_err(|_| DropReason::KeyBindingMismatch)?;
        verify_ed25519_b64(&self.node_pubkey, &transcript, &self.binding_sig_b64)
            .map_err(|_| DropReason::KeyBindingMismatch)?;

        // Revocation delta lookup (checked even if peer reports a stale sequence number).
        let lease_id = lease.lease_id.to_string();
        match trust.check_revocation(&normalized_member, &lease_id, self.revocation_delta_seq) {
            PeerRevocationState::Revoked => return Err(DropReason::Revoked),
            PeerRevocationState::Downgraded(reason) => {
                standing = standing.combine(PeerStandingAccess::SeedOnly(reason));
            }
            PeerRevocationState::NotRevoked => {}
        }

        let lease_standing = match lease.standing_state {
            StandingState::Active => PeerStandingAccess::Full,
            StandingState::SeedOnly => {
                PeerStandingAccess::SeedOnly(SeedOnlyReason::Quarantined3Strikes)
            }
            StandingState::RestrictedAccess => {
                PeerStandingAccess::SeedOnly(SeedOnlyReason::RestrictedCollateral)
            }
            StandingState::Frozen => PeerStandingAccess::SeedOnly(SeedOnlyReason::Frozen),
        };
        standing = standing.combine(lease_standing);

        if validity == LeaseValidity::SeedOnlyPartitionFallback {
            standing = standing.combine(PeerStandingAccess::SeedOnly(
                SeedOnlyReason::PartitionGrace72h,
            ));
        }

        let pre_sunset_warning = sunset
            .is_some_and(|p| self.protocol_version < p.min_protocol_version && now < p.sunset_at);

        Ok(VerifiedSwarmPeer {
            member_id: normalized_member,
            node_pubkey: self.node_pubkey,
            protocol_version: self.protocol_version,
            lease_id,
            lease_expires_at: lease.expires_at,
            operational_epoch_day: lease.operational_epoch_day,
            operational_epoch_rev: lease.operational_epoch_rev,
            cluster_anchor_cert_id: lease.cluster_anchor_cert_id.to_string(),
            sponsor_cert_id: lease.sponsor_cert_id.map(|u| u.to_string()),
            revocation_delta_seq: self.revocation_delta_seq,
            standing,
            pre_sunset_warning,
            upgrade_reason_code: standing
                .reason_code()
                .or(pre_sunset_warning.then_some(SWARM_UPGRADE_REQUIRED_CODE)),
            handshake_hash: *handshake_hash,
            used_prev_psk: false,
        })
    }
}

/// Verified remote peer metadata produced by a completed `SwarmNoise` mutual handshake.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedSwarmPeer {
    pub member_id: String,
    pub node_pubkey: [u8; 32],
    pub protocol_version: u32,
    pub lease_id: String,
    /// Authenticated lease bounds retained for long-lived managed connections.
    pub lease_expires_at: DateTime<Utc>,
    pub operational_epoch_day: u64,
    pub operational_epoch_rev: u32,
    pub cluster_anchor_cert_id: String,
    pub sponsor_cert_id: Option<String>,
    pub revocation_delta_seq: u64,
    pub standing: PeerStandingAccess,
    pub pre_sunset_warning: bool,
    pub upgrade_reason_code: Option<&'static str>,
    pub handshake_hash: [u8; 32],
    pub used_prev_psk: bool,
}

/// Local identity and policy configuration for initiating or accepting `SwarmNoise` connections.
#[derive(Clone)]
pub struct SwarmNoiseConfig {
    pub swarm_id: [u8; 32],
    pub protocol_version: u32,
    pub member_id: String,
    pub node_key: SwarmSigningKey,
    pub lease_token: String,
    pub revocation_delta_seq: u64,
    pub psk_schedule: SwarmEpochPskSchedule,
    pub sunset_policy: Option<ProtocolSunsetPolicy>,
    pub handshake_timeout: StdDuration,
}

impl fmt::Debug for SwarmNoiseConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SwarmNoiseConfig")
            .field("swarm_id", &hex::encode(self.swarm_id))
            .field("protocol_version", &self.protocol_version)
            .field("member_id", &self.member_id)
            .field("revocation_delta_seq", &self.revocation_delta_seq)
            .field("psk_schedule", &self.psk_schedule)
            .field("sunset_policy", &self.sunset_policy)
            .finish()
    }
}

/// Pure-`ring` Noise cipher state (`ChaCha20-Poly1305` with 96-bit LE counter nonce, zeroized on drop).
#[derive(Zeroize, ZeroizeOnDrop)]
struct CipherState {
    key: [u8; 32],
    nonce: u64,
}

impl CipherState {
    fn new(key: [u8; 32]) -> Self {
        Self { key, nonce: 0 }
    }

    fn next_nonce(&mut self) -> io::Result<Nonce> {
        if self.nonce == u64::MAX {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "SwarmNoise nonce counter exhausted",
            ));
        }
        let mut raw = [0u8; NONCE_LEN];
        raw[4..12].copy_from_slice(&self.nonce.to_le_bytes());
        self.nonce += 1;
        Ok(Nonce::assume_unique_for_key(raw))
    }

    fn encrypt_with_ad(&mut self, ad: &[u8], plaintext: &[u8]) -> io::Result<Vec<u8>> {
        let unbound = UnboundKey::new(&CHACHA20_POLY1305, &self.key)
            .map_err(|_| io::Error::other("ChaCha20-Poly1305 key init failed"))?;
        let nonce = self.next_nonce()?;
        let mut buf = Vec::with_capacity(plaintext.len() + AEAD_TAG_LEN);
        buf.extend_from_slice(plaintext);
        LessSafeKey::new(unbound)
            .seal_in_place_append_tag(nonce, Aad::from(ad), &mut buf)
            .map_err(|_| io::Error::other("ChaCha20-Poly1305 seal failed"))?;
        Ok(buf)
    }

    fn decrypt_with_ad(&mut self, ad: &[u8], ciphertext: &[u8]) -> io::Result<Vec<u8>> {
        if ciphertext.len() < AEAD_TAG_LEN {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "SwarmNoise frame shorter than AEAD tag",
            ));
        }
        let unbound = UnboundKey::new(&CHACHA20_POLY1305, &self.key)
            .map_err(|_| io::Error::other("ChaCha20-Poly1305 key init failed"))?;
        let nonce = self.next_nonce()?;
        let mut buf = ciphertext.to_vec();
        let plain = LessSafeKey::new(unbound)
            .open_in_place(nonce, Aad::from(ad), &mut buf)
            .map_err(|_| io::Error::new(ErrorKind::InvalidData, "SwarmNoise AEAD auth failed"))?;
        let plain_len = plain.len();
        buf.truncate(plain_len);
        Ok(buf)
    }
}

fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    let d = digest(&SHA256, data);
    d.as_ref().try_into().expect("SHA-256 is 32 bytes")
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let k = HmacKey::new(HMAC_SHA256, key);
    hmac_sign(&k, data)
        .as_ref()
        .try_into()
        .expect("HMAC-SHA256 is 32 bytes")
}

/// Noise Protocol Framework rev 34 §4.3 `HKDF(chaining_key, ikm, 2)`.
fn noise_hkdf2(ck: &[u8; 32], ikm: &[u8]) -> ([u8; 32], [u8; 32]) {
    let temp_key = Zeroizing::new(hmac_sha256(ck, ikm));
    let out1 = hmac_sha256(&*temp_key, &[0x01]);
    let mut in2 = [0u8; 33];
    in2[..32].copy_from_slice(&out1);
    in2[32] = 0x02;
    let out2 = hmac_sha256(&*temp_key, &in2);
    in2.zeroize();
    (out1, out2)
}

/// Noise Protocol Framework rev 34 §4.3 `HKDF(chaining_key, ikm, 3)`.
fn noise_hkdf3(ck: &[u8; 32], ikm: &[u8]) -> ([u8; 32], [u8; 32], [u8; 32]) {
    let temp_key = Zeroizing::new(hmac_sha256(ck, ikm));
    let out1 = hmac_sha256(&*temp_key, &[0x01]);
    let mut in2 = [0u8; 33];
    in2[..32].copy_from_slice(&out1);
    in2[32] = 0x02;
    let out2 = hmac_sha256(&*temp_key, &in2);
    let mut in3 = [0u8; 33];
    in3[..32].copy_from_slice(&out2);
    in3[32] = 0x03;
    let out3 = hmac_sha256(&*temp_key, &in3);
    in2.zeroize();
    in3.zeroize();
    (out1, out2, out3)
}

#[derive(Clone, Zeroize, ZeroizeOnDrop)]
struct SymmetricState {
    h: [u8; 32],
    ck: [u8; 32],
    k: Option<[u8; 32]>,
    n: u64,
}

impl SymmetricState {
    fn initialize(swarm_id: &[u8; 32]) -> Self {
        let name = NOISE_PROTOCOL_NAME.as_bytes();
        let h = if name.len() <= 32 {
            let mut padded = [0u8; 32];
            padded[..name.len()].copy_from_slice(name);
            padded
        } else {
            sha256_bytes(name)
        };
        let mut st = Self {
            h,
            ck: h,
            k: None,
            n: 0,
        };
        let mut prologue = Vec::with_capacity(NOISE_PROLOGUE_PREFIX.len() + 32);
        prologue.extend_from_slice(NOISE_PROLOGUE_PREFIX);
        prologue.extend_from_slice(swarm_id);
        st.mix_hash(&prologue);
        st
    }

    fn mix_hash(&mut self, data: &[u8]) {
        let mut buf = Vec::with_capacity(32 + data.len());
        buf.extend_from_slice(&self.h);
        buf.extend_from_slice(data);
        self.h = sha256_bytes(&buf);
    }

    fn mix_key(&mut self, ikm: &[u8]) {
        let (ck, temp_k) = noise_hkdf2(&self.ck, ikm);
        self.ck = ck;
        self.k = Some(temp_k);
        self.n = 0;
    }

    fn mix_key_and_hash(&mut self, ikm: &[u8]) {
        let (ck, temp_h, temp_k) = noise_hkdf3(&self.ck, ikm);
        self.ck = ck;
        self.mix_hash(&temp_h);
        self.k = Some(temp_k);
        self.n = 0;
    }

    fn encrypt_and_hash(&mut self, plaintext: &[u8]) -> io::Result<Vec<u8>> {
        let ct = if let Some(key) = self.k {
            let mut cs = CipherState { key, nonce: self.n };
            let out = cs.encrypt_with_ad(&self.h, plaintext)?;
            self.n = cs.nonce;
            out
        } else {
            plaintext.to_vec()
        };
        self.mix_hash(&ct);
        Ok(ct)
    }

    fn decrypt_and_hash(&mut self, ciphertext: &[u8]) -> io::Result<Vec<u8>> {
        let pt = if let Some(key) = self.k {
            let mut cs = CipherState { key, nonce: self.n };
            let out = cs.decrypt_with_ad(&self.h, ciphertext)?;
            self.n = cs.nonce;
            out
        } else {
            ciphertext.to_vec()
        };
        self.mix_hash(ciphertext);
        Ok(pt)
    }

    fn split(&self) -> (CipherState, CipherState, [u8; 32]) {
        let (k1, k2) = noise_hkdf2(&self.ck, &[]);
        (CipherState::new(k1), CipherState::new(k2), self.h)
    }
}

fn validate_non_zero_x25519(bytes: &[u8; 32]) -> bool {
    let mut masked = *bytes;
    masked[31] &= 0x7f;
    masked.iter().any(|&b| b != 0)
}

/// Owned encrypted read half of a split [`SwarmNoiseStream`].
pub struct SwarmNoiseReadHalf<R> {
    inner: R,
    cipher: CipherState,
    plaintext_buf: Vec<u8>,
    plaintext_pos: usize,
    len_buf: [u8; 4],
    len_pos: usize,
    ct_buf: Vec<u8>,
    ct_pos: usize,
    ct_target: usize,
    eof: bool,
}

impl<R: AsyncRead + Unpin> AsyncRead for SwarmNoiseReadHalf<R> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        loop {
            if this.plaintext_pos < this.plaintext_buf.len() {
                let avail = &this.plaintext_buf[this.plaintext_pos..];
                let to_copy = avail.len().min(buf.remaining());
                buf.put_slice(&avail[..to_copy]);
                this.plaintext_pos += to_copy;
                if this.plaintext_pos == this.plaintext_buf.len() {
                    this.plaintext_buf.clear();
                    this.plaintext_pos = 0;
                }
                return Poll::Ready(Ok(()));
            }
            if this.eof {
                return Poll::Ready(Ok(()));
            }
            if this.ct_target == 0 {
                let mut rb = ReadBuf::new(&mut this.len_buf[this.len_pos..]);
                let before = rb.filled().len();
                match Pin::new(&mut this.inner).poll_read(cx, &mut rb) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                    Poll::Ready(Ok(())) => {
                        let read = rb.filled().len() - before;
                        if read == 0 {
                            if this.len_pos == 0 {
                                this.eof = true;
                                return Poll::Ready(Ok(()));
                            }
                            return Poll::Ready(Err(io::Error::new(
                                ErrorKind::UnexpectedEof,
                                "truncated SwarmNoise frame length",
                            )));
                        }
                        this.len_pos += read;
                        if this.len_pos == 4 {
                            let frame_len = u32::from_be_bytes(this.len_buf) as usize;
                            this.len_pos = 0;
                            let max_ct = MAX_NOISE_FRAME_LEN + AEAD_TAG_LEN;
                            if frame_len < AEAD_TAG_LEN + 1 || frame_len > max_ct {
                                return Poll::Ready(Err(io::Error::new(
                                    ErrorKind::InvalidData,
                                    "SwarmNoise frame length out of bounds",
                                )));
                            }
                            this.ct_buf.resize(frame_len, 0);
                            this.ct_pos = 0;
                            this.ct_target = frame_len;
                        }
                    }
                }
            } else {
                let mut rb = ReadBuf::new(&mut this.ct_buf[this.ct_pos..this.ct_target]);
                let before = rb.filled().len();
                match Pin::new(&mut this.inner).poll_read(cx, &mut rb) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                    Poll::Ready(Ok(())) => {
                        let read = rb.filled().len() - before;
                        if read == 0 {
                            return Poll::Ready(Err(io::Error::new(
                                ErrorKind::UnexpectedEof,
                                "truncated SwarmNoise ciphertext frame",
                            )));
                        }
                        this.ct_pos += read;
                        if this.ct_pos == this.ct_target {
                            let pt = this.cipher.decrypt_with_ad(&[], &this.ct_buf)?;
                            this.ct_buf.clear();
                            if this.ct_buf.capacity() > 64 * 1024 {
                                this.ct_buf.shrink_to(0);
                            }
                            this.ct_pos = 0;
                            this.ct_target = 0;
                            this.plaintext_buf = pt;
                            this.plaintext_pos = 0;
                        }
                    }
                }
            }
        }
    }
}

/// Owned encrypted write half of a split [`SwarmNoiseStream`].
pub struct SwarmNoiseWriteHalf<W> {
    inner: W,
    cipher: CipherState,
    pending_frame: Vec<u8>,
    pending_pos: usize,
}

impl<W: AsyncWrite + Unpin> SwarmNoiseWriteHalf<W> {
    fn poll_drain_pending(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        while self.pending_pos < self.pending_frame.len() {
            match Pin::new(&mut self.inner).poll_write(cx, &self.pending_frame[self.pending_pos..])
            {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                Poll::Ready(Ok(0)) => {
                    return Poll::Ready(Err(io::Error::new(
                        ErrorKind::WriteZero,
                        "SwarmNoise underlying write returned 0",
                    )));
                }
                Poll::Ready(Ok(n)) => {
                    self.pending_pos += n;
                }
            }
        }
        self.pending_frame.clear();
        self.pending_pos = 0;
        if self.pending_frame.capacity() > 64 * 1024 {
            self.pending_frame.shrink_to(0);
        }
        Poll::Ready(Ok(()))
    }
}

impl<W: AsyncWrite + Unpin> AsyncWrite for SwarmNoiseWriteHalf<W> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        if this.pending_pos < this.pending_frame.len() {
            match this.poll_drain_pending(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                Poll::Ready(Ok(())) => {}
            }
        }
        let chunk_len = buf.len().min(MAX_NOISE_FRAME_LEN);
        let ct = this.cipher.encrypt_with_ad(&[], &buf[..chunk_len])?;
        let frame_len = u32::try_from(ct.len())
            .map_err(|_| io::Error::new(ErrorKind::InvalidInput, "frame overflow"))?;
        this.pending_frame.clear();
        this.pending_frame.reserve(4 + ct.len());
        this.pending_frame
            .extend_from_slice(&frame_len.to_be_bytes());
        this.pending_frame.extend_from_slice(&ct);
        this.pending_pos = 0;
        // Surface underlying write errors immediately instead of deferring to the next write/flush.
        match this.poll_drain_pending(cx) {
            Poll::Ready(Err(e)) => Poll::Ready(Err(e)),
            Poll::Ready(Ok(())) | Poll::Pending => Poll::Ready(Ok(chunk_len)),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        match this.poll_drain_pending(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Err(e)) => Poll::Ready(Err(e)),
            Poll::Ready(Ok(())) => Pin::new(&mut this.inner).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        match this.poll_drain_pending(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Err(e)) => Poll::Ready(Err(e)),
            Poll::Ready(Ok(())) => Pin::new(&mut this.inner).poll_shutdown(cx),
        }
    }
}

/// Authenticated encrypted length-prefixed `SwarmNoise` stream implementing `AsyncRead + AsyncWrite`.
pub struct SwarmNoiseStream<S> {
    inner: S,
    is_utp_transport: bool,
    peer_info: VerifiedSwarmPeer,
    send_cipher: CipherState,
    recv_cipher: CipherState,
    plaintext_buf: Vec<u8>,
    plaintext_pos: usize,
    len_buf: [u8; 4],
    len_pos: usize,
    ct_buf: Vec<u8>,
    ct_pos: usize,
    ct_target: usize,
    eof: bool,
    pending_frame: Vec<u8>,
    pending_pos: usize,
}

impl<S> SwarmNoiseStream<S> {
    fn from_parts(
        inner: S,
        is_utp_transport: bool,
        peer_info: VerifiedSwarmPeer,
        send_cipher: CipherState,
        recv_cipher: CipherState,
    ) -> Self {
        Self {
            inner,
            is_utp_transport,
            peer_info,
            send_cipher,
            recv_cipher,
            plaintext_buf: Vec::new(),
            plaintext_pos: 0,
            len_buf: [0u8; 4],
            len_pos: 0,
            ct_buf: Vec::new(),
            ct_pos: 0,
            ct_target: 0,
            eof: false,
            pending_frame: Vec::new(),
            pending_pos: 0,
        }
    }

    pub fn is_utp(&self) -> bool {
        self.is_utp_transport
    }

    pub fn peer_info(&self) -> &VerifiedSwarmPeer {
        &self.peer_info
    }

    pub fn standing(&self) -> PeerStandingAccess {
        self.peer_info.standing
    }

    pub fn into_split(
        self,
    ) -> (
        SwarmNoiseReadHalf<S::ReadHalf>,
        SwarmNoiseWriteHalf<S::WriteHalf>,
    )
    where
        S: SplitStream,
    {
        let (r, w) = self.inner.split_stream();
        (
            SwarmNoiseReadHalf {
                inner: r,
                cipher: self.recv_cipher,
                plaintext_buf: self.plaintext_buf,
                plaintext_pos: self.plaintext_pos,
                len_buf: self.len_buf,
                len_pos: self.len_pos,
                ct_buf: self.ct_buf,
                ct_pos: self.ct_pos,
                ct_target: self.ct_target,
                eof: self.eof,
            },
            SwarmNoiseWriteHalf {
                inner: w,
                cipher: self.send_cipher,
                pending_frame: self.pending_frame,
                pending_pos: self.pending_pos,
            },
        )
    }

    fn poll_drain_pending(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>>
    where
        S: AsyncWrite + Unpin,
    {
        while self.pending_pos < self.pending_frame.len() {
            match Pin::new(&mut self.inner).poll_write(cx, &self.pending_frame[self.pending_pos..])
            {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                Poll::Ready(Ok(0)) => {
                    return Poll::Ready(Err(io::Error::new(
                        ErrorKind::WriteZero,
                        "SwarmNoise underlying write returned 0",
                    )));
                }
                Poll::Ready(Ok(n)) => {
                    self.pending_pos += n;
                }
            }
        }
        self.pending_frame.clear();
        self.pending_pos = 0;
        if self.pending_frame.capacity() > 64 * 1024 {
            self.pending_frame.shrink_to(0);
        }
        Poll::Ready(Ok(()))
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for SwarmNoiseStream<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        loop {
            if this.plaintext_pos < this.plaintext_buf.len() {
                let avail = &this.plaintext_buf[this.plaintext_pos..];
                let to_copy = avail.len().min(buf.remaining());
                buf.put_slice(&avail[..to_copy]);
                this.plaintext_pos += to_copy;
                if this.plaintext_pos == this.plaintext_buf.len() {
                    this.plaintext_buf.clear();
                    this.plaintext_pos = 0;
                }
                return Poll::Ready(Ok(()));
            }
            if this.eof {
                return Poll::Ready(Ok(()));
            }
            if this.ct_target == 0 {
                let mut rb = ReadBuf::new(&mut this.len_buf[this.len_pos..]);
                let before = rb.filled().len();
                match Pin::new(&mut this.inner).poll_read(cx, &mut rb) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                    Poll::Ready(Ok(())) => {
                        let read = rb.filled().len() - before;
                        if read == 0 {
                            if this.len_pos == 0 {
                                this.eof = true;
                                return Poll::Ready(Ok(()));
                            }
                            return Poll::Ready(Err(io::Error::new(
                                ErrorKind::UnexpectedEof,
                                "truncated SwarmNoise frame length",
                            )));
                        }
                        this.len_pos += read;
                        if this.len_pos == 4 {
                            let frame_len = u32::from_be_bytes(this.len_buf) as usize;
                            this.len_pos = 0;
                            let max_ct = MAX_NOISE_FRAME_LEN + AEAD_TAG_LEN;
                            if frame_len < AEAD_TAG_LEN + 1 || frame_len > max_ct {
                                return Poll::Ready(Err(io::Error::new(
                                    ErrorKind::InvalidData,
                                    "SwarmNoise frame length out of bounds",
                                )));
                            }
                            this.ct_buf.resize(frame_len, 0);
                            this.ct_pos = 0;
                            this.ct_target = frame_len;
                        }
                    }
                }
            } else {
                let mut rb = ReadBuf::new(&mut this.ct_buf[this.ct_pos..this.ct_target]);
                let before = rb.filled().len();
                match Pin::new(&mut this.inner).poll_read(cx, &mut rb) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                    Poll::Ready(Ok(())) => {
                        let read = rb.filled().len() - before;
                        if read == 0 {
                            return Poll::Ready(Err(io::Error::new(
                                ErrorKind::UnexpectedEof,
                                "truncated SwarmNoise ciphertext frame",
                            )));
                        }
                        this.ct_pos += read;
                        if this.ct_pos == this.ct_target {
                            let pt = this.recv_cipher.decrypt_with_ad(&[], &this.ct_buf)?;
                            this.ct_buf.clear();
                            if this.ct_buf.capacity() > 64 * 1024 {
                                this.ct_buf.shrink_to(0);
                            }
                            this.ct_pos = 0;
                            this.ct_target = 0;
                            this.plaintext_buf = pt;
                            this.plaintext_pos = 0;
                        }
                    }
                }
            }
        }
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for SwarmNoiseStream<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        if this.pending_pos < this.pending_frame.len() {
            match this.poll_drain_pending(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                Poll::Ready(Ok(())) => {}
            }
        }
        let chunk_len = buf.len().min(MAX_NOISE_FRAME_LEN);
        let ct = this.send_cipher.encrypt_with_ad(&[], &buf[..chunk_len])?;
        let frame_len = u32::try_from(ct.len())
            .map_err(|_| io::Error::new(ErrorKind::InvalidInput, "frame overflow"))?;
        this.pending_frame.clear();
        this.pending_frame.reserve(4 + ct.len());
        this.pending_frame
            .extend_from_slice(&frame_len.to_be_bytes());
        this.pending_frame.extend_from_slice(&ct);
        this.pending_pos = 0;
        match this.poll_drain_pending(cx) {
            Poll::Ready(Err(e)) => Poll::Ready(Err(e)),
            Poll::Ready(Ok(())) | Poll::Pending => Poll::Ready(Ok(chunk_len)),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        match this.poll_drain_pending(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Err(e)) => Poll::Ready(Err(e)),
            Poll::Ready(Ok(())) => Pin::new(&mut this.inner).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        match this.poll_drain_pending(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Err(e)) => Poll::Ready(Err(e)),
            Poll::Ready(Ok(())) => Pin::new(&mut this.inner).poll_shutdown(cx),
        }
    }
}

async fn write_encrypted_auth_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    cipher: &mut CipherState,
    frame: &SwarmPeerAuthFrame,
) -> Result<()> {
    let raw = serde_json::to_vec(frame)
        .map_err(|e| MonarrError::Internal(format!("serialize SwarmPeerAuthFrame: {e}")))?;
    if raw.len() > MAX_AUTH_FRAME_BYTES {
        return Err(MonarrError::Policy(
            "SwarmPeerAuthFrame exceeds MAX_AUTH_FRAME_BYTES".into(),
        ));
    }
    let mut plain = Vec::with_capacity(4 + raw.len());
    plain.extend_from_slice(&(raw.len() as u32).to_be_bytes());
    plain.extend_from_slice(&raw);
    let ct = cipher.encrypt_with_ad(&[], &plain)?;
    let frame_len = u32::try_from(ct.len())
        .map_err(|_| MonarrError::Parse("SwarmNoise auth frame overflow".into()))?;
    writer.write_all(&frame_len.to_be_bytes()).await?;
    writer.write_all(&ct).await?;
    writer.flush().await?;
    Ok(())
}

async fn read_encrypted_auth_frame<R: AsyncRead + Unpin>(
    reader: &mut R,
    cipher: &mut CipherState,
) -> Result<SwarmPeerAuthFrame> {
    let mut len_buf = [0u8; 4];
    reader.read_exact(&mut len_buf).await?;
    let ct_len = u32::from_be_bytes(len_buf) as usize;
    let max_ct = 4 + MAX_AUTH_FRAME_BYTES + AEAD_TAG_LEN;
    if ct_len < 4 + AEAD_TAG_LEN || ct_len > max_ct {
        return Err(MonarrError::Policy(
            "SwarmNoise auth frame length out of bounds".into(),
        ));
    }
    let mut ct = vec![0u8; ct_len];
    reader.read_exact(&mut ct).await?;
    let plain = cipher.decrypt_with_ad(&[], &ct)?;
    if plain.len() < 4 {
        return Err(MonarrError::Policy(
            "SwarmNoise auth frame truncated".into(),
        ));
    }
    let inner_len = u32::from_be_bytes(plain[..4].try_into().unwrap_or([0; 4])) as usize;
    if inner_len == 0 || inner_len > MAX_AUTH_FRAME_BYTES || 4 + inner_len != plain.len() {
        return Err(MonarrError::Policy(
            "SwarmNoise auth inner payload length invalid".into(),
        ));
    }
    serde_json::from_slice(&plain[4..])
        .map_err(|e| MonarrError::Policy(format!("invalid SwarmPeerAuthFrame: {e}")))
}

/// Complete an outbound `SwarmNoise` handshake + mutual `SwarmStandingLease` verification.
pub async fn connect_swarm_noise<S: AsyncRead + AsyncWrite + Unpin>(
    mut stream: S,
    is_utp_transport: bool,
    cfg: &SwarmNoiseConfig,
    trust: &dyn SwarmTrustVerifier,
    now: DateTime<Utc>,
) -> Result<SwarmNoiseStream<S>> {
    let res = tokio::time::timeout(cfg.handshake_timeout, async {
        let rng = SystemRandom::new();
        let mut sym = SymmetricState::initialize(&cfg.swarm_id);

        // -> psk, e
        sym.mix_key_and_hash(cfg.psk_schedule.current_psk());
        let e_priv = EphemeralPrivateKey::generate(&X25519, &rng)
            .map_err(|_| MonarrError::Internal("X25519 keygen failed".into()))?;
        let e_pub = e_priv
            .compute_public_key()
            .map_err(|_| MonarrError::Internal("X25519 pubkey failed".into()))?;
        let mut e_pub_bytes = [0u8; 32];
        e_pub_bytes.copy_from_slice(e_pub.as_ref());
        sym.mix_hash(&e_pub_bytes);
        sym.mix_key(&e_pub_bytes);
        let tag1 = sym.encrypt_and_hash(&[])?;
        let mut msg1 = Vec::with_capacity(2 + HANDSHAKE_MSG_LEN);
        msg1.extend_from_slice(&(HANDSHAKE_MSG_LEN as u16).to_be_bytes());
        msg1.extend_from_slice(&e_pub_bytes);
        msg1.extend_from_slice(&tag1);
        stream.write_all(&msg1).await?;
        stream.flush().await?;

        // <- e, ee
        let mut len2 = [0u8; 2];
        stream.read_exact(&mut len2).await?;
        if u16::from_be_bytes(len2) as usize != HANDSHAKE_MSG_LEN {
            return Err(MonarrError::Policy(
                DropReason::Unauthenticated.code().into(),
            ));
        }
        let mut msg2 = [0u8; HANDSHAKE_MSG_LEN];
        stream.read_exact(&mut msg2).await?;
        let re_pub_bytes: [u8; 32] = msg2[..32].try_into().unwrap_or([0; 32]);
        if !validate_non_zero_x25519(&re_pub_bytes) {
            return Err(MonarrError::Policy(
                DropReason::Unauthenticated.code().into(),
            ));
        }
        sym.mix_hash(&re_pub_bytes);
        sym.mix_key(&re_pub_bytes);
        let shared = agree_ephemeral(
            e_priv,
            &UnparsedPublicKey::new(&X25519, &re_pub_bytes),
            |ss| {
                let mut out = Zeroizing::new([0u8; 32]);
                if ss.len() == 32 {
                    out.copy_from_slice(ss);
                }
                out
            },
        )
        .map_err(|_| MonarrError::Policy(DropReason::Unauthenticated.code().into()))?;
        sym.mix_key(&*shared);
        let payload2 = sym
            .decrypt_and_hash(&msg2[32..])
            .map_err(|_| MonarrError::Policy(DropReason::Unauthenticated.code().into()))?;
        if !payload2.is_empty() {
            return Err(MonarrError::Policy(
                DropReason::Unauthenticated.code().into(),
            ));
        }

        let (mut send_cipher, mut recv_cipher, handshake_hash) = sym.split();

        // Initiator authenticates first inside the AEAD tunnel.
        let my_auth = SwarmPeerAuthFrame::sign(
            cfg.protocol_version,
            cfg.swarm_id,
            cfg.member_id.clone(),
            &cfg.node_key,
            cfg.lease_token.clone(),
            cfg.revocation_delta_seq,
            AUTH_ROLE_INITIATOR,
            &handshake_hash,
        )?;
        write_encrypted_auth_frame(&mut stream, &mut send_cipher, &my_auth).await?;

        let peer_auth = read_encrypted_auth_frame(&mut stream, &mut recv_cipher).await?;
        let peer_info = peer_auth
            .verify_peer(
                &cfg.swarm_id,
                AUTH_ROLE_RESPONDER,
                &handshake_hash,
                trust,
                cfg.sunset_policy.as_ref(),
                now,
            )
            .map_err(|reason| MonarrError::Policy(reason.code().into()))?;

        Ok(SwarmNoiseStream::from_parts(
            stream,
            is_utp_transport,
            peer_info,
            send_cipher,
            recv_cipher,
        ))
    })
    .await;

    match res {
        Ok(inner) => inner,
        Err(_) => Err(MonarrError::Policy(
            "SwarmNoise outbound handshake timed out".into(),
        )),
    }
}

/// Accept an inbound `SwarmNoise` connection with silent drop (`0` bytes written) on any invalid
/// probe, wrong `swarm_id`, expired/mismatched PSK, or unauthorized peer.
pub async fn accept_swarm_noise<S: AsyncRead + AsyncWrite + Unpin>(
    mut stream: S,
    is_utp_transport: bool,
    cfg: &SwarmNoiseConfig,
    trust: &dyn SwarmTrustVerifier,
    now: DateTime<Utc>,
) -> Result<SwarmNoiseStream<S>> {
    let res = tokio::time::timeout(cfg.handshake_timeout, async {
        // Read Message 1 header strictly; any mismatch (including stock qBittorrent handshake)
        // returns immediately with 0 bytes written.
        let mut len1 = [0u8; 2];
        stream
            .read_exact(&mut len1)
            .await
            .map_err(|_| MonarrError::Policy(DropReason::Unauthenticated.code().into()))?;
        if u16::from_be_bytes(len1) as usize != HANDSHAKE_MSG_LEN {
            return Err(MonarrError::Policy(
                DropReason::Unauthenticated.code().into(),
            ));
        }
        let mut msg1 = [0u8; HANDSHAKE_MSG_LEN];
        stream
            .read_exact(&mut msg1)
            .await
            .map_err(|_| MonarrError::Policy(DropReason::Unauthenticated.code().into()))?;
        let ie_pub_bytes: [u8; 32] = msg1[..32].try_into().unwrap_or([0; 32]);
        if !validate_non_zero_x25519(&ie_pub_bytes) {
            return Err(MonarrError::Policy(
                DropReason::Unauthenticated.code().into(),
            ));
        }

        // Try current PSK first; inside ±1h UTC midnight overlap also accept previous day's PSK.
        let try_msg1 = |psk: &[u8; 32]| -> Option<SymmetricState> {
            let mut st = SymmetricState::initialize(&cfg.swarm_id);
            st.mix_key_and_hash(psk);
            st.mix_hash(&ie_pub_bytes);
            st.mix_key(&ie_pub_bytes);
            let pt = st.decrypt_and_hash(&msg1[32..]).ok()?;
            pt.is_empty().then_some(st)
        };

        let (mut sym, used_prev_psk) = if let Some(st) = try_msg1(cfg.psk_schedule.current_psk()) {
            (st, false)
        } else if let Some(prev) = cfg.psk_schedule.acceptable_prev_psk(now) {
            match try_msg1(prev) {
                Some(st) => (st, true),
                None => {
                    return Err(MonarrError::Policy(
                        DropReason::Unauthenticated.code().into(),
                    ))
                }
            }
        } else {
            return Err(MonarrError::Policy(
                DropReason::Unauthenticated.code().into(),
            ));
        };

        // <- e, ee
        let rng = SystemRandom::new();
        let re_priv = EphemeralPrivateKey::generate(&X25519, &rng)
            .map_err(|_| MonarrError::Internal("X25519 keygen failed".into()))?;
        let re_pub = re_priv
            .compute_public_key()
            .map_err(|_| MonarrError::Internal("X25519 pubkey failed".into()))?;
        let mut re_pub_bytes = [0u8; 32];
        re_pub_bytes.copy_from_slice(re_pub.as_ref());
        sym.mix_hash(&re_pub_bytes);
        sym.mix_key(&re_pub_bytes);
        let shared = agree_ephemeral(
            re_priv,
            &UnparsedPublicKey::new(&X25519, &ie_pub_bytes),
            |ss| {
                let mut out = Zeroizing::new([0u8; 32]);
                if ss.len() == 32 {
                    out.copy_from_slice(ss);
                }
                out
            },
        )
        .map_err(|_| MonarrError::Policy(DropReason::Unauthenticated.code().into()))?;
        sym.mix_key(&*shared);
        let tag2 = sym.encrypt_and_hash(&[])?;
        let mut msg2 = Vec::with_capacity(2 + HANDSHAKE_MSG_LEN);
        msg2.extend_from_slice(&(HANDSHAKE_MSG_LEN as u16).to_be_bytes());
        msg2.extend_from_slice(&re_pub_bytes);
        msg2.extend_from_slice(&tag2);
        stream.write_all(&msg2).await?;
        stream.flush().await?;

        let (mut recv_cipher, mut send_cipher, handshake_hash) = sym.split();

        // Verify initiator auth before sending responder's identity or lease.
        let peer_auth = read_encrypted_auth_frame(&mut stream, &mut recv_cipher).await?;
        let mut peer_info = peer_auth
            .verify_peer(
                &cfg.swarm_id,
                AUTH_ROLE_INITIATOR,
                &handshake_hash,
                trust,
                cfg.sunset_policy.as_ref(),
                now,
            )
            .map_err(|reason| MonarrError::Policy(reason.code().into()))?;
        peer_info.used_prev_psk = used_prev_psk;

        let my_auth = SwarmPeerAuthFrame::sign(
            cfg.protocol_version,
            cfg.swarm_id,
            cfg.member_id.clone(),
            &cfg.node_key,
            cfg.lease_token.clone(),
            cfg.revocation_delta_seq,
            AUTH_ROLE_RESPONDER,
            &handshake_hash,
        )?;
        write_encrypted_auth_frame(&mut stream, &mut send_cipher, &my_auth).await?;

        Ok(SwarmNoiseStream::from_parts(
            stream,
            is_utp_transport,
            peer_info,
            send_cipher,
            recv_cipher,
        ))
    })
    .await;

    match res {
        Ok(inner) => inner,
        Err(_) => Err(MonarrError::Policy(
            DropReason::Unauthenticated.code().into(),
        )),
    }
}

mod serde_b64 {
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64URL, Engine as _};
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(data: &[u8], ser: S) -> std::result::Result<S::Ok, S::Error> {
        ser.serialize_str(&B64URL.encode(data))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(de: D) -> std::result::Result<Vec<u8>, D::Error> {
        let s = String::deserialize(de)?;
        B64URL
            .decode(s.as_bytes())
            .map_err(serde::de::Error::custom)
    }
}

/// One BEP-52 block proof entry carried inside `0x83 PosBurstProof`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PosBlockProof {
    pub block_index: u32,
    #[serde(with = "serde_b64")]
    pub data: Vec<u8>,
    pub merkle_proof: Vec<[u8; 32]>,
}

/// Signed `0x85 UtpPunchSignal` payload exchanged strictly inside `SwarmNoise`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UtpPunchSignal {
    pub swarm_id: [u8; 32],
    pub token: String,
    pub peer_addr: SocketAddr,
    pub issue_unix_secs: i64,
    pub signer_pubkey: [u8; 32],
    pub signature_b64: String,
}

impl UtpPunchSignal {
    /// Canonical signing transcript excluding `signature_b64`.
    pub fn signing_bytes(&self) -> Result<Vec<u8>> {
        serde_json::to_vec(&(
            "monarr.swarm.utp_punch.v1",
            self.swarm_id,
            &self.token,
            self.peer_addr.to_string(),
            self.issue_unix_secs,
            self.signer_pubkey,
        ))
        .map_err(|e| MonarrError::Internal(format!("serialize UtpPunchSignal transcript: {e}")))
    }

    /// Build and sign a `UtpPunchSignal`.
    pub fn sign(
        swarm_id: [u8; 32],
        token: impl Into<String>,
        peer_addr: SocketAddr,
        issue_unix_secs: i64,
        signing_key: &SwarmSigningKey,
    ) -> Result<Self> {
        let mut sig = Self {
            swarm_id,
            token: token.into(),
            peer_addr,
            issue_unix_secs,
            signer_pubkey: signing_key.public_key_bytes(),
            signature_b64: String::new(),
        };
        let msg = sig.signing_bytes()?;
        sig.signature_b64 = signing_key.sign_b64(&msg);
        Ok(sig)
    }

    /// Verify Ed25519 signature against `expected_signer_pubkey`.
    pub fn verify_signature(&self, expected_signer_pubkey: &[u8; 32]) -> Result<()> {
        validate_ed25519_pubkey(&self.signer_pubkey)
            .map_err(|e| MonarrError::Policy(format!("invalid UtpPunchSignal pubkey: {e}")))?;
        if &self.signer_pubkey != expected_signer_pubkey {
            return Err(MonarrError::Policy(
                "UtpPunchSignal signer_pubkey mismatch".into(),
            ));
        }
        let msg = self.signing_bytes()?;
        verify_ed25519_b64(&self.signer_pubkey, &msg, &self.signature_b64)
            .map_err(|e| MonarrError::Policy(format!("invalid UtpPunchSignal signature: {e}")))
    }
}

/// Extended Mycelium wire messages (`0x80..=0x85`), allowed ONLY inside `SwarmNoise`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MyceliumMessage {
    PosWake {
        challenge_id: [u8; 32],
        info_hash: [u8; 32],
        file_index: u32,
    },
    PosReady {
        challenge_id: [u8; 32],
    },
    PosBurstChallenge {
        challenge_id: [u8; 32],
        block_indices: Vec<u32>,
        nonce: [u8; 32],
    },
    PosBurstProof {
        challenge_id: [u8; 32],
        blocks: Vec<PosBlockProof>,
    },
    SwapReceipt {
        info_hash: [u8; 32],
        epoch_day: u64,
        uploader_id: String,
        downloader_id: String,
        cumulative_bytes: u64,
        piece_acc_hex: String,
        session_nonce: [u8; 32],
        downloader_sig_b64: String,
    },
    UtpPunchSignal(UtpPunchSignal),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PosWakeWire {
    challenge_id: [u8; 32],
    info_hash: [u8; 32],
    file_index: u32,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PosReadyWire {
    challenge_id: [u8; 32],
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PosBurstChallengeWire {
    challenge_id: [u8; 32],
    block_indices: Vec<u32>,
    nonce: [u8; 32],
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PosBurstProofWire {
    challenge_id: [u8; 32],
    blocks: Vec<PosBlockProof>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SwapReceiptWire {
    info_hash: [u8; 32],
    epoch_day: u64,
    uploader_id: String,
    downloader_id: String,
    cumulative_bytes: u64,
    piece_acc_hex: String,
    session_nonce: [u8; 32],
    downloader_sig_b64: String,
}

fn validate_wire_ident(val: &str, label: &str) -> Result<()> {
    if val.is_empty()
        || val.len() > MAX_MYCELIUM_STR_LEN
        || val.bytes().any(|b| b.is_ascii_control())
    {
        return Err(MonarrError::Parse(format!("invalid {label}")));
    }
    Ok(())
}

impl MyceliumMessage {
    /// Wire opcode byte (`0x80..=0x85`).
    pub const fn opcode(&self) -> u8 {
        match self {
            Self::PosWake { .. } => OPCODE_POS_WAKE,
            Self::PosReady { .. } => OPCODE_POS_READY,
            Self::PosBurstChallenge { .. } => OPCODE_POS_BURST_CHALLENGE,
            Self::PosBurstProof { .. } => OPCODE_POS_BURST_PROOF,
            Self::SwapReceipt { .. } => OPCODE_SWAP_RECEIPT,
            Self::UtpPunchSignal(_) => OPCODE_UTP_PUNCH_SIGNAL,
        }
    }

    /// Encode `(opcode, payload)` rejecting non-`SwarmNoise` transports and oversized frames.
    pub fn encode(&self, is_swarm_noise: bool) -> Result<(u8, Vec<u8>)> {
        let opcode = self.opcode();
        if !is_swarm_noise {
            return Err(MonarrError::Policy(format!(
                "Mycelium opcode 0x{opcode:02x} forbidden on non-SwarmNoise transport"
            )));
        }
        let payload = match self {
            Self::PosWake {
                challenge_id,
                info_hash,
                file_index,
            } => serde_json::to_vec(&PosWakeWire {
                challenge_id: *challenge_id,
                info_hash: *info_hash,
                file_index: *file_index,
            }),
            Self::PosReady { challenge_id } => serde_json::to_vec(&PosReadyWire {
                challenge_id: *challenge_id,
            }),
            Self::PosBurstChallenge {
                challenge_id,
                block_indices,
                nonce,
            } => {
                if block_indices.is_empty() || block_indices.len() > MAX_POS_BURST_BLOCKS {
                    return Err(MonarrError::Parse(
                        "PosBurstChallenge block_indices out of bounds".into(),
                    ));
                }
                serde_json::to_vec(&PosBurstChallengeWire {
                    challenge_id: *challenge_id,
                    block_indices: block_indices.clone(),
                    nonce: *nonce,
                })
            }
            Self::PosBurstProof {
                challenge_id,
                blocks,
            } => {
                if blocks.is_empty() || blocks.len() > MAX_POS_BURST_BLOCKS {
                    return Err(MonarrError::Parse(
                        "PosBurstProof blocks out of bounds".into(),
                    ));
                }
                for b in blocks {
                    if b.data.len() > BLOCK_SIZE as usize
                        || b.merkle_proof.len() > MAX_POS_MERKLE_PROOF_LEN
                    {
                        return Err(MonarrError::Parse(
                            "PosBurstProof block or Merkle proof exceeds cap".into(),
                        ));
                    }
                }
                serde_json::to_vec(&PosBurstProofWire {
                    challenge_id: *challenge_id,
                    blocks: blocks.clone(),
                })
            }
            Self::SwapReceipt {
                info_hash,
                epoch_day,
                uploader_id,
                downloader_id,
                cumulative_bytes,
                piece_acc_hex,
                session_nonce,
                downloader_sig_b64,
            } => {
                validate_wire_ident(uploader_id, "uploader_id")?;
                validate_wire_ident(downloader_id, "downloader_id")?;
                validate_wire_ident(piece_acc_hex, "piece_acc_hex")?;
                validate_wire_ident(downloader_sig_b64, "downloader_sig_b64")?;
                serde_json::to_vec(&SwapReceiptWire {
                    info_hash: *info_hash,
                    epoch_day: *epoch_day,
                    uploader_id: uploader_id.clone(),
                    downloader_id: downloader_id.clone(),
                    cumulative_bytes: *cumulative_bytes,
                    piece_acc_hex: piece_acc_hex.clone(),
                    session_nonce: *session_nonce,
                    downloader_sig_b64: downloader_sig_b64.clone(),
                })
            }
            Self::UtpPunchSignal(sig) => {
                validate_wire_ident(&sig.token, "punch token")?;
                validate_wire_ident(&sig.signature_b64, "punch signature_b64")?;
                serde_json::to_vec(sig)
            }
        }
        .map_err(|e| MonarrError::Parse(format!("encode Mycelium 0x{opcode:02x}: {e}")))?;

        if 1 + payload.len() > MAX_MYCELIUM_FRAME_BYTES {
            return Err(MonarrError::Parse(format!(
                "Mycelium frame 0x{opcode:02x} ({} bytes) exceeds MAX_MYCELIUM_FRAME_BYTES",
                1 + payload.len()
            )));
        }
        Ok((opcode, payload))
    }

    /// Decode `(opcode, payload)` rejecting non-`SwarmNoise` transports, unknown opcodes,
    /// unknown fields, and oversized payloads.
    pub fn decode(opcode: u8, payload: &[u8], is_swarm_noise: bool) -> Result<Self> {
        if !is_swarm_noise {
            return Err(MonarrError::Policy(format!(
                "Mycelium opcode 0x{opcode:02x} rejected on non-SwarmNoise transport"
            )));
        }
        if 1 + payload.len() > MAX_MYCELIUM_FRAME_BYTES {
            return Err(MonarrError::Parse(format!(
                "Mycelium frame 0x{opcode:02x} exceeds MAX_MYCELIUM_FRAME_BYTES"
            )));
        }
        match opcode {
            OPCODE_POS_WAKE => {
                let w: PosWakeWire = serde_json::from_slice(payload)
                    .map_err(|e| MonarrError::Parse(format!("decode PosWake: {e}")))?;
                Ok(Self::PosWake {
                    challenge_id: w.challenge_id,
                    info_hash: w.info_hash,
                    file_index: w.file_index,
                })
            }
            OPCODE_POS_READY => {
                let w: PosReadyWire = serde_json::from_slice(payload)
                    .map_err(|e| MonarrError::Parse(format!("decode PosReady: {e}")))?;
                Ok(Self::PosReady {
                    challenge_id: w.challenge_id,
                })
            }
            OPCODE_POS_BURST_CHALLENGE => {
                let w: PosBurstChallengeWire = serde_json::from_slice(payload)
                    .map_err(|e| MonarrError::Parse(format!("decode PosBurstChallenge: {e}")))?;
                if w.block_indices.is_empty() || w.block_indices.len() > MAX_POS_BURST_BLOCKS {
                    return Err(MonarrError::Parse(
                        "PosBurstChallenge block_indices out of bounds".into(),
                    ));
                }
                Ok(Self::PosBurstChallenge {
                    challenge_id: w.challenge_id,
                    block_indices: w.block_indices,
                    nonce: w.nonce,
                })
            }
            OPCODE_POS_BURST_PROOF => {
                let w: PosBurstProofWire = serde_json::from_slice(payload)
                    .map_err(|e| MonarrError::Parse(format!("decode PosBurstProof: {e}")))?;
                if w.blocks.is_empty() || w.blocks.len() > MAX_POS_BURST_BLOCKS {
                    return Err(MonarrError::Parse(
                        "PosBurstProof blocks out of bounds".into(),
                    ));
                }
                for b in &w.blocks {
                    if b.data.len() > BLOCK_SIZE as usize
                        || b.merkle_proof.len() > MAX_POS_MERKLE_PROOF_LEN
                    {
                        return Err(MonarrError::Parse(
                            "PosBurstProof block or Merkle proof exceeds cap".into(),
                        ));
                    }
                }
                Ok(Self::PosBurstProof {
                    challenge_id: w.challenge_id,
                    blocks: w.blocks,
                })
            }
            OPCODE_SWAP_RECEIPT => {
                let w: SwapReceiptWire = serde_json::from_slice(payload)
                    .map_err(|e| MonarrError::Parse(format!("decode SwapReceipt: {e}")))?;
                validate_wire_ident(&w.uploader_id, "uploader_id")?;
                validate_wire_ident(&w.downloader_id, "downloader_id")?;
                validate_wire_ident(&w.piece_acc_hex, "piece_acc_hex")?;
                if w.piece_acc_hex.len() > 128
                    || !w.piece_acc_hex.bytes().all(|b| b.is_ascii_hexdigit())
                {
                    return Err(MonarrError::Parse(
                        "SwapReceipt piece_acc_hex must be valid hex".into(),
                    ));
                }
                validate_wire_ident(&w.downloader_sig_b64, "downloader_sig_b64")?;
                Ok(Self::SwapReceipt {
                    info_hash: w.info_hash,
                    epoch_day: w.epoch_day,
                    uploader_id: w.uploader_id,
                    downloader_id: w.downloader_id,
                    cumulative_bytes: w.cumulative_bytes,
                    piece_acc_hex: w.piece_acc_hex,
                    session_nonce: w.session_nonce,
                    downloader_sig_b64: w.downloader_sig_b64,
                })
            }
            OPCODE_UTP_PUNCH_SIGNAL => {
                let w: UtpPunchSignal = serde_json::from_slice(payload)
                    .map_err(|e| MonarrError::Parse(format!("decode UtpPunchSignal: {e}")))?;
                validate_wire_ident(&w.token, "punch token")?;
                validate_wire_ident(&w.signature_b64, "punch signature_b64")?;
                Ok(Self::UtpPunchSignal(w))
            }
            other => Err(MonarrError::Parse(format!(
                "unknown Mycelium opcode 0x{other:02x}"
            ))),
        }
    }

    /// Write a length-prefixed `[len_be: u32][opcode: u8][payload]` Mycelium frame.
    pub async fn write_to<W: AsyncWrite + Unpin>(
        &self,
        writer: &mut W,
        is_swarm_noise: bool,
    ) -> Result<()> {
        let (opcode, payload) = self.encode(is_swarm_noise)?;
        let len = u32::try_from(1 + payload.len())
            .map_err(|_| MonarrError::Parse("Mycelium frame length overflow".into()))?;
        let mut hdr = [0u8; 5];
        hdr[0..4].copy_from_slice(&len.to_be_bytes());
        hdr[4] = opcode;
        writer.write_all(&hdr).await?;
        writer.write_all(&payload).await?;
        writer.flush().await?;
        Ok(())
    }

    /// Read a length-prefixed `[len_be: u32][opcode: u8][payload]` Mycelium frame.
    pub async fn read_from<R: AsyncRead + Unpin>(
        reader: &mut R,
        is_swarm_noise: bool,
    ) -> Result<Self> {
        let mut len_buf = [0u8; 4];
        reader.read_exact(&mut len_buf).await?;
        let len = u32::from_be_bytes(len_buf) as usize;
        if len == 0 || len > MAX_MYCELIUM_FRAME_BYTES {
            return Err(MonarrError::Parse(format!(
                "Mycelium frame length {len} exceeds safety bound"
            )));
        }
        let mut opcode = [0u8; 1];
        reader.read_exact(&mut opcode).await?;
        if !is_swarm_noise {
            return Err(MonarrError::Policy(format!(
                "Mycelium opcode 0x{:02x} rejected on non-SwarmNoise transport",
                opcode[0]
            )));
        }
        let mut payload = vec![0u8; len - 1];
        reader.read_exact(&mut payload).await?;
        Self::decode(opcode[0], &payload, is_swarm_noise)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::Handshake;
    use chrono::TimeZone;
    use monarr_swarm_crypto::certs::{SwarmSupernodeCert, WitnessSignature};
    use monarr_swarm_crypto::generate_x25519_pubkey_b64;
    use tokio::net::{TcpListener, TcpStream};

    fn test_uuid_v4<T: serde::de::DeserializeOwned>() -> T {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let s = format!("\"00000000-0000-4000-8000-{n:012x}\"");
        serde_json::from_str(&s).expect("valid synthetic UUIDv4")
    }

    struct TestFixture {
        swarm_id: [u8; 32],
        now: DateTime<Utc>,
        supernodes: Vec<(SwarmSigningKey, SwarmSupernodeCert)>,
        trust: StaticSwarmTrustVerifier,
    }

    impl TestFixture {
        fn new(now: DateTime<Utc>) -> Self {
            let swarm_id = [0x42u8; 32];
            let mut supernodes = Vec::new();
            for i in 0..5u8 {
                let sk = SwarmSigningKey::generate().unwrap();
                let x_pk = generate_x25519_pubkey_b64().unwrap();
                let commit = hex::encode([i + 1; 32]);
                let cert = SwarmSupernodeCert::new_uniform(
                    test_uuid_v4(),
                    sk.public_key_b64(),
                    x_pk,
                    commit,
                    10,
                    now - Duration::hours(1),
                );
                supernodes.push((sk, cert));
            }
            let trust =
                StaticSwarmTrustVerifier::new(supernodes.iter().map(|(_, c)| c.clone()).collect());
            Self {
                swarm_id,
                now,
                supernodes,
                trust,
            }
        }

        fn mint_member_and_lease(
            &mut self,
            standing_state: StandingState,
            issued_at: DateTime<Utc>,
            expires_at: DateTime<Utc>,
            sponsor_idx: Option<usize>,
            sign_witness_indices: &[usize],
        ) -> (String, SwarmSigningKey, String) {
            let member_id: String = test_uuid_v4::<String>();
            let node_key = SwarmSigningKey::generate().unwrap();
            let cluster_anchor = self.supernodes[0].1.cert_id;
            let sponsor_cert_id = sponsor_idx.map(|i| self.supernodes[i].1.cert_id);
            let epoch_day = self.now.timestamp().div_euclid(86_400) as u64;
            let mut lease = SwarmStandingLease {
                proto_epoch: 1,
                alg: monarr_swarm_crypto::AlgId::Ed25519V1,
                swarm_id_hex: hex::encode(self.swarm_id),
                lease_id: test_uuid_v4(),
                member_cert_id: serde_json::from_str(&format!("\"{member_id}\"")).unwrap(),
                cluster_anchor_cert_id: cluster_anchor,
                sponsor_cert_id,
                standing_state,
                issued_at,
                expires_at,
                operational_epoch_day: epoch_day,
                operational_epoch_rev: 0,
                sealed_epoch_psk_b64: None,
                witness_sigs: Vec::new(),
            };
            let witnesses: Vec<&(SwarmSigningKey, SwarmSupernodeCert)> = sign_witness_indices
                .iter()
                .map(|&i| &self.supernodes[i])
                .collect();
            lease.sign_witnesses(&witnesses).unwrap();
            let token = lease.encode().unwrap();
            self.trust
                .bind_member(member_id.to_string(), node_key.public_key_bytes());
            (member_id.to_string(), node_key, token)
        }

        fn make_cfg(
            &self,
            member_id: String,
            node_key: SwarmSigningKey,
            lease_token: String,
            psk_schedule: SwarmEpochPskSchedule,
            protocol_version: u32,
            sunset_policy: Option<ProtocolSunsetPolicy>,
        ) -> SwarmNoiseConfig {
            SwarmNoiseConfig {
                swarm_id: self.swarm_id,
                protocol_version,
                member_id,
                node_key,
                lease_token,
                revocation_delta_seq: 1,
                psk_schedule,
                sunset_policy,
                handshake_timeout: StdDuration::from_secs(2),
            }
        }
    }

    async fn run_tcp_pair(
        cli_cfg: SwarmNoiseConfig,
        srv_cfg: SwarmNoiseConfig,
        trust: StaticSwarmTrustVerifier,
        now: DateTime<Utc>,
    ) -> (
        Result<SwarmNoiseStream<TcpStream>>,
        Result<SwarmNoiseStream<TcpStream>>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let trust_srv = trust.clone();
        let srv = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            accept_swarm_noise(sock, false, &srv_cfg, &trust_srv, now).await
        });
        let cli_sock = TcpStream::connect(addr).await.unwrap();
        let cli_res = connect_swarm_noise(cli_sock, false, &cli_cfg, &trust, now).await;
        let srv_res = srv.await.unwrap();
        (cli_res, srv_res)
    }

    #[tokio::test]
    async fn stock_qbittorrent_probe_gets_zero_bytes_and_silent_drop() {
        let now = Utc.with_ymd_and_hms(2026, 12, 26, 12, 0, 0).unwrap();
        let mut fx = TestFixture::new(now);
        let (srv_id, srv_key, srv_lease) = fx.mint_member_and_lease(
            StandingState::Active,
            now - Duration::minutes(10),
            now + Duration::hours(5),
            None,
            &[1, 2, 3],
        );
        let day = now.timestamp().div_euclid(86_400) as u64;
        let srv_cfg = fx.make_cfg(
            srv_id,
            srv_key,
            srv_lease,
            SwarmEpochPskSchedule::new(day, [0xAA; 32], None),
            SWARM_NOISE_PROTOCOL_VERSION,
            None,
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let trust = fx.trust.clone();
        let srv = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            accept_swarm_noise(sock, false, &srv_cfg, &trust, now).await
        });

        let mut probe = TcpStream::connect(addr).await.unwrap();
        let bt_hs = Handshake::new([0x11; 20], *b"-qB4650-0123456789ab", false).encode();
        probe.write_all(&bt_hs).await.unwrap();
        probe.flush().await.unwrap();
        let mut echoed = Vec::new();
        match probe.read_to_end(&mut echoed).await {
            Ok(0) => {}
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::ConnectionReset | ErrorKind::UnexpectedEof
                ) => {}
            other => panic!("expected silent drop with 0 bytes, got {other:?}"),
        }
        assert!(
            echoed.is_empty(),
            "unauth stock qBittorrent probe must receive 0 bytes"
        );
        assert!(srv.await.unwrap().is_err());

        // Also test a 50-byte forged frame matching length prefix with wrong PSK.
        let (srv_id2, srv_key2, srv_lease2) = fx.mint_member_and_lease(
            StandingState::Active,
            now - Duration::minutes(10),
            now + Duration::hours(5),
            None,
            &[1, 2, 3],
        );
        let srv_cfg2 = fx.make_cfg(
            srv_id2,
            srv_key2,
            srv_lease2,
            SwarmEpochPskSchedule::new(day, [0xAA; 32], None),
            SWARM_NOISE_PROTOCOL_VERSION,
            None,
        );
        let listener2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr2 = listener2.local_addr().unwrap();
        let trust2 = fx.trust.clone();
        let srv2 = tokio::spawn(async move {
            let (sock, _) = listener2.accept().await.unwrap();
            accept_swarm_noise(sock, false, &srv_cfg2, &trust2, now).await
        });
        let mut probe2 = TcpStream::connect(addr2).await.unwrap();
        let mut fake = [0x55u8; 50];
        fake[..2].copy_from_slice(&(HANDSHAKE_MSG_LEN as u16).to_be_bytes());
        probe2.write_all(&fake).await.unwrap();
        probe2.flush().await.unwrap();
        let mut echoed2 = Vec::new();
        assert_eq!(probe2.read_to_end(&mut echoed2).await.unwrap(), 0);
        assert!(srv2.await.unwrap().is_err());
    }

    #[tokio::test]
    async fn dual_psk_overlap_accepts_prev_inside_utc_midnight_window_and_rejects_outside() {
        let midnight = Utc.with_ymd_and_hms(2026, 12, 26, 0, 0, 0).unwrap();
        let day_cur = midnight.timestamp().div_euclid(86_400) as u64;
        let day_prev = day_cur - 1;
        let psk_prev = [0x11u8; 32];
        let psk_cur = [0x22u8; 32];

        for (label, offset_secs, should_succeed) in [
            ("before_midnight_inside", -1800, true),
            ("after_midnight_inside", 1800, true),
            ("after_midnight_boundary", 3600, true),
            ("after_midnight_outside", 3601, false),
            ("midday_outside", 12 * 3600, false),
        ] {
            let now = midnight + Duration::seconds(offset_secs);
            let mut fx = TestFixture::new(now);
            let (cli_id, cli_key, cli_lease) = fx.mint_member_and_lease(
                StandingState::Active,
                now - Duration::minutes(10),
                now + Duration::hours(5),
                None,
                &[1, 2, 3],
            );
            let (srv_id, srv_key, srv_lease) = fx.mint_member_and_lease(
                StandingState::Active,
                now - Duration::minutes(10),
                now + Duration::hours(5),
                None,
                &[1, 2, 3],
            );
            let cli_cfg = fx.make_cfg(
                cli_id,
                cli_key,
                cli_lease,
                SwarmEpochPskSchedule::new(day_prev, psk_prev, None),
                SWARM_NOISE_PROTOCOL_VERSION,
                None,
            );
            let srv_cfg = fx.make_cfg(
                srv_id,
                srv_key,
                srv_lease,
                SwarmEpochPskSchedule::new(day_cur, psk_cur, Some((day_prev, psk_prev))),
                SWARM_NOISE_PROTOCOL_VERSION,
                None,
            );
            let (c, s) = run_tcp_pair(cli_cfg, srv_cfg, fx.trust, now).await;
            assert_eq!(
                c.is_ok() && s.is_ok(),
                should_succeed,
                "case {label} unexpected result: cli={} srv={}",
                c.is_ok(),
                s.is_ok()
            );
            if should_succeed {
                assert!(s.unwrap().peer_info().used_prev_psk);
            }
        }

        // Stale PSK from day_cur - 2 must be rejected even inside overlap window.
        let now = midnight + Duration::minutes(15);
        let mut fx = TestFixture::new(now);
        let (cli_id, cli_key, cli_lease) = fx.mint_member_and_lease(
            StandingState::Active,
            now - Duration::minutes(10),
            now + Duration::hours(5),
            None,
            &[1, 2, 3],
        );
        let (srv_id, srv_key, srv_lease) = fx.mint_member_and_lease(
            StandingState::Active,
            now - Duration::minutes(10),
            now + Duration::hours(5),
            None,
            &[1, 2, 3],
        );
        let cli_cfg = fx.make_cfg(
            cli_id,
            cli_key,
            cli_lease,
            SwarmEpochPskSchedule::new(day_cur - 2, psk_prev, None),
            SWARM_NOISE_PROTOCOL_VERSION,
            None,
        );
        let srv_cfg = fx.make_cfg(
            srv_id,
            srv_key,
            srv_lease,
            SwarmEpochPskSchedule::new(day_cur, psk_cur, Some((day_cur - 2, psk_prev))),
            SWARM_NOISE_PROTOCOL_VERSION,
            None,
        );
        let (c, s) = run_tcp_pair(cli_cfg, srv_cfg, fx.trust, now).await;
        assert!(c.is_err() && s.is_err());
    }

    #[tokio::test]
    async fn seed_only_modes_reject_downloads_with_bep6_while_allowing_uploads() {
        let now = Utc.with_ymd_and_hms(2026, 12, 26, 12, 0, 0).unwrap();
        let day = now.timestamp().div_euclid(86_400) as u64;
        let sunset = ProtocolSunsetPolicy {
            min_protocol_version: 2,
            sunset_at: now - Duration::days(1),
            urgent_cve_hard_cut: false,
        };

        for (label, state, issued, expires, peer_ver, policy, expected_reason) in [
            (
                "strike3_quarantine",
                StandingState::SeedOnly,
                now - Duration::minutes(10),
                now + Duration::hours(5),
                2,
                None,
                SeedOnlyReason::Quarantined3Strikes,
            ),
            (
                "restricted_collateral",
                StandingState::RestrictedAccess,
                now - Duration::minutes(10),
                now + Duration::hours(5),
                2,
                None,
                SeedOnlyReason::RestrictedCollateral,
            ),
            (
                "frozen",
                StandingState::Frozen,
                now - Duration::minutes(10),
                now + Duration::hours(5),
                2,
                None,
                SeedOnlyReason::Frozen,
            ),
            (
                "partition_grace_72h",
                StandingState::Active,
                now - Duration::hours(6),
                now - Duration::hours(1),
                2,
                None,
                SeedOnlyReason::PartitionGrace72h,
            ),
            (
                "post_sunset_grace_30d",
                StandingState::Active,
                now - Duration::minutes(10),
                now + Duration::hours(5),
                1,
                Some(sunset),
                SeedOnlyReason::PostSunsetGrace30d,
            ),
        ] {
            let mut fx = TestFixture::new(now);
            let (cli_id, cli_key, cli_lease) =
                fx.mint_member_and_lease(state, issued, expires, None, &[1, 2, 3]);
            let (srv_id, srv_key, srv_lease) = fx.mint_member_and_lease(
                StandingState::Active,
                now - Duration::minutes(10),
                now + Duration::hours(5),
                None,
                &[1, 2, 3],
            );
            let cli_cfg = fx.make_cfg(
                cli_id,
                cli_key,
                cli_lease,
                SwarmEpochPskSchedule::new(day, [0x77; 32], None),
                peer_ver,
                policy,
            );
            let srv_cfg = fx.make_cfg(
                srv_id,
                srv_key,
                srv_lease,
                SwarmEpochPskSchedule::new(day, [0x77; 32], None),
                2,
                policy,
            );
            let (c, s) = run_tcp_pair(cli_cfg, srv_cfg, fx.trust, now).await;
            let mut cli = c.unwrap_or_else(|e| panic!("{label} cli failed: {e}"));
            let mut srv = s.unwrap_or_else(|e| panic!("{label} srv failed: {e}"));
            assert_eq!(
                srv.standing(),
                PeerStandingAccess::SeedOnly(expected_reason),
                "unexpected standing for {label}"
            );
            assert!(!srv.standing().can_serve_download_to_peer());
            assert!(srv.standing().can_request_upload_from_peer());
            if expected_reason == SeedOnlyReason::PostSunsetGrace30d {
                assert_eq!(
                    srv.standing().reason_code(),
                    Some(SWARM_UPGRADE_REQUIRED_CODE)
                );
            }

            // SEED_ONLY peer requests a block -> server MUST emit Choke + RejectRequest (0 bytes downloaded).
            PeerMessage::Request {
                index: 0,
                begin: 0,
                length: BLOCK_SIZE,
            }
            .write_to(&mut cli)
            .await
            .unwrap();
            let req = PeerMessage::read_from(&mut srv).await.unwrap();
            match enforce_standing_on_incoming(srv.standing(), &req) {
                StandingMessageAction::RejectWithBep6 {
                    index,
                    begin,
                    length,
                } => {
                    PeerMessage::Choke.write_to(&mut srv).await.unwrap();
                    PeerMessage::RejectRequest {
                        index,
                        begin,
                        length,
                    }
                    .write_to(&mut srv)
                    .await
                    .unwrap();
                }
                other => panic!("{label}: expected RejectWithBep6, got {other:?}"),
            }
            assert_eq!(
                PeerMessage::read_from(&mut cli).await.unwrap(),
                PeerMessage::Choke
            );
            assert_eq!(
                PeerMessage::read_from(&mut cli).await.unwrap(),
                PeerMessage::RejectRequest {
                    index: 0,
                    begin: 0,
                    length: BLOCK_SIZE,
                }
            );

            // Server requests block FROM SEED_ONLY peer -> upload succeeds cleanly.
            PeerMessage::Request {
                index: 1,
                begin: 0,
                length: 4,
            }
            .write_to(&mut srv)
            .await
            .unwrap();
            let _ = PeerMessage::read_from(&mut cli).await.unwrap();
            PeerMessage::Piece {
                index: 1,
                begin: 0,
                block: bytes::Bytes::from_static(b"SEED"),
            }
            .write_to(&mut cli)
            .await
            .unwrap();
            let up = PeerMessage::read_from(&mut srv).await.unwrap();
            assert_eq!(
                enforce_standing_on_incoming(srv.standing(), &up),
                StandingMessageAction::Allow
            );
            assert_eq!(
                up,
                PeerMessage::Piece {
                    index: 1,
                    begin: 0,
                    block: bytes::Bytes::from_static(b"SEED"),
                }
            );
        }
    }

    #[tokio::test]
    async fn revoked_urgent_cve_sponsor_only_and_key_mismatch_disconnect_fail_closed() {
        let now = Utc.with_ymd_and_hms(2026, 12, 26, 12, 0, 0).unwrap();
        let day = now.timestamp().div_euclid(86_400) as u64;

        // 1. Revoked via revocation_delta lookup.
        let mut fx = TestFixture::new(now);
        let (cli_id, cli_key, cli_lease) = fx.mint_member_and_lease(
            StandingState::Active,
            now - Duration::minutes(10),
            now + Duration::hours(5),
            None,
            &[1, 2, 3],
        );
        fx.trust
            .set_member_revocation(&cli_id, PeerRevocationState::Revoked);
        let (srv_id, srv_key, srv_lease) = fx.mint_member_and_lease(
            StandingState::Active,
            now - Duration::minutes(10),
            now + Duration::hours(5),
            None,
            &[1, 2, 3],
        );
        let cli_cfg = fx.make_cfg(
            cli_id,
            cli_key,
            cli_lease,
            SwarmEpochPskSchedule::new(day, [0x33; 32], None),
            2,
            None,
        );
        let srv_cfg = fx.make_cfg(
            srv_id,
            srv_key,
            srv_lease,
            SwarmEpochPskSchedule::new(day, [0x33; 32], None),
            2,
            None,
        );
        let (c, s) = run_tcp_pair(cli_cfg, srv_cfg, fx.trust, now).await;
        assert!(c.is_err() && s.is_err());

        // 2. Urgent CVE hard cut post-sunset -> UPGRADE_REQUIRED disconnect.
        let mut fx2 = TestFixture::new(now);
        let (cli_id2, cli_key2, cli_lease2) = fx2.mint_member_and_lease(
            StandingState::Active,
            now - Duration::minutes(10),
            now + Duration::hours(5),
            None,
            &[1, 2, 3],
        );
        let (srv_id2, srv_key2, srv_lease2) = fx2.mint_member_and_lease(
            StandingState::Active,
            now - Duration::minutes(10),
            now + Duration::hours(5),
            None,
            &[1, 2, 3],
        );
        let urgent = ProtocolSunsetPolicy {
            min_protocol_version: 2,
            sunset_at: now - Duration::seconds(1),
            urgent_cve_hard_cut: true,
        };
        let cli_cfg2 = fx2.make_cfg(
            cli_id2,
            cli_key2,
            cli_lease2,
            SwarmEpochPskSchedule::new(day, [0x44; 32], None),
            1,
            Some(urgent),
        );
        let srv_cfg2 = fx2.make_cfg(
            srv_id2,
            srv_key2,
            srv_lease2,
            SwarmEpochPskSchedule::new(day, [0x44; 32], None),
            2,
            Some(urgent),
        );
        let (c2, s2) = run_tcp_pair(cli_cfg2, srv_cfg2, fx2.trust, now).await;
        assert!(c2.is_err());
        assert!(s2
            .err()
            .unwrap()
            .to_string()
            .contains(UPGRADE_REQUIRED_CODE));

        // 3. Sponsor exclusion: if sponsor is 1 of 3 sigs, only 2 non-sponsor sigs remain (< 3 needed).
        let mut fx3 = TestFixture::new(now);
        let (cli_id3, cli_key3, cli_lease3) = fx3.mint_member_and_lease(
            StandingState::Active,
            now - Duration::minutes(10),
            now + Duration::hours(5),
            Some(1),
            &[1, 2, 3],
        );
        let (srv_id3, srv_key3, srv_lease3) = fx3.mint_member_and_lease(
            StandingState::Active,
            now - Duration::minutes(10),
            now + Duration::hours(5),
            None,
            &[1, 2, 3],
        );
        let (c3, s3) = run_tcp_pair(
            fx3.make_cfg(
                cli_id3,
                cli_key3,
                cli_lease3,
                SwarmEpochPskSchedule::new(day, [0x55; 32], None),
                2,
                None,
            ),
            fx3.make_cfg(
                srv_id3,
                srv_key3,
                srv_lease3,
                SwarmEpochPskSchedule::new(day, [0x55; 32], None),
                2,
                None,
            ),
            fx3.trust,
            now,
        )
        .await;
        assert!(c3.is_err() && s3.is_err());

        // 4. Forged lease / mismatched node key binding fails closed.
        let mut fx4 = TestFixture::new(now);
        let (cli_id4, _registered_key, cli_lease4) = fx4.mint_member_and_lease(
            StandingState::Active,
            now - Duration::minutes(10),
            now + Duration::hours(5),
            None,
            &[1, 2, 3],
        );
        let attacker_key = SwarmSigningKey::generate().unwrap();
        let (srv_id4, srv_key4, srv_lease4) = fx4.mint_member_and_lease(
            StandingState::Active,
            now - Duration::minutes(10),
            now + Duration::hours(5),
            None,
            &[1, 2, 3],
        );
        let (c4, s4) = run_tcp_pair(
            fx4.make_cfg(
                cli_id4,
                attacker_key,
                cli_lease4,
                SwarmEpochPskSchedule::new(day, [0x66; 32], None),
                2,
                None,
            ),
            fx4.make_cfg(
                srv_id4,
                srv_key4,
                srv_lease4,
                SwarmEpochPskSchedule::new(day, [0x66; 32], None),
                2,
                None,
            ),
            fx4.trust.clone(),
            now,
        )
        .await;
        assert!(c4.is_err() && s4.is_err());

        // 5. Post-sunset past 30d grace hard-cuts with UPGRADE_REQUIRED.
        let expired_sunset = ProtocolSunsetPolicy {
            min_protocol_version: 2,
            sunset_at: now - Duration::days(31),
            urgent_cve_hard_cut: false,
        };
        assert_eq!(
            expired_sunset.evaluate(1, now),
            PeerStandingAccess::Drop(DropReason::PostSunsetHardCut)
        );
        // Tampered WitnessSignature fails lease verification.
        let mut bad_lease = SwarmStandingLease::decode(&srv_lease4_dummy(now)).unwrap();
        bad_lease.witness_sigs.push(WitnessSignature {
            signer_cert_id: test_uuid_v4(),
            alg: monarr_swarm_crypto::AlgId::Ed25519V1,
            signature_b64: "AAAA".into(),
        });
        assert!(bad_lease
            .verify(
                &hex::encode(fx4.swarm_id),
                fx4.trust.active_supernodes(),
                now
            )
            .is_err());
    }

    fn srv_lease4_dummy(now: DateTime<Utc>) -> String {
        SwarmStandingLease {
            proto_epoch: 1,
            alg: monarr_swarm_crypto::AlgId::Ed25519V1,
            swarm_id_hex: hex::encode([0x42u8; 32]),
            lease_id: test_uuid_v4(),
            member_cert_id: test_uuid_v4(),
            cluster_anchor_cert_id: test_uuid_v4(),
            sponsor_cert_id: None,
            standing_state: StandingState::Active,
            issued_at: now - Duration::minutes(1),
            expires_at: now + Duration::hours(1),
            operational_epoch_day: 1,
            operational_epoch_rev: 0,
            sealed_epoch_psk_b64: None,
            witness_sigs: Vec::new(),
        }
        .encode()
        .unwrap()
    }

    #[tokio::test]
    async fn mycelium_opcodes_roundtrip_reject_oversized_and_non_swarm_noise() {
        let sk = SwarmSigningKey::generate().unwrap();
        let punch = UtpPunchSignal::sign(
            [0x12; 32],
            "punch-tok-abc",
            "8.8.8.8:45001".parse().unwrap(),
            1_766_750_000,
            &sk,
        )
        .unwrap();
        let burst_blocks: Vec<PosBlockProof> = (0..8u32)
            .map(|i| PosBlockProof {
                block_index: i,
                data: vec![i as u8; BLOCK_SIZE as usize],
                merkle_proof: vec![[i as u8; 32]; 6],
            })
            .collect();
        let msgs = vec![
            MyceliumMessage::PosWake {
                challenge_id: [0x01; 32],
                info_hash: [0x02; 32],
                file_index: 3,
            },
            MyceliumMessage::PosReady {
                challenge_id: [0x01; 32],
            },
            MyceliumMessage::PosBurstChallenge {
                challenge_id: [0x01; 32],
                block_indices: vec![0, 3, 7, 9, 11, 13, 15, 21],
                nonce: [0x03; 32],
            },
            MyceliumMessage::PosBurstProof {
                challenge_id: [0x01; 32],
                blocks: burst_blocks,
            },
            MyceliumMessage::SwapReceipt {
                info_hash: [0x04; 32],
                epoch_day: 20_813,
                uploader_id: "member-a".into(),
                downloader_id: "member-b".into(),
                cumulative_bytes: 1_048_576,
                piece_acc_hex: hex::encode([0xAB; 32]),
                session_nonce: [0x05; 32],
                downloader_sig_b64: sk.sign_b64(b"receipt"),
            },
            MyceliumMessage::UtpPunchSignal(punch),
        ];

        for msg in &msgs {
            assert!(is_mycelium_opcode(msg.opcode()));
            // Reject on non-SwarmNoise transport (encode, decode, write_to, read_from).
            assert!(msg.encode(false).is_err());
            let (op, payload) = msg.encode(true).unwrap();
            assert!(MyceliumMessage::decode(op, &payload, false).is_err());
            let decoded = MyceliumMessage::decode(op, &payload, true).unwrap();
            assert_eq!(&decoded, msg);

            let mut wire = Vec::new();
            assert!(msg.write_to(&mut wire, false).await.is_err());
            msg.write_to(&mut wire, true).await.unwrap();
            assert!(MyceliumMessage::read_from(&mut &wire[..], false)
                .await
                .is_err());
            let from_wire = MyceliumMessage::read_from(&mut &wire[..], true)
                .await
                .unwrap();
            assert_eq!(&from_wire, msg);
        }

        // Oversized payload rejected before allocation.
        let mut oversized = Vec::new();
        oversized.extend_from_slice(&((MAX_MYCELIUM_FRAME_BYTES + 1) as u32).to_be_bytes());
        oversized.push(OPCODE_POS_WAKE);
        assert!(MyceliumMessage::read_from(&mut &oversized[..], true)
            .await
            .is_err());
        assert!(MyceliumMessage::decode(
            OPCODE_POS_WAKE,
            &vec![0u8; MAX_MYCELIUM_FRAME_BYTES],
            true
        )
        .is_err());

        // Unknown opcode and oversized burst block count rejected.
        assert!(MyceliumMessage::decode(0x86, b"{}", true).is_err());
        assert!(MyceliumMessage::decode(
            OPCODE_POS_BURST_CHALLENGE,
            &serde_json::to_vec(&PosBurstChallengeWire {
                challenge_id: [0; 32],
                block_indices: vec![0; MAX_POS_BURST_BLOCKS + 1],
                nonce: [0; 32],
            })
            .unwrap(),
            true
        )
        .is_err());
    }
}
