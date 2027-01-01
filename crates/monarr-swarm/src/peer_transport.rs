//! Live authenticated peer transport for Monarr Mycelium (`MonarrSwarm`).
//!
//! Built strictly on top of `monarr_bt::swarm_noise` (`Noise_NNpsk0_25519_ChaChaPoly_SHA256`
//! paired with mutual persistent Ed25519 static identity signatures and `SwarmStandingLease`
//! verification over TCP). Zero HTTP trackers, zero DHT/PEX/LSD, zero external client fallback,
//! and `PUBLIC_DISCOVERY_COMPILED` is asserted `false` at compile time.

pub(crate) mod assembly;
mod broker;
pub use broker::{ApprovedSeed, ApprovedSeedFile};
mod layout;
mod membership;
mod observation;
pub use observation::{RescueProbe, DOMAIN_RESCUE_PROBE};
mod partial;
mod pos_proof;

use crate::backend::{
    open_seed_nofollow, strict_swarm_bt_config, validate_swarm_metainfo, SwarmConfig, SwarmPaths,
};
use crate::db::{ensure_dir_0700, SwarmCatalogDb, SwarmDb};
use crate::pos::{SwapReceiptRecord, SwapReceiptVerifier, POS_WAKE_BUDGET_MS};
use base64::{engine::general_purpose::STANDARD as B64_STD, Engine as _};
use chrono::Utc;
pub use monarr_bt::mycelium::verify_piece_bytes;
use monarr_bt::mycelium::{expected_piece_len, sha1_bytes, Bitfield};
use monarr_bt::swarm_noise::{
    accept_swarm_noise, connect_swarm_noise, PeerRevocationState, PosBlockProof,
    ProtocolSunsetPolicy, SwarmEpochPskSchedule, SwarmNoiseConfig, SwarmTrustVerifier,
    SWARM_NOISE_PROTOCOL_VERSION,
};
use monarr_core::{MonarrError, Result};
use monarr_metainfo::merkle::{
    compute_file_merkle_root, compute_piece_merkle_root, compute_single_piece_file_merkle_root,
    verify_merkle_proof_for_file, MERKLE_BLOCK_SIZE,
};
use monarr_metainfo::metainfo::TorrentMetainfo;
use monarr_swarm_crypto::certs::SwarmSupernodeCert;
use monarr_swarm_crypto::{
    canonical_json_bytes, validate_ed25519_pubkey, verify_ed25519_b64, SwarmSigningKey,
};
use monarr_swarm_econ::SubnetPrefix;
use ring::rand::{SecureRandom, SystemRandom};
use rusqlite::{params, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock as StdRwLock};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, Semaphore};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};
use uuid::Uuid;

// Refuse any public-discovery build at compile time.
const _: () = assert!(!monarr_bt::PUBLIC_DISCOVERY_COMPILED);

/// Strict maximum serialized JSON frame size on `SwarmPeerTransport` (`1 MiB`).
pub const MAX_TRANSPORT_FRAME_BYTES: usize = 1024 * 1024;
/// Maximum serialized binary frame size for `PieceData` and `MetainfoData` (`4 MiB + 64 KiB`).
pub const MAX_BINARY_FRAME_BYTES: usize = 4 * 1024 * 1024 + 65_536;
/// Default handshake timeout for inbound/outbound `SwarmNoise` connections.
pub const DEFAULT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
/// Default per-frame read/write timeout on `SwarmPeerTransport` sessions.
pub const DEFAULT_FRAME_IO_TIMEOUT: Duration = Duration::from_secs(30);
const CANCELLED_SENTINEL: &str = "swarm_transfer_cancelled";
/// Maximum concurrent peer connections served by `run_accept_loop`.
const MAX_CONCURRENT_PEERS: usize = 64;
/// Maximum pieces permitted in a single 2-phase PoS challenge.
const MAX_POS_CHALLENGE_PIECES: usize = 16;
/// Maximum in-flight `PosWake` challenges tracked per connection.
const MAX_PENDING_POS_PER_CONN: usize = 8;

/// The file may be paused, replaced or rechecked between the two frames.
/// A fresh transfer of the same hash must receive its own wake request.
struct PendingProbe {
    hash: String,
    generation: String,
    started: Instant,
}

const FRAME_TAG_JSON: u8 = 0x01;
const FRAME_TAG_PIECE_DATA: u8 = 0x02;
const FRAME_TAG_METAINFO_DATA: u8 = 0x03;
const PIECE_HEADER_LEN: usize = 40 + 4;
const METAINFO_HEADER_LEN: usize = 40 + 64;
const MAX_PEER_ADDRS: usize = 64;

/// Canonical signature domain for seeder `PosResponse` attestations.
pub const DOMAIN_POS_RESPONSE: &str = "monarr.swarm.pos_response.v1";
/// Canonical signature domain for witness `swarm_pos_journal` attestations.
pub const DOMAIN_POS_WITNESS_ATTEST: &str = "monarr.swarm.pos_witness_attest.v1";

/// Optional synchronous revocation hook consulted during `SwarmNoise` handshakes.
pub type RevocationCheckFn = Arc<dyn Fn(&str, &str) -> bool + Send + Sync>;

fn db_err(e: rusqlite::Error) -> MonarrError {
    MonarrError::Database(format!("swarm transport db: {e}"))
}

fn transport_err(msg: impl Into<String>) -> MonarrError {
    MonarrError::Transfer {
        backend: "monarr_swarm".into(),
        message: msg.into(),
    }
}

fn validate_info_hash_v1(raw: &str) -> Result<String> {
    let lower = raw.trim().to_ascii_lowercase();
    if lower.len() != 40 || !lower.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(MonarrError::Policy("invalid info_hash_v1".into()));
    }
    Ok(lower)
}

fn validate_hex64(raw: &str, label: &str) -> Result<String> {
    let lower = raw.trim().to_ascii_lowercase();
    if lower.len() != 64 || !lower.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(MonarrError::Policy(format!("invalid {label}")));
    }
    Ok(lower)
}

fn random_bytes_32() -> Result<[u8; 32]> {
    let mut out = [0u8; 32];
    SystemRandom::new()
        .fill(&mut out)
        .map_err(|_| MonarrError::Internal("CSPRNG failure".into()))?;
    Ok(out)
}

/// Local node cryptographic identity and dual-PSK configuration for `SwarmPeerTransport`.
#[derive(Clone)]
pub struct SwarmTransportIdentity {
    pub swarm_id: [u8; 32],
    pub member_id: String,
    pub local_signer: SwarmSigningKey,
    pub standing_lease_b64: String,
    pub epoch_psk: [u8; 32],
    pub prev_epoch_psk: Option<[u8; 32]>,
    pub epoch_day: u64,
    pub witness_roster: Vec<SwarmSupernodeCert>,
    pub revocation_delta_seq: u64,
    pub sunset_policy: Option<ProtocolSunsetPolicy>,
    pub handshake_timeout: Duration,
    pub is_revoked: Option<RevocationCheckFn>,
}

impl std::fmt::Debug for SwarmTransportIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SwarmTransportIdentity")
            .field("swarm_id", &hex::encode(self.swarm_id))
            .field("member_id", &self.member_id)
            .field("epoch_day", &self.epoch_day)
            .field("has_prev_epoch_psk", &self.prev_epoch_psk.is_some())
            .field("witness_count", &self.witness_roster.len())
            .field("revocation_delta_seq", &self.revocation_delta_seq)
            .finish()
    }
}

impl SwarmTransportIdentity {
    /// Build the underlying `monarr_bt::swarm_noise::SwarmNoiseConfig` supporting `±1h` dual-PSK.
    pub fn to_noise_config(&self) -> SwarmNoiseConfig {
        let prev = self
            .prev_epoch_psk
            .map(|psk| (self.epoch_day.saturating_sub(1), psk));
        SwarmNoiseConfig {
            swarm_id: self.swarm_id,
            protocol_version: SWARM_NOISE_PROTOCOL_VERSION,
            member_id: self.member_id.trim().to_ascii_lowercase(),
            node_key: self.local_signer.clone(),
            lease_token: self.standing_lease_b64.clone(),
            revocation_delta_seq: self.revocation_delta_seq,
            psk_schedule: SwarmEpochPskSchedule::new(self.epoch_day, self.epoch_psk, prev),
            sunset_policy: self.sunset_policy,
            handshake_timeout: self.handshake_timeout,
        }
    }

    pub fn swarm_id_hex(&self) -> String {
        hex::encode(self.swarm_id)
    }
}

/// Bounded length-prefixed framing carried inside `SwarmNoiseStream`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TransportFrame {
    RequestBitfield {
        info_hash_v1: String,
    },
    HaveBitfield {
        info_hash_v1: String,
        piece_count: u32,
        bitfield_b64: String,
    },
    RequestPiece {
        info_hash_v1: String,
        piece_index: u32,
    },
    PieceData {
        info_hash_v1: String,
        piece_index: u32,
        data: Vec<u8>,
    },
    RequestMetainfo {
        info_hash_v1: String,
        raw_info_sha256: String,
    },
    MetainfoData {
        info_hash_v1: String,
        raw_info_sha256: String,
        torrent_bytes: Vec<u8>,
    },
    SwapReceiptNotice {
        receipt_json: String,
    },
    SwapReceiptAck {
        accepted: bool,
        credited_bytes: u64,
        #[serde(default)]
        error: Option<String>,
    },
    PosWake {
        challenge_id: String,
        info_hash_v1: String,
        witness_id: String,
    },
    PosReady {
        challenge_id: String,
        wake_ms: u64,
    },
    PosChallenge {
        challenge_id: String,
        info_hash_v1: String,
        piece_indices: Vec<u32>,
        nonce_hex: String,
        witness_id: String,
        deadline_ms: u64,
    },
    PosResponse {
        challenge_id: String,
        block_digests_hex: Vec<String>,
        wake_ms: u64,
        burst_ms: u64,
        seeder_sig_b64: String,
        #[serde(default)]
        block_proofs: Vec<PosBlockProof>,
    },
    Error {
        code: String,
        message: String,
    },
}

/// Write a single bounded frame (`[len_be: u32][tag: u8][payload]`) over `SwarmNoiseStream`.
pub async fn write_transport_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    frame: &TransportFrame,
) -> Result<()> {
    let (tag, body) = match frame {
        TransportFrame::PieceData {
            info_hash_v1,
            piece_index,
            data,
        } => {
            let ih = validate_info_hash_v1(info_hash_v1)?;
            if 1 + PIECE_HEADER_LEN + data.len() > MAX_BINARY_FRAME_BYTES {
                return Err(MonarrError::Parse(
                    "PieceData frame exceeds binary transport frame cap".into(),
                ));
            }
            let mut buf = Vec::with_capacity(PIECE_HEADER_LEN + data.len());
            buf.extend_from_slice(ih.as_bytes());
            buf.extend_from_slice(&piece_index.to_be_bytes());
            buf.extend_from_slice(data);
            (FRAME_TAG_PIECE_DATA, buf)
        }
        TransportFrame::MetainfoData {
            info_hash_v1,
            raw_info_sha256,
            torrent_bytes,
        } => {
            let ih = validate_info_hash_v1(info_hash_v1)?;
            let sha = validate_hex64(raw_info_sha256, "raw_info_sha256")?;
            if 1 + METAINFO_HEADER_LEN + torrent_bytes.len() > MAX_BINARY_FRAME_BYTES {
                return Err(MonarrError::Parse(
                    "MetainfoData frame exceeds binary transport frame cap".into(),
                ));
            }
            let mut buf = Vec::with_capacity(METAINFO_HEADER_LEN + torrent_bytes.len());
            buf.extend_from_slice(ih.as_bytes());
            buf.extend_from_slice(sha.as_bytes());
            buf.extend_from_slice(torrent_bytes);
            (FRAME_TAG_METAINFO_DATA, buf)
        }
        other => {
            let buf = serde_json::to_vec(other)
                .map_err(|e| MonarrError::Parse(format!("serialize transport frame: {e}")))?;
            if 1 + buf.len() > MAX_TRANSPORT_FRAME_BYTES {
                return Err(MonarrError::Parse(
                    "transport frame exceeds 1 MiB frame cap".into(),
                ));
            }
            (FRAME_TAG_JSON, buf)
        }
    };
    let total_len = u32::try_from(1 + body.len())
        .map_err(|_| MonarrError::Parse("transport frame length overflow".into()))?;
    let mut hdr = [0u8; 5];
    hdr[0..4].copy_from_slice(&total_len.to_be_bytes());
    hdr[4] = tag;
    writer.write_all(&hdr).await?;
    writer.write_all(&body).await?;
    writer.flush().await?;
    Ok(())
}

/// Read a single bounded frame (`<= 1 MiB` JSON, `<= MAX_BINARY_FRAME_BYTES` binary).
pub async fn read_transport_frame<R: AsyncRead + Unpin>(reader: &mut R) -> Result<TransportFrame> {
    let mut len_buf = [0u8; 4];
    reader.read_exact(&mut len_buf).await?;
    let total_len = u32::from_be_bytes(len_buf) as usize;
    if total_len == 0 || total_len > MAX_BINARY_FRAME_BYTES {
        return Err(MonarrError::Parse(format!(
            "transport frame length {total_len} out of bounds (cap {MAX_BINARY_FRAME_BYTES})"
        )));
    }
    let mut tag = [0u8; 1];
    reader.read_exact(&mut tag).await?;
    let max_for_tag = match tag[0] {
        FRAME_TAG_JSON => MAX_TRANSPORT_FRAME_BYTES,
        FRAME_TAG_PIECE_DATA | FRAME_TAG_METAINFO_DATA => MAX_BINARY_FRAME_BYTES,
        other => {
            return Err(MonarrError::Parse(format!(
                "unknown transport frame tag 0x{other:02x}"
            )));
        }
    };
    if total_len > max_for_tag {
        return Err(MonarrError::Parse(format!(
            "transport frame length {total_len} out of bounds for tag 0x{:02x} (cap {max_for_tag})",
            tag[0]
        )));
    }
    let body_len = total_len - 1;
    let mut body = vec![0u8; body_len];
    if body_len > 0 {
        reader.read_exact(&mut body).await?;
    }
    match tag[0] {
        FRAME_TAG_JSON => {
            let frame: TransportFrame = serde_json::from_slice(&body)
                .map_err(|e| MonarrError::Parse(format!("invalid JSON transport frame: {e}")))?;
            if matches!(
                frame,
                TransportFrame::PieceData { .. } | TransportFrame::MetainfoData { .. }
            ) {
                return Err(MonarrError::Parse(
                    "binary payload variants must use binary framing".into(),
                ));
            }
            validate_decoded_frame(&frame)?;
            Ok(frame)
        }
        FRAME_TAG_PIECE_DATA => {
            if body.len() < PIECE_HEADER_LEN {
                return Err(MonarrError::Parse(
                    "truncated binary PieceData frame".into(),
                ));
            }
            let ih_str = std::str::from_utf8(&body[..40])
                .map_err(|_| MonarrError::Parse("non-UTF8 info_hash in PieceData".into()))?;
            let info_hash_v1 = validate_info_hash_v1(ih_str)?;
            let piece_index = u32::from_be_bytes(
                body[40..44]
                    .try_into()
                    .map_err(|_| MonarrError::Parse("piece_index slice".into()))?,
            );
            let data = body[44..].to_vec();
            Ok(TransportFrame::PieceData {
                info_hash_v1,
                piece_index,
                data,
            })
        }
        FRAME_TAG_METAINFO_DATA => {
            if body.len() < METAINFO_HEADER_LEN {
                return Err(MonarrError::Parse(
                    "truncated binary MetainfoData frame".into(),
                ));
            }
            let ih_str = std::str::from_utf8(&body[..40])
                .map_err(|_| MonarrError::Parse("non-UTF8 info_hash in MetainfoData".into()))?;
            let info_hash_v1 = validate_info_hash_v1(ih_str)?;
            let sha_str = std::str::from_utf8(&body[40..104]).map_err(|_| {
                MonarrError::Parse("non-UTF8 raw_info_sha256 in MetainfoData".into())
            })?;
            let raw_info_sha256 = validate_hex64(sha_str, "raw_info_sha256")?;
            let torrent_bytes = body[METAINFO_HEADER_LEN..].to_vec();
            Ok(TransportFrame::MetainfoData {
                info_hash_v1,
                raw_info_sha256,
                torrent_bytes,
            })
        }
        _ => unreachable!("tag validated above"),
    }
}

fn validate_decoded_frame(frame: &TransportFrame) -> Result<()> {
    match frame {
        TransportFrame::PosChallenge {
            piece_indices,
            nonce_hex,
            ..
        } => {
            if piece_indices.is_empty() || piece_indices.len() > MAX_POS_CHALLENGE_PIECES {
                return Err(MonarrError::Parse(
                    "PosChallenge piece_indices count out of bounds".into(),
                ));
            }
            let _ = validate_hex64(nonce_hex, "nonce_hex")?;
        }
        TransportFrame::PosResponse {
            block_digests_hex,
            block_proofs,
            ..
        } => {
            if block_digests_hex.len() > MAX_POS_CHALLENGE_PIECES
                || block_proofs.len() > MAX_POS_CHALLENGE_PIECES
            {
                return Err(MonarrError::Parse(
                    "PosResponse proof count out of bounds".into(),
                ));
            }
            for proof in block_proofs {
                if proof.data.len() > MERKLE_BLOCK_SIZE as usize || proof.merkle_proof.len() > 64 {
                    return Err(MonarrError::Parse(
                        "PosResponse block proof exceeds cap".into(),
                    ));
                }
            }
        }
        TransportFrame::SwapReceiptNotice { receipt_json }
            if receipt_json.is_empty() || receipt_json.len() > 16 * 1024 =>
        {
            return Err(MonarrError::Parse(
                "SwapReceiptNotice exceeds bounds".into(),
            ));
        }
        _ => {}
    }
    Ok(())
}

/// Result of completing an outbound authenticated download from a peer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadReport {
    pub info_hash_v1: String,
    pub verified_pieces: u32,
    pub total_pieces: u32,
    pub downloaded_bytes: u64,
    pub receipt_sent: bool,
    pub receipt_accepted: bool,
    pub state: String,
}

/// Outcome of executing a 2-phase BEP-52 PoS challenge over `SwarmNoiseStream`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PosChallengeOutcome {
    pub challenge_id: String,
    pub info_hash_v1: String,
    pub seeder_id: String,
    pub outcome: String,
    pub wake_ms: u64,
    pub burst_ms: u64,
    pub deadline_ms: u64,
    pub witness_sig_b64: String,
}

#[derive(Clone)]
struct DynamicTrustVerifier {
    epoch: Option<(u64, u32)>,
    lease_start: Option<chrono::DateTime<Utc>>,
    active_supernodes: Vec<SwarmSupernodeCert>,
    member_pubkeys: Arc<StdRwLock<BTreeMap<String, [u8; 32]>>>,
    revoked_ids: Arc<StdRwLock<BTreeSet<String>>>,
    is_revoked: Option<RevocationCheckFn>,
}

impl DynamicTrustVerifier {
    fn new(
        active_supernodes: Vec<SwarmSupernodeCert>,
        is_revoked: Option<RevocationCheckFn>,
    ) -> Self {
        Self {
            epoch: None,
            lease_start: None,
            active_supernodes,
            member_pubkeys: Arc::new(StdRwLock::new(BTreeMap::new())),
            revoked_ids: Arc::new(StdRwLock::new(BTreeSet::new())),
            is_revoked,
        }
    }

    fn bind_member(&self, member_id: &str, pubkey: [u8; 32]) {
        if let Ok(mut map) = self.member_pubkeys.write() {
            map.insert(member_id.trim().to_ascii_lowercase(), pubkey);
        }
    }

    fn merge_revoked(&self, revoked: BTreeSet<String>) -> Result<()> {
        // Concurrent snapshots of the append-only log may finish out of
        // order. A slower read must never undo a newer revocation.
        self.revoked_ids
            .write()
            .map_err(|_| MonarrError::Policy("revocation registry unavailable".into()))?
            .extend(revoked);
        Ok(())
    }
}

impl SwarmTrustVerifier for DynamicTrustVerifier {
    fn required_operational_epoch(&self) -> Option<(u64, u32)> {
        self.epoch
    }

    fn required_lease_start(&self) -> Option<chrono::DateTime<Utc>> {
        self.lease_start
    }

    fn active_supernodes(&self) -> &[SwarmSupernodeCert] {
        &self.active_supernodes
    }

    fn expected_node_pubkey(&self, member_id: &str) -> Option<[u8; 32]> {
        let key = member_id.trim().to_ascii_lowercase();
        self.member_pubkeys.read().ok()?.get(&key).copied()
    }

    fn check_revocation(
        &self,
        member_id: &str,
        lease_id: &str,
        _peer_revocation_delta_seq: u64,
    ) -> PeerRevocationState {
        let member_norm = member_id.trim().to_ascii_lowercase();
        let lease_norm = lease_id.trim().to_ascii_lowercase();
        if let Some(cb) = &self.is_revoked {
            if cb(&member_norm, &lease_norm) {
                return PeerRevocationState::Revoked;
            }
        }
        match self.revoked_ids.read() {
            Ok(set) if !set.contains(&member_norm) && !set.contains(&lease_norm) => {
                PeerRevocationState::NotRevoked
            }
            _ => PeerRevocationState::Revoked,
        }
    }
}

/// Live TCP peer transport strictly layered over `monarr_bt::swarm_noise`.
pub struct SwarmPeerTransport {
    broker: Option<broker::Sources>,
    member_id: String,
    membership: StdRwLock<membership::Membership>,
    paths: SwarmPaths,
    swarm_db: SwarmDb,
    catalog_db: SwarmCatalogDb,
    bt_cfg: monarr_bt::config::BtNativeConfig,
    peer_addrs: Arc<Mutex<Vec<SocketAddr>>>,
    peer_endpoints: Arc<Mutex<Vec<String>>>,
    listener: Arc<Mutex<Option<TcpListener>>>,
    bound_addr: Arc<StdRwLock<Option<SocketAddr>>>,
    active_peers: Arc<AtomicU64>,
    conn_slots: Arc<Semaphore>,
    frame_io_timeout: Duration,
}

async fn write_transport_frame_bounded<W: AsyncWrite + Unpin>(
    writer: &mut W,
    frame: &TransportFrame,
    io_timeout: Duration,
    cancel: Option<&CancellationToken>,
) -> Result<()> {
    let fut = tokio::time::timeout(io_timeout, write_transport_frame(writer, frame));
    let res = match cancel {
        Some(tok) => tokio::select! {
            biased;
            _ = tok.cancelled() => return Err(MonarrError::Policy(CANCELLED_SENTINEL.into())),
            r = fut => r,
        },
        None => fut.await,
    };
    res.map_err(|_| transport_err("transport frame write timed out"))?
}

async fn read_transport_frame_bounded<R: AsyncRead + Unpin>(
    reader: &mut R,
    io_timeout: Duration,
    cancel: Option<&CancellationToken>,
) -> Result<TransportFrame> {
    let fut = tokio::time::timeout(io_timeout, read_transport_frame(reader));
    let res = match cancel {
        Some(tok) => tokio::select! {
            biased;
            _ = tok.cancelled() => return Err(MonarrError::Policy(CANCELLED_SENTINEL.into())),
            r = fut => r,
        },
        None => fut.await,
    };
    res.map_err(|_| transport_err("transport frame read timed out"))?
}

fn is_cancelled_err(err: &MonarrError) -> bool {
    matches!(err, MonarrError::Policy(msg) if msg == CANCELLED_SENTINEL)
}

struct ActivePeerGuard(Arc<AtomicU64>);

impl Drop for ActivePeerGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

impl SwarmPeerTransport {
    pub fn new(
        identity: SwarmTransportIdentity,
        paths: SwarmPaths,
        cfg: &SwarmConfig,
        swarm_db: SwarmDb,
        catalog_db: SwarmCatalogDb,
    ) -> Result<Self> {
        paths.ensure_dirs_0700()?;
        let bt_cfg = strict_swarm_bt_config(&paths, cfg);
        let trust =
            DynamicTrustVerifier::new(identity.witness_roster.clone(), identity.is_revoked.clone());
        // Always bind own pubkey so self-verification errors fail cleanly on self-dealing checks.
        trust.bind_member(
            &identity.member_id,
            identity.local_signer.public_key_bytes(),
        );
        Ok(Self {
            broker: None,
            member_id: identity.member_id.clone(),
            membership: StdRwLock::new(membership::Membership::new(identity, trust)),
            paths,
            swarm_db,
            catalog_db,
            bt_cfg,
            peer_addrs: Arc::new(Mutex::new(Vec::new())),
            peer_endpoints: Arc::new(Mutex::new(Vec::new())),
            listener: Arc::new(Mutex::new(None)),
            bound_addr: Arc::new(StdRwLock::new(None)),
            active_peers: Arc::new(AtomicU64::new(0)),
            conn_slots: Arc::new(Semaphore::new(MAX_CONCURRENT_PEERS)),
            frame_io_timeout: DEFAULT_FRAME_IO_TIMEOUT,
        })
    }

    /// Override the per-frame read/write timeout (primarily for tests).
    pub fn with_frame_io_timeout(mut self, timeout: Duration) -> Self {
        self.frame_io_timeout = timeout.max(Duration::from_millis(50));
        self
    }

    /// Configured per-frame read/write timeout.
    pub fn frame_io_timeout(&self) -> Duration {
        self.frame_io_timeout
    }

    pub fn member_id(&self) -> &str {
        &self.member_id
    }

    pub fn local_addr(&self) -> Option<SocketAddr> {
        self.bound_addr.read().ok().and_then(|g| *g)
    }

    fn track_peer(&self) -> ActivePeerGuard {
        self.active_peers.fetch_add(1, Ordering::AcqRel);
        ActivePeerGuard(Arc::clone(&self.active_peers))
    }

    /// Authenticated connections in either direction, including parallel sessions.
    pub fn active_peer_count(&self) -> u64 {
        self.active_peers.load(Ordering::Acquire)
    }

    /// Register a trusted peer's Ed25519 node public key for `SwarmNoise` mutual auth.
    pub async fn register_peer_pubkey(&self, member_id: &str, pubkey: [u8; 32]) -> Result<()> {
        validate_ed25519_pubkey(&pubkey)
            .map_err(|_| MonarrError::Policy("invalid peer Ed25519 public key".into()))?;
        let credentials = self.current_credentials()?;
        if member_id.trim().eq_ignore_ascii_case(&self.member_id)
            && pubkey != credentials.identity.local_signer.public_key_bytes()
        {
            return Err(MonarrError::Policy("local peer key mismatch".into()));
        }
        credentials.trust.bind_member(member_id, pubkey);
        Ok(())
    }

    /// Register an authenticated peer socket address for outbound transfers (newest first, capped at 64).
    pub async fn register_peer_addr(&self, addr: SocketAddr) {
        let mut addrs = self.peer_addrs.lock().await;
        addrs.retain(|existing| existing != &addr);
        addrs.insert(0, addr);
        addrs.truncate(MAX_PEER_ADDRS);
    }

    /// Register a peer endpoint string (`ip:port` or `host:port`) for periodic DNS re-resolution.
    /// Immediately resolves if possible, and retains the endpoint even when lookup temporarily fails.
    pub async fn register_peer_endpoint(&self, endpoint: &str) {
        let trimmed = endpoint.trim();
        if trimmed.is_empty() || trimmed.len() > 253 {
            return;
        }
        {
            let mut eps = self.peer_endpoints.lock().await;
            eps.retain(|existing| !existing.eq_ignore_ascii_case(trimmed));
            eps.insert(0, trimmed.to_string());
            eps.truncate(MAX_PEER_ADDRS);
        }
        if let Ok(sock) = trimmed.parse::<SocketAddr>() {
            self.register_peer_addr(sock).await;
        } else if let Ok(Ok(resolved)) =
            tokio::time::timeout(Duration::from_secs(3), tokio::net::lookup_host(trimmed)).await
        {
            for sock in resolved {
                self.register_peer_addr(sock).await;
            }
        }
    }

    /// Re-resolve all registered hostname peer endpoints, merging newly resolved addresses into
    /// `peer_addrs` while retaining cached addresses on transient DNS failures.
    pub async fn refresh_peer_addrs(&self) -> usize {
        let endpoints = self.peer_endpoints.lock().await.clone();
        let mut resolved_count = 0usize;
        for ep in endpoints {
            if let Ok(sock) = ep.parse::<SocketAddr>() {
                self.register_peer_addr(sock).await;
                resolved_count += 1;
            } else if let Ok(Ok(addrs)) =
                tokio::time::timeout(Duration::from_secs(3), tokio::net::lookup_host(ep.as_str()))
                    .await
            {
                for sock in addrs {
                    self.register_peer_addr(sock).await;
                    resolved_count += 1;
                }
            }
        }
        resolved_count
    }

    /// Snapshot registered peer endpoint strings.
    pub async fn peer_endpoints(&self) -> Vec<String> {
        self.peer_endpoints.lock().await.clone()
    }

    /// Snapshot registered peer socket addresses.
    pub async fn peer_addrs(&self) -> Vec<SocketAddr> {
        self.peer_addrs.lock().await.clone()
    }

    /// Bind dedicated TCP listener (supports `127.0.0.1:0` for ephemeral test ports).
    pub async fn bind(&self, addr: SocketAddr) -> Result<SocketAddr> {
        let mut slot = self.listener.lock().await;
        if let Some(existing) = slot.as_ref() {
            return existing.local_addr().map_err(Into::into);
        }
        let listener = TcpListener::bind(addr).await.map_err(|e| {
            transport_err(format!("failed binding SwarmPeerTransport on {addr}: {e}"))
        })?;
        let local = listener.local_addr()?;
        *slot = Some(listener);
        if let Ok(mut guard) = self.bound_addr.write() {
            *guard = Some(local);
        }
        Ok(local)
    }

    /// Reload revocations and retire live credentials if a checkpoint superseded them.
    pub async fn refresh_revocations(&self) -> Result<()> {
        let snapshot = self.current_credentials()?;
        let revoked: BTreeSet<String> = self
            .swarm_db
            .call_conn(move |conn| {
                snapshot.check_governance(conn)?;
                let mut stmt = conn
                    .prepare("SELECT target_id FROM swarm_revocation_deltas")
                    .map_err(db_err)?;
                let rows = stmt
                    .query_map([], |r| r.get::<_, String>(0))
                    .map_err(db_err)?;
                let mut out = BTreeSet::new();
                for r in rows {
                    out.insert(r.map_err(db_err)?.trim().to_ascii_lowercase());
                }
                Ok(out)
            })
            .await?;
        self.current_credentials()?.trust.merge_revoked(revoked)
    }

    /// Run the `CancellationToken`-bounded inbound `SwarmNoise` accept loop.
    pub async fn run_accept_loop(self: Arc<Self>, cancel: CancellationToken) -> Result<()> {
        let listener = {
            let mut slot = self.listener.lock().await;
            slot.take()
                .ok_or_else(|| transport_err("SwarmPeerTransport::bind must be called first"))?
        };
        loop {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => break,
                accepted = listener.accept() => {
                    let (tcp, peer_addr) = match accepted {
                        Ok(pair) => pair,
                        Err(e) => {
                            warn!(error = %e, "SwarmPeerTransport accept error");
                            continue;
                        }
                    };
                    let Ok(permit) = self.conn_slots.clone().try_acquire_owned() else {
                        drop(tcp);
                        continue;
                    };
                    let me = Arc::clone(&self);
                    let conn_cancel = cancel.clone();
                    tokio::spawn(async move {
                        let _permit = permit;
                        me.handle_inbound(tcp, peer_addr, conn_cancel).await;
                    });
                }
            }
        }
        Ok(())
    }

    async fn handle_inbound(
        &self,
        tcp: TcpStream,
        peer_addr: SocketAddr,
        cancel: CancellationToken,
    ) {
        if let Err(e) = self.refresh_revocations().await {
            debug!(error = %e, "revocation refresh failed; dropping inbound peer");
            return;
        }
        let Ok(credentials) = self.for_handshake() else {
            return;
        };
        let noise_cfg = credentials.identity.to_noise_config();
        let mut stream = match accept_swarm_noise(
            tcp,
            false,
            &noise_cfg,
            &credentials.trust,
            Utc::now(),
        )
        .await
        {
            Ok(s) => s,
            Err(e) => {
                // Silent drop with 0 bytes echoed on unauthenticated/revoked/wrong-PSK probes.
                debug!(peer = %peer_addr, error = %e, "SwarmNoise inbound rejected");
                return;
            }
        };
        let _guard = self.track_peer();
        let peer_info = stream.peer_info().clone();
        if self.check_after_io(&credentials, &peer_info).await.is_err() {
            return;
        }
        let mut pending_pos: BTreeMap<String, PendingProbe> = BTreeMap::new();

        loop {
            let frame = tokio::select! {
                biased;
                _ = cancel.cancelled() => break,
                _ = credentials.retired.cancelled() => break,
                res = read_transport_frame_bounded(&mut stream, self.frame_io_timeout, Some(&cancel)) => match res {
                    Ok(f) => f,
                    Err(_) => break,
                }
            };
            if self.refresh_revocations().await.is_err()
                || credentials.check_peer(&peer_info).is_err()
            {
                break;
            }
            let reply = self
                .dispatch_inbound_frame(
                    frame,
                    &peer_info,
                    peer_addr,
                    &mut pending_pos,
                    &credentials,
                )
                .await;
            if let Some(resp) = reply {
                if self.recheck_after_io(&credentials).await.is_err()
                    || credentials.check_peer(&peer_info).is_err()
                {
                    break;
                }
                if write_transport_frame_bounded(
                    &mut stream,
                    &resp,
                    self.frame_io_timeout,
                    Some(&cancel),
                )
                .await
                .is_err()
                {
                    break;
                }
            }
        }
    }

    async fn dispatch_inbound_frame(
        &self,
        frame: TransportFrame,
        peer_info: &monarr_bt::swarm_noise::VerifiedSwarmPeer,
        peer_addr: SocketAddr,
        pending_pos: &mut BTreeMap<String, PendingProbe>,
        credentials: &Arc<membership::Credentials>,
    ) -> Option<TransportFrame> {
        // Proof responses include actual file blocks. Apply the same download permission.
        if matches!(
            &frame,
            TransportFrame::RequestPiece { .. }
                | TransportFrame::PosWake { .. }
                | TransportFrame::PosChallenge { .. }
        ) && !peer_info.standing.can_serve_download_to_peer()
        {
            return Some(TransportFrame::Error {
                code: peer_info
                    .standing
                    .reason_code()
                    .unwrap_or("SEED_ONLY")
                    .into(),
                message: "peer standing forbids downloading pieces".into(),
            });
        }
        match frame {
            TransportFrame::RequestBitfield { info_hash_v1 } => {
                match self.build_bitfield(&info_hash_v1).await {
                    Ok((piece_count, bitfield_b64)) => Some(TransportFrame::HaveBitfield {
                        info_hash_v1: info_hash_v1.to_ascii_lowercase(),
                        piece_count,
                        bitfield_b64,
                    }),
                    Err(e) => Some(TransportFrame::Error {
                        code: "UNAVAILABLE".into(),
                        message: e.to_string(),
                    }),
                }
            }
            TransportFrame::RequestMetainfo {
                info_hash_v1,
                raw_info_sha256,
            } => match self.serve_metainfo(&info_hash_v1, &raw_info_sha256).await {
                Ok(torrent_bytes) => Some(TransportFrame::MetainfoData {
                    info_hash_v1: info_hash_v1.to_ascii_lowercase(),
                    raw_info_sha256: raw_info_sha256.to_ascii_lowercase(),
                    torrent_bytes,
                }),
                Err(e) => Some(TransportFrame::Error {
                    code: "UNAVAILABLE".into(),
                    message: e.to_string(),
                }),
            },
            TransportFrame::RequestPiece {
                info_hash_v1,
                piece_index,
            } => match self.serve_piece(&info_hash_v1, piece_index).await {
                Ok(data) => Some(TransportFrame::PieceData {
                    info_hash_v1: info_hash_v1.to_ascii_lowercase(),
                    piece_index,
                    data,
                }),
                Err(e) => Some(TransportFrame::Error {
                    code: "PIECE_REFUSED".into(),
                    message: e.to_string(),
                }),
            },
            TransportFrame::SwapReceiptNotice { receipt_json } => {
                match self
                    .record_swap_receipt(&receipt_json, peer_info, peer_addr, credentials)
                    .await
                {
                    Ok(credited_bytes) => Some(TransportFrame::SwapReceiptAck {
                        accepted: true,
                        credited_bytes,
                        error: None,
                    }),
                    Err(e) => Some(TransportFrame::SwapReceiptAck {
                        accepted: false,
                        credited_bytes: 0,
                        error: Some(e.to_string()),
                    }),
                }
            }
            TransportFrame::PosWake {
                challenge_id,
                info_hash_v1,
                witness_id: _,
            } => match self.handle_pos_wake(&challenge_id, &info_hash_v1).await {
                Ok((wake, wake_ms)) => {
                    if pending_pos.len() >= MAX_PENDING_POS_PER_CONN {
                        if let Some(oldest) = pending_pos.keys().next().cloned() {
                            pending_pos.remove(&oldest);
                        }
                    }
                    pending_pos.insert(challenge_id.clone(), wake);
                    Some(TransportFrame::PosReady {
                        challenge_id,
                        wake_ms,
                    })
                }
                Err(e) => Some(TransportFrame::Error {
                    code: "POS_WAKE_FAILED".into(),
                    message: e.to_string(),
                }),
            },
            TransportFrame::PosChallenge {
                challenge_id,
                info_hash_v1,
                piece_indices,
                nonce_hex,
                witness_id: _,
                deadline_ms: _,
            } => {
                let Some(wake) = pending_pos.remove(&challenge_id) else {
                    return Some(TransportFrame::Error {
                        code: "POS_PHASE_ORDER".into(),
                        message: "PosWake required before PosChallenge".into(),
                    });
                };
                match validate_info_hash_v1(&info_hash_v1) {
                    Ok(h) if h == wake.hash => {}
                    _ => {
                        return Some(TransportFrame::Error {
                            code: "POS_HASH_MISMATCH".into(),
                            message: "PosChallenge info_hash_v1 does not match PosWake".into(),
                        });
                    }
                }
                match self
                    .handle_pos_challenge(
                        &challenge_id,
                        &wake,
                        &piece_indices,
                        &nonce_hex,
                        &credentials.identity,
                    )
                    .await
                {
                    Ok(resp) => Some(resp),
                    Err(e) => Some(TransportFrame::Error {
                        code: "POS_FAILED".into(),
                        message: e.to_string(),
                    }),
                }
            }
            _ => None,
        }
    }

    async fn load_metainfo(&self, info_hash_v1: &str) -> Result<(String, TorrentMetainfo)> {
        let ih = validate_info_hash_v1(info_hash_v1)?;
        let torrents = self.paths.torrents_dir();
        let bt_cfg = self.bt_cfg.clone();
        let hash = ih.clone();
        let meta = tokio::task::spawn_blocking(move || {
            crate::backend::files::metadata(&torrents, &hash, &bt_cfg)
        })
        .await
        .map_err(|_| transport_err("torrent load task aborted"))??;
        Ok((ih, meta))
    }

    async fn transfer_state(&self, info_hash_v1: &str) -> Result<(String, String, Option<String>)> {
        let ih = info_hash_v1.to_string();
        self.swarm_db
            .call_conn(move |conn| {
                let cryo: bool = conn
                    .query_row(
                        "SELECT cryo FROM swarm_controls WHERE singleton=1",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(db_err)?;
                if cryo {
                    return Err(MonarrError::Policy("Cryo-Freeze active".into()));
                }
                let state: Option<(String, String, Option<String>)> = conn
                    .query_row(
                        "SELECT state,generation,broker_seed FROM swarm_staged_torrents WHERE info_hash_v1=?1",
                        [ih],
                        |r| Ok((r.get(0)?, r.get(1)?,r.get(2)?)),
                    )
                    .optional()
                    .map_err(db_err)?;
                state.ok_or_else(|| MonarrError::NotFound("swarm transfer not found".into()))
            })
            .await
    }

    async fn transfer_gate(&self, hash: &str) -> Result<(String, String, Option<String>)> {
        let (state, generation, managed) = self.transfer_state(hash).await?;
        if !matches!(state.as_str(), "seeding" | "downloading") || generation.is_empty() {
            return Err(MonarrError::Policy("transfer is not serving".into()));
        }
        Ok((state, generation, managed))
    }

    async fn check_serving_generation(&self, hash: &str, expected: &str) -> Result<()> {
        if self.transfer_gate(hash).await?.1 != expected {
            return Err(MonarrError::Policy(
                "transfer changed during request".into(),
            ));
        }
        Ok(())
    }

    pub(crate) async fn is_current_download(&self, hash: &str, generation: &str) -> Result<bool> {
        let (state, current, managed) = self.transfer_state(hash).await?;
        Ok(managed.is_none() && current == generation && state == "downloading")
    }

    async fn serve_metainfo(&self, info_hash_v1: &str, raw_info_sha256: &str) -> Result<Vec<u8>> {
        let ih = validate_info_hash_v1(info_hash_v1)?;
        let sha = validate_hex64(raw_info_sha256, "raw_info_sha256")?;
        let ih_q = ih.clone();
        let sha_q = sha.clone();
        let active: bool = self
            .catalog_db
            .call_conn(move |conn| {
                conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM catalog_releases \
                     WHERE info_hash_v1=?1 AND raw_info_sha256=?2 AND quarantined_state='active')",
                    params![ih_q, sha_q],
                    |r| r.get(0),
                )
                .map_err(db_err)
            })
            .await?;
        if !active {
            return Err(MonarrError::NotFound(
                "active release metainfo unavailable".into(),
            ));
        }
        let bytes = if let Some(cached) = self
            .catalog_db
            .get_cached_torrent(sha.clone(), None)
            .await?
        {
            cached
        } else {
            let path = self.paths.torrents_dir().join(format!("{ih}.torrent"));
            tokio::task::spawn_blocking(move || fs::read(&path))
                .await
                .map_err(|_| transport_err("torrent read task aborted"))?
                .map_err(|_| MonarrError::NotFound("metainfo not available locally".into()))?
        };
        let bt_cfg = self.bt_cfg.clone();
        let ih_v = ih.clone();
        let sha_v = sha.clone();
        let bytes_out = tokio::task::spawn_blocking(move || -> Result<Vec<u8>> {
            let meta = validate_swarm_metainfo(&bytes, &bt_cfg)?;
            let got_sha = torrent_raw_info_sha256(&bytes)?;
            if meta.info_hash_v1_hex != ih_v || got_sha != sha_v {
                return Err(MonarrError::Policy("metainfo hash mismatch".into()));
            }
            Ok(bytes)
        })
        .await
        .map_err(|_| transport_err("metainfo verify task aborted"))??;
        Ok(bytes_out)
    }

    /// Fetch a verified `.torrent` payload on demand from registered authenticated peers
    /// over `SwarmNoise`, confirming both `info_hash_v1` and `SHA256(raw_info)` before caching.
    pub async fn fetch_metainfo_from_peers(
        &self,
        info_hash_v1: &str,
        raw_info_sha256: &str,
    ) -> Result<Vec<u8>> {
        let ih = validate_info_hash_v1(info_hash_v1)?;
        let sha = validate_hex64(raw_info_sha256, "raw_info_sha256")?;
        let peers = self.peer_addrs().await;
        if peers.is_empty() {
            return Err(MonarrError::NotFound(
                "no authenticated peers registered for metainfo fetch".into(),
            ));
        }
        let mut last_err = None;
        for addr in peers {
            self.refresh_revocations().await?;
            let credentials = self.for_handshake()?;
            let noise_cfg = credentials.identity.to_noise_config();
            let tcp = match tokio::time::timeout(
                credentials.identity.handshake_timeout,
                TcpStream::connect(addr),
            )
            .await
            {
                Ok(Ok(s)) => s,
                Ok(Err(e)) => {
                    last_err = Some(transport_err(format!("connect {addr} failed: {e}")));
                    continue;
                }
                Err(_) => {
                    last_err = Some(transport_err(format!("connect {addr} timed out")));
                    continue;
                }
            };
            let mut stream =
                match connect_swarm_noise(tcp, false, &noise_cfg, &credentials.trust, Utc::now())
                    .await
                {
                    Ok(s) => s,
                    Err(e) => {
                        last_err = Some(e);
                        continue;
                    }
                };
            self.check_after_io(&credentials, stream.peer_info())
                .await?;
            let _guard = self.track_peer();
            if let Err(e) = write_transport_frame_bounded(
                &mut stream,
                &TransportFrame::RequestMetainfo {
                    info_hash_v1: ih.clone(),
                    raw_info_sha256: sha.clone(),
                },
                self.frame_io_timeout.min(Duration::from_secs(15)),
                None,
            )
            .await
            {
                last_err = Some(e);
                continue;
            }
            let frame = match read_transport_frame_bounded(
                &mut stream,
                self.frame_io_timeout.min(Duration::from_secs(15)),
                None,
            )
            .await
            {
                Ok(f) => f,
                Err(e) => {
                    last_err = Some(e);
                    continue;
                }
            };
            self.check_after_io(&credentials, stream.peer_info())
                .await?;
            match frame {
                TransportFrame::MetainfoData {
                    info_hash_v1: resp_ih,
                    raw_info_sha256: resp_sha,
                    torrent_bytes,
                } if resp_ih == ih && resp_sha == sha => {
                    let bt_cfg = self.bt_cfg.clone();
                    let ih_v = ih.clone();
                    let sha_v = sha.clone();
                    let verified = tokio::task::spawn_blocking(move || -> Result<Vec<u8>> {
                        let meta = validate_swarm_metainfo(&torrent_bytes, &bt_cfg)?;
                        let got_sha = torrent_raw_info_sha256(&torrent_bytes)?;
                        if meta.info_hash_v1_hex != ih_v || got_sha != sha_v {
                            return Err(MonarrError::Policy(
                                "peer returned mismatched metainfo".into(),
                            ));
                        }
                        Ok(torrent_bytes)
                    })
                    .await
                    .map_err(|_| transport_err("metainfo verify task aborted"))??;
                    let _ = self
                        .catalog_db
                        .put_cached_torrent(sha.clone(), verified.clone(), None)
                        .await;
                    return Ok(verified);
                }
                TransportFrame::Error { code, message } => {
                    last_err = Some(transport_err(format!(
                        "peer {addr} metainfo refused ({code}): {message}"
                    )));
                }
                _ => {
                    last_err = Some(transport_err(format!(
                        "peer {addr} returned unexpected metainfo response"
                    )));
                }
            }
        }
        Err(last_err.unwrap_or_else(|| {
            MonarrError::NotFound("metainfo not found on connected peers".into())
        }))
    }

    async fn build_bitfield(&self, info_hash_v1: &str) -> Result<(u32, String)> {
        let ih = validate_info_hash_v1(info_hash_v1)?;
        let (state, generation, managed) = self.transfer_gate(&ih).await?;
        let (_, meta) = self.load_metainfo(&ih).await?;
        if let Some(binding) = managed {
            self.check_managed(&binding, &meta, &generation).await?;
            self.check_serving_generation(&ih, &generation).await?;
            let total = u32::try_from(meta.pieces_v1.len())
                .map_err(|_| transport_err("invalid piece count"))?;
            return Ok((
                total,
                B64_STD.encode(Bitfield::full(total as usize).as_bytes()),
            ));
        }
        // Fast path for verified seeding torrents: avoid re-hashing hundreds of MiB per handshake.
        if state == "seeding" {
            let ih_q = ih.clone();
            let counts: Option<(i64, i64)> = self
                .swarm_db
                .call_conn(move |conn| {
                    conn.query_row(
                        "SELECT verified_pieces, total_pieces FROM swarm_staged_torrents WHERE info_hash_v1=?1",
                        [ih_q],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()
                    .map_err(db_err)
                })
                .await?;
            let expected_total = i64::try_from(meta.pieces_v1.len()).unwrap_or(0);
            if matches!(counts, Some((v, t)) if t > 0 && t == expected_total && v >= t) {
                let seeds = self.paths.seeds_dir();
                let ih_chk = ih.clone();
                let files_chk = meta.files.clone();
                let sizes_ok = tokio::task::spawn_blocking(move || -> bool {
                    for f in files_chk {
                        if f.is_padding {
                            continue;
                        }
                        let rel = Path::new(&ih_chk).join(&f.relative_path);
                        let Ok(fd) = open_seed_nofollow(&seeds, &rel) else {
                            return false;
                        };
                        if fd.metadata().map(|m| m.len()).ok() != Some(f.length) {
                            return false;
                        }
                    }
                    true
                })
                .await
                .unwrap_or(false);
                if sizes_ok {
                    self.check_serving_generation(&ih, &generation).await?;
                    let total = u32::try_from(meta.pieces_v1.len()).unwrap_or(0);
                    return Ok((
                        total,
                        B64_STD.encode(Bitfield::full(total as usize).as_bytes()),
                    ));
                }
            }
        }
        let seeds = self.paths.seeds_dir();
        let scan_hash = ih.clone();
        let (bits, total) =
            tokio::task::spawn_blocking(move || compute_local_bitfield(&seeds, &scan_hash, &meta))
                .await
                .map_err(|_| transport_err("bitfield scan aborted"))??;
        self.check_serving_generation(&ih, &generation).await?;
        Ok((total, B64_STD.encode(bits)))
    }

    async fn serve_piece(&self, info_hash_v1: &str, piece_index: u32) -> Result<Vec<u8>> {
        let ih = validate_info_hash_v1(info_hash_v1)?;
        let (_, generation, managed) = self.transfer_gate(&ih).await?;
        let (_, meta) = self.load_metainfo(&ih).await?;
        let data = if let Some(binding) = managed {
            self.managed_piece(&binding, &meta, &generation, piece_index)
                .await?
        } else {
            let seeds = self.paths.seeds_dir();
            let ih_read = ih.clone();
            tokio::task::spawn_blocking(move || {
                read_piece_nofollow(&seeds, &ih_read, &meta, piece_index)
            })
            .await
            .map_err(|_| transport_err("piece read aborted"))??
        };
        let len_i64 = i64::try_from(data.len()).unwrap_or(0);
        // A pause, cryo freeze or replacement while the read was in flight
        // invalidates both the response and its accounting.
        self.swarm_db
            .call_conn(move |conn| {
                let updated = conn
                    .execute(
                        "UPDATE swarm_staged_torrents SET uploaded_bytes = uploaded_bytes + ?2
                     WHERE info_hash_v1=?1 AND generation=?3 AND state IN ('seeding','downloading')
                     AND (SELECT cryo=0 FROM swarm_controls WHERE singleton=1)",
                        params![ih, len_i64, generation],
                    )
                    .map_err(db_err)?;
                if updated != 1 {
                    return Err(MonarrError::Policy("transfer changed during read".into()));
                }
                Ok(())
            })
            .await?;
        Ok(data)
    }

    async fn record_swap_receipt(
        &self,
        receipt_json: &str,
        peer_info: &monarr_bt::swarm_noise::VerifiedSwarmPeer,
        peer_addr: SocketAddr,
        credentials: &Arc<membership::Credentials>,
    ) -> Result<u64> {
        let identity = &credentials.identity;
        let receipt: SwapReceiptRecord = serde_json::from_str(receipt_json)
            .map_err(|_| MonarrError::Policy("invalid SwapReceipt JSON".into()))?;
        let my_swarm = identity.swarm_id_hex();
        let my_id = identity.member_id.trim().to_ascii_lowercase();
        let peer_id = peer_info.member_id.trim().to_ascii_lowercase();
        if receipt.swarm_id_hex != my_swarm {
            return Err(MonarrError::Policy("SwapReceipt swarm_id mismatch".into()));
        }
        if receipt.uploader_id.trim().to_ascii_lowercase() != my_id {
            return Err(MonarrError::Policy(
                "SwapReceipt uploader_id mismatch".into(),
            ));
        }
        if receipt.downloader_id.trim().to_ascii_lowercase() != peer_id {
            return Err(MonarrError::Policy(
                "SwapReceipt downloader_id mismatch".into(),
            ));
        }
        if receipt.uploader_id == receipt.downloader_id || receipt.cumulative_bytes == 0 {
            return Err(MonarrError::Policy(
                "invalid self-dealing or empty SwapReceipt".into(),
            ));
        }
        let msg = receipt
            .signing_bytes()
            .map_err(|e| MonarrError::Policy(e.to_string()))?;
        verify_ed25519_b64(&peer_info.node_pubkey, &msg, &receipt.downloader_sig_b64)
            .map_err(|_| MonarrError::Policy("invalid SwapReceipt signature".into()))?;

        let info_hash_v2_hex = hex::encode(receipt.info_hash);
        let subnet_bucket = format_subnet_bucket(SubnetPrefix::from_ip(peer_addr.ip()));
        let nonce_hex = hex::encode(receipt.session_nonce);
        let uploader = receipt.uploader_id.trim().to_ascii_lowercase();
        let downloader = receipt.downloader_id.trim().to_ascii_lowercase();
        let cum_bytes = receipt.cumulative_bytes;
        let epoch_day = i64::try_from(receipt.epoch_day)
            .map_err(|_| MonarrError::Policy("SwapReceipt epoch_day overflow".into()))?;
        let piece_acc_hex = receipt.piece_acc_hex.clone();
        let sig_b64 = receipt.downloader_sig_b64.clone();
        let now_rfc = Utc::now().to_rfc3339();

        // Resolve info_hash_v1 and total_bytes from staged torrents (or catalog fallback).
        let lookup_v2 = info_hash_v2_hex.clone();
        let staged_meta: Option<(String, i64)> = self
            .swarm_db
            .call_conn(move |conn| {
                conn.query_row(
                    "SELECT info_hash_v1, total_bytes FROM swarm_staged_torrents WHERE info_hash_v2=?1",
                    [lookup_v2],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()
                .map_err(db_err)
            })
            .await?;
        let (info_hash_v1, total_bytes_i64) = match staged_meta {
            Some((hash,_)) => {
                // A staged job's progress includes BEP-47 alignment bytes.
                // Match the catalog's real-byte denominator for upload credit.
                let (_,meta)=self.load_metainfo(&hash).await?;
                if meta.info_hash_v2_hex.as_deref()!=Some(&info_hash_v2_hex){
                    return Err(MonarrError::Policy("SwapReceipt release changed".into()));
                }
                (hash,i64::try_from(layout::payload_size(&meta)?).map_err(|_|transport_err("invalid content size"))?)
            },
            None => self
                .catalog_db
                .call_conn(move |conn| {
                    conn.query_row(
                        "SELECT info_hash_v1, total_bytes FROM catalog_releases WHERE info_hash_v2=?1",
                        [info_hash_v2_hex],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()
                    .map_err(db_err)
                })
                .await?
                .ok_or_else(|| MonarrError::Policy("SwapReceipt references unknown torrent".into()))?,
        };
        let total_bytes = u64::try_from(total_bytes_i64.max(0)).unwrap_or(0);
        if total_bytes == 0 {
            return Err(MonarrError::Policy(
                "SwapReceipt torrent total_bytes must be > 0".into(),
            ));
        }
        let cap_bytes = SwapReceiptVerifier::credit_cap_bytes(total_bytes);
        let credentials = Arc::clone(credentials);
        let peer = peer_info.clone();

        self.swarm_db
            .call_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(db_err)?;
                // Governance might have advanced during the catalog lookup.
                credentials.check_governance(&tx)?;
                credentials.check_peer(&peer)?;
                let prev_session: Option<(i64, i64)> = tx
                    .query_row(
                        "SELECT cumulative_bytes, credited_bytes FROM swarm_swap_receipts \
                         WHERE info_hash_v1=?1 AND uploader_id=?2 AND downloader_id=?3 AND session_nonce=?4",
                        params![info_hash_v1, uploader, downloader, nonce_hex],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()
                    .map_err(db_err)?;
                let (prev_cum, prev_sess_credited) = match prev_session {
                    Some((c, cr)) => (u64::try_from(c.max(0)).unwrap_or(0), u64::try_from(cr.max(0)).unwrap_or(0)),
                    None => (0, 0),
                };
                if cum_bytes <= prev_cum {
                    return Err(MonarrError::Policy(
                        "non-monotonic or replayed SwapReceipt".into(),
                    ));
                }
                let delta = cum_bytes - prev_cum;
                let total_credited_all: i64 = tx
                    .query_row(
                        "SELECT COALESCE(SUM(credited_bytes), 0) FROM swarm_swap_receipts \
                         WHERE info_hash_v1=?1 AND downloader_id=?2",
                        params![info_hash_v1, downloader],
                        |r| r.get(0),
                    )
                    .map_err(db_err)?;
                let used = u64::try_from(total_credited_all.max(0)).unwrap_or(0);
                let remaining_cap = cap_bytes.saturating_sub(used);
                let new_credit = delta.min(remaining_cap);
                let sess_credited = prev_sess_credited.saturating_add(new_credit);
                let receipt_id = Uuid::new_v4().to_string();
                tx.execute(
                    "INSERT INTO swarm_swap_receipts(
                        receipt_id, info_hash_v1, epoch_day, uploader_id, downloader_id,
                        cumulative_bytes, piece_acc_hex, session_nonce, downloader_sig_b64,
                        subnet_bucket, credited_bytes, recorded_at
                     ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)
                     ON CONFLICT(info_hash_v1, uploader_id, downloader_id, session_nonce)
                     DO UPDATE SET
                        cumulative_bytes=excluded.cumulative_bytes,
                        piece_acc_hex=excluded.piece_acc_hex,
                        downloader_sig_b64=excluded.downloader_sig_b64,
                        credited_bytes=excluded.credited_bytes,
                        recorded_at=excluded.recorded_at
                     WHERE excluded.cumulative_bytes > swarm_swap_receipts.cumulative_bytes",
                    params![
                        receipt_id,
                        info_hash_v1,
                        epoch_day,
                        uploader,
                        downloader,
                        i64::try_from(cum_bytes).unwrap_or(i64::MAX),
                        piece_acc_hex,
                        nonce_hex,
                        sig_b64,
                        subnet_bucket,
                        i64::try_from(sess_credited).unwrap_or(i64::MAX),
                        now_rfc,
                    ],
                )
                .map_err(db_err)?;
                tx.commit().map_err(db_err)?;
                Ok(new_credit)
            })
            .await
    }

    async fn handle_pos_wake(
        &self,
        challenge_id: &str,
        info_hash_v1: &str,
    ) -> Result<(PendingProbe, u64)> {
        if challenge_id.trim().is_empty() || challenge_id.len() > 128 {
            return Err(MonarrError::Policy("invalid PoS challenge_id".into()));
        }
        let started = Instant::now();
        let ih = validate_info_hash_v1(info_hash_v1)?;
        let (_, generation, managed) = self.transfer_gate(&ih).await?;
        let (_, meta) = self.load_metainfo(&ih).await?;
        if let Some(binding) = managed {
            self.check_managed(&binding, &meta, &generation).await?;
        } else {
            let seeds = self.paths.seeds_dir();
            let ih_check = ih.clone();
            tokio::task::spawn_blocking(move || -> Result<()> {
                let first = meta
                    .files
                    .iter()
                    .find(|f| !f.is_padding)
                    .ok_or_else(|| MonarrError::Policy("torrent has no files".into()))?;
                let rel = Path::new(&ih_check).join(&first.relative_path);
                let _f = open_seed_nofollow(&seeds, &rel)?;
                Ok(())
            })
            .await
            .map_err(|_| transport_err("PoS wake check aborted"))??;
        }
        self.check_serving_generation(&ih, &generation).await?;
        let wake_ms = started.elapsed().as_millis() as u64;
        Ok((
            PendingProbe {
                hash: ih,
                generation,
                started,
            },
            wake_ms,
        ))
    }

    async fn handle_pos_challenge(
        &self,
        challenge_id: &str,
        wake: &PendingProbe,
        piece_indices: &[u32],
        nonce_hex: &str,
        identity: &SwarmTransportIdentity,
    ) -> Result<TransportFrame> {
        let burst_started = Instant::now();
        if wake.started.elapsed() > Duration::from_millis(POS_WAKE_BUDGET_MS) {
            return Err(MonarrError::Policy("proof wake expired".into()));
        }
        let (_, generation, managed) = self.transfer_gate(&wake.hash).await?;
        if generation != wake.generation {
            return Err(MonarrError::Policy(
                "transfer changed during request".into(),
            ));
        }
        let (ih, meta) = self.load_metainfo(&wake.hash).await?;
        let indices = piece_indices.to_vec();
        let (digests, proofs) = if let Some(binding) = managed {
            self.managed_proof(&binding, &meta, &generation, &indices)
                .await?
        } else {
            let seeds = self.paths.seeds_dir();
            let ih_read = ih.clone();
            tokio::task::spawn_blocking(move || {
                pos_proof::answer(&seeds, &ih_read, &meta, &indices)
            })
            .await
            .map_err(|_| transport_err("PoS burst task aborted"))??
        };
        self.check_serving_generation(&ih, &wake.generation).await?;
        let wake_ms = wake.started.elapsed().as_millis() as u64;
        let burst_ms = burst_started.elapsed().as_millis() as u64;
        let sig_bytes = pos_response_signing_bytes(
            &identity.swarm_id_hex(),
            challenge_id,
            &ih,
            piece_indices,
            nonce_hex,
            &digests,
            wake_ms,
            burst_ms,
            &proofs,
        )?;
        let seeder_sig_b64 = identity.local_signer.sign_b64(&sig_bytes);
        Ok(TransportFrame::PosResponse {
            challenge_id: challenge_id.to_string(),
            block_digests_hex: digests,
            wake_ms,
            burst_ms,
            seeder_sig_b64,
            block_proofs: proofs,
        })
    }

    /// Dial an authenticated peer over `SwarmNoise`, download missing verified pieces,
    /// send a signed `SwapReceiptNotice`, and atomically assemble `seeds_dir/<info_hash_v1>/`.
    pub async fn download_torrent_from_peer(
        &self,
        peer_addr: SocketAddr,
        info_hash_v1: &str,
        torrent_bytes: &[u8],
    ) -> Result<DownloadReport> {
        self.download_torrent_from_peer_cancellable(
            peer_addr,
            info_hash_v1,
            torrent_bytes,
            CancellationToken::new(),
        )
        .await
    }

    pub async fn download_torrent_from_peer_cancellable(
        &self,
        peer_addr: SocketAddr,
        info_hash_v1: &str,
        torrent_bytes: &[u8],
        cancel: CancellationToken,
    ) -> Result<DownloadReport> {
        let ih = validate_info_hash_v1(info_hash_v1)?;
        let (_, generation, _) = self.transfer_state(&ih).await?;
        self.download_for_generation(peer_addr, &ih, torrent_bytes, cancel, &generation)
            .await
    }

    pub(crate) async fn download_for_generation(
        &self,
        peer_addr: SocketAddr,
        info_hash_v1: &str,
        torrent_bytes: &[u8],
        cancel: CancellationToken,
        generation: &str,
    ) -> Result<DownloadReport> {
        let ih = validate_info_hash_v1(info_hash_v1)?;
        let meta = validate_swarm_metainfo(torrent_bytes, &self.bt_cfg)?;
        if meta.info_hash_v1_hex != ih {
            return Err(MonarrError::Policy(
                "provided torrent bytes do not match info_hash_v1".into(),
            ));
        }
        let (state, current, managed) = self.transfer_state(&ih).await?;
        if managed.is_some() || state == "paused" || current != generation {
            return Err(MonarrError::Policy("Transfer paused or replaced.".into()));
        }
        let total_pieces = u32::try_from(meta.pieces_v1.len())
            .map_err(|_| MonarrError::Policy("torrent piece count exceeds u32".into()))?;
        if total_pieces == 0 {
            return Err(MonarrError::Policy("torrent has zero pieces".into()));
        }

        if cancel.is_cancelled() {
            return Ok(DownloadReport {
                info_hash_v1: ih,
                verified_pieces: 0,
                total_pieces,
                downloaded_bytes: 0,
                receipt_sent: false,
                receipt_accepted: false,
                state: "paused".into(),
            });
        }
        self.refresh_revocations().await?;
        let credentials = self.for_handshake()?;
        let noise_cfg = credentials.identity.to_noise_config();
        let tcp = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                return Ok(DownloadReport {
                    info_hash_v1: ih,
                    verified_pieces: 0,
                    total_pieces,
                    downloaded_bytes: 0,
                    receipt_sent: false,
                    receipt_accepted: false,
                    state: "paused".into(),
                });
            }
            res = tokio::time::timeout(
                credentials.identity.handshake_timeout,
                TcpStream::connect(peer_addr),
            ) => res
                .map_err(|_| transport_err(format!("timed out connecting to peer {peer_addr}")))?
                .map_err(|e| transport_err(format!("failed connecting to peer {peer_addr}: {e}")))?,
        };
        let mut stream = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                return Ok(DownloadReport {
                    info_hash_v1: ih,
                    verified_pieces: 0,
                    total_pieces,
                    downloaded_bytes: 0,
                    receipt_sent: false,
                    receipt_accepted: false,
                    state: "paused".into(),
                });
            }
            res = connect_swarm_noise(tcp, false, &noise_cfg, &credentials.trust, Utc::now()) => res?,
        };
        let _guard = self.track_peer();
        let peer_info = stream.peer_info().clone();
        self.check_after_io(&credentials, &peer_info).await?;
        let identity = &credentials.identity;

        let key = ih.clone();
        let expected = generation.to_owned();
        let changed = self.swarm_db.call_conn(move |conn| {
            conn.execute(
                "UPDATE swarm_staged_torrents SET total_pieces=?2, state='downloading', last_error=NULL
                 WHERE info_hash_v1=?1 AND state <> 'paused' AND generation=?3",
                params![key, total_pieces, expected],
            ).map_err(db_err)
        }).await?;
        if changed != 1 {
            return Err(transport_err("Transfer changed before peer connection"));
        }

        if let Err(e) = write_transport_frame_bounded(
            &mut stream,
            &TransportFrame::RequestBitfield {
                info_hash_v1: ih.clone(),
            },
            self.frame_io_timeout,
            Some(&cancel),
        )
        .await
        {
            if is_cancelled_err(&e) {
                return Ok(DownloadReport {
                    info_hash_v1: ih,
                    verified_pieces: 0,
                    total_pieces,
                    downloaded_bytes: 0,
                    receipt_sent: false,
                    receipt_accepted: false,
                    state: "paused".into(),
                });
            }
            return Err(e);
        }
        let bf_frame =
            match read_transport_frame_bounded(&mut stream, self.frame_io_timeout, Some(&cancel))
                .await
            {
                Ok(f) => f,
                Err(e) if is_cancelled_err(&e) => {
                    return Ok(DownloadReport {
                        info_hash_v1: ih,
                        verified_pieces: 0,
                        total_pieces,
                        downloaded_bytes: 0,
                        receipt_sent: false,
                        receipt_accepted: false,
                        state: "paused".into(),
                    });
                }
                Err(e) => return Err(e),
            };
        let (peer_count, peer_bits) = match bf_frame {
            TransportFrame::HaveBitfield {
                info_hash_v1: resp_ih,
                piece_count,
                bitfield_b64,
            } if resp_ih == ih => {
                let raw = B64_STD
                    .decode(bitfield_b64.as_bytes())
                    .map_err(|_| MonarrError::Parse("invalid bitfield_b64".into()))?;
                (piece_count, raw)
            }
            TransportFrame::Error { code, message } => {
                return Err(transport_err(format!(
                    "peer refused bitfield ({code}): {message}"
                )));
            }
            _ => return Err(MonarrError::Parse("unexpected bitfield response".into())),
        };
        if peer_count != total_pieces {
            return Err(MonarrError::Policy("peer piece count mismatch".into()));
        }

        let seeds_local = self.paths.seeds_dir();
        let ih_local = ih.clone();
        let meta_local = meta.clone();
        let peer_bits = Bitfield::from_wire_bytes(&peer_bits, total_pieces as usize)?;
        let (local_bits, _) = tokio::task::spawn_blocking(move || {
            compute_local_bitfield(&seeds_local, &ih_local, &meta_local)
        })
        .await
        .map_err(|_| transport_err("local bitfield scan aborted"))??;

        let mut local_bits = Bitfield::from_wire_bytes(&local_bits, total_pieces as usize)?;
        let mut verified_count = local_bits.count_ones() as u32;
        let mut downloaded_bytes: u64 = 0;
        for idx in 0..total_pieces {
            if local_bits.has(idx) {
                downloaded_bytes = downloaded_bytes.saturating_add(expected_piece_len(&meta, idx));
            }
        }
        let session_nonce = random_bytes_32()?;
        let mut session_bytes: u64 = 0;
        let mut piece_acc = [0u8; 32];

        let mut since_progress_flush: u32 = 0;
        let mut flushed_first = false;
        let layout = Arc::new(meta.clone());
        for idx in 0..total_pieces {
            if local_bits.has(idx) {
                continue;
            }
            if cancel.is_cancelled() || !self.is_current_download(&ih, generation).await? {
                self.update_transfer_progress(
                    &ih,
                    verified_count,
                    total_pieces,
                    downloaded_bytes,
                    generation,
                    local_bits.as_bytes(),
                )
                .await?;
                return Ok(DownloadReport {
                    info_hash_v1: ih,
                    verified_pieces: verified_count,
                    total_pieces,
                    downloaded_bytes,
                    receipt_sent: false,
                    receipt_accepted: false,
                    state: "paused".into(),
                });
            }
            if !peer_bits.has(idx) {
                continue;
            }
            self.refresh_revocations().await?;
            self.check_access(&credentials, &peer_info)?;
            if let Err(e) = write_transport_frame_bounded(
                &mut stream,
                &TransportFrame::RequestPiece {
                    info_hash_v1: ih.clone(),
                    piece_index: idx,
                },
                self.frame_io_timeout,
                Some(&cancel),
            )
            .await
            {
                let _ = self
                    .update_transfer_progress(
                        &ih,
                        verified_count,
                        total_pieces,
                        downloaded_bytes,
                        generation,
                        local_bits.as_bytes(),
                    )
                    .await;
                if is_cancelled_err(&e) {
                    return Ok(DownloadReport {
                        info_hash_v1: ih,
                        verified_pieces: verified_count,
                        total_pieces,
                        downloaded_bytes,
                        receipt_sent: false,
                        receipt_accepted: false,
                        state: "paused".into(),
                    });
                }
                return Err(e);
            }
            let piece_frame = match read_transport_frame_bounded(
                &mut stream,
                self.frame_io_timeout,
                Some(&cancel),
            )
            .await
            {
                Ok(f) => f,
                Err(e) => {
                    let _ = self
                        .update_transfer_progress(
                            &ih,
                            verified_count,
                            total_pieces,
                            downloaded_bytes,
                            generation,
                            local_bits.as_bytes(),
                        )
                        .await;
                    if is_cancelled_err(&e) {
                        return Ok(DownloadReport {
                            info_hash_v1: ih,
                            verified_pieces: verified_count,
                            total_pieces,
                            downloaded_bytes,
                            receipt_sent: false,
                            receipt_accepted: false,
                            state: "paused".into(),
                        });
                    }
                    return Err(e);
                }
            };
            let data = match piece_frame {
                TransportFrame::PieceData {
                    info_hash_v1: resp_ih,
                    piece_index,
                    data,
                } if resp_ih == ih && piece_index == idx => data,
                TransportFrame::Error { code, message } => {
                    let msg = format!("peer refused piece {idx} ({code}): {message}");
                    self.record_transfer_error(&ih, &msg, generation).await;
                    return Err(transport_err(msg));
                }
                _ => {
                    let msg = format!("unexpected frame while awaiting piece {idx}");
                    self.record_transfer_error(&ih, &msg, generation).await;
                    return Err(transport_err(msg));
                }
            };
            // Verify SHA-1 (and v2 piece layer / BEP-52 Merkle hash) BEFORE touching disk.
            if let Err(err) = partial::verify(&meta, idx, &data) {
                let msg = format!("piece {idx} verification rejected: {err}");
                self.record_transfer_error(&ih, &msg, generation).await;
                return Err(MonarrError::Policy(msg));
            }
            let piece_len = data.len() as u64;
            let piece_sha1 = sha1_bytes(&data);
            if cancel.is_cancelled() || !self.is_current_download(&ih, generation).await? {
                return Err(transport_err("Transfer paused or replaced"));
            }
            self.check_after_io(&credentials, &peer_info).await?;
            let seeds_w = self.paths.seeds_dir();
            let ih_w = ih.clone();
            let layout = Arc::clone(&layout);
            // Keep the generation check and filesystem creation serialized with
            // removal and admission. A stale worker must never write under a
            // hash that has since been assigned to a broker owner.
            let expected = generation.to_owned();
            self.swarm_db.call_conn(move |db| {
                let active:bool = db.query_row("SELECT EXISTS(SELECT 1 FROM swarm_staged_torrents
                    WHERE info_hash_v1=?1 AND generation=?2 AND state='downloading'
                    AND broker_seed IS NULL AND (SELECT cryo=0 FROM swarm_controls WHERE singleton=1))",
                    params![ih_w,expected], |row| row.get(0)).map_err(db_err)?;
                if !active {return Err(transport_err("Transfer paused or replaced"));}
                partial::write_piece(&seeds_w, &ih_w, &layout, idx, &data)
            }).await?;

            local_bits.set(idx);
            verified_count += 1;
            downloaded_bytes = downloaded_bytes.saturating_add(piece_len);
            session_bytes = session_bytes.saturating_add(layout::payload_in_piece(&meta, idx)?);
            let mut hasher = Sha256::new();
            hasher.update(piece_acc);
            hasher.update(idx.to_be_bytes());
            hasher.update(piece_sha1);
            piece_acc = hasher.finalize().into();

            since_progress_flush += 1;
            if !flushed_first || since_progress_flush >= 8 || verified_count == total_pieces {
                self.update_transfer_progress(
                    &ih,
                    verified_count,
                    total_pieces,
                    downloaded_bytes,
                    generation,
                    local_bits.as_bytes(),
                )
                .await?;
                flushed_first = true;
                since_progress_flush = 0;
            }
        }

        let mut receipt_sent = false;
        let mut receipt_accepted = false;
        if session_bytes > 0 && self.check_after_io(&credentials, &peer_info).await.is_ok() {
            let v2_hash = meta
                .info_hash_v2
                .ok_or_else(|| MonarrError::Policy("Hybrid torrent missing v2 hash".into()))?;
            let receipt = SwapReceiptRecord::sign(
                identity.swarm_id_hex(),
                v2_hash,
                identity.epoch_day,
                peer_info.member_id.clone(),
                identity.member_id.clone(),
                session_bytes,
                hex::encode(piece_acc),
                session_nonce,
                &identity.local_signer,
            )
            .map_err(|e| MonarrError::Policy(e.to_string()))?;
            let receipt_json = serde_json::to_string(&receipt)
                .map_err(|e| MonarrError::Parse(format!("serialize SwapReceipt: {e}")))?;
            if write_transport_frame_bounded(
                &mut stream,
                &TransportFrame::SwapReceiptNotice { receipt_json },
                self.frame_io_timeout,
                Some(&cancel),
            )
            .await
            .is_ok()
            {
                receipt_sent = true;
                if let Ok(TransportFrame::SwapReceiptAck { accepted, .. }) =
                    read_transport_frame_bounded(&mut stream, self.frame_io_timeout, Some(&cancel))
                        .await
                {
                    receipt_accepted =
                        accepted && self.check_after_io(&credentials, &peer_info).await.is_ok();
                }
            }
        }

        let final_state = if verified_count == total_pieces {
            // Expose verifying/checking while streaming BEP-52 assembly and fsync run.
            let ih_v = ih.clone();
            let total_sz_v = i64::try_from(meta.total_size).unwrap_or(i64::MAX);
            let total_p_v = i64::from(total_pieces);
            let expected = generation.to_string();
            let started = self.swarm_db
                .call_conn(move |conn| {
                    conn.execute(
                        "UPDATE swarm_staged_torrents SET state='verifying', verified_pieces=?2, total_pieces=?2, downloaded_bytes=?3, last_error=NULL WHERE info_hash_v1=?1 AND state='downloading' AND generation=?4",
                        params![ih_v, total_p_v, total_sz_v, expected],
                    )
                    .map_err(db_err)
                })
                .await?;
            if started == 0 || cancel.is_cancelled() {
                return Ok(DownloadReport {
                    info_hash_v1: ih,
                    verified_pieces: verified_count,
                    total_pieces,
                    downloaded_bytes,
                    receipt_sent,
                    receipt_accepted,
                    state: "paused".into(),
                });
            }
            let work = assembly::Assembly::new(
                self.paths.seeds_dir(),
                &ih,
                meta,
                generation,
                cancel,
                false,
            );
            if work.run(&self.swarm_db).await? {
                "seeding".to_string()
            } else {
                "paused".to_string()
            }
        } else {
            "downloading".to_string()
        };

        Ok(DownloadReport {
            info_hash_v1: ih,
            verified_pieces: verified_count,
            total_pieces,
            downloaded_bytes,
            receipt_sent,
            receipt_accepted,
            state: final_state,
        })
    }

    /// Execute a real 2-phase BEP-52 PoS challenge over `SwarmNoise` using the locally stored
    /// `.torrent` metainfo and write the witness-signed outcome into `swarm_pos_journal`.
    pub async fn issue_pos_challenge(
        &self,
        peer_addr: SocketAddr,
        info_hash_v1: &str,
        piece_indices: Vec<u32>,
        deadline_ms: u64,
        witness_signer: &SwarmSigningKey,
    ) -> Result<PosChallengeOutcome> {
        let (_, meta) = self.load_metainfo(info_hash_v1).await?;
        self.issue_pos_challenge_with_metainfo(
            peer_addr,
            &meta,
            piece_indices,
            deadline_ms,
            witness_signer,
        )
        .await
    }

    /// Execute a real 2-phase BEP-52 PoS challenge over `SwarmNoise` without storing media bytes.
    pub async fn issue_pos_challenge_with_metainfo(
        &self,
        peer_addr: SocketAddr,
        meta: &TorrentMetainfo,
        piece_indices: Vec<u32>,
        deadline_ms: u64,
        witness_signer: &SwarmSigningKey,
    ) -> Result<PosChallengeOutcome> {
        // Keep the frame buffers and proof exchange off callers' async stacks.
        let observation::ResultKind::Journaled(row) = Box::pin(self.challenge(
            peer_addr,
            meta,
            piece_indices,
            deadline_ms,
            witness_signer,
            None,
        ))
        .await?
        else {
            return Err(transport_err("unexpected observation type"));
        };
        Ok(row)
    }

    async fn challenge(
        &self,
        peer_addr: SocketAddr,
        meta: &TorrentMetainfo,
        piece_indices: Vec<u32>,
        deadline_ms: u64,
        witness_signer: &SwarmSigningKey,
        rescue: Option<&RescueProbe<'_>>,
    ) -> Result<observation::ResultKind> {
        let ih = validate_info_hash_v1(&meta.info_hash_v1_hex)?;
        if piece_indices.is_empty() || piece_indices.len() > MAX_POS_CHALLENGE_PIECES {
            return Err(MonarrError::Policy(
                "PoS challenge piece_indices count out of bounds".into(),
            ));
        }
        let witness_id = hex::encode(&Sha256::digest(witness_signer.public_key_bytes())[..16]);
        let challenge_id = Uuid::new_v4().to_string();
        let nonce_hex = hex::encode(random_bytes_32()?);

        self.refresh_revocations().await?;
        let credentials = if let Some(probe) = rescue {
            let credentials = self.for_witness()?;
            credentials.check_probe_roles(probe, witness_signer, None)?;
            credentials
        } else {
            self.for_handshake()?
        };
        let noise_cfg = credentials.identity.to_noise_config();
        let tcp = TcpStream::connect(peer_addr)
            .await
            .map_err(|e| transport_err(format!("failed connecting PoS peer {peer_addr}: {e}")))?;
        if rescue.is_some() {
            tcp.set_nodelay(true)?;
        }
        let mut stream =
            connect_swarm_noise(tcp, false, &noise_cfg, &credentials.trust, Utc::now()).await?;
        let _guard = self.track_peer();
        let peer_info = stream.peer_info().clone();
        self.check_after_io(&credentials, &peer_info).await?;
        let identity = &credentials.identity;

        if let Some(probe) = rescue {
            credentials.check_probe_peer(probe, &peer_info, witness_signer)?;
        }
        let can_send = || {
            if let Some(probe) = rescue {
                self.check_rescue_access(&credentials, &peer_info)?;
                credentials.check_probe_peer(probe, &peer_info, witness_signer)?;
            }
            Ok(())
        };
        // Phase 1: wake without disclosing piece indices.
        let wake = observation::timing::Phase::start(rescue.map(|_| POS_WAKE_BUDGET_MS));
        let (ready, wake_ms) = wake
            .exchange(
                &mut stream,
                &TransportFrame::PosWake {
                    challenge_id: challenge_id.clone(),
                    info_hash_v1: ih.clone(),
                    witness_id: witness_id.clone(),
                },
                self.frame_io_timeout,
                can_send,
            )
            .await?;
        match ready {
            TransportFrame::PosReady {
                challenge_id: cid, ..
            } if cid == challenge_id => {}
            TransportFrame::Error { code, message } => {
                return Err(transport_err(format!(
                    "PosWake refused ({code}): {message}"
                )));
            }
            _ => return Err(MonarrError::Parse("unexpected PosReady frame".into())),
        }

        // Phase 2: burst challenge for specific piece indices + fresh nonce.
        // Authorization can itself have consumed the remaining wake window.
        // Never disclose the selected pieces after that deadline.
        wake.before_challenge(async {
            self.check_after_io(&credentials, &peer_info).await?;
            if let Some(probe) = rescue {
                credentials.check_probe_peer(probe, &peer_info, witness_signer)?;
            }
            Ok(())
        })
        .await?;
        let burst = wake.burst(deadline_ms)?;
        let (resp, burst_ms) = burst
            .exchange(
                &mut stream,
                &TransportFrame::PosChallenge {
                    challenge_id: challenge_id.clone(),
                    info_hash_v1: ih.clone(),
                    piece_indices: piece_indices.clone(),
                    nonce_hex: nonce_hex.clone(),
                    witness_id: witness_id.clone(),
                    deadline_ms,
                },
                self.frame_io_timeout,
                can_send,
            )
            .await?;
        // Verification and revocation refresh must not extend measured service.
        let received_at = Utc::now().timestamp();

        let (digests, reported_wake_ms, reported_burst_ms, seeder_sig_b64, block_proofs) =
            match resp {
                TransportFrame::PosResponse {
                    challenge_id: cid,
                    block_digests_hex,
                    wake_ms: w,
                    burst_ms: b,
                    seeder_sig_b64,
                    block_proofs,
                } if cid == challenge_id => (block_digests_hex, w, b, seeder_sig_b64, block_proofs),
                TransportFrame::Error { code, message } => {
                    return Err(transport_err(format!(
                        "PosChallenge refused ({code}): {message}"
                    )));
                }
                _ => return Err(MonarrError::Parse("unexpected PosResponse frame".into())),
            };

        let mut ok = wake_ms <= POS_WAKE_BUDGET_MS
            && burst_ms <= deadline_ms
            && digests.len() == piece_indices.len();

        if ok {
            let sig_bytes = pos_response_signing_bytes(
                &identity.swarm_id_hex(),
                &challenge_id,
                &ih,
                &piece_indices,
                &nonce_hex,
                &digests,
                reported_wake_ms,
                reported_burst_ms,
                &block_proofs,
            )?;
            if verify_ed25519_b64(&peer_info.node_pubkey, &sig_bytes, &seeder_sig_b64).is_err() {
                ok = false;
            }
        }
        if ok {
            for (&piece_idx, got_hex) in piece_indices.iter().zip(digests.iter()) {
                let Some(expected) = meta.pieces_v1.get(piece_idx as usize) else {
                    ok = false;
                    break;
                };
                if got_hex.to_ascii_lowercase() != hex::encode(expected) {
                    ok = false;
                    break;
                }
            }
        }
        // A legacy multi-file digest-only response cannot qualify a rescue.
        // Every returned leaf must authenticate to its own file, even when
        // the v1 piece on the wire ends in virtual zero padding.
        if ok
            && (rescue.is_some()
                || !block_proofs.is_empty()
                || (meta.files.len() == 1 && meta.files[0].pieces_root.is_some()))
        {
            let layout = layout::Layout::new(meta)?;
            ok = block_proofs.len() == piece_indices.len()
                && piece_indices
                    .iter()
                    .zip(&block_proofs)
                    .all(|(&idx, proof)| {
                        let Ok(span) = layout.piece(idx) else {
                            return false;
                        };
                        let f = &meta.files[span.entry];
                        let Some(pieces_root) = f.pieces_root else {
                            return false;
                        };
                        let Ok(offset) = span.offset(idx, meta.piece_length) else {
                            return false;
                        };
                        let block = u64::from(MERKLE_BLOCK_SIZE);
                        if offset >= f.length
                            || offset % block != 0
                            || offset / block != u64::from(proof.block_index)
                            || proof.data.len() as u64 != (f.length - offset).min(block)
                        {
                            return false;
                        }
                        let leaf_hash: [u8; 32] = Sha256::digest(&proof.data).into();
                        verify_merkle_proof_for_file(
                            &pieces_root,
                            f.length,
                            0,
                            proof.block_index,
                            &[leaf_hash],
                            &proof.merkle_proof,
                        )
                    });
        }

        self.refresh_revocations().await?;
        self.check_access(&credentials, &peer_info)?;
        if let Some(probe) = rescue {
            credentials.check_probe_peer(probe, &peer_info, witness_signer)?;
        }
        let outcome = if ok { "pass" } else { "fail" }.to_string();
        let attest_bytes = canonical_json_bytes(&(
            DOMAIN_POS_WITNESS_ATTEST,
            identity.swarm_id_hex(),
            &challenge_id,
            &ih,
            &peer_info.member_id,
            &witness_id,
            identity.epoch_day,
            &piece_indices,
            wake_ms,
            burst_ms,
            deadline_ms,
            &outcome,
        ))
        .map_err(|e| MonarrError::Parse(format!("serialize PoS witness attestation: {e}")))?;
        let witness_sig_b64 = witness_signer.sign_b64(&attest_bytes);
        let row = PosChallengeOutcome {
            challenge_id,
            info_hash_v1: ih,
            seeder_id: peer_info.member_id.clone(),
            outcome,
            wake_ms,
            burst_ms,
            deadline_ms,
            witness_sig_b64,
        };
        if let Some(probe) = rescue {
            // A rescue observation must never also satisfy a request bounty.
            if !ok {
                return Err(transport_err("rescue service proof failed"));
            }
            let check = probe.attest(
                row,
                &piece_indices,
                &block_proofs,
                witness_signer,
                received_at,
            )?;
            can_send()?;
            return Ok(check);
        }
        let indices_json = serde_json::to_string(&piece_indices)
            .map_err(|e| MonarrError::Parse(format!("serialize piece indices: {e}")))?;
        let created_at = Utc::now().to_rfc3339();
        let epoch_day = i64::try_from(identity.epoch_day).unwrap_or(0);
        let cid_db = row.challenge_id.clone();
        let ih_db = row.info_hash_v1.clone();
        let seeder_db = peer_info.member_id.clone();
        let witness_db = witness_id.clone();
        let outcome_db = row.outcome.clone();
        let sig_db = row.witness_sig_b64.clone();

        self.swarm_db
            .call_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(db_err)?;
                credentials.check_governance(&tx)?;
                credentials.check_peer(&peer_info)?;
                tx.execute(
                    "INSERT INTO swarm_pos_journal(
                        challenge_id, info_hash_v1, seeder_id, witness_id, epoch_day,
                        phase1_wake_ms, phase2_burst_ms, rtt_p20_ms, deadline_ms,
                        block_indices_json, outcome, witness_sig_b64, created_at
                     ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)",
                    params![
                        cid_db,
                        ih_db,
                        seeder_db,
                        witness_db,
                        epoch_day,
                        i64::try_from(wake_ms).unwrap_or(i64::MAX),
                        i64::try_from(burst_ms).unwrap_or(i64::MAX),
                        i64::try_from(wake_ms.min(burst_ms)).unwrap_or(0),
                        i64::try_from(deadline_ms).unwrap_or(i64::MAX),
                        indices_json,
                        outcome_db,
                        sig_db,
                        created_at,
                    ],
                )
                .map_err(db_err)?;
                tx.commit().map_err(db_err)
            })
            .await?;

        Ok(observation::ResultKind::Journaled(row))
    }

    /// Re-hash local seed files via `open_seed_nofollow` and persist updated counts and state.
    pub async fn recheck_torrent(&self, info_hash_v1: &str) -> Result<(u32, u32, u64)> {
        let hash = validate_info_hash_v1(info_hash_v1)?;
        let (_, previous, _) = self.transfer_state(&hash).await?;
        self.recheck_generation(&hash, previous).await
    }

    pub(crate) async fn recheck_generation(
        &self,
        hash: &str,
        previous: String,
    ) -> Result<(u32, u32, u64)> {
        let (ih, meta) = self.load_metainfo(hash).await?;
        let (_, current, managed) = self.transfer_state(&ih).await?;
        if previous != current {
            return Err(MonarrError::Policy(
                "transfer changed during request".into(),
            ));
        }
        let key = ih.clone();
        let generation = Uuid::new_v4().simple().to_string();
        let next = generation.clone();
        let started = self.swarm_db.call_conn(move |conn| {
            conn.execute("UPDATE swarm_staged_torrents SET state='verifying', last_error=NULL,generation=?3
                WHERE info_hash_v1=?1 AND generation=?2 AND (SELECT cryo=0 FROM swarm_controls WHERE singleton=1)",
                params![key,previous,next]).map_err(db_err)
        }).await?;
        if started == 0 {
            return Err(MonarrError::Policy(
                "Transfer changed or sharing is frozen. Refresh before checking.".into(),
            ));
        }
        if let Some(binding) = managed {
            return self.recheck_managed(binding, meta, generation).await;
        }
        let seeds = self.paths.seeds_dir();
        let ih_scan = ih.clone();
        let meta_scan = meta.clone();
        let (bits, total_pieces, final_check) = tokio::task::spawn_blocking(move || {
            let (bits, total) = compute_local_bitfield(&seeds, &ih_scan, &meta_scan)?;
            let check = if total > 0 && count_set_bits(&bits, total) == total {
                verify_assembled_seed_files(&seeds, &ih_scan, &meta_scan)
            } else {
                Ok(())
            };
            Ok::<_, MonarrError>((bits, total, check))
        })
        .await
        .map_err(|_| transport_err("recheck scan aborted"))??;
        let verified = count_set_bits(&bits, total_pieces);
        let mut downloaded_bytes: u64 = 0;
        for idx in 0..total_pieces {
            if has_bit(&bits, idx) {
                downloaded_bytes = downloaded_bytes.saturating_add(expected_piece_len(&meta, idx));
            }
        }
        let ih_db = ih.clone();
        let problem = final_check.as_ref().err().map(|_| {
            "All pieces found, but the finished files could not be verified. Open Mycelium → File repairs to check whether they can be rebuilt."
        });
        let new_state = if problem.is_some() {
            "error"
        } else if total_pieces > 0 && verified == total_pieces {
            "seeding"
        } else {
            "paused"
        };
        let state_str = new_state.to_string();
        let updated = self
            .swarm_db
            .call_conn(move |conn| {
                conn.execute(
                    "UPDATE swarm_staged_torrents SET verified_pieces=?2, total_pieces=?3, downloaded_bytes=?4, state=?5, last_error=?6,verified_map=?7 WHERE info_hash_v1=?1 AND state='verifying' AND generation=?8",
                    params![
                        ih_db,
                        i64::from(verified),
                        i64::from(total_pieces),
                        i64::try_from(downloaded_bytes).unwrap_or(i64::MAX),
                        state_str,
                        problem,bits,generation,
                    ],
                )
                .map_err(db_err)
            })
            .await?;
        if updated != 1 {
            return Err(MonarrError::Policy(
                "The transfer changed during verification. Check its current state.".into(),
            ));
        }
        final_check?;
        Ok((verified, total_pieces, downloaded_bytes))
    }

    async fn update_transfer_progress(
        &self,
        info_hash_v1: &str,
        verified_pieces: u32,
        total_pieces: u32,
        downloaded_bytes: u64,
        generation: &str,
        bits: &[u8],
    ) -> Result<()> {
        let ih = info_hash_v1.to_string();
        let expected = generation.to_owned();
        let verified_map = bits.to_vec();
        self.swarm_db
            .call_conn(move |conn| {
                conn.execute(
                    "UPDATE swarm_staged_torrents SET verified_pieces=?2, total_pieces=?3, downloaded_bytes=?4, last_error=NULL, verified_map=?5 WHERE info_hash_v1=?1 AND generation=?6 AND state='downloading'",
                    params![
                        ih,
                        i64::from(verified_pieces),
                        i64::from(total_pieces),
                        i64::try_from(downloaded_bytes).unwrap_or(i64::MAX),verified_map,expected,
                    ],
                )
                .map_err(db_err)?;
                Ok(())
            })
            .await
    }

    async fn record_transfer_error(&self, info_hash_v1: &str, message: &str, generation: &str) {
        let expected = generation.to_string();
        let ih = info_hash_v1.to_string();
        let msg = message.chars().take(512).collect::<String>();
        let _ = self
            .swarm_db
            .call_conn(move |conn| {
                conn.execute(
                    "UPDATE swarm_staged_torrents SET last_error=?2 WHERE info_hash_v1=?1 AND generation=?3 AND state='downloading'",
                    params![ih, msg,expected],
                )
                .map_err(db_err)?;
                Ok(())
            })
            .await;
    }
}

fn format_subnet_bucket(prefix: SubnetPrefix) -> String {
    match prefix {
        SubnetPrefix::V4([a, b, c]) => format!("{a}.{b}.{c}.0/24"),
        SubnetPrefix::V6([a, b, c]) => format!("{a:x}:{b:x}:{c:x}::/48"),
    }
}

#[allow(clippy::too_many_arguments)]
fn pos_response_signing_bytes(
    swarm_id_hex: &str,
    challenge_id: &str,
    info_hash_v1: &str,
    piece_indices: &[u32],
    nonce_hex: &str,
    block_digests_hex: &[String],
    wake_ms: u64,
    burst_ms: u64,
    block_proofs: &[PosBlockProof],
) -> Result<Vec<u8>> {
    let proof_digests: Vec<String> = block_proofs
        .iter()
        .map(|p| hex::encode(Sha256::digest(&p.data)))
        .collect();
    canonical_json_bytes(&(
        DOMAIN_POS_RESPONSE,
        swarm_id_hex,
        challenge_id,
        info_hash_v1,
        piece_indices,
        nonce_hex,
        block_digests_hex,
        wake_ms,
        burst_ms,
        proof_digests,
    ))
    .map_err(|e| MonarrError::Parse(format!("serialize PosResponse transcript: {e}")))
}

pub(crate) fn has_bit(bits: &[u8], idx: u32) -> bool {
    let byte = (idx / 8) as usize;
    let mask = 1u8 << (7 - (idx % 8));
    bits.get(byte).is_some_and(|b| b & mask != 0)
}

fn set_bit(bits: &mut [u8], idx: u32) {
    let byte = (idx / 8) as usize;
    let mask = 1u8 << (7 - (idx % 8));
    if let Some(slot) = bits.get_mut(byte) {
        *slot |= mask;
    }
}

fn count_set_bits(bits: &[u8], total: u32) -> u32 {
    (0..total).filter(|&i| has_bit(bits, i)).count() as u32
}

fn compute_local_bitfield(
    seeds_dir: &Path,
    info_hash_v1: &str,
    meta: &TorrentMetainfo,
) -> Result<(Vec<u8>, u32)> {
    let total = u32::try_from(meta.pieces_v1.len())
        .map_err(|_| MonarrError::Policy("piece count overflow".into()))?;
    let mut bits = vec![0u8; (total as usize).div_ceil(8)];
    for idx in 0..total {
        // Check assembled seed files first, then verified `.parts/` fallback.
        let ok_assembled = read_piece_from_assembled(seeds_dir, info_hash_v1, meta, idx)
            .ok()
            .is_some_and(|buf| partial::verify(meta, idx, &buf).is_ok());
        if ok_assembled {
            set_bit(&mut bits, idx);
            continue;
        }
        let part_rel = Path::new(info_hash_v1)
            .join(".parts")
            .join(format!("{idx}.part"));
        let ok_part = open_seed_nofollow(seeds_dir, &part_rel)
            .and_then(|f| {
                let mut buf = Vec::new();
                f.take(expected_piece_len(meta, idx).saturating_add(1))
                    .read_to_end(&mut buf)?;
                Ok(buf)
            })
            .ok()
            .is_some_and(|buf| partial::verify(meta, idx, &buf).is_ok());
        if ok_part {
            set_bit(&mut bits, idx);
        }
    }
    Ok((bits, total))
}

fn read_piece_nofollow(
    seeds_dir: &Path,
    info_hash_v1: &str,
    meta: &TorrentMetainfo,
    piece_index: u32,
) -> Result<Vec<u8>> {
    if let Ok(data) = read_piece_from_assembled(seeds_dir, info_hash_v1, meta, piece_index) {
        if partial::verify(meta, piece_index, &data).is_ok() {
            return Ok(data);
        }
    }
    let part_rel = Path::new(info_hash_v1)
        .join(".parts")
        .join(format!("{piece_index}.part"));
    let f = open_seed_nofollow(seeds_dir, &part_rel)?;
    let mut buf = Vec::new();
    f.take(expected_piece_len(meta, piece_index).saturating_add(1))
        .read_to_end(&mut buf)?;
    partial::verify(meta, piece_index, &buf)?;
    Ok(buf)
}

fn read_piece_from_assembled(
    seeds_dir: &Path,
    info_hash_v1: &str,
    meta: &TorrentMetainfo,
    piece_index: u32,
) -> Result<Vec<u8>> {
    let total_pieces = u32::try_from(meta.pieces_v1.len())
        .map_err(|_| MonarrError::Policy("piece count overflow".into()))?;
    if piece_index >= total_pieces {
        return Err(MonarrError::Policy("piece_index out of range".into()));
    }
    let p_start = u64::from(piece_index)
        .checked_mul(meta.piece_length)
        .ok_or_else(|| MonarrError::Policy("piece offset overflow".into()))?;
    let p_len = expected_piece_len(meta, piece_index);
    let p_end = p_start.saturating_add(p_len);
    let mut out = Vec::with_capacity(p_len as usize);
    let mut cursor = 0u64;
    for f in &meta.files {
        let f_end = cursor.saturating_add(f.length);
        if f_end > p_start && cursor < p_end {
            let take_start = p_start.max(cursor) - cursor;
            let take_end = p_end.min(f_end) - cursor;
            let take_len = (take_end - take_start) as usize;
            if f.is_padding {
                out.resize(out.len() + take_len, 0u8);
            } else {
                let mut fd = partial::local_file(seeds_dir, info_hash_v1, f)?;
                fd.seek(SeekFrom::Start(take_start))?;
                let mut chunk = vec![0u8; take_len];
                fd.read_exact(&mut chunk)?;
                out.extend_from_slice(&chunk);
            }
        }
        cursor = f_end;
        if cursor >= p_end {
            break;
        }
    }
    if out.len() as u64 != p_len {
        return Err(transport_err("incomplete seed slice read"));
    }
    Ok(out)
}

fn ensure_safe_subdir_0700(root: &Path, rel: &Path) -> Result<PathBuf> {
    let mut cur = root.to_path_buf();
    ensure_dir_0700(&cur)?;
    for comp in rel.components() {
        match comp {
            Component::Normal(seg) => {
                cur.push(seg);
                if let Ok(meta) = fs::symlink_metadata(&cur) {
                    if meta.file_type().is_symlink() || !meta.is_dir() {
                        return Err(MonarrError::Policy(
                            "refusing symlink or non-directory inside seeds root".into(),
                        ));
                    }
                }
                ensure_dir_0700(&cur)?;
            }
            Component::CurDir => {}
            _ => {
                return Err(MonarrError::Policy(
                    "invalid path component inside seeds root".into(),
                ));
            }
        }
    }
    Ok(cur)
}

pub(crate) fn torrent_raw_info_sha256(bytes: &[u8]) -> Result<String> {
    let (_, raw_info_opt) = monarr_metainfo::bencode::decode_with_raw_info(bytes)
        .map_err(|_| MonarrError::Policy("invalid torrent bencode".into()))?;
    let raw_info = raw_info_opt.ok_or_else(|| MonarrError::Policy("missing info dict".into()))?;
    Ok(hex::encode(Sha256::digest(raw_info)))
}

// Complete piece coverage can come entirely from .parts. Only the final
// paths, exact lengths and file roots establish a usable seed.
pub(crate) fn verify_assembled_seed_files(
    seeds_dir: &Path,
    info_hash_v1: &str,
    meta: &TorrentMetainfo,
) -> Result<()> {
    // Stream BEP-52 Merkle root verification in bounded `piece_length` chunks.
    let pl = meta.piece_length as usize;
    let mut chunk_buf = vec![0u8; pl];
    for f in &meta.files {
        if f.is_padding {
            continue;
        }
        let target_rel = Path::new(info_hash_v1).join(&f.relative_path);
        let mut fd = open_seed_nofollow(seeds_dir, &target_rel)?;
        if fd.metadata()?.len() != f.length {
            return Err(transport_err("assembled seed file has the wrong length"));
        }
        if let Some(expected_root) = f.pieces_root {
            let got_root = if f.length <= meta.piece_length {
                let mut single = vec![0u8; f.length as usize];
                if !single.is_empty() {
                    fd.read_exact(&mut single)?;
                }
                compute_single_piece_file_merkle_root(&single)
            } else {
                let mut piece_hashes = Vec::new();
                loop {
                    let mut filled = 0usize;
                    while filled < pl {
                        let n = fd.read(&mut chunk_buf[filled..])?;
                        if n == 0 {
                            break;
                        }
                        filled += n;
                    }
                    if filled == 0 {
                        break;
                    }
                    piece_hashes.push(compute_piece_merkle_root(&chunk_buf[..filled], pl));
                }
                compute_file_merkle_root(&piece_hashes, pl)
            };
            if got_root != expected_root {
                return Err(MonarrError::Policy(format!(
                    "BEP-52 Merkle root verification failed for '{}'",
                    f.relative_path.display()
                )));
            }
        }
    }

    Ok(())
}
