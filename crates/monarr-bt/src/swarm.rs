use crate::bencode::decode_with_raw_info;
use crate::config::{BtNativeConfig, EncryptionMode, PrivateTrackerMode};
use crate::dials::BtTuningDials;
pub(crate) use crate::disk_recovery::DiskFaultState;
#[cfg(feature = "bt-public-discovery")]
use crate::metadata_exchange::{
    build_ut_metadata_response, encode_ut_metadata, parse_ut_metadata, MetadataAssembler,
    UtMetadataMessage, OUR_UT_METADATA_ID,
};
#[cfg(feature = "bt-public-discovery")]
use crate::metainfo::build_torrent_bytes_from_raw_info;
use crate::metainfo::{TorrentMetainfo, MAX_METADATA_SIZE};
use crate::mse::{
    accept_inbound as mse_accept_inbound, compute_req2, connect_outbound as mse_connect_outbound,
};
use crate::partfile::PartfileStore;
#[cfg(feature = "bt-public-discovery")]
use crate::pex::{
    encode_ext_handshake_with_caps, encode_ut_pex, parse_ext_handshake, parse_ut_pex,
    MAX_PEX_PEERS_PER_MSG, OUR_UT_PEX_ID,
};
#[cfg(feature = "bt-public-discovery")]
use crate::piece_picker::compute_piece_priorities;
use crate::piece_picker::{BlockOutcome, PiecePicker};
use crate::policy::{check_public_discovery_quarantine, SwarmPolicy};
pub use crate::rate::{BandwidthLimiter, DialRateLimiter, RateMeter};
#[cfg(feature = "bt-public-discovery")]
use crate::resume::save_torrent_bytes;
use crate::resume::{save_compact_state, torrent_file_path, CompactTorrentState};
pub use crate::schedulers::{AnnounceScheduler, ChokeScheduler, DialScheduler};
use crate::storage_io::{
    is_hash_mismatch_error, is_malformed_torrent_error, Bitfield, DiskIoEngine, PieceBufferPool,
    PieceMap,
};
use crate::telemetry::BtTelemetryCounters;
use crate::tracker::{
    announce_outcome_with_policy, redact_error_urls, shuffle_bep12_tiers, tracker_identity,
    AnnounceEvent, AnnounceOutcome, AnnounceParams, ParkedStop, PreparedAnnounce,
    TrackerHostHealth, TrackerRetryDirective, TrackerSession, PARKED_STOP_MAX_ATTEMPTS,
    SWITCH_MIN_FAILED_ROUNDS,
};
use crate::transport::{PeerStream, RawPeerStream};
use crate::utp::UtpMux;
use crate::wire::{decode_peer_client, Handshake, PeerMessage, BLOCK_SIZE};
use bytes::{Bytes, BytesMut};
use chrono::{DateTime, Utc};
use monarr_core::{
    EventBus, MonarrError, MonarrEvent, Result, TransferBackendKind, TransferContentLayout,
    TransferFilePriority, TransferPeerInfo, TransferState,
};
#[cfg(feature = "bt-public-discovery")]
use rand::seq::SliceRandom;
use reqwest::Client;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{
    AtomicBool, AtomicU16, AtomicU32, AtomicU64, AtomicU8, AtomicUsize, Ordering,
};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader, BufWriter};
use tokio::sync::{broadcast, mpsc, Notify};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

#[cfg(feature = "bt-public-discovery")]
const MIN_PIPELINE_DEPTH: usize = 48;
const MAX_PIPELINE_DEPTH: usize = 1024;
const STRIKES_BEFORE_BAN: u32 = 3;
const MAX_INBOUND_CONNS_PER_IP: usize = 4;
const MAX_CONCURRENT_INBOUND_HANDSHAKES: usize = 64;
pub const MAX_BANNED_IPS: usize = 10_000;
pub const BAN_TTL: Duration = Duration::from_secs(24 * 60 * 60);
const DEFAULT_UNNEGOTIATED_REQQ: u32 = 250;
const MIN_ADAPTIVE_REQQ: u32 = 16;
const MAX_WRITER_DRAIN_BATCH: usize = 8;
const WRITER_IO_TIMEOUT: Duration = Duration::from_secs(15);
const KEEPALIVE_IDLE_MS: u64 = 75_000;
const PEER_READ_TIMEOUT: Duration = Duration::from_secs(180);
const HAPPY_EYEBALLS_STAGGER: Duration = Duration::from_millis(200);
const MIN_MSE_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(3);
const SNUB_IDLE_MS: u64 = 60_000;

pub(crate) fn redact_error_urls_pub(msg: &str) -> String {
    redact_error_urls(msg)
}

pub(crate) fn is_vpn_kill_switch_error(err: &MonarrError) -> bool {
    err.to_string()
        .to_ascii_lowercase()
        .contains("vpn kill-switch")
}

pub(crate) fn encode_transfer_state(st: TransferState) -> u8 {
    match st {
        TransferState::Queued => 0,
        TransferState::Checking => 1,
        TransferState::FetchingMetadata => 2,
        TransferState::Downloading => 3,
        TransferState::Seeding => 4,
        TransferState::Paused => 5,
        TransferState::Completed => 6,
        TransferState::Error => 7,
    }
}

pub(crate) fn decode_transfer_state(code: u8) -> TransferState {
    match code {
        0 => TransferState::Queued,
        1 => TransferState::Checking,
        2 => TransferState::FetchingMetadata,
        3 => TransferState::Downloading,
        4 => TransferState::Seeding,
        5 => TransferState::Paused,
        6 => TransferState::Completed,
        _ => TransferState::Error,
    }
}

#[derive(Debug, Clone, Copy)]
enum CandidateInsertMode {
    Back,
    Front,
    #[cfg_attr(not(feature = "bt-public-discovery"), allow(dead_code))]
    DhtInterleave(usize),
}

/// Bounded LRU + TTL IP ban table (`MAX_BANNED_IPS` cap, `BAN_TTL` expiry).
#[derive(Debug, Default)]
pub struct BannedIpMap {
    entries: HashMap<IpAddr, Instant>,
    order: VecDeque<(IpAddr, Instant)>,
}

impl BannedIpMap {
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn contains(&self, ip: &IpAddr) -> bool {
        self.entries
            .get(ip)
            .is_some_and(|&ts| ts.elapsed() < BAN_TTL)
    }

    pub fn contains_at(&mut self, ip: &IpAddr, now: Instant) -> bool {
        let Some(&ts) = self.entries.get(ip) else {
            return false;
        };
        if now.saturating_duration_since(ts) >= BAN_TTL {
            self.entries.remove(ip);
            return false;
        }
        true
    }

    pub fn insert(&mut self, ip: IpAddr) {
        self.insert_at(ip, Instant::now());
    }

    pub fn insert_at(&mut self, ip: IpAddr, now: Instant) {
        self.prune_expired_at(now);
        self.entries.insert(ip, now);
        self.order.push_back((ip, now));
        while self.entries.len() > MAX_BANNED_IPS {
            let Some((old_ip, old_ts)) = self.order.pop_front() else {
                break;
            };
            if self.entries.get(&old_ip) == Some(&old_ts) {
                self.entries.remove(&old_ip);
            }
        }
        if self.order.len() > MAX_BANNED_IPS.saturating_mul(2) {
            let mut items: Vec<(IpAddr, Instant)> =
                self.entries.iter().map(|(&k, &v)| (k, v)).collect();
            items.sort_by_key(|&(_, ts)| ts);
            self.order = items.into_iter().collect();
        }
    }

    pub fn prune_expired_at(&mut self, now: Instant) {
        while let Some(&(front_ip, front_ts)) = self.order.front() {
            if now.saturating_duration_since(front_ts) < BAN_TTL {
                break;
            }
            self.order.pop_front();
            if self.entries.get(&front_ip) == Some(&front_ts) {
                self.entries.remove(&front_ip);
            }
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ParoleAssignment {
    pub current_peer: u64,
    pub remaining_suspects: VecDeque<u64>,
    pub original_contributors: Vec<(u64, IpAddr)>,
}

#[derive(Debug, Default)]
pub(crate) struct ParoleState {
    pub active: HashMap<u32, ParoleAssignment>,
    pub ip_suspicion: HashMap<IpAddr, u32>,
}

#[derive(Debug)]
pub(crate) struct OutboundWireItem {
    pub msg: PeerMessage,
    pub upload_payload_bytes: u64,
}

impl OutboundWireItem {
    fn control(msg: PeerMessage) -> Self {
        Self {
            msg,
            upload_payload_bytes: 0,
        }
    }

    fn piece(index: u32, begin: u32, block: Bytes) -> Self {
        let sz = block.len() as u64;
        Self {
            msg: PeerMessage::Piece {
                index,
                begin,
                block,
            },
            upload_payload_bytes: sz,
        }
    }
}

#[derive(Clone)]
pub(crate) struct PeerHotState {
    dl_meter: Arc<RateMeter>,
    peer_reqq: Arc<AtomicU32>,
    last_block_rx_ms: Arc<AtomicU64>,
    downloaded: Arc<AtomicU64>,
    in_flight_blocks: Arc<AtomicU32>,
    connect_rtt_ms: Option<u32>,
    ewma_rtt_ms: Option<f64>,
    peer_choking: bool,
    choked_since: Option<Instant>,
}

impl PeerHotState {
    fn record_block_rtt(&mut self, rtt_ms: f64) {
        let clamped = rtt_ms.clamp(5.0, 5000.0);
        self.ewma_rtt_ms = Some(match self.ewma_rtt_ms {
            Some(prev) => prev * 0.875 + clamped * 0.125,
            None => clamped,
        });
    }

    fn effective_rtt_ms(&self) -> f64 {
        self.ewma_rtt_ms
            .unwrap_or_else(|| f64::from(self.connect_rtt_ms.unwrap_or(150)))
    }

    fn backoff_reqq(&self, current_in_flight: usize) {
        let cur = self.peer_reqq.load(Ordering::Relaxed);
        // Never increase a small queue explicitly advertised by the peer.
        let floor = MIN_ADAPTIVE_REQQ.min(cur);
        let shrunk = ((cur.saturating_mul(3)) / 4).max(floor);
        let target = if current_in_flight > 0 {
            shrunk.min((current_in_flight as u32).max(floor))
        } else {
            shrunk
        };
        self.peer_reqq.store(target, Ordering::Relaxed);
    }
}

/// Compute BDP-scaled per-peer pipeline target depth using EWMA RTT (`2.5 * rtt` clamped to
/// `[150ms, 1500ms]`). Returns `(target_depth, clamped_by_reqq)`.
pub(crate) fn compute_bdp_target_depth(
    rate_bps: u64,
    ewma_rtt_ms: f64,
    min_depth: u64,
    max_cap: u64,
) -> (usize, bool) {
    let window_ms = (2.5 * ewma_rtt_ms).clamp(150.0, 1500.0);
    let raw_depth = (((rate_bps as f64) * window_ms) / 1000.0 / (BLOCK_SIZE as f64)) as u64;
    let clamped = raw_depth > max_cap;
    let eff_min = min_depth.min(max_cap);
    (raw_depth.clamp(eff_min, max_cap) as usize, clamped)
}

#[cfg(feature = "bt-public-discovery")]
pub struct MetadataFetchState {
    pub assembler: MetadataAssembler,
    pub trackers: Vec<String>,
    pub in_flight: HashMap<u32, (u64 /*peer_key*/, Instant)>,
    pub rejected_by: HashMap<u32, HashSet<u64>>,
    pub started_at: Instant,
    pub reset_count: u32,
    pub _permit: Option<tokio::sync::OwnedSemaphorePermit>,
}

#[derive(Debug, Clone)]
enum PendingPeerBitfield {
    Bitfield(Vec<u8>),
    HaveAll,
    HaveNone,
}

pub(crate) type PendingUploadMap = HashMap<(u32, u32), (u32, CancellationToken)>;
pub(crate) type MseReq2Map = HashMap<[u8; 20], [u8; 20]>;

#[derive(Clone)]
pub(crate) struct PeerHandle {
    pub key: u64,
    pub addr: SocketAddr,
    pub client: String,
    pub connection_label: String,
    pub peer_bf: Bitfield,
    pub am_choking: bool,
    pub am_interested: bool,
    pub peer_choking: bool,
    pub peer_interested: bool,
    pub peer_supports_fast: bool,
    pub unchoked_since: Option<Instant>,
    pub downloaded_from_peer: Arc<AtomicU64>,
    pub uploaded_to_peer: u64,
    pub dl_meter: Arc<RateMeter>,
    pub ul_meter: Arc<RateMeter>,
    #[cfg_attr(not(feature = "bt-public-discovery"), allow(dead_code))]
    pub peer_reqq: Arc<AtomicU32>,
    #[cfg_attr(not(feature = "bt-public-discovery"), allow(dead_code))]
    pub peer_ut_pex_id: Arc<AtomicU8>,
    #[cfg_attr(not(feature = "bt-public-discovery"), allow(dead_code))]
    pub peer_ut_metadata_id: Arc<AtomicU8>,
    pub last_block_rx_ms: Arc<AtomicU64>,
    pub connected_at_ms: u64,
    pub is_inbound: bool,
    pub connect_rtt_ms: Option<u32>,
    pub have_rx_count: Arc<AtomicU64>,
    pub pending_uploads: Arc<Mutex<PendingUploadMap>>,
    pub ctrl_tx: mpsc::Sender<OutboundWireItem>,
    pub cancel: CancellationToken,
}

/// Runtime state for one managed BitTorrent transfer.
///
/// ## Strict 4-Domain Lock Ordering Invariant
/// Whenever multiple locks on a `TorrentRuntimeEntry` must be held simultaneously, callers
/// MUST strictly obey the ascending domain order below (NEVER acquire a lower-numbered domain
/// lock while holding a higher-numbered domain lock):
/// 1. **Domain 1 — Meta / Lifecycle**: `metainfo`, `policy`, `pieces_v1`, `piece_map`,
///    `save_path`, `state`, `disk_fault`.
/// 2. **Domain 2 — Swarm / Peers**: `peers`, `peer_candidates`, `known_peers`, `parole`.
/// 3. **Domain 3 — Picker / Super-Seed**: `picker`, `super_seed_offered`, `super_seed_confirmed`.
///    (In particular, `peers` MUST NEVER be acquired while holding `picker`.)
/// 4. **Domain 4 — Tracker / Persistence / Ops**: `tracker`, `tracker_status`, `category`,
///    `tags`, `completed_at`, `last_state_save`, `last_activity_at`, `have_tx`, etc.
pub struct TorrentRuntimeEntry {
    // Only set by the startup verifier. Never sample files on a periodic save.
    pub(crate) verified_layout: OnceLock<String>,
    pub(crate) resume_requires_recheck: AtomicBool,
    // --- Domain 1: Meta / Lifecycle ---
    pub metainfo: std::sync::RwLock<Arc<TorrentMetainfo>>,
    pub policy: std::sync::RwLock<SwarmPolicy>,
    /// Shared SHA-1 piece hash table (shared with `PieceMap::pieces_v1`, eliminating 2x hash
    /// duplication, and dropped to `None` on cold 100% seeds when `torrents/{hash}.torrent`
    /// exists on disk; reloaded lazily on `Recheck`).
    pub pieces_v1: std::sync::RwLock<Option<Arc<[[u8; 20]]>>>,
    pub raw_info_bytes: Mutex<Option<Vec<u8>>>,
    pub piece_map: std::sync::RwLock<Arc<PieceMap>>,
    pub save_path: std::sync::RwLock<PathBuf>,
    pub state: Mutex<TransferState>,
    state_code: AtomicU8,
    total_size_bytes: AtomicU64,
    /// Local storage fault bookkeeping (see `SwarmCoordinator::on_piece_write_failed`).
    pub(crate) disk_fault: Mutex<DiskFaultState>,

    // --- Domain 2: Swarm / Peers ---
    pub(crate) peers: Mutex<HashMap<u64, PeerHandle>>,
    connected_peers_count: AtomicUsize,
    pub peer_candidates: Mutex<VecDeque<SocketAddr>>,
    pub known_peers: Mutex<HashMap<SocketAddr, (Option<Instant>, u32)>>,
    pub(crate) parole: Mutex<ParoleState>,

    // --- Domain 3: Picker / Super-Seed ---
    pub picker: Mutex<PiecePicker>,
    pub super_seed_offered: Mutex<HashMap<u64, u32>>,
    pub super_seed_confirmed: Mutex<HashMap<u32, u64>>,

    // --- Domain 4: Tracker / Persistence / Ops ---
    pub tracker: Mutex<TrackerSession>,
    pub tracker_status: Mutex<Option<String>>,
    pub category: Mutex<Option<String>>,
    pub tags: Mutex<Vec<String>>,
    pub downloaded_bytes: AtomicU64,
    pub uploaded_bytes: AtomicU64,
    pub seed_time_secs: AtomicU64,
    pub added_at: DateTime<Utc>,
    pub completed_at: Mutex<Option<DateTime<Utc>>>,
    pub dl_limit: Arc<BandwidthLimiter>,
    pub ul_limit: Arc<BandwidthLimiter>,
    pub dl_meter: Arc<RateMeter>,
    pub ul_meter: Arc<RateMeter>,
    /// Lazy piece-completion broadcast channel (`None` for 100% complete cold seeds).
    pub have_tx: Mutex<Option<broadcast::Sender<u32>>>,
    pub swarm_cancel: Mutex<Option<CancellationToken>>,
    pub recheck_cancel: Mutex<Option<CancellationToken>>,
    pub last_state_save: Mutex<Option<Instant>>,
    pub last_hillclimb_at: Mutex<Option<Instant>>,
    pub last_dead_sweep_at: Mutex<Option<Instant>>,
    pub dial_notify: Arc<Notify>,
    dial_scheduler_wake: OnceLock<Arc<Notify>>,
    pub metadata_ready_notify: Arc<Notify>,
    pub piece_slot_notify: Arc<Notify>,
    pub piece_buf_pool: Arc<PieceBufferPool>,
    pub files_deleted: Arc<std::sync::RwLock<bool>>,
    pub lifecycle_epoch: AtomicU64,
    pub announce_lock: Arc<tokio::sync::Mutex<()>>,
    pub pending_stop_cancel: Mutex<Option<CancellationToken>>,
    #[cfg(feature = "bt-public-discovery")]
    pub metadata_fetch: Mutex<Option<MetadataFetchState>>,
    pub content_layout: Mutex<TransferContentLayout>,
    pub auto_tmm: AtomicBool,
    pub force_start: AtomicBool,
    pub sequential_download: AtomicBool,
    pub first_last_piece_prio: AtomicBool,
    pub super_seeding: AtomicBool,
    pub queue_position: AtomicU32,
    pub ratio_limit: Mutex<Option<f64>>,
    pub seeding_time_limit_mins: Mutex<Option<i64>>,
    pub inactive_seeding_time_limit_mins: Mutex<Option<i64>>,
    pub inactive_seeding_secs: AtomicU64,
    pub last_activity_at: Mutex<Option<DateTime<Utc>>>,
    pub file_priorities: Mutex<Vec<TransferFilePriority>>,
    file_priorities_cache: Mutex<Arc<[TransferFilePriority]>>,
    pub initial_file_priorities: Mutex<Option<BTreeMap<usize, TransferFilePriority>>>,
    pub start_paused_after_metadata: AtomicBool,
    pub is_moving: AtomicBool,
    pub missing_files: AtomicBool,
    /// Dirty flag for periodic resume-state persistence (only dirty entries are flushed every 5m).
    pub dirty: AtomicBool,
    /// True once `torrents/{hash}.torrent` is known to exist on disk, allowing `to_compact_state`
    /// to omit `metainfo_fallback` without cloning `TorrentMetainfo` and allowing cold seeds to
    /// drop in-memory `pieces_v1`.
    pub has_torrent_file: AtomicBool,
    pub epoch: Instant,
    next_peer_key: AtomicU64,
}

impl TorrentRuntimeEntry {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        mut metainfo: TorrentMetainfo,
        policy: SwarmPolicy,
        save_path: PathBuf,
        category: Option<String>,
        tags: Vec<String>,
        state: TransferState,
        bitfield: Bitfield,
        downloaded_bytes: u64,
        uploaded_bytes: u64,
        seed_time_secs: u64,
        tracker_status: Option<String>,
        added_at: DateTime<Utc>,
        completed_at: Option<DateTime<Utc>>,
        dl_limit_bps: i64,
        ul_limit_bps: i64,
        completed_sent: bool,
    ) -> Self {
        let total_size = metainfo.total_size;
        let file_count = metainfo.files.len();
        // Move `pieces_v1` once into a shared `Arc<[[u8; 20]]>` referenced by both `PieceMap`
        // and `TorrentRuntimeEntry` (eliminating 2x hash duplication).
        let shared_pieces_v1: Arc<[[u8; 20]]> =
            Arc::from(std::mem::take(&mut metainfo.pieces_v1).into_boxed_slice());
        let pieces_v1_opt = (!shared_pieces_v1.is_empty()).then(|| Arc::clone(&shared_pieces_v1));
        let piece_map = Arc::new(PieceMap::from_metainfo_with_layout_and_pieces(
            &metainfo,
            &save_path,
            TransferContentLayout::Original,
            Some(shared_pieces_v1),
        ));
        let picker = PiecePicker::new(bitfield, &piece_map);
        Self {
            metainfo: std::sync::RwLock::new(Arc::new(metainfo)),
            policy: std::sync::RwLock::new(policy),
            pieces_v1: std::sync::RwLock::new(pieces_v1_opt),
            raw_info_bytes: Mutex::new(None),
            piece_map: std::sync::RwLock::new(piece_map),
            save_path: std::sync::RwLock::new(save_path),
            state: Mutex::new(state),
            state_code: AtomicU8::new(encode_transfer_state(state)),
            total_size_bytes: AtomicU64::new(total_size),
            disk_fault: Mutex::new(DiskFaultState::default()),
            peers: Mutex::new(HashMap::new()),
            connected_peers_count: AtomicUsize::new(0),
            peer_candidates: Mutex::new(VecDeque::new()),
            known_peers: Mutex::new(HashMap::new()),
            parole: Mutex::new(ParoleState::default()),
            picker: Mutex::new(picker),
            super_seed_offered: Mutex::new(HashMap::new()),
            super_seed_confirmed: Mutex::new(HashMap::new()),
            tracker: Mutex::new(TrackerSession::new(completed_sent)),
            tracker_status: Mutex::new(tracker_status),
            category: Mutex::new(category),
            tags: Mutex::new(tags),
            downloaded_bytes: AtomicU64::new(downloaded_bytes),
            uploaded_bytes: AtomicU64::new(uploaded_bytes),
            seed_time_secs: AtomicU64::new(seed_time_secs),
            added_at,
            completed_at: Mutex::new(completed_at),
            dl_limit: Arc::new(BandwidthLimiter::new(dl_limit_bps.max(0) as u64)),
            ul_limit: Arc::new(BandwidthLimiter::new(ul_limit_bps.max(0) as u64)),
            dl_meter: Arc::new(RateMeter::new()),
            ul_meter: Arc::new(RateMeter::new()),
            have_tx: Mutex::new(None),
            swarm_cancel: Mutex::new(None),
            recheck_cancel: Mutex::new(None),
            last_state_save: Mutex::new(None),
            last_hillclimb_at: Mutex::new(None),
            last_dead_sweep_at: Mutex::new(None),
            dial_notify: Arc::new(Notify::new()),
            dial_scheduler_wake: OnceLock::new(),
            verified_layout: OnceLock::new(),
            resume_requires_recheck: AtomicBool::new(false),
            metadata_ready_notify: Arc::new(Notify::new()),
            piece_slot_notify: Arc::new(Notify::new()),
            piece_buf_pool: Arc::new(PieceBufferPool::with_byte_cap(8, 32 * 1024 * 1024)),
            files_deleted: Arc::new(std::sync::RwLock::new(false)),
            lifecycle_epoch: AtomicU64::new(0),
            announce_lock: Arc::new(tokio::sync::Mutex::new(())),
            pending_stop_cancel: Mutex::new(None),
            #[cfg(feature = "bt-public-discovery")]
            metadata_fetch: Mutex::new(None),
            content_layout: Mutex::new(TransferContentLayout::Original),
            auto_tmm: AtomicBool::new(false),
            force_start: AtomicBool::new(false),
            sequential_download: AtomicBool::new(false),
            first_last_piece_prio: AtomicBool::new(false),
            super_seeding: AtomicBool::new(false),
            queue_position: AtomicU32::new(0),
            ratio_limit: Mutex::new(None),
            seeding_time_limit_mins: Mutex::new(None),
            inactive_seeding_time_limit_mins: Mutex::new(None),
            inactive_seeding_secs: AtomicU64::new(0),
            last_activity_at: Mutex::new(None),
            file_priorities: Mutex::new(vec![TransferFilePriority::Normal; file_count]),
            file_priorities_cache: Mutex::new(Arc::from(vec![
                TransferFilePriority::Normal;
                file_count
            ])),
            initial_file_priorities: Mutex::new(None),
            start_paused_after_metadata: AtomicBool::new(false),
            is_moving: AtomicBool::new(false),
            missing_files: AtomicBool::new(false),
            dirty: AtomicBool::new(false),
            has_torrent_file: AtomicBool::new(false),
            epoch: Instant::now(),
            next_peer_key: AtomicU64::new(1),
        }
    }

    pub fn sync_state_atomic(&self, st: TransferState) {
        self.state_code
            .store(encode_transfer_state(st), Ordering::Release);
    }

    /// Lock-free state read used by O(1) summary snapshots and centralized schedulers.
    pub fn fast_state(&self) -> TransferState {
        decode_transfer_state(self.state_code.load(Ordering::Acquire))
    }

    pub fn connected_peers_count(&self) -> usize {
        self.connected_peers_count.load(Ordering::Acquire)
    }

    pub(crate) fn set_connected_peers_count(&self, count: usize) {
        self.connected_peers_count.store(count, Ordering::Release);
    }

    pub fn total_size_bytes(&self) -> u64 {
        self.total_size_bytes.load(Ordering::Acquire)
    }

    #[cfg(feature = "bt-public-discovery")]
    pub(crate) fn set_total_size_bytes(&self, total_size: u64) {
        self.total_size_bytes.store(total_size, Ordering::Release);
    }

    pub fn total_piece_count(&self) -> usize {
        self.piece_map_arc().piece_count
    }

    // A finished file selection and a cached byte count are both insufficient
    // to claim the whole torrent. The picker also survives cold seed compaction.
    pub(crate) fn tracker_bytes_left(&self, total: u64) -> u64 {
        let count = self.total_piece_count();
        if total == 0 || count == 0 || self.missing_files.load(Ordering::Acquire) {
            return total.max(1);
        }
        let Ok(pk) = self.picker.lock() else {
            return total;
        };
        if pk.have().piece_count() != count {
            return total;
        }
        // Piece writes and invalidations update this count under the picker
        // lock. A normal partial transfer or compact seed needs no scan.
        let cached = self.downloaded_bytes.load(Ordering::Acquire);
        if cached < total {
            return total - cached;
        }
        if pk.is_compacted() || pk.is_complete() {
            return 0;
        }
        // A stale full count must never override a partial bitfield.
        total.saturating_sub(pk.verified_bytes()).max(1)
    }

    pub fn pieces_v1_arc(&self) -> Option<Arc<[[u8; 20]]>> {
        self.pieces_v1.read().ok().and_then(|g| g.clone())
    }

    pub fn mark_dirty(&self) {
        self.dirty.store(true, Ordering::Release);
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty.load(Ordering::Acquire)
    }

    pub fn take_dirty(&self) -> bool {
        self.dirty.swap(false, Ordering::AcqRel)
    }

    pub fn has_have_tx(&self) -> bool {
        self.have_tx.lock().is_ok_and(|g| g.is_some())
    }

    /// Subscribe lazily to piece-completion notifications; returns `None` for 100% complete
    /// cold seeds so zero broadcast channel buffers are allocated for seeding torrents.
    pub fn subscribe_have(&self) -> Option<broadcast::Receiver<u32>> {
        let is_complete = self
            .picker
            .lock()
            .is_ok_and(|pk| pk.is_complete() && pk.have().piece_count() > 0);
        if is_complete {
            return None;
        }
        let mut g = self.have_tx.lock().ok()?;
        let tx = g.get_or_insert_with(|| broadcast::channel(512).0);
        Some(tx.subscribe())
    }

    pub fn broadcast_have(&self, piece_idx: u32) {
        if let Ok(g) = self.have_tx.lock() {
            if let Some(ref tx) = *g {
                let _ = tx.send(piece_idx);
            }
        }
    }

    pub(crate) fn attach_dial_wake(&self, wake: Arc<Notify>) {
        let _ = self.dial_scheduler_wake.set(wake);
    }

    pub fn notify_dial(&self) {
        self.dial_notify.notify_one();
        if let Some(w) = self.dial_scheduler_wake.get() {
            w.notify_one();
        }
    }

    /// Compact a 100% complete seeding torrent to `< 2 KiB` RAM by dropping `PiecePicker`
    /// working vectors, lazy `have_tx`, discovery queues, and (when `torrents/{hash}.torrent`
    /// exists on disk) the in-memory `pieces_v1` hash table and `raw_info_bytes`.
    pub fn compact_for_cold_seeding(&self, resume_dir: &Path) -> bool {
        if self.current_state() != TransferState::Seeding
            || self.super_seeding.load(Ordering::Relaxed)
        {
            return false;
        }
        let compacted_picker = self
            .picker
            .lock()
            .is_ok_and(|mut pk| pk.compact_for_seeding());
        if !compacted_picker {
            return false;
        }
        if let Ok(mut tx) = self.have_tx.lock() {
            *tx = None;
        }
        if let Ok(mut q) = self.peer_candidates.lock() {
            q.clear();
            q.shrink_to_fit();
        }
        if let Ok(mut km) = self.known_peers.lock() {
            km.clear();
            km.shrink_to_fit();
        }
        let hash = self.metainfo_arc().info_hash_v1_hex.clone();
        let has_file = self.has_torrent_file.load(Ordering::Acquire)
            || torrent_file_path(resume_dir, &hash).exists();
        if has_file {
            self.has_torrent_file.store(true, Ordering::Release);
            if let Ok(mut raw) = self.raw_info_bytes.lock() {
                *raw = None;
            }
            if let Ok(mut pv1) = self.pieces_v1.write() {
                *pv1 = None;
            }
            if let Ok(mut pm) = self.piece_map.write() {
                if !pm.pieces_v1.is_empty() {
                    pm.remember_metainfo(torrent_file_path(resume_dir, &hash));
                    *pm = Arc::new(pm.without_pieces_v1());
                }
            }
        }
        true
    }

    /// Lazily reload `pieces_v1` from `torrents/{hash}.torrent` when a compacted seed enters
    /// `Recheck` or otherwise needs SHA-1 piece hashes for verification.
    pub fn ensure_pieces_v1_loaded(&self, resume_dir: &Path) -> Result<Arc<PieceMap>> {
        let cur_map = self.piece_map_arc();
        if cur_map.is_pure_v2 || !cur_map.pieces_v1.is_empty() || cur_map.piece_count == 0 {
            return Ok(cur_map);
        }
        if let Some(existing) = self.pieces_v1_arc() {
            if !existing.is_empty() {
                if existing.len() != cur_map.piece_count {
                    return Err(MonarrError::Storage("cached piece count mismatch".into()));
                }
                let updated = Arc::new(cur_map.with_pieces_v1(existing));
                if let Ok(mut pm) = self.piece_map.write() {
                    *pm = Arc::clone(&updated);
                }
                return Ok(updated);
            }
        }
        let expected = self.metainfo_arc();
        let path =
            crate::resume::checked_torrent_file_path(resume_dir, &expected.info_hash_v1_hex)?;
        let raw = std::fs::read(&path).map_err(|e| {
            MonarrError::Storage(format!(
                "failed to reload torrent hashes from {}: {e}",
                path.display()
            ))
        })?;
        let parsed = TorrentMetainfo::from_bytes(&raw)?;
        // Tracker URLs can change. The cached job still pins the original
        // info dictionary and piece geometry before either cache is updated.
        if parsed.info_hash_v1 != expected.info_hash_v1
            || parsed.info_hash_v2 != expected.info_hash_v2
            || parsed.pieces_v1.len() != cur_map.piece_count
            || parsed.piece_length != cur_map.piece_length
            || parsed.total_size != cur_map.total_size
        {
            return Err(MonarrError::Storage(
                "reloaded torrent does not match the original seed".into(),
            ));
        }
        let shared: Arc<[[u8; 20]]> = Arc::from(parsed.pieces_v1.into_boxed_slice());
        if let Ok(mut pv1) = self.pieces_v1.write() {
            *pv1 = Some(Arc::clone(&shared));
        }
        let updated = Arc::new(cur_map.with_pieces_v1(shared));
        if let Ok(mut pm) = self.piece_map.write() {
            *pm = Arc::clone(&updated);
        }
        Ok(updated)
    }

    pub fn metainfo_arc(&self) -> Arc<TorrentMetainfo> {
        self.metainfo
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn policy(&self) -> SwarmPolicy {
        *self.policy.read().unwrap_or_else(|e| e.into_inner())
    }

    pub fn piece_map_arc(&self) -> Arc<PieceMap> {
        self.piece_map
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn save_path_buf(&self) -> PathBuf {
        self.save_path
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn is_fetching_metadata(&self) -> bool {
        #[cfg(feature = "bt-public-discovery")]
        {
            self.metadata_fetch
                .lock()
                .map(|g| g.is_some())
                .unwrap_or(false)
        }
        #[cfg(not(feature = "bt-public-discovery"))]
        {
            false
        }
    }

    pub fn content_layout_val(&self) -> TransferContentLayout {
        self.content_layout
            .lock()
            .map(|g| *g)
            .unwrap_or(TransferContentLayout::Original)
    }

    pub fn file_priorities_vec(&self) -> Vec<TransferFilePriority> {
        self.file_priorities
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    /// Return a shared `Arc<[TransferFilePriority]>` snapshot without cloning the underlying `Vec`
    /// on the upload hot path unless priorities actually changed.
    pub fn file_priorities_arc(&self) -> Arc<[TransferFilePriority]> {
        let Ok(raw) = self.file_priorities.lock() else {
            return Arc::from([]);
        };
        if let Ok(mut cache) = self.file_priorities_cache.lock() {
            if cache.as_ref() != raw.as_slice() {
                *cache = Arc::from(raw.as_slice());
            }
            return Arc::clone(&cache);
        }
        Arc::from(raw.as_slice())
    }

    pub fn touch_activity(&self) {
        if let Ok(mut g) = self.last_activity_at.lock() {
            *g = Some(Utc::now());
        }
    }

    pub fn with_piece_buf_pool(mut self, pool: Arc<PieceBufferPool>) -> Self {
        self.piece_buf_pool = pool;
        self
    }

    pub fn advance_lifecycle_epoch(&self) -> u64 {
        if let Ok(mut g) = self.recheck_cancel.lock() {
            if let Some(tok) = g.take() {
                tok.cancel();
            }
        }
        self.lifecycle_epoch.fetch_add(1, Ordering::AcqRel) + 1
    }

    pub fn cancel_pending_stop(&self) {
        if let Ok(mut g) = self.pending_stop_cancel.lock() {
            if let Some(tok) = g.take() {
                tok.cancel();
            }
        }
    }

    pub fn current_state(&self) -> TransferState {
        self.state
            .lock()
            .map(|g| *g)
            .unwrap_or(TransferState::Error)
    }

    pub fn set_raw_info_from_torrent_bytes(&self, raw_torrent: &[u8]) {
        if let Ok((_, Some(raw_info))) = decode_with_raw_info(raw_torrent) {
            if !raw_info.is_empty() && raw_info.len() <= MAX_METADATA_SIZE {
                if let Ok(mut guard) = self.raw_info_bytes.lock() {
                    *guard = Some(raw_info.to_vec());
                }
            }
        }
    }

    pub fn to_compact_state(&self) -> CompactTorrentState {
        let meta = self.metainfo_arc();
        let count = self.total_piece_count();
        let state = self.current_state();
        let (state, bitfield_hex, downloaded_bytes) = match self.picker.lock() {
            Ok(pk) if pk.have().piece_count() == count => (
                state,
                pk.have().to_hex(),
                self.downloaded_bytes.load(Ordering::Acquire),
            ),
            // Empty hex is a legacy shortcut for a full seed on resume. Persist
            // explicit missing pieces and require a recheck before sharing.
            _ => (TransferState::Error, Bitfield::new(count).to_hex(), 0),
        };
        let completed_sent = self
            .tracker
            .lock()
            .map(|t| t.completed_sent)
            .unwrap_or(false);
        let metainfo_fallback = if self.has_torrent_file.load(Ordering::Acquire) {
            None
        } else {
            let mut m = (*meta).clone();
            if m.pieces_v1.is_empty() {
                if let Some(pv1) = self.pieces_v1_arc() {
                    m.pieces_v1 = pv1.to_vec();
                }
            }
            Some(m)
        };
        CompactTorrentState {
            info_hash: meta.info_hash_v1_hex.clone(),
            save_path: self.save_path_buf(),
            category: self.category.lock().ok().and_then(|g| g.clone()),
            tags: self.tags.lock().map(|g| g.clone()).unwrap_or_default(),
            state,
            verified_bitfield_hex: bitfield_hex,
            verified_layout: self.verified_layout.get().cloned(),
            resume_requires_recheck: self.resume_requires_recheck.load(Ordering::Acquire),
            downloaded_bytes,
            uploaded_bytes: self.uploaded_bytes.load(Ordering::Relaxed),
            seed_time_secs: self.seed_time_secs.load(Ordering::Relaxed),
            tracker_status: self.tracker_status.lock().ok().and_then(|g| g.clone()),
            added_at: self.added_at,
            completed_at: self.completed_at.lock().ok().and_then(|g| *g),
            download_limit_bps: self.dl_limit.limit_bps() as i64,
            upload_limit_bps: self.ul_limit.limit_bps() as i64,
            completed_sent,
            content_layout: self.content_layout_val(),
            auto_tmm: self.auto_tmm.load(Ordering::Relaxed),
            force_start: self.force_start.load(Ordering::Relaxed),
            sequential_download: self.sequential_download.load(Ordering::Relaxed),
            first_last_piece_prio: self.first_last_piece_prio.load(Ordering::Relaxed),
            super_seeding: self.super_seeding.load(Ordering::Relaxed),
            queue_position: self.queue_position.load(Ordering::Relaxed),
            ratio_limit: self.ratio_limit.lock().ok().and_then(|g| *g),
            seeding_time_limit_mins: self.seeding_time_limit_mins.lock().ok().and_then(|g| *g),
            inactive_seeding_time_limit_mins: self
                .inactive_seeding_time_limit_mins
                .lock()
                .ok()
                .and_then(|g| *g),
            inactive_seeding_secs: self.inactive_seeding_secs.load(Ordering::Relaxed),
            last_activity_at: self.last_activity_at.lock().ok().and_then(|g| *g),
            file_priorities: self.file_priorities_vec(),
            start_paused_after_metadata: self.start_paused_after_metadata.load(Ordering::Relaxed),
            metainfo_fallback,
        }
    }

    pub fn peer_infos(&self) -> Vec<TransferPeerInfo> {
        let Ok(guard) = self.peers.lock() else {
            return Vec::new();
        };
        let total = self.total_piece_count().max(1);
        guard
            .values()
            .map(|p| {
                let mut flags = String::new();
                if p.am_interested {
                    flags.push('I');
                }
                if !p.peer_choking {
                    flags.push('D');
                }
                if p.peer_interested {
                    flags.push('i');
                }
                if !p.am_choking {
                    flags.push('U');
                }
                TransferPeerInfo {
                    ip: p.addr.ip().to_string(),
                    port: p.addr.port(),
                    client: p.client.clone(),
                    progress: (p.peer_bf.count_ones() as f64 / total as f64).clamp(0.0, 1.0),
                    download_rate_bps: p.dl_meter.rate_bps(),
                    upload_rate_bps: p.ul_meter.rate_bps(),
                    downloaded_bytes: p.downloaded_from_peer.load(Ordering::Relaxed),
                    uploaded_bytes: p.uploaded_to_peer,
                    flags,
                    flags_desc: None,
                    connection: p.connection_label.clone(),
                    country: None,
                    country_code: None,
                    relevance: None,
                    i2p_dest: None,
                    host_name: None,
                    contribution: None,
                    rtt_ms: p.connect_rtt_ms,
                    is_inbound: Some(p.is_inbound),
                    have_rx_count: p.have_rx_count.load(Ordering::Relaxed),
                }
            })
            .collect()
    }

    pub fn candidate_peers_count(&self) -> usize {
        self.known_peers.lock().map(|g| g.len()).unwrap_or(0)
    }

    pub fn merge_peer_candidates(&self, addrs: &[SocketAddr], self_port: u16) -> usize {
        self.merge_candidates_inner(addrs, self_port, CandidateInsertMode::Back)
    }

    pub fn merge_peer_candidates_with_priority(
        &self,
        addrs: &[SocketAddr],
        self_port: u16,
        front: bool,
    ) -> usize {
        let mode = if front {
            CandidateInsertMode::Front
        } else {
            CandidateInsertMode::Back
        };
        self.merge_candidates_inner(addrs, self_port, mode)
    }

    #[cfg(feature = "bt-public-discovery")]
    pub fn merge_dht_candidates(
        &self,
        addrs: &[SocketAddr],
        self_port: u16,
        interleave_front_k: usize,
    ) -> usize {
        if addrs.is_empty() {
            return 0;
        }
        let mut shuffled = addrs.to_vec();
        shuffled.shuffle(&mut rand::rng());
        self.merge_candidates_inner(
            &shuffled,
            self_port,
            CandidateInsertMode::DhtInterleave(interleave_front_k),
        )
    }

    fn merge_candidates_inner(
        &self,
        addrs: &[SocketAddr],
        self_port: u16,
        mode: CandidateInsertMode,
    ) -> usize {
        let connected: HashSet<SocketAddr> = self
            .peers
            .lock()
            .map(|g| g.values().map(|p| p.addr).collect())
            .unwrap_or_default();
        let Ok(mut q) = self.peer_candidates.lock() else {
            return 0;
        };
        let mut existing_q: HashSet<SocketAddr> = q.iter().copied().collect();
        let mut known = self.known_peers.lock().ok();
        let mut added = 0usize;
        let mut front_v4 = Vec::new();
        let mut interleave_v4 = Vec::new();
        for &addr in addrs {
            if addr.port() == 0 {
                continue;
            }
            if addr.port() == self_port && addr.ip().is_loopback() {
                continue;
            }
            // Evict previously failing stale ports on the same IP unless actively connected;
            // keep untried/healthy same-IP ports intact (shared seedboxes / loopback tests).
            let mut evicted_failed: Option<HashSet<SocketAddr>> = None;
            if let Some(ref mut km) = known {
                km.retain(|existing, slot| {
                    let drop_stale = existing.ip() == addr.ip()
                        && existing.port() != addr.port()
                        && slot.1 > 0
                        && !connected.contains(existing);
                    if drop_stale {
                        evicted_failed
                            .get_or_insert_with(HashSet::new)
                            .insert(*existing);
                    }
                    !drop_stale
                });
                if km.len() < 256 {
                    km.entry(addr)
                        .and_modify(|e| {
                            e.0 = None;
                            e.1 = 0;
                        })
                        .or_insert((None, 0));
                }
            }
            if let Some(ref evicted) = evicted_failed {
                for ev in evicted {
                    existing_q.remove(ev);
                }
                q.retain(|existing| !evicted.contains(existing));
            }
            if !existing_q.contains(&addr) {
                match mode {
                    CandidateInsertMode::Front => {
                        if addr.is_ipv4() {
                            existing_q.insert(addr);
                            front_v4.push(addr);
                            added += 1;
                        } else if q.len() < 512 {
                            existing_q.insert(addr);
                            q.push_back(addr);
                            added += 1;
                        }
                    }
                    CandidateInsertMode::DhtInterleave(k) => {
                        if addr.is_ipv4() && interleave_v4.len() < k {
                            existing_q.insert(addr);
                            interleave_v4.push(addr);
                            added += 1;
                        } else if q.len() < 512 {
                            existing_q.insert(addr);
                            q.push_back(addr);
                            added += 1;
                        }
                    }
                    CandidateInsertMode::Back => {
                        if q.len() < 512 {
                            existing_q.insert(addr);
                            q.push_back(addr);
                            added += 1;
                        }
                    }
                }
            }
        }
        for addr in front_v4.into_iter().rev() {
            if q.len() >= 512 {
                q.pop_back();
            }
            q.push_front(addr);
        }
        if !interleave_v4.is_empty() {
            // Interleave diverse DHT responders behind live tracker/PEX front (indices 0..8)
            // so stale DHT nodes cannot monopolize cold-start dials.
            let insert_at = q.len().min(8);
            for (offset, addr) in interleave_v4.into_iter().enumerate() {
                if q.len() >= 512 {
                    q.pop_back();
                }
                let idx = (insert_at + offset).min(q.len());
                q.insert(idx, addr);
            }
        }
        if added > 0 {
            self.notify_dial();
        }
        added
    }
}

/// Leak-proof RAII guard enforcing `MAX_INBOUND_CONNS_PER_IP` per source IP.
struct InboundIpGuard {
    ip: IpAddr,
    counts: Arc<Mutex<HashMap<IpAddr, usize>>>,
}

impl Drop for InboundIpGuard {
    fn drop(&mut self) {
        if let Ok(mut g) = self.counts.lock() {
            if let Some(cnt) = g.get_mut(&self.ip) {
                if *cnt <= 1 {
                    g.remove(&self.ip);
                } else {
                    *cnt -= 1;
                }
            }
        }
    }
}

/// Leak-proof RAII slot guard tracking live peer sessions across all swarms.
struct GlobalPeerGuard(Arc<AtomicUsize>);

impl Drop for GlobalPeerGuard {
    fn drop(&mut self) {
        let _ = self.0.try_update(Ordering::AcqRel, Ordering::Acquire, |v| {
            Some(v.saturating_sub(1))
        });
    }
}

#[derive(Clone)]
pub struct SwarmCoordinator {
    pub cfg: BtNativeConfig,
    live_tracker_policy: Arc<std::sync::RwLock<crate::net_guard::LiveTrackerPolicy>>,
    pub peer_id: [u8; 20],
    pub http: Client,
    pub disk: DiskIoEngine,
    pub events: EventBus,
    pub entries: Arc<tokio::sync::RwLock<HashMap<String, Arc<TorrentRuntimeEntry>>>>,
    // Path changes and removals are exclusive with registration of new
    // file maps. Peer reads and ordinary tracker operations never take it.
    pub(crate) path_changes: Arc<tokio::sync::RwLock<()>>,
    pub telemetry: Arc<BtTelemetryCounters>,
    pub dials: Arc<BtTuningDials>,
    pub global_active_peers: Arc<AtomicUsize>,
    pub inbound_per_ip_counts: Arc<Mutex<HashMap<IpAddr, usize>>>,
    pub banned_ips: Arc<Mutex<BannedIpMap>>,
    pub corrupt_strikes: Arc<Mutex<HashMap<IpAddr, u32>>>,
    pub global_dl_limit: Arc<BandwidthLimiter>,
    pub global_ul_limit: Arc<BandwidthLimiter>,
    pub alt_speed_enabled: Arc<AtomicBool>,
    pub bound_port: Arc<AtomicU16>,
    pub listener_running: Arc<AtomicBool>,
    pub strict_private_mode: Arc<AtomicBool>,
    pub dht_socket_running: Arc<AtomicBool>,
    dht_cancel: Arc<Mutex<Option<CancellationToken>>>,
    lsd_cancel: Arc<Mutex<Option<CancellationToken>>>,
    dht_notify: Arc<Notify>,
    dial_limiter: Option<Arc<DialRateLimiter>>,
    half_open_sem: Option<Arc<tokio::sync::Semaphore>>,
    active_downloading_swarms: Arc<AtomicUsize>,
    downloading_swarms: Arc<Mutex<HashSet<String>>>,
    ipv6_disabled_until: Arc<Mutex<Option<Instant>>>,
    detached_stop_inflight: Arc<AtomicUsize>,
    detached_stop_notify: Arc<Notify>,
    pub partfile: Arc<PartfileStore>,
    #[cfg(feature = "bt-public-discovery")]
    pub metadata_fetch_sem: Arc<tokio::sync::Semaphore>,
    pub mse_req2_index: Arc<std::sync::RwLock<Arc<MseReq2Map>>>,
    inbound_handshake_sem: Arc<tokio::sync::Semaphore>,
    utp_mux: Arc<Mutex<Option<UtpMux>>>,
    listener_handle: Arc<tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>>,
    utp_handle: Arc<tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>>,
    run_cancel: Arc<std::sync::RwLock<CancellationToken>>,
    pub announce_scheduler: Arc<AnnounceScheduler>,
    pub choke_scheduler: Arc<ChokeScheduler>,
    pub dial_scheduler: Arc<DialScheduler>,
    schedulers_cancel: Arc<Mutex<Option<CancellationToken>>>,
    scheduled_entries: Arc<Mutex<HashMap<String, Weak<TorrentRuntimeEntry>>>>,
}

struct DetachedStopGuard {
    inflight: Arc<AtomicUsize>,
    notify: Arc<Notify>,
}

impl Drop for DetachedStopGuard {
    fn drop(&mut self) {
        self.inflight.fetch_sub(1, Ordering::AcqRel);
        self.notify.notify_waiters();
    }
}

impl SwarmCoordinator {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        cfg: BtNativeConfig,
        peer_id: [u8; 20],
        http: Client,
        disk: DiskIoEngine,
        events: EventBus,
        entries: Arc<tokio::sync::RwLock<HashMap<String, Arc<TorrentRuntimeEntry>>>>,
        telemetry: Arc<BtTelemetryCounters>,
        dials: Arc<BtTuningDials>,
        global_dl_limit: Arc<BandwidthLimiter>,
        global_ul_limit: Arc<BandwidthLimiter>,
        alt_speed_enabled: Arc<AtomicBool>,
    ) -> Self {
        let live_tracker_policy = Arc::new(std::sync::RwLock::new(
            crate::net_guard::LiveTrackerPolicy::from(&cfg),
        ));
        Self::new_with_live_policy(
            cfg,
            peer_id,
            http,
            disk,
            events,
            entries,
            telemetry,
            dials,
            global_dl_limit,
            global_ul_limit,
            alt_speed_enabled,
            live_tracker_policy,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new_with_live_policy(
        cfg: BtNativeConfig,
        peer_id: [u8; 20],
        http: Client,
        disk: DiskIoEngine,
        events: EventBus,
        entries: Arc<tokio::sync::RwLock<HashMap<String, Arc<TorrentRuntimeEntry>>>>,
        telemetry: Arc<BtTelemetryCounters>,
        dials: Arc<BtTuningDials>,
        global_dl_limit: Arc<BandwidthLimiter>,
        global_ul_limit: Arc<BandwidthLimiter>,
        alt_speed_enabled: Arc<AtomicBool>,
        live_tracker_policy: Arc<std::sync::RwLock<crate::net_guard::LiveTrackerPolicy>>,
    ) -> Self {
        let initial_strict = cfg.private_tracker_mode == PrivateTrackerMode::AlwaysStrict
            || !cfg!(feature = "bt-public-discovery");
        let dial_limiter = Some(Arc::new(DialRateLimiter::with_dials(
            cfg.connection_speed_per_sec,
            Arc::clone(&dials),
        )));
        let half_open_sem = (cfg.max_half_open_connections > 0)
            .then(|| Arc::new(tokio::sync::Semaphore::new(cfg.max_half_open_connections)));
        let partfile = Arc::new(PartfileStore::new(cfg.resume_dir.clone()));
        Self {
            cfg,
            live_tracker_policy,
            peer_id,
            http,
            disk,
            events,
            entries,
            path_changes: Arc::default(),
            telemetry,
            dials,
            global_active_peers: Arc::new(AtomicUsize::new(0)),
            inbound_per_ip_counts: Arc::new(Mutex::new(HashMap::new())),
            banned_ips: Arc::new(Mutex::new(BannedIpMap::default())),
            corrupt_strikes: Arc::new(Mutex::new(HashMap::new())),
            global_dl_limit,
            global_ul_limit,
            alt_speed_enabled,
            bound_port: Arc::new(AtomicU16::new(0)),
            listener_running: Arc::new(AtomicBool::new(false)),
            strict_private_mode: Arc::new(AtomicBool::new(initial_strict)),
            dht_socket_running: Arc::new(AtomicBool::new(false)),
            dht_cancel: Arc::new(Mutex::new(None)),
            lsd_cancel: Arc::new(Mutex::new(None)),
            dht_notify: Arc::new(Notify::new()),
            dial_limiter,
            half_open_sem,
            active_downloading_swarms: Arc::new(AtomicUsize::new(0)),
            downloading_swarms: Arc::new(Mutex::new(HashSet::new())),
            ipv6_disabled_until: Arc::new(Mutex::new(None)),
            detached_stop_inflight: Arc::new(AtomicUsize::new(0)),
            detached_stop_notify: Arc::new(Notify::new()),
            partfile,
            #[cfg(feature = "bt-public-discovery")]
            metadata_fetch_sem: Arc::new(tokio::sync::Semaphore::new(2)),
            mse_req2_index: Arc::new(std::sync::RwLock::new(Arc::new(HashMap::new()))),
            inbound_handshake_sem: Arc::new(tokio::sync::Semaphore::new(
                MAX_CONCURRENT_INBOUND_HANDSHAKES,
            )),
            utp_mux: Arc::new(Mutex::new(None)),
            listener_handle: Arc::new(tokio::sync::Mutex::new(None)),
            utp_handle: Arc::new(tokio::sync::Mutex::new(None)),
            run_cancel: Arc::new(std::sync::RwLock::new(CancellationToken::new())),
            announce_scheduler: Arc::new(AnnounceScheduler::new()),
            choke_scheduler: Arc::new(ChokeScheduler::new()),
            dial_scheduler: Arc::new(DialScheduler::new()),
            schedulers_cancel: Arc::new(Mutex::new(None)),
            scheduled_entries: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn update_runtime_blocked_trackers(&self, blocked_trackers: Vec<String>) {
        if let Ok(mut g) = self.live_tracker_policy.write() {
            g.blocked_trackers = blocked_trackers;
        }
    }

    pub(crate) fn policy_cfg(&self) -> BtNativeConfig {
        let mut cfg = self.cfg.clone();
        if let Ok(g) = self.live_tracker_policy.read() {
            cfg.blocked_trackers = g.blocked_trackers.clone();
        }
        cfg
    }

    /// Return the active run's cancellation token.
    pub fn run_cancel_token(&self) -> CancellationToken {
        self.run_cancel
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Reset the coordinator's run cancellation token for a new `NativeBtEngine::run()` cycle.
    pub fn reset_for_run(&self, next_cancel: CancellationToken) {
        let mut guard = self.run_cancel.write().unwrap_or_else(|e| e.into_inner());
        if !guard.is_cancelled() {
            guard.cancel();
        }
        *guard = next_cancel;
        drop(guard);
        if let Ok(mut sg) = self.schedulers_cancel.lock() {
            if let Some(old) = sg.take() {
                old.cancel();
            }
        }
        self.announce_scheduler.clear();
        self.choke_scheduler.clear();
        self.dial_scheduler.clear();
        self.clear_downloading_swarms();
        if let Ok(mut m) = self.scheduled_entries.lock() {
            m.clear();
        }
    }

    /// Signal background recovery tasks and coordinator workers that engine shutdown has started.
    pub fn begin_shutdown(&self) {
        self.run_cancel
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .cancel();
        if let Ok(mut sg) = self.schedulers_cancel.lock() {
            if let Some(old) = sg.take() {
                old.cancel();
            }
        }
        self.announce_scheduler.clear();
        self.choke_scheduler.clear();
        self.dial_scheduler.clear();
        self.clear_downloading_swarms();
    }

    /// Cancel and await any running TCP/uTP listener tasks so subsequent restarts bind cleanly.
    pub async fn shutdown_listener(&self) {
        self.begin_shutdown();
        if let Some(mut handle) = self.listener_handle.lock().await.take() {
            if tokio::time::timeout(Duration::from_secs(2), &mut handle)
                .await
                .is_err()
            {
                handle.abort();
                let _ = handle.await;
            }
        }
        if let Some(mut handle) = self.utp_handle.lock().await.take() {
            if tokio::time::timeout(Duration::from_secs(2), &mut handle)
                .await
                .is_err()
            {
                handle.abort();
                let _ = handle.await;
            }
        }
        if let Ok(mut g) = self.utp_mux.lock() {
            *g = None;
        }
        self.listener_running.store(false, Ordering::SeqCst);
        self.bound_port.store(0, Ordering::SeqCst);
    }

    pub fn register_torrent_index(&self, meta: &TorrentMetainfo) {
        if let Ok(mut g) = self.mse_req2_index.write() {
            let map = Arc::make_mut(&mut *g);
            map.insert(compute_req2(&meta.info_hash_v1), meta.info_hash_v1);
            if let Some(trunc) = meta.truncated_v2_hash() {
                if trunc != meta.info_hash_v1 {
                    map.insert(compute_req2(&trunc), trunc);
                }
            }
        }
    }

    pub fn unregister_torrent_index(&self, meta: &TorrentMetainfo) {
        if let Ok(mut g) = self.mse_req2_index.write() {
            let map = Arc::make_mut(&mut *g);
            map.remove(&compute_req2(&meta.info_hash_v1));
            if let Some(trunc) = meta.truncated_v2_hash() {
                map.remove(&compute_req2(&trunc));
            }
        }
    }

    pub fn utp_dht_crosstalk_blocked_count(&self) -> u64 {
        let mux_count = self
            .utp_mux
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|m| m.dht_crosstalk_blocked_count()))
            .unwrap_or(0);
        mux_count.saturating_add(
            self.telemetry
                .utp_dht_crosstalk_blocked
                .load(Ordering::Relaxed),
        )
    }

    pub fn detached_stop_inflight_count(&self) -> usize {
        self.detached_stop_inflight.load(Ordering::Acquire)
    }

    pub fn set_swarm_downloading(&self, info_hash: &str, downloading: bool) {
        if let Ok(mut g) = self.downloading_swarms.lock() {
            let changed = if downloading {
                g.insert(info_hash.to_string())
            } else {
                !g.is_empty() && g.remove(info_hash)
            };
            if changed {
                self.active_downloading_swarms
                    .store(g.len(), Ordering::Relaxed);
            }
        }
    }

    fn clear_downloading_swarms(&self) {
        if let Ok(mut g) = self.downloading_swarms.lock() {
            g.clear();
        }
        self.active_downloading_swarms.store(0, Ordering::Relaxed);
    }

    pub fn refresh_active_downloading_swarms(&self) -> usize {
        if let Ok(guard) = self.entries.try_read() {
            let mut active = HashSet::new();
            for (hash, entry) in guard.iter() {
                if entry.current_state() == TransferState::Downloading {
                    active.insert(hash.clone());
                }
            }
            let count = active.len();
            if let Ok(mut g) = self.downloading_swarms.lock() {
                *g = active;
            }
            self.active_downloading_swarms
                .store(count, Ordering::Relaxed);
            count
        } else {
            self.active_downloading_swarms.load(Ordering::Relaxed)
        }
    }

    pub async fn drain_detached_stops(&self, max_wait: Duration) {
        let deadline = Instant::now() + max_wait;
        while self.detached_stop_inflight.load(Ordering::Acquire) > 0 {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let remaining = deadline - now;
            let _ = tokio::time::timeout(remaining, self.detached_stop_notify.notified()).await;
        }
    }

    fn is_ipv6_disabled(&self) -> bool {
        self.ipv6_disabled_until
            .lock()
            .ok()
            .and_then(|g| *g)
            .is_some_and(|until| Instant::now() < until)
    }

    fn try_acquire_inbound_ip_slot(&self, ip: IpAddr) -> Option<InboundIpGuard> {
        let mut g = self.inbound_per_ip_counts.lock().ok()?;
        let cur = g.get(&ip).copied().unwrap_or(0);
        if cur >= MAX_INBOUND_CONNS_PER_IP {
            return None;
        }
        g.insert(ip, cur + 1);
        Some(InboundIpGuard {
            ip,
            counts: Arc::clone(&self.inbound_per_ip_counts),
        })
    }

    fn try_acquire_global_peer_slot(&self, is_downloading: bool) -> Option<GlobalPeerGuard> {
        let limit = (self.dials.max_global_peers.load(Ordering::Relaxed) as usize).max(1);
        let effective_limit = if !is_downloading && limit >= 10 {
            let reserved = (limit / 5).clamp(1, 50);
            limit.saturating_sub(reserved)
        } else {
            limit
        };
        self.global_active_peers
            .try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                if cur < effective_limit {
                    Some(cur + 1)
                } else {
                    None
                }
            })
            .ok()
            .map(|_| GlobalPeerGuard(Arc::clone(&self.global_active_peers)))
    }

    fn mark_ipv6_unreachable(&self) {
        if let Ok(mut g) = self.ipv6_disabled_until.lock() {
            *g = Some(Instant::now() + Duration::from_secs(300));
        }
    }

    pub fn is_strict_private_mode(&self) -> bool {
        self.strict_private_mode.load(Ordering::SeqCst)
    }

    pub fn is_dht_running(&self) -> bool {
        self.dht_socket_running.load(Ordering::SeqCst)
    }

    pub fn stop_dht(&self) {
        if let Ok(mut guard) = self.dht_cancel.lock() {
            if let Some(tok) = guard.take() {
                tok.cancel();
            }
        }
        if let Ok(mut guard) = self.lsd_cancel.lock() {
            if let Some(tok) = guard.take() {
                tok.cancel();
            }
        }
        self.dht_socket_running.store(false, Ordering::SeqCst);
    }

    pub fn start_lsd(&self) -> bool {
        let vpn_blocked = !self.strict_private_mode.load(Ordering::SeqCst)
            && self.cfg.private_tracker_mode != PrivateTrackerMode::AlwaysStrict
            && self.cfg.enable_lsd_public
            && crate::net_guard::non_empty_opt(self.cfg.bind_interface.as_deref()).is_some();
        if self.strict_private_mode.load(Ordering::SeqCst)
            || self.cfg.private_tracker_mode == PrivateTrackerMode::AlwaysStrict
            || !self.cfg.enable_lsd_public
            || crate::net_guard::non_empty_opt(self.cfg.proxy_url.as_deref()).is_some()
            || crate::net_guard::non_empty_opt(self.cfg.bind_interface.as_deref()).is_some()
        {
            if vpn_blocked {
                self.telemetry
                    .vpn_kill_switch_blocks
                    .fetch_add(1, Ordering::Relaxed);
            }
            if let Ok(mut guard) = self.lsd_cancel.lock() {
                if let Some(tok) = guard.take() {
                    tok.cancel();
                }
            }
            return false;
        }
        #[cfg(feature = "bt-public-discovery")]
        {
            let Ok(mut guard) = self.lsd_cancel.lock() else {
                return false;
            };
            if let Some(ref existing) = *guard {
                if !existing.is_cancelled() {
                    return true;
                }
            }
            let tok = CancellationToken::new();
            match crate::public_discovery::lsd::spawn_lsd_loop(
                tok.clone(),
                Arc::clone(&self.strict_private_mode),
                Arc::clone(&self.entries),
                self.effective_listen_port(),
                self.cfg.enable_lsd_public,
                self.cfg.bind_interface.as_deref(),
                self.cfg.proxy_url.as_deref(),
            ) {
                Ok(true) => {
                    *guard = Some(tok);
                    true
                }
                Ok(false) => false,
                Err(e) => {
                    warn!(error = %e, "failed to start public LSD discovery");
                    false
                }
            }
        }
        #[cfg(not(feature = "bt-public-discovery"))]
        {
            false
        }
    }

    pub fn start_dht(&self) -> bool {
        if self.strict_private_mode.load(Ordering::SeqCst)
            || self.cfg.private_tracker_mode == PrivateTrackerMode::AlwaysStrict
        {
            self.stop_dht();
            return false;
        }
        let _ = self.start_lsd();
        if !self.cfg.enable_dht_public {
            if let Ok(mut guard) = self.dht_cancel.lock() {
                if let Some(tok) = guard.take() {
                    tok.cancel();
                }
            }
            self.dht_socket_running.store(false, Ordering::SeqCst);
            return false;
        }
        #[cfg(feature = "bt-public-discovery")]
        {
            let Ok(mut guard) = self.dht_cancel.lock() else {
                return false;
            };
            if let Some(ref existing) = *guard {
                if !existing.is_cancelled() && self.dht_socket_running.load(Ordering::SeqCst) {
                    return true;
                }
            }
            let tok = CancellationToken::new();
            match crate::public_discovery::dht::spawn_dht_loop(
                tok.clone(),
                Arc::clone(&self.strict_private_mode),
                Arc::clone(&self.dht_socket_running),
                Arc::clone(&self.entries),
                Arc::clone(&self.telemetry),
                self.effective_listen_port(),
                self.cfg.dht_upload_rate_limit_bps,
                Arc::clone(&self.dht_notify),
                Arc::clone(&self.dials),
                crate::public_discovery::dht::DhtOptions {
                    ssrf_mitigation: self.cfg.ssrf_mitigation,
                    enable_bep42: self.cfg.enable_bep42_dht,
                    bind_interface: self.cfg.bind_interface.clone(),
                    proxy_url: self.cfg.proxy_url.clone(),
                },
            ) {
                Ok(()) => {
                    *guard = Some(tok);
                    true
                }
                Err(e) => {
                    warn!(error = %e, "failed to start public DHT node");
                    false
                }
            }
        }
        #[cfg(not(feature = "bt-public-discovery"))]
        {
            false
        }
    }

    pub fn effective_listen_port(&self) -> u16 {
        if crate::net_guard::non_empty_opt(self.cfg.proxy_url.as_deref()).is_some() {
            return 0;
        }
        let bound = self.bound_port.load(Ordering::Relaxed);
        if bound > 0 {
            return bound;
        }
        self.cfg
            .listen_addr
            .rsplit(':')
            .next()
            .and_then(|p| p.parse().ok())
            .filter(|&p| p > 0)
            .unwrap_or(6881)
    }

    pub fn is_ip_banned(&self, ip: IpAddr) -> bool {
        self.banned_ips
            .lock()
            .map(|mut g| g.contains_at(&ip, Instant::now()))
            .unwrap_or(false)
    }

    pub fn ban_ip(&self, ip: IpAddr) {
        if let Ok(mut g) = self.banned_ips.lock() {
            g.insert(ip);
        }
    }

    pub fn record_corrupt_strike(&self, ip: IpAddr) -> bool {
        let strikes = {
            let Ok(mut g) = self.corrupt_strikes.lock() else {
                return false;
            };
            let entry = g.entry(ip).or_insert(0);
            *entry = entry.saturating_add(1);
            *entry
        };
        if strikes >= STRIKES_BEFORE_BAN {
            self.ban_ip(ip);
            self.telemetry
                .corrupt_auto_bans
                .fetch_add(1, Ordering::Relaxed);
            self.telemetry.record_security_event(
                "peer_auto_banned",
                "warn",
                Some(ip),
                None,
                format!("auto-banned after {strikes} corrupt pieces"),
            );
            warn!(ip = %ip, strikes, "auto-banned peer after repeated corrupt pieces");
            return true;
        }
        self.telemetry.record_security_event(
            "corrupt_piece_strike",
            "info",
            Some(ip),
            None,
            format!("corrupt SHA-1 piece strike #{strikes}"),
        );
        false
    }

    pub async fn start_listener(&self, cancel: CancellationToken) -> Result<SocketAddr> {
        if crate::net_guard::non_empty_opt(self.cfg.proxy_url.as_deref()).is_some() {
            self.bound_port.store(0, Ordering::SeqCst);
            self.listener_running.store(false, Ordering::SeqCst);
            return Err(MonarrError::Policy(
                "inbound clearnet listener blocked while proxy_url kill-switch is active".into(),
            ));
        }
        let listener = match crate::net_guard::bind_tcp_listener_async(
            &self.cfg.listen_addr,
            self.cfg.bind_interface.as_deref(),
        )
        .await
        {
            Ok(l) => l,
            Err(e) => {
                if is_vpn_kill_switch_error(&e) {
                    self.telemetry
                        .vpn_kill_switch_blocks
                        .fetch_add(1, Ordering::Relaxed);
                }
                return Err(e);
            }
        };
        let local = listener.local_addr()?;
        self.bound_port.store(local.port(), Ordering::Relaxed);
        self.listener_running.store(true, Ordering::Relaxed);

        if self.cfg.enable_port_mapping {
            crate::portmap::spawn_port_mapping_loop(
                cancel.clone(),
                local.port(),
                self.cfg.enable_utp,
                self.cfg.bind_interface.as_deref(),
                self.cfg.proxy_url.as_deref(),
            );
        }

        if self.cfg.enable_utp
            && crate::net_guard::non_empty_opt(self.cfg.proxy_url.as_deref()).is_none()
        {
            let max_global = (self.dials.max_global_peers.load(Ordering::Relaxed) as usize).max(32);
            match UtpMux::bind_with_interface(
                local,
                max_global,
                self.cfg.bind_interface.as_deref(),
                cancel.clone(),
            )
            .await
            {
                Ok((mux, mut accept_rx, _udp_addr)) => {
                    if let Ok(mut g) = self.utp_mux.lock() {
                        *g = Some(mux);
                    }
                    let coord_utp = self.clone();
                    let cancel_utp = cancel.clone();
                    let utp_join = tokio::spawn(async move {
                        loop {
                            let stream = tokio::select! {
                                _ = cancel_utp.cancelled() => break,
                                s = accept_rx.recv() => match s {
                                    Some(s) => s,
                                    None => break,
                                }
                            };
                            let addr = stream.peer_addr();
                            let c = coord_utp.clone();
                            tokio::spawn(async move {
                                c.handle_inbound_raw(RawPeerStream::Utp(stream), addr).await;
                            });
                        }
                    });
                    *self.utp_handle.lock().await = Some(utp_join);
                }
                Err(e) => {
                    if is_vpn_kill_switch_error(&e) {
                        self.telemetry
                            .vpn_kill_switch_blocks
                            .fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        }

        let coord = self.clone();
        let tcp_join = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    res = listener.accept() => {
                        match res {
                            Ok((stream, addr)) => {
                                let _ = stream.set_nodelay(true);
                                let c = coord.clone();
                                tokio::spawn(async move {
                                    c.handle_inbound_raw(RawPeerStream::Tcp(stream), addr).await;
                                });
                            }
                            Err(e) => {
                                debug!(error = %e, "bt listener accept error");
                                tokio::time::sleep(Duration::from_millis(50)).await;
                            }
                        }
                    }
                }
            }
            coord.listener_running.store(false, Ordering::SeqCst);
        });
        *self.listener_handle.lock().await = Some(tcp_join);
        Ok(local)
    }

    async fn handle_inbound_raw(&self, mut raw_stream: RawPeerStream, addr: SocketAddr) {
        if crate::net_guard::non_empty_opt(self.cfg.proxy_url.as_deref()).is_some() {
            return;
        }
        if self.cfg.ssrf_mitigation && crate::net_guard::is_blocked_public_ip(addr.ip()) {
            self.telemetry.ssrf_blocks.fetch_add(1, Ordering::Relaxed);
            return;
        }
        if self.is_ip_banned(addr.ip()) {
            self.telemetry
                .inbound_connections_rejected_banned
                .fetch_add(1, Ordering::Relaxed);
            self.telemetry.record_security_event(
                "inbound_rejected_banned",
                "warn",
                Some(addr.ip()),
                None,
                "rejected inbound peer on IP ban list",
            );
            return;
        }
        let Some(ip_guard) = self.try_acquire_inbound_ip_slot(addr.ip()) else {
            self.telemetry
                .inbound_connections_rejected_ip_limit
                .fetch_add(1, Ordering::Relaxed);
            self.telemetry.record_security_event(
                "inbound_rejected_ip_limit",
                "warn",
                Some(addr.ip()),
                None,
                format!("exceeded max {MAX_INBOUND_CONNS_PER_IP} inbound connections per IP"),
            );
            return;
        };
        let Ok(handshake_permit) = Arc::clone(&self.inbound_handshake_sem).try_acquire_owned()
        else {
            self.telemetry
                .handshake_failures
                .fetch_add(1, Ordering::Relaxed);
            return;
        };
        let is_utp = raw_stream.is_utp();
        let mut prefix = [0u8; 20];
        if tokio::time::timeout(Duration::from_secs(5), raw_stream.read_exact(&mut prefix))
            .await
            .is_err()
        {
            self.telemetry
                .handshake_failures
                .fetch_add(1, Ordering::Relaxed);
            return;
        }

        let (mut peer_stream, remote_hs) = if &prefix == b"\x13BitTorrent protocol" {
            if self.cfg.encryption_mode == EncryptionMode::Require {
                self.telemetry
                    .handshake_failures
                    .fetch_add(1, Ordering::Relaxed);
                return;
            }
            let mut rest = [0u8; 48];
            if tokio::time::timeout(Duration::from_secs(5), raw_stream.read_exact(&mut rest))
                .await
                .is_err()
            {
                self.telemetry
                    .handshake_failures
                    .fetch_add(1, Ordering::Relaxed);
                return;
            }
            let mut full = [0u8; 68];
            full[..20].copy_from_slice(&prefix);
            full[20..68].copy_from_slice(&rest);
            let mut reserved = [0u8; 8];
            let mut info_hash = [0u8; 20];
            let mut peer_id = [0u8; 20];
            reserved.copy_from_slice(&full[20..28]);
            info_hash.copy_from_slice(&full[28..48]);
            peer_id.copy_from_slice(&full[48..68]);
            (
                PeerStream::Plain(raw_stream),
                Handshake {
                    reserved,
                    info_hash,
                    peer_id,
                },
            )
        } else {
            if self.cfg.encryption_mode == EncryptionMode::Disabled {
                self.telemetry
                    .handshake_failures
                    .fetch_add(1, Ordering::Relaxed);
                return;
            }
            let req2_map: Arc<HashMap<[u8; 20], [u8; 20]>> = self
                .mse_req2_index
                .read()
                .map(|g| Arc::clone(&*g))
                .unwrap_or_default();
            let mse_timeout = Duration::from_secs(5).max(MIN_MSE_HANDSHAKE_TIMEOUT);
            let Ok(Ok((mse_stream, matched_hash))) = tokio::time::timeout(
                mse_timeout,
                mse_accept_inbound(raw_stream, &prefix, &req2_map, self.cfg.encryption_mode),
            )
            .await
            else {
                self.telemetry
                    .handshake_failures
                    .fetch_add(1, Ordering::Relaxed);
                return;
            };
            self.telemetry
                .mse_handshakes_succeeded
                .fetch_add(1, Ordering::Relaxed);
            if mse_stream.is_encrypted() {
                self.telemetry
                    .mse_rc4_sessions
                    .fetch_add(1, Ordering::Relaxed);
            }
            let mut wrapped = PeerStream::Mse(Box::new(mse_stream));
            let Ok(Ok(hs)) =
                tokio::time::timeout(Duration::from_secs(5), Handshake::read_from(&mut wrapped))
                    .await
            else {
                self.telemetry
                    .handshake_failures
                    .fetch_add(1, Ordering::Relaxed);
                return;
            };
            if hs.info_hash != matched_hash {
                self.telemetry
                    .handshake_failures
                    .fetch_add(1, Ordering::Relaxed);
                self.telemetry.record_security_event(
                    "mse_infohash_mismatch",
                    "warn",
                    Some(addr.ip()),
                    Some(&hex::encode(hs.info_hash)),
                    "rejected inbound MSE peer whose BT handshake info_hash differed from req2",
                );
                return;
            }
            (wrapped, hs)
        };
        drop(handshake_permit);

        if remote_hs.peer_id == self.peer_id {
            return;
        }
        let hash_hex = hex::encode(remote_hs.info_hash);
        let entry = {
            let guard = self.entries.read().await;
            guard.get(&hash_hex).cloned()
        };
        let Some(entry) = entry else {
            self.telemetry
                .inbound_connections_rejected_unknown
                .fetch_add(1, Ordering::Relaxed);
            self.telemetry.record_security_event(
                "inbound_rejected_unknown",
                "info",
                Some(addr.ip()),
                Some(&hash_hex),
                "rejected inbound peer for unknown info_hash",
            );
            return;
        };
        if matches!(
            entry.current_state(),
            TransferState::Paused | TransferState::Error
        ) {
            self.telemetry
                .inbound_connections_rejected_unknown
                .fetch_add(1, Ordering::Relaxed);
            self.telemetry.record_security_event(
                "inbound_rejected_unknown",
                "info",
                Some(addr.ip()),
                Some(&hash_hex),
                "rejected inbound peer for paused or errored torrent",
            );
            return;
        }
        let swarm_cancel = match entry.swarm_cancel.lock() {
            Ok(g) => g.clone(),
            Err(_) => return,
        };
        let Some(swarm_cancel) = swarm_cancel else {
            return;
        };
        let max_peers = (self.dials.max_peers_per_torrent.load(Ordering::Relaxed) as usize).max(1);
        if entry.peers.lock().map(|g| g.len()).unwrap_or(0) >= max_peers {
            self.telemetry
                .inbound_connections_rejected_cap
                .fetch_add(1, Ordering::Relaxed);
            self.telemetry.record_security_event(
                "inbound_rejected_cap",
                "info",
                Some(addr.ip()),
                Some(&hash_hex),
                "per-torrent max_peers_per_torrent cap reached",
            );
            return;
        }
        let Some(global_guard) = self.try_acquire_global_peer_slot(matches!(
            entry.current_state(),
            TransferState::Downloading | TransferState::FetchingMetadata
        )) else {
            self.telemetry
                .inbound_connections_rejected_cap
                .fetch_add(1, Ordering::Relaxed);
            self.telemetry.record_security_event(
                "inbound_rejected_cap",
                "info",
                Some(addr.ip()),
                Some(&hash_hex),
                "global max_global_peers cap reached",
            );
            return;
        };

        let policy = entry.policy();
        let allow_ext = policy.bep10_enabled && !self.strict_private_mode.load(Ordering::Relaxed);
        let enable_v2 = false;
        let hs = Handshake::new_with_v2_caps(
            remote_hs.info_hash,
            self.peer_id,
            allow_ext,
            true,
            enable_v2,
        );
        if tokio::time::timeout(Duration::from_secs(5), peer_stream.write_all(&hs.encode()))
            .await
            .is_err()
        {
            self.telemetry
                .handshake_failures
                .fetch_add(1, Ordering::Relaxed);
            return;
        }
        let _ = peer_stream.flush().await;
        self.telemetry
            .inbound_connections_accepted
            .fetch_add(1, Ordering::Relaxed);
        if is_utp {
            self.telemetry
                .utp_connections_accepted
                .fetch_add(1, Ordering::Relaxed);
        }

        let is_enc = peer_stream.is_encrypted();
        let conn_label = peer_stream.connection_label(is_utp, is_enc);
        self.run_peer_session(
            entry,
            peer_stream,
            conn_label,
            addr,
            remote_hs,
            swarm_cancel,
            true,
            None,
            global_guard,
            Some(ip_guard),
        )
        .await;
    }

    pub async fn announce_event(
        &self,
        entry: &Arc<TorrentRuntimeEntry>,
        event: AnnounceEvent,
        force_ignore_min_interval: bool,
    ) -> Option<String> {
        self.announce_event_with_guard(entry, event, force_ignore_min_interval, None, None)
            .await
    }

    async fn announce_event_with_guard(
        &self,
        entry: &Arc<TorrentRuntimeEntry>,
        event: AnnounceEvent,
        force_ignore_min_interval: bool,
        expected_epoch: Option<u64>,
        cancel_tok: Option<&CancellationToken>,
    ) -> Option<String> {
        if let Some(tok) = cancel_tok {
            if tok.is_cancelled() {
                return None;
            }
        }
        if let Some(exp) = expected_epoch {
            if entry.lifecycle_epoch.load(Ordering::Acquire) != exp {
                return None;
            }
        }

        let _ann_guard = if let Some(tok) = cancel_tok {
            tokio::select! {
                _ = tok.cancelled() => return None,
                g = entry.announce_lock.lock() => g,
            }
        } else {
            entry.announce_lock.lock().await
        };

        if let Some(tok) = cancel_tok {
            if tok.is_cancelled() {
                return None;
            }
        }
        if let Some(exp) = expected_epoch {
            if entry.lifecycle_epoch.load(Ordering::Acquire) != exp {
                return None;
            }
        }

        let meta = entry.metainfo_arc();
        let policy_cfg = self.policy_cfg();
        if let Err(e) = crate::policy::check_tracker_policy(&meta, &policy_cfg) {
            self.telemetry
                .strict_whitelist_blocks
                .fetch_add(1, Ordering::Relaxed);
            return Some(format!("error: {e}"));
        }
        if let Err(e) = check_public_discovery_quarantine(&meta) {
            self.telemetry
                .strict_whitelist_blocks
                .fetch_add(1, Ordering::Relaxed);
            return Some(format!("error: {e}"));
        }
        let policy = entry.policy();
        let tiers = shuffle_bep12_tiers(&meta.announce_tiers());
        let urls: Vec<String> = tiers.into_iter().flatten().collect();
        if urls.is_empty() {
            return None;
        }
        let is_fetching_meta = entry.current_state() == TransferState::FetchingMetadata
            || entry.is_fetching_metadata()
            || (meta.files.is_empty() && entry.total_piece_count() == 0);
        let left = if is_fetching_meta {
            16_384
        } else {
            entry.tracker_bytes_left(meta.total_size)
        };
        if event == AnnounceEvent::Completed && left > 0 {
            return None;
        }
        let is_seeding =
            !is_fetching_meta && (entry.current_state() == TransferState::Seeding || left == 0);

        let (prepared, start_tier, prev_active_url, prev_started, prev_failed_rounds, live_urls) = {
            let Ok(tr) = entry.tracker.lock() else {
                return None;
            };
            let live: Vec<(usize, String)> = urls
                .iter()
                .enumerate()
                .filter(|(_, u)| !tr.dead_urls.contains(u.as_str()))
                .map(|(i, u)| (i, u.clone()))
                .collect();
            if live.is_empty() {
                drop(tr);
                self.telemetry
                    .announces_suppressed_permanent
                    .fetch_add(1, Ordering::Relaxed);
                return None;
            }
            let Some(prep) = tr.plan_announce(
                event,
                left,
                is_seeding,
                Instant::now(),
                force_ignore_min_interval,
            ) else {
                drop(tr);
                if event == AnnounceEvent::None {
                    self.telemetry
                        .announces_suppressed_min_interval
                        .fetch_add(1, Ordering::Relaxed);
                }
                return None;
            };
            (
                prep,
                tr.tier_index,
                tr.active_tracker_url.clone(),
                tr.session_started,
                tr.active_failed_rounds,
                live,
            )
        };

        let timeout = if event == AnnounceEvent::Stopped {
            Duration::from_secs(self.cfg.shutdown_announce_timeout_secs.max(1))
        } else {
            Duration::from_secs(self.cfg.announce_timeout_secs.max(3))
        };
        let port = self.effective_listen_port();

        let rotate_from_tier = |list: &[(usize, String)]| -> Vec<(usize, String)> {
            if list.is_empty() {
                return Vec::new();
            }
            let start_pos = list.iter().position(|(i, _)| *i >= start_tier).unwrap_or(0);
            (0..list.len())
                .map(|off| list[(start_pos + off) % list.len()].clone())
                .collect()
        };
        // BEP-27: a private torrent uses one tracker at a time. URLs sharing the active
        // tracker's identity are that same tracker and are tried freely; a different tracker
        // is considered only once the active one has failed `SWITCH_MIN_FAILED_ROUNDS` rounds
        // in a row (or has no usable URL left).
        let ordered_urls: Vec<(usize, String)> =
            match prev_active_url.as_deref().filter(|_| policy.is_private) {
                Some(act) => {
                    let act_id = tracker_identity(act);
                    let (mut aliases, others): (Vec<_>, Vec<_>) = live_urls
                        .iter()
                        .cloned()
                        .partition(|(_, u)| tracker_identity(u) == act_id);
                    if let Some(pos) = aliases.iter().position(|(_, u)| u == act) {
                        aliases.rotate_left(pos);
                    }
                    let may_switch = prepared.event != AnnounceEvent::Stopped
                        && (aliases.is_empty()
                            || prev_failed_rounds.saturating_add(1) >= SWITCH_MIN_FAILED_ROUNDS);
                    if may_switch {
                        aliases.extend(rotate_from_tier(&others));
                    }
                    if aliases.is_empty() {
                        // `stopped` with the active tracker gone: nothing to tell anyone else.
                        if let Ok(mut tr) = entry.tracker.lock() {
                            tr.abandon_session();
                        }
                        return None;
                    }
                    aliases
                }
                // No tracker holds a session of ours: a private `stopped` goes to one tracker
                // only, anything else may walk the tiers.
                None if policy.is_private && prepared.event == AnnounceEvent::Stopped => {
                    rotate_from_tier(&live_urls).into_iter().take(1).collect()
                }
                None if !policy.is_private && prepared.event == AnnounceEvent::Stopped => {
                    if let Some(act) = prev_active_url.as_deref() {
                        if let Some((idx, u)) = live_urls.iter().find(|(_, u)| u == act) {
                            vec![(*idx, u.clone())]
                        } else {
                            if let Ok(mut tr) = entry.tracker.lock() {
                                tr.abandon_session();
                            }
                            return None;
                        }
                    } else {
                        rotate_from_tier(&live_urls).into_iter().take(1).collect()
                    }
                }
                None => rotate_from_tier(&live_urls),
            };

        let mut last_err = None;
        let mut last_directive = TrackerRetryDirective::Backoff;
        let mut last_outage_suspected = false;
        let mut last_url = ordered_urls[0].1.clone();
        let mut cur_prepared = prepared.clone();
        let mut switched_from_active = false;
        let t_start = Instant::now();
        for (idx, url) in ordered_urls {
            if let Some(tok) = cancel_tok {
                if tok.is_cancelled() {
                    return None;
                }
            }
            if let Some(exp) = expected_epoch {
                if entry.lifecycle_epoch.load(Ordering::Acquire) != exp {
                    return None;
                }
            }

            // BEP-27 strict multi-tracker switch: never mix peers across private trackers
            // and never carry tracker A's byte counters/tracker_id onto tracker B.
            if policy.is_private
                && cur_prepared.event != AnnounceEvent::Stopped
                && !switched_from_active
            {
                if let Some(ref old_url) = prev_active_url {
                    if tracker_identity(&url) != tracker_identity(old_url) {
                        switched_from_active = true;
                        let stop_timeout = Duration::from_secs(
                            self.cfg.shutdown_announce_timeout_secs.clamp(1, 3),
                        );
                        if prev_started {
                            // The old tracker is owed a `stopped` carrying everything it has
                            // not acknowledged. If it cannot take it now, park it: those bytes
                            // were really transferred and must not be silently dropped.
                            let mut owed = ParkedStop {
                                announce_url: old_url.clone(),
                                uploaded: prepared.uploaded,
                                downloaded: prepared.downloaded,
                                corrupt: prepared.corrupt,
                                left: prepared.left,
                                key: prepared.key.clone(),
                                tracker_id: prepared.tracker_id.clone(),
                                attempts: 0,
                            };
                            if self
                                .send_parked_stop(&meta, port, &mut owed, stop_timeout)
                                .await
                                == crate::tracker::ParkedStopOutcome::Retryable
                            {
                                if let Ok(mut tr) = entry.tracker.lock() {
                                    tr.push_parked_stop(owed);
                                }
                            }
                        }
                        self.disconnect_all_peers_and_clear_candidates(entry);
                        if let Ok(mut tr) = entry.tracker.lock() {
                            tr.reset_for_tracker_switch(
                                &url,
                                prepared.event == AnnounceEvent::Completed,
                            );
                        }
                        cur_prepared = PreparedAnnounce {
                            uploaded: 0,
                            downloaded: 0,
                            corrupt: 0,
                            left,
                            event: AnnounceEvent::Started,
                            numwant: if is_seeding { 0 } else { 50 },
                            key: prepared.key.clone(),
                            tracker_id: None,
                        };
                    }
                }
            }

            // Unconditionally close any earlier parked session on `url`'s tracker before
            // sending `started`, regardless of whether `prev_active_url` was `Some` or `None`,
            // and never re-queue after `started` so a stale `stopped` cannot follow `started`.
            if cur_prepared.event == AnnounceEvent::Started {
                let target_id = tracker_identity(&url);
                let earlier: Vec<ParkedStop> = entry
                    .tracker
                    .lock()
                    .map(|mut tr| {
                        let (same, rest) = std::mem::take(&mut tr.parked_stops)
                            .into_iter()
                            .partition(|p| tracker_identity(&p.announce_url) == target_id);
                        tr.parked_stops = rest;
                        same
                    })
                    .unwrap_or_default();
                if !earlier.is_empty() {
                    let stop_timeout =
                        Duration::from_secs(self.cfg.shutdown_announce_timeout_secs.clamp(1, 3));
                    for mut owed in earlier {
                        let _ = self
                            .send_parked_stop(&meta, port, &mut owed, stop_timeout)
                            .await;
                    }
                }
            }

            last_url = url.clone();
            self.telemetry
                .announces_total
                .fetch_add(1, Ordering::Relaxed);
            let params = AnnounceParams {
                announce_url: url.clone(),
                info_hash: meta.info_hash_v1,
                peer_id: self.peer_id,
                port,
                uploaded: cur_prepared.uploaded,
                downloaded: cur_prepared.downloaded,
                left: cur_prepared.left,
                event: cur_prepared.event,
                numwant: if cur_prepared.numwant > 0 && !policy.is_private {
                    200
                } else {
                    cur_prepared.numwant
                },
                key: Some(cur_prepared.key.clone()),
                is_private: policy.is_private,
                corrupt: cur_prepared.corrupt,
                tracker_id: cur_prepared.tracker_id.clone(),
                encryption_mode: self.cfg.encryption_mode,
                announce_dual_stack_ip: self.cfg.announce_dual_stack_ip,
                listen_addr: self.cfg.listen_addr.clone(),
                announce_ipv4: self.cfg.announce_ipv4,
                announce_ipv6: self.cfg.announce_ipv6,
                approved_private_trackers: policy_cfg.approved_private_trackers.clone(),
            };
            // Mark `pending_stopped` BEFORE sending `Started` on the wire so canceling an
            // in-flight `Started` still permits `stop_swarm` / shutdown to emit `stopped`.
            let prev_pending_stopped = if cur_prepared.event == AnnounceEvent::Started {
                entry.tracker.lock().ok().map(|mut tr| {
                    let prev = tr.pending_stopped;
                    tr.pending_stopped = true;
                    prev
                })
            } else {
                None
            };
            let ann_res = if let Some(tok) = cancel_tok {
                tokio::select! {
                    _ = tok.cancelled() => return None,
                    r = announce_outcome_with_policy(
                        &self.http,
                        &params,
                        &policy_cfg,
                        timeout,
                        self.cfg.ssrf_mitigation,
                        self.cfg.bind_interface.as_deref(),
                        self.cfg.proxy_url.as_deref(),
                        &self.cfg.user_agent,
                    ) => r,
                }
            } else {
                announce_outcome_with_policy(
                    &self.http,
                    &params,
                    &policy_cfg,
                    timeout,
                    self.cfg.ssrf_mitigation,
                    self.cfg.bind_interface.as_deref(),
                    self.cfg.proxy_url.as_deref(),
                    &self.cfg.user_agent,
                )
                .await
            };
            match ann_res {
                Ok(AnnounceOutcome::Ok(resp)) => {
                    let latency_ms = t_start.elapsed().as_millis() as u64;
                    let stale_stopped = cur_prepared.event == AnnounceEvent::Stopped
                        && (expected_epoch.is_some_and(|exp| {
                            entry.lifecycle_epoch.load(Ordering::Acquire) != exp
                        }) || entry
                            .swarm_cancel
                            .lock()
                            .map(|g| g.is_some())
                            .unwrap_or(false));
                    if !stale_stopped {
                        entry.merge_peer_candidates_with_priority(&resp.peers, port, true);
                        if let Ok(mut tr) = entry.tracker.lock() {
                            tr.tier_index = idx;
                            tr.commit_announce_success(
                                &url,
                                &cur_prepared,
                                &resp,
                                latency_ms,
                                Instant::now(),
                            );
                        }
                    }
                    self.telemetry.announces_ok.fetch_add(1, Ordering::Relaxed);
                    match cur_prepared.event {
                        AnnounceEvent::Started => {
                            self.telemetry
                                .events_started_sent
                                .fetch_add(1, Ordering::Relaxed);
                        }
                        AnnounceEvent::Completed => {
                            self.telemetry
                                .events_completed_sent
                                .fetch_add(1, Ordering::Relaxed);
                        }
                        AnnounceEvent::Stopped => {
                            self.telemetry
                                .events_stopped_sent
                                .fetch_add(1, Ordering::Relaxed);
                        }
                        AnnounceEvent::None => {
                            self.telemetry
                                .events_periodic_sent
                                .fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    let msg = format!(
                        "ok (peers={}, seeders={}, interval={}s)",
                        resp.peers.len(),
                        resp.complete.unwrap_or(0),
                        resp.interval
                    );
                    if !stale_stopped {
                        if let Ok(mut st) = entry.tracker_status.lock() {
                            *st = Some(msg.clone());
                        }
                        if matches!(
                            cur_prepared.event,
                            AnnounceEvent::Started
                                | AnnounceEvent::Completed
                                | AnnounceEvent::Stopped
                        ) {
                            entry.mark_dirty();
                        }
                        if cur_prepared.event != AnnounceEvent::Stopped {
                            self.schedule_next_announce_for(entry, &meta.info_hash_v1_hex);
                        }
                    }
                    let active_id = (cur_prepared.event != AnnounceEvent::Stopped || stale_stopped)
                        .then(|| tracker_identity(&url));
                    self.deliver_parked_stops(entry, &meta, port, active_id.as_deref())
                        .await;
                    return Some(msg);
                }
                Ok(AnnounceOutcome::Failure(fail)) => {
                    if let Some(prev) = prev_pending_stopped {
                        if let Ok(mut tr) = entry.tracker.lock() {
                            tr.pending_stopped = prev;
                        }
                    }
                    last_err = Some(redact_error_urls(&fail.reason));
                    last_directive = fail.retry;
                    // "Not registered" is what a tracker outage looks like from the outside, so
                    // judge it against how this host is treating the rest of the fleet.
                    let dormant_since = entry.tracker.lock().ok().and_then(|tr| tr.dormant_since);
                    let host_health = self.tracker_host_health(entry, &url, dormant_since);
                    let mut first_dormant = false;
                    if let Ok(mut tr) = entry.tracker.lock() {
                        last_directive =
                            tr.effective_retry_directive(&fail, Instant::now(), host_health);
                        first_dormant = last_directive == TrackerRetryDirective::Dormant
                            && tr.dormant_failures == 0;
                        if last_directive == TrackerRetryDirective::Never {
                            tr.dead_urls.insert(url.clone());
                        }
                    }
                    if last_directive == TrackerRetryDirective::Dormant {
                        last_outage_suspected = host_health.outage_suspected();
                        if first_dormant {
                            let (event, detail) = if last_outage_suspected {
                                (
                                    "tracker_outage_suspected",
                                    "most torrents on this tracker report unregistered; keeping sessions alive",
                                )
                            } else {
                                (
                                    "tracker_unregistered_dormant",
                                    "tracker reports unregistered; retrying at tracker interval",
                                )
                            };
                            self.telemetry.record_security_event(
                                event,
                                "warn",
                                None,
                                Some(meta.info_hash_v1_hex.as_str()),
                                detail,
                            );
                        }
                        // The tracker answered authoritatively: failing over to another
                        // tracker (and dropping the swarm, BEP-27) would not help.
                        last_url = url.clone();
                        break;
                    }
                }
                Err(e) => {
                    if let Some(prev) = prev_pending_stopped {
                        if let Ok(mut tr) = entry.tracker.lock() {
                            tr.pending_stopped = prev;
                        }
                    }
                    if is_vpn_kill_switch_error(&e) {
                        self.telemetry
                            .vpn_kill_switch_blocks
                            .fetch_add(1, Ordering::Relaxed);
                    }
                    last_err = Some(redact_error_urls(&e.to_string()));
                    last_directive = TrackerRetryDirective::Backoff;
                }
            }
        }

        // Every URL we were allowed to try failed. For a private torrent with an active
        // tracker that is one more failed round toward permitting a switch; a dormant
        // ("unregistered") answer is the tracker speaking, not the tracker failing.
        if policy.is_private
            && prev_active_url.is_some()
            && !switched_from_active
            && cur_prepared.event != AnnounceEvent::Stopped
            && last_directive != TrackerRetryDirective::Dormant
        {
            if let Ok(mut tr) = entry.tracker.lock() {
                tr.active_failed_rounds = tr.active_failed_rounds.saturating_add(1);
            }
        }
        let err_str = last_err.unwrap_or_else(|| "unknown".into());
        let latency_ms = t_start.elapsed().as_millis() as u64;
        let stale_stopped = cur_prepared.event == AnnounceEvent::Stopped
            && (expected_epoch
                .is_some_and(|exp| entry.lifecycle_epoch.load(Ordering::Acquire) != exp)
                || entry
                    .swarm_cancel
                    .lock()
                    .map(|g| g.is_some())
                    .unwrap_or(false));
        let mut all_dead_now = false;
        if !stale_stopped {
            if let Ok(mut tr) = entry.tracker.lock() {
                tr.commit_announce_failure_with_directive(
                    &last_url,
                    &cur_prepared,
                    &err_str,
                    last_directive,
                    &urls,
                    latency_ms,
                    Instant::now(),
                );
                all_dead_now = !urls.is_empty() && urls.iter().all(|u| tr.dead_urls.contains(u));
            }
        }
        self.telemetry
            .announces_failed
            .fetch_add(1, Ordering::Relaxed);
        if last_directive == TrackerRetryDirective::Never && all_dead_now {
            self.telemetry
                .announces_suppressed_permanent
                .fetch_add(1, Ordering::Relaxed);
        }
        if last_directive == TrackerRetryDirective::Dormant {
            self.telemetry
                .announces_dormant
                .fetch_add(1, Ordering::Relaxed);
        }
        let err_msg = if last_directive == TrackerRetryDirective::Never && all_dead_now {
            format!("stopped (permanent): {err_str}")
        } else if last_directive == TrackerRetryDirective::Dormant && last_outage_suspected {
            format!("dormant (tracker outage suspected, retrying): {err_str}")
        } else if last_directive == TrackerRetryDirective::Dormant {
            format!("dormant (retrying): {err_str}")
        } else {
            format!("error: {err_str}")
        };
        if !stale_stopped {
            if let Ok(mut st) = entry.tracker_status.lock() {
                *st = Some(err_msg.clone());
            }
            entry.mark_dirty();
            if cur_prepared.event != AnnounceEvent::Stopped {
                self.schedule_next_announce_for(entry, &meta.info_hash_v1_hex);
            }
        }
        Some(err_msg)
    }

    /// Send one owed `stopped`, distinguishing acknowledgement from permanent rejection.
    async fn send_parked_stop(
        &self,
        meta: &TorrentMetainfo,
        port: u16,
        owed: &mut ParkedStop,
        timeout: Duration,
    ) -> crate::tracker::ParkedStopOutcome {
        owed.attempts = owed.attempts.saturating_add(1);
        let policy_cfg = self.policy_cfg();
        let params = AnnounceParams {
            announce_url: owed.announce_url.clone(),
            info_hash: meta.info_hash_v1,
            peer_id: self.peer_id,
            port,
            uploaded: owed.uploaded,
            downloaded: owed.downloaded,
            left: owed.left,
            event: AnnounceEvent::Stopped,
            numwant: 0,
            key: Some(owed.key.clone()),
            is_private: true,
            corrupt: owed.corrupt,
            tracker_id: owed.tracker_id.clone(),
            encryption_mode: self.cfg.encryption_mode,
            announce_dual_stack_ip: self.cfg.announce_dual_stack_ip,
            listen_addr: self.cfg.listen_addr.clone(),
            announce_ipv4: self.cfg.announce_ipv4,
            announce_ipv6: self.cfg.announce_ipv6,
            approved_private_trackers: policy_cfg.approved_private_trackers.clone(),
        };
        if let Err(e) = crate::policy::check_tracker_url_policy(&owed.announce_url, &policy_cfg) {
            warn!(url = %crate::tracker::redact_error_urls(&owed.announce_url), error = %e, "abandoning parked stop blocked by tracker policy");
            self.telemetry
                .parked_stops_abandoned
                .fetch_add(1, Ordering::Relaxed);
            return crate::tracker::ParkedStopOutcome::PermanentReject;
        }
        match announce_outcome_with_policy(
            &self.http,
            &params,
            &policy_cfg,
            timeout,
            self.cfg.ssrf_mitigation,
            self.cfg.bind_interface.as_deref(),
            self.cfg.proxy_url.as_deref(),
            &self.cfg.user_agent,
        )
        .await
        {
            Ok(AnnounceOutcome::Ok(_)) => {
                self.telemetry
                    .parked_stops_delivered
                    .fetch_add(1, Ordering::Relaxed);
                crate::tracker::ParkedStopOutcome::Delivered
            }
            Ok(AnnounceOutcome::Failure(fail)) if fail.retry == TrackerRetryDirective::Never => {
                self.telemetry
                    .parked_stops_abandoned
                    .fetch_add(1, Ordering::Relaxed);
                crate::tracker::ParkedStopOutcome::PermanentReject
            }
            Ok(AnnounceOutcome::Failure(_)) => crate::tracker::ParkedStopOutcome::Retryable,
            Err(e) => {
                if is_vpn_kill_switch_error(&e) {
                    self.telemetry
                        .vpn_kill_switch_blocks
                        .fetch_add(1, Ordering::Relaxed);
                }
                crate::tracker::ParkedStopOutcome::Retryable
            }
        }
    }

    /// After a successful announce (or on shutdown when `active_identity` is `None`), retry
    /// each owed `stopped` once. Skips/drops entries matching `active_identity`, retires
    /// permanent rejections immediately, and stops retryable ones after `PARKED_STOP_MAX_ATTEMPTS`.
    pub(crate) async fn deliver_parked_stops(
        &self,
        entry: &Arc<TorrentRuntimeEntry>,
        meta: &TorrentMetainfo,
        port: u16,
        active_identity: Option<&str>,
    ) {
        let owed: Vec<ParkedStop> = entry
            .tracker
            .lock()
            .map(|mut tr| std::mem::take(&mut tr.parked_stops))
            .unwrap_or_default();
        if owed.is_empty() {
            return;
        }
        let timeout = Duration::from_secs(self.cfg.shutdown_announce_timeout_secs.clamp(1, 3));
        let mut keep = Vec::new();
        for mut p in owed {
            if active_identity.is_some_and(|act| tracker_identity(&p.announce_url) == act) {
                continue;
            }
            match self.send_parked_stop(meta, port, &mut p, timeout).await {
                crate::tracker::ParkedStopOutcome::Delivered
                | crate::tracker::ParkedStopOutcome::PermanentReject => {}
                crate::tracker::ParkedStopOutcome::Retryable => {
                    if p.attempts < PARKED_STOP_MAX_ATTEMPTS {
                        keep.push(p);
                    } else {
                        self.telemetry
                            .parked_stops_abandoned
                            .fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        }
        if !keep.is_empty() {
            if let Ok(mut tr) = entry.tracker.lock() {
                let newer = std::mem::take(&mut tr.parked_stops);
                for p in keep {
                    tr.push_parked_stop(p);
                }
                for p in newer {
                    tr.push_parked_stop(p);
                }
            }
        }
    }

    /// How the other torrents announcing to `url`'s host are doing right now. Returns an
    /// empty (inconclusive) snapshot when the torrent table is momentarily write-locked, which
    /// errs toward keeping a session alive. Siblings only count as healthy when their last
    /// successful announce is at least as recent as `dormant_since`.
    fn tracker_host_health(
        &self,
        entry: &Arc<TorrentRuntimeEntry>,
        url: &str,
        dormant_since: Option<Instant>,
    ) -> TrackerHostHealth {
        let mut health = TrackerHostHealth::default();
        let Some(host) = url::Url::parse(url)
            .ok()
            .and_then(|u| u.host_str().map(str::to_ascii_lowercase))
        else {
            return health;
        };
        let Ok(entries) = self.entries.try_read() else {
            return health;
        };
        // This torrent is about to be counted as failing.
        health.registration_failing = 1;
        for other in entries.values() {
            if Arc::ptr_eq(other, entry) {
                continue;
            }
            let Ok(tr) = other.tracker.lock() else {
                continue;
            };
            if tr.last_announce_host() != Some(host.as_str()) {
                continue;
            }
            if tr.last_announce_ok()
                && tr
                    .last_ok_instant
                    .is_some_and(|t| dormant_since.is_none_or(|ds| t >= ds))
            {
                health.healthy += 1;
            } else if tr.registration_failing {
                health.registration_failing += 1;
            }
        }
        health
    }

    async fn lookup_scheduled_entry(&self, hash: &str) -> Option<Arc<TorrentRuntimeEntry>> {
        if let Some(e) = self.entries.read().await.get(hash).cloned() {
            return Some(e);
        }
        self.scheduled_entries
            .lock()
            .ok()
            .and_then(|g| g.get(hash).and_then(Weak::upgrade))
    }

    pub(crate) fn schedule_next_announce_for(&self, entry: &Arc<TorrentRuntimeEntry>, hash: &str) {
        if matches!(
            entry.current_state(),
            TransferState::Error | TransferState::Paused | TransferState::Queued
        ) {
            self.announce_scheduler.unschedule(hash);
            return;
        }
        let is_active_swarm = entry
            .swarm_cancel
            .lock()
            .is_ok_and(|g| g.as_ref().is_some_and(|t| !t.is_cancelled()));
        if !is_active_swarm {
            self.announce_scheduler.unschedule(hash);
            return;
        }
        let now = Instant::now();
        let next_due = entry.tracker.lock().ok().and_then(|tr| {
            if let Some(t) = tr.next_announce_at {
                // Clamp to at least 1s ahead when already in the past after a suppressed announce
                // so a broken/suppressed tracker can never spin the heap at 100% CPU.
                Some(if t <= now {
                    now + Duration::from_secs(1)
                } else {
                    t
                })
            } else if !tr.session_started && tr.last_announce_at.is_none() {
                Some(now + Duration::from_secs(5))
            } else if !entry.policy().is_private
                && matches!(
                    entry.current_state(),
                    TransferState::Downloading | TransferState::FetchingMetadata
                )
            {
                let refresh_secs = tr.min_interval_secs.max(120);
                tr.last_announce_at
                    .map(|last| last + Duration::from_secs(refresh_secs))
            } else {
                None
            }
        });
        if let Some(due_at) = next_due {
            self.announce_scheduler.schedule(hash.to_string(), due_at);
        } else {
            self.announce_scheduler.unschedule(hash);
        }
    }

    async fn run_scheduled_announce_for_entry(
        &self,
        entry: &Arc<TorrentRuntimeEntry>,
        hash: &str,
        swarm_tok: &CancellationToken,
    ) {
        if swarm_tok.is_cancelled()
            || matches!(
                entry.current_state(),
                TransferState::Error | TransferState::Paused | TransferState::Queued
            )
        {
            self.announce_scheduler.unschedule(hash);
            return;
        }
        let now = Instant::now();
        let (due_ev, is_retry) = {
            let tr_info = entry.tracker.lock().ok().map(|t| {
                let ev = t.next_due_event(now);
                let needs_initial_start =
                    ev.is_none() && !t.session_started && t.last_announce_at.is_none();
                let had_prior = t.last_announce_at.is_some();
                (
                    ev,
                    needs_initial_start,
                    had_prior,
                    t.min_interval_secs,
                    t.session_started,
                    t.last_announce_at,
                )
            });
            match tr_info {
                Some((Some(ev), _, had_prior, _, _, _)) => {
                    (Some(ev), had_prior && ev != AnnounceEvent::None)
                }
                Some((None, true, _, _, _, _)) => (Some(AnnounceEvent::Started), false),
                Some((None, false, _, min_i, session_started, last_ann))
                    if !entry.policy().is_private
                        && matches!(
                            entry.current_state(),
                            TransferState::Downloading | TransferState::FetchingMetadata
                        )
                        && entry.connected_peers_count() == 0
                        && entry
                            .peer_candidates
                            .lock()
                            .map(|g| g.is_empty())
                            .unwrap_or(false) =>
                {
                    let refresh_secs = min_i.max(120);
                    if session_started
                        && last_ann.is_some_and(|last| {
                            now.saturating_duration_since(last) >= Duration::from_secs(refresh_secs)
                        })
                    {
                        (Some(AnnounceEvent::None), false)
                    } else {
                        (None, false)
                    }
                }
                _ => (None, false),
            }
        };
        if let Some(ev) = due_ev {
            if is_retry {
                self.telemetry
                    .announces_retried_backoff
                    .fetch_add(1, Ordering::Relaxed);
            }
            tokio::select! {
                biased;
                _ = swarm_tok.cancelled() => return,
                _ = self.announce_event(entry, ev, ev != AnnounceEvent::None) => {}
            }
        }
        if !swarm_tok.is_cancelled() {
            self.schedule_next_announce_for(entry, hash);
        }
    }

    /// Spawn the 3 centralized coordinator schedulers (`AnnounceScheduler`, `ChokeScheduler`,
    /// `DialScheduler`) once per run cycle, replacing per-torrent timer tasks.
    pub(crate) fn ensure_schedulers_running(&self) {
        let run_cancel = self.run_cancel_token();
        if run_cancel.is_cancelled() {
            return;
        }
        let sched_tok = {
            let Ok(mut g) = self.schedulers_cancel.lock() else {
                return;
            };
            if g.as_ref().is_some_and(|t| !t.is_cancelled()) {
                return;
            }
            let tok = run_cancel.child_token();
            *g = Some(tok.clone());
            tok
        };

        // 1. Centralized AnnounceScheduler min-heap loop (O(1) idle, ~5.5 wakeups/s for 10k seeds).
        {
            let coord = self.clone();
            let tok = sched_tok.clone();
            tokio::spawn(async move {
                let notify = coord.announce_scheduler.notify_handle();
                let announce_sem = Arc::new(tokio::sync::Semaphore::new(64));
                loop {
                    if tok.is_cancelled() {
                        break;
                    }
                    let next_due = coord.announce_scheduler.peek_next_due();
                    match next_due {
                        None => {
                            tokio::select! {
                                biased;
                                _ = tok.cancelled() => break,
                                _ = notify.notified() => continue,
                            }
                        }
                        Some(due_at) => {
                            let now = Instant::now();
                            if due_at > now {
                                let wait = due_at.saturating_duration_since(now);
                                tokio::select! {
                                    biased;
                                    _ = tok.cancelled() => break,
                                    _ = notify.notified() => continue,
                                    _ = tokio::time::sleep(wait) => {}
                                }
                            }
                        }
                    }
                    let due_hashes = coord.announce_scheduler.pop_due(Instant::now());
                    for hash in due_hashes {
                        if tok.is_cancelled() {
                            break;
                        }
                        let Some(entry) = coord.lookup_scheduled_entry(&hash).await else {
                            continue;
                        };
                        if matches!(
                            entry.current_state(),
                            TransferState::Error | TransferState::Paused | TransferState::Queued
                        ) {
                            continue;
                        }
                        let swarm_tok = entry.swarm_cancel.lock().ok().and_then(|g| g.clone());
                        let Some(swarm_tok) = swarm_tok else {
                            continue;
                        };
                        if swarm_tok.is_cancelled() {
                            continue;
                        }
                        let Ok(permit) = Arc::clone(&announce_sem).acquire_owned().await else {
                            break;
                        };
                        let c = coord.clone();
                        tokio::spawn(async move {
                            let _permit = permit;
                            c.run_scheduled_announce_for_entry(&entry, &hash, &swarm_tok)
                                .await;
                        });
                    }
                }
            });
        }

        // 2. Centralized ChokeScheduler loop (iterates ONLY torrents with connected_peers > 0).
        {
            let coord = self.clone();
            let tok = sched_tok.clone();
            tokio::spawn(async move {
                let wake = coord.choke_scheduler.notify_handle();
                let mut opt_idx = 0usize;
                let mut sweep_tick = 0usize;
                loop {
                    if tok.is_cancelled() {
                        break;
                    }
                    if coord.choke_scheduler.is_empty() {
                        tokio::select! {
                            biased;
                            _ = tok.cancelled() => break,
                            _ = wake.notified() => continue,
                        }
                    }
                    let choke_secs = coord
                        .dials
                        .choke_rotation_secs
                        .load(Ordering::Relaxed)
                        .clamp(5, 30);
                    tokio::select! {
                        biased;
                        _ = tok.cancelled() => break,
                        _ = tokio::time::sleep(Duration::from_secs(choke_secs)) => {}
                    }
                    opt_idx = opt_idx.wrapping_add(1);
                    sweep_tick = sweep_tick.wrapping_add(1);
                    let active = coord.choke_scheduler.snapshot_active();
                    for hash in active {
                        let Some(entry) = coord.lookup_scheduled_entry(&hash).await else {
                            coord.choke_scheduler.mark_no_peers(&hash);
                            continue;
                        };
                        if entry.connected_peers_count() == 0 {
                            coord.choke_scheduler.mark_no_peers(&hash);
                            continue;
                        }
                        coord.run_choker(&entry, opt_idx);
                        if sweep_tick.is_multiple_of(2)
                            && entry.current_state() == TransferState::Seeding
                        {
                            coord.sweep_seeding_peers(&entry);
                        }
                    }
                }
            });
        }

        // 3. Centralized DialScheduler loop (iterates ONLY Downloading | FetchingMetadata).
        {
            let coord = self.clone();
            let tok = sched_tok;
            tokio::spawn(async move {
                let wake = coord.dial_scheduler.notify_handle();
                let mut last_disk_check = Instant::now();
                loop {
                    if tok.is_cancelled() {
                        break;
                    }
                    if coord.dial_scheduler.is_empty() {
                        tokio::select! {
                            biased;
                            _ = tok.cancelled() => break,
                            _ = wake.notified() => continue,
                        }
                    }
                    tokio::select! {
                        biased;
                        _ = tok.cancelled() => break,
                        _ = wake.notified() => {}
                        _ = tokio::time::sleep(Duration::from_millis(50)) => {}
                    }
                    let active = coord.dial_scheduler.snapshot_active();
                    let check_disk = last_disk_check.elapsed() >= Duration::from_secs(5);
                    if check_disk {
                        last_disk_check = Instant::now();
                    }
                    for hash in active {
                        let Some(entry) = coord.lookup_scheduled_entry(&hash).await else {
                            coord.dial_scheduler.unregister(&hash);
                            continue;
                        };
                        let st = entry.current_state();
                        if !matches!(
                            st,
                            TransferState::Downloading | TransferState::FetchingMetadata
                        ) {
                            coord.dial_scheduler.unregister(&hash);
                            continue;
                        }
                        let swarm_tok = entry.swarm_cancel.lock().ok().and_then(|g| g.clone());
                        let Some(swarm_tok) = swarm_tok else {
                            coord.dial_scheduler.unregister(&hash);
                            continue;
                        };
                        if swarm_tok.is_cancelled() {
                            coord.dial_scheduler.unregister(&hash);
                            continue;
                        }
                        coord.dial_candidates(&entry, &swarm_tok).await;
                        if check_disk
                            && st == TransferState::Downloading
                            && coord.check_low_disk_space_and_pause(&entry).await
                        {
                            coord.dial_scheduler.unregister(&hash);
                        }
                    }
                }
            });
        }
    }

    pub async fn start_swarm(&self, entry: Arc<TorrentRuntimeEntry>) {
        self.start_swarm_with_delay(entry, Duration::ZERO).await;
    }

    pub async fn start_swarm_with_delay(
        &self,
        entry: Arc<TorrentRuntimeEntry>,
        initial_announce_delay: Duration,
    ) {
        entry.cancel_pending_stop();
        entry.dl_meter.attach_dials(Arc::clone(&self.dials));
        entry.ul_meter.attach_dials(Arc::clone(&self.dials));
        entry.attach_dial_wake(self.dial_scheduler.notify_handle());
        if let Ok(mut pk) = entry.picker.lock() {
            pk.set_runtime_hooks(
                Arc::clone(&self.dials),
                Arc::clone(&self.telemetry),
                Arc::clone(&entry.piece_buf_pool),
            );
            pk.set_active_downloading_swarms(Arc::clone(&self.active_downloading_swarms));
        }
        let token = {
            let Ok(mut g) = entry.swarm_cancel.lock() else {
                return;
            };
            if let Some(old) = g.take() {
                old.cancel();
            }
            let t = CancellationToken::new();
            *g = Some(t.clone());
            t
        };

        let hash = entry.metainfo_arc().info_hash_v1_hex.clone();
        if let Ok(mut g) = self.scheduled_entries.lock() {
            g.insert(hash.clone(), Arc::downgrade(&entry));
        }
        self.ensure_schedulers_running();

        let state_now = entry.current_state();
        entry.sync_state_atomic(state_now);
        self.set_swarm_downloading(&hash, state_now == TransferState::Downloading);
        if matches!(
            state_now,
            TransferState::Downloading | TransferState::FetchingMetadata
        ) {
            self.dial_scheduler.register_downloading(&hash);
        } else {
            self.dial_scheduler.unregister(&hash);
        }
        if entry.connected_peers_count() > 0 {
            self.choke_scheduler.mark_has_peers(&hash);
        }
        self.dht_notify.notify_one();

        #[cfg(feature = "bt-public-discovery")]
        if entry.policy().webseed_enabled
            && !entry.policy().is_private
            && !self.is_strict_private_mode()
            && !entry.metainfo_arc().url_list.is_empty()
            && !crate::net_guard::non_empty_opt(self.cfg.proxy_url.as_deref())
                .is_some_and(crate::net_guard::is_socks5_proxy)
        {
            let ws_coord = self.clone();
            let ws_entry = Arc::clone(&entry);
            let ws_tok = token.clone();
            tokio::spawn(async move {
                crate::public_discovery::webseed::run_webseed_worker(ws_coord, ws_entry, ws_tok)
                    .await;
            });
        }

        let already_started = entry.tracker.lock().is_ok_and(|tr| tr.session_started);
        if already_started {
            self.schedule_next_announce_for(&entry, &hash);
        } else if initial_announce_delay.is_zero() {
            let (init_tx, init_rx) = tokio::sync::oneshot::channel::<()>();
            let ann_coord = self.clone();
            let ann_entry = Arc::clone(&entry);
            let ann_tok = token.clone();
            let ann_hash = hash.clone();
            tokio::spawn(async move {
                tokio::select! {
                    _ = ann_tok.cancelled() => return,
                    _ = ann_coord.announce_event(&ann_entry, AnnounceEvent::Started, true) => {}
                }
                if !ann_tok.is_cancelled() {
                    ann_coord.schedule_next_announce_for(&ann_entry, &ann_hash);
                }
                let _ = init_tx.send(());
            });
            let init_wait_ms = self.dials.start_swarm_init_wait_ms.load(Ordering::Relaxed);
            if init_wait_ms > 0 {
                let _ = tokio::time::timeout(Duration::from_millis(init_wait_ms), init_rx).await;
            }
        } else {
            // Staggered boot seeds schedule directly into the centralized min-heap with ZERO
            // spawned sleep tasks.
            self.announce_scheduler
                .schedule(hash, Instant::now() + initial_announce_delay);
        }
    }

    /// BEP-27 strict tracker-switch isolation: drop every active peer, clear all
    /// queued/known peer candidates, and return in-flight blocks to the picker.
    pub fn disconnect_all_peers_and_clear_candidates(&self, entry: &Arc<TorrentRuntimeEntry>) {
        let drained: Vec<(u64, Bitfield)> = if let Ok(mut peers) = entry.peers.lock() {
            let items = peers
                .drain()
                .map(|(k, p)| {
                    p.cancel.cancel();
                    (k, p.peer_bf)
                })
                .collect();
            entry.set_connected_peers_count(0);
            items
        } else {
            Vec::new()
        };
        let hash = entry.metainfo_arc().info_hash_v1_hex.clone();
        self.choke_scheduler.mark_no_peers(&hash);
        if !drained.is_empty() {
            if let Ok(mut picker) = entry.picker.lock() {
                for (peer_key, bf) in drained {
                    picker.on_peer_disconnected(peer_key, &bf);
                }
            }
        }
        if let Ok(mut q) = entry.peer_candidates.lock() {
            q.clear();
        }
        if let Ok(mut known) = entry.known_peers.lock() {
            known.clear();
        }
        self.telemetry
            .bep27_tracker_switches
            .fetch_add(1, Ordering::Relaxed);
    }

    fn cancel_swarm_and_peers(entry: &Arc<TorrentRuntimeEntry>) {
        let prev = entry.swarm_cancel.lock().ok().and_then(|mut g| g.take());
        if let Some(tok) = prev {
            tok.cancel();
        }
        let drained: Vec<(u64, Bitfield)> = if let Ok(mut peers) = entry.peers.lock() {
            let items = peers
                .drain()
                .map(|(k, p)| {
                    p.cancel.cancel();
                    (k, p.peer_bf)
                })
                .collect();
            entry.set_connected_peers_count(0);
            items
        } else {
            Vec::new()
        };
        if !drained.is_empty() {
            if let Ok(mut picker) = entry.picker.lock() {
                for (peer_key, bf) in drained {
                    picker.on_peer_disconnected(peer_key, &bf);
                }
            }
        }
        entry.piece_buf_pool.clear();
    }

    fn unregister_and_cancel_swarm(&self, entry: &Arc<TorrentRuntimeEntry>) {
        let hash = entry.metainfo_arc().info_hash_v1_hex.clone();
        self.announce_scheduler.unschedule(&hash);
        self.choke_scheduler.mark_no_peers(&hash);
        self.dial_scheduler.unregister(&hash);
        self.set_swarm_downloading(&hash, false);
        if let Ok(mut g) = self.scheduled_entries.lock() {
            g.remove(&hash);
        }
        Self::cancel_swarm_and_peers(entry);
    }

    pub async fn stop_swarm(&self, entry: &Arc<TorrentRuntimeEntry>, flush_stopped: bool) {
        self.unregister_and_cancel_swarm(entry);
        if flush_stopped {
            let stop_epoch = entry.lifecycle_epoch.load(Ordering::Acquire);
            let _ = self
                .announce_event_with_guard(
                    entry,
                    AnnounceEvent::Stopped,
                    true,
                    Some(stop_epoch),
                    None,
                )
                .await;
        }
    }

    /// Stop the swarm and disconnect peers immediately, dispatching any `event=stopped`
    /// tracker announce in a tracked background task guarded by `lifecycle_epoch` + `announce_lock`.
    pub fn stop_swarm_detached(&self, entry: &Arc<TorrentRuntimeEntry>, flush_stopped: bool) {
        self.unregister_and_cancel_swarm(entry);
        if flush_stopped {
            let stop_epoch = entry.lifecycle_epoch.load(Ordering::Acquire);
            let stop_tok = CancellationToken::new();
            if let Ok(mut g) = entry.pending_stop_cancel.lock() {
                if let Some(old) = g.replace(stop_tok.clone()) {
                    old.cancel();
                }
            }
            self.detached_stop_inflight.fetch_add(1, Ordering::AcqRel);
            let guard = DetachedStopGuard {
                inflight: Arc::clone(&self.detached_stop_inflight),
                notify: Arc::clone(&self.detached_stop_notify),
            };
            let coord = self.clone();
            let entry = Arc::clone(entry);
            tokio::spawn(async move {
                let _guard = guard;
                if stop_tok.is_cancelled()
                    || entry.lifecycle_epoch.load(Ordering::Acquire) != stop_epoch
                {
                    return;
                }
                let _ = coord
                    .announce_event_with_guard(
                        &entry,
                        AnnounceEvent::Stopped,
                        true,
                        Some(stop_epoch),
                        Some(&stop_tok),
                    )
                    .await;
            });
        }
    }

    async fn dial_candidates(
        &self,
        entry: &Arc<TorrentRuntimeEntry>,
        swarm_cancel: &CancellationToken,
    ) {
        if !matches!(
            entry.current_state(),
            TransferState::Downloading | TransferState::FetchingMetadata
        ) {
            return;
        }
        let max_peers = (self.dials.max_peers_per_torrent.load(Ordering::Relaxed) as usize).max(1);
        let (connected_count, connected_addrs): (usize, HashSet<SocketAddr>) = {
            let Ok(g) = entry.peers.lock() else {
                return;
            };
            (g.len(), g.values().map(|p| p.addr).collect())
        };
        let waiting_cands = entry.peer_candidates.lock().map(|q| q.len()).unwrap_or(0);
        let verified = entry.downloaded_bytes.load(Ordering::Relaxed);
        let total = entry.metainfo_arc().total_size;
        let allow_hillclimb = total == 0 || verified.saturating_mul(100) / total.max(1) < 96;
        let bp_bytes = self
            .dials
            .disk_backpressure_threshold_mib
            .load(Ordering::Relaxed)
            .saturating_mul(1024 * 1024);
        let disk_backpressured = self
            .telemetry
            .write_queue_pending_bytes
            .load(Ordering::Relaxed)
            >= bp_bytes;

        if waiting_cands > 0
            && allow_hillclimb
            && !disk_backpressured
            && connected_count >= max_peers.saturating_sub(2)
        {
            let now_ms = entry.epoch.elapsed().as_millis() as u64;
            let total_rate = entry.dl_meter.rate_bps();
            let turnover_interval = Duration::from_secs(
                self.dials
                    .peer_turnover_interval_secs
                    .load(Ordering::Relaxed)
                    .max(1),
            );
            let turnover_pct = self.dials.peer_turnover_pct.load(Ordering::Relaxed) as usize;
            let turnover_cap = ((max_peers * turnover_pct) / 100).clamp(1, 3);
            let dead_cooldown = Duration::from_millis(
                self.dials
                    .dead_sweep_cooldown_ms
                    .load(Ordering::Relaxed)
                    .max(100),
            );
            let dead_batch_cap =
                (self.dials.dead_sweep_batch_cap.load(Ordering::Relaxed) as usize).max(1);
            let dead_unint_ms = self
                .dials
                .dead_uninterested_evict_ms
                .load(Ordering::Relaxed);
            let dead_choked_ms = self.dials.dead_choked_idle_evict_ms.load(Ordering::Relaxed);
            let dead_unchoked_ms = self
                .dials
                .dead_unchoked_snub_evict_ms
                .load(Ordering::Relaxed);
            let dead_sweep_due = entry
                .last_dead_sweep_at
                .lock()
                .map(|g| g.is_none_or(|t| t.elapsed() >= dead_cooldown))
                .unwrap_or(false);
            let hillclimb_due = entry
                .last_hillclimb_at
                .lock()
                .map(|g| g.is_none_or(|t| t.elapsed() >= turnover_interval))
                .unwrap_or(false);
            if dead_sweep_due || hillclimb_due {
                if dead_sweep_due {
                    if let Ok(mut g) = entry.last_dead_sweep_at.lock() {
                        *g = Some(Instant::now());
                    }
                }
                let mut evict_unint = 0u64;
                let mut evict_choked = 0u64;
                let mut evict_unchoked = 0u64;
                let mut evict_slow = 0u64;
                let to_evict: Vec<CancellationToken> = entry
                    .peers
                    .lock()
                    .ok()
                    .map(|peers| {
                        let mut dead: Vec<(u8, u64, CancellationToken)> = Vec::new();
                        let mut slow: Vec<(u64, CancellationToken)> = Vec::new();
                        let floor_bps = (total_rate / (connected_count.max(1) as u64) / 3)
                            .clamp(256 * 1024, 2 * 1024 * 1024);
                        for p in peers.values() {
                            if p.cancel.is_cancelled() {
                                continue;
                            }
                            let rate = p.dl_meter.rate_bps();
                            let age_ms = now_ms.saturating_sub(p.connected_at_ms);
                            let idle_ms =
                                now_ms.saturating_sub(p.last_block_rx_ms.load(Ordering::Relaxed));
                            if dead_sweep_due && rate < 256 * 1024 {
                                if !p.am_interested && age_ms > dead_unint_ms {
                                    dead.push((0, idle_ms, p.cancel.clone()));
                                } else if p.am_interested
                                    && p.peer_choking
                                    && rate == 0
                                    && age_ms > dead_choked_ms
                                    && idle_ms > dead_choked_ms
                                {
                                    dead.push((1, idle_ms, p.cancel.clone()));
                                } else if p.am_interested
                                    && !p.peer_choking
                                    && age_ms > dead_unchoked_ms
                                    && idle_ms > dead_choked_ms
                                    && rate < 32 * 1024
                                {
                                    dead.push((2, idle_ms, p.cancel.clone()));
                                }
                            }
                            if hillclimb_due && age_ms > 15_000 && idle_ms > 3_000 {
                                let lifetime_bps = p
                                    .downloaded_from_peer
                                    .load(Ordering::Relaxed)
                                    .saturating_mul(1000)
                                    / age_ms.max(1);
                                if rate < floor_bps && lifetime_bps < floor_bps {
                                    slow.push((rate, p.cancel.clone()));
                                }
                            }
                        }
                        if !dead.is_empty() {
                            dead.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| b.1.cmp(&a.1)));
                            let picked: Vec<(u8, u64, CancellationToken)> =
                                dead.into_iter().take(dead_batch_cap).collect();
                            for (kind, _, _) in &picked {
                                match kind {
                                    0 => evict_unint += 1,
                                    1 => evict_choked += 1,
                                    _ => evict_unchoked += 1,
                                }
                            }
                            picked.into_iter().map(|(_, _, t)| t).collect()
                        } else if hillclimb_due
                            && connected_count >= max_peers
                            && waiting_cands >= 10
                            && !slow.is_empty()
                        {
                            slow.sort_by_key(|(r, _)| *r);
                            let picked: Vec<(u64, CancellationToken)> =
                                slow.into_iter().take(turnover_cap).collect();
                            evict_slow = picked.len() as u64;
                            picked.into_iter().map(|(_, t)| t).collect()
                        } else {
                            Vec::new()
                        }
                    })
                    .unwrap_or_default();
                if evict_slow > 0 {
                    if let Ok(mut g) = entry.last_hillclimb_at.lock() {
                        *g = Some(Instant::now());
                    }
                    self.telemetry
                        .evictions_slow_turnover
                        .fetch_add(evict_slow, Ordering::Relaxed);
                }
                if evict_unint > 0 {
                    self.telemetry
                        .evictions_uninterested
                        .fetch_add(evict_unint, Ordering::Relaxed);
                }
                if evict_choked > 0 {
                    self.telemetry
                        .evictions_choked_idle
                        .fetch_add(evict_choked, Ordering::Relaxed);
                }
                if evict_unchoked > 0 {
                    self.telemetry
                        .evictions_unchoked_snub
                        .fetch_add(evict_unchoked, Ordering::Relaxed);
                }
                if !to_evict.is_empty() {
                    let evicted_n = to_evict.len() as u64;
                    for tok in to_evict {
                        tok.cancel();
                    }
                    self.telemetry
                        .snubbed_peers_evicted
                        .fetch_add(evicted_n, Ordering::Relaxed);
                }
            }
        }

        let global_limit = (self.dials.max_global_peers.load(Ordering::Relaxed) as usize).max(1);
        let global_now = self.global_active_peers.load(Ordering::Relaxed);
        if connected_count >= max_peers || global_now >= global_limit {
            return;
        }

        let mut active_dl = self.active_downloading_swarms.load(Ordering::Relaxed);
        if active_dl == 0 {
            active_dl = self.refresh_active_downloading_swarms();
        }
        let active_dl = active_dl.max(1);
        let now = Instant::now();
        let mut to_dial = Vec::new();
        let batch_cap = if active_dl > 1 && self.half_open_sem.is_some() {
            let cap_raw = self.dials.max_half_open_connections.load(Ordering::Relaxed) as usize;
            let half_open_cap = if cap_raw > 0 { cap_raw } else { 30 };
            if connected_count < 6 {
                ((half_open_cap * 2) / active_dl).clamp(3, 12)
            } else if connected_count < 15 {
                (half_open_cap / active_dl).clamp(2, 8)
            } else {
                (half_open_cap / active_dl).clamp(1, 4)
            }
        } else if connected_count < 25 {
            40
        } else {
            32
        };
        let mut budget = (max_peers - connected_count)
            .min(global_limit - global_now)
            .min(batch_cap);
        if let Some(ref sem) = self.half_open_sem {
            let avail = sem.available_permits();
            if active_dl > 1 {
                let cap_raw = self.dials.max_half_open_connections.load(Ordering::Relaxed) as usize;
                let half_open_cap = if cap_raw > 0 { cap_raw } else { 30 };
                let reserved = (half_open_cap / 3).max(4);
                if connected_count >= 10 && avail <= reserved {
                    return;
                }
            }
            if avail == 0 && waiting_cands > 0 {
                self.telemetry
                    .half_open_saturated_count
                    .fetch_add(1, Ordering::Relaxed);
            }
            budget = budget.min(avail);
        }
        if budget == 0 {
            return;
        }
        let ipv6_disabled = self.is_ipv6_disabled();
        if let Ok(mut q) = entry.peer_candidates.lock() {
            if q.is_empty() && connected_count < 3 {
                if let Ok(known) = entry.known_peers.lock() {
                    for (&addr, &(last_try, failures)) in known.iter() {
                        if connected_addrs.contains(&addr)
                            || (ipv6_disabled && addr.is_ipv6())
                            || self.is_ip_banned(addr.ip())
                            || failures >= 5
                            || (connected_count > 0 && failures > 0)
                        {
                            continue;
                        }
                        let backoff_secs = 60u64.saturating_mul(1u64 << failures.min(4));
                        if last_try.is_none_or(|t| {
                            now.saturating_duration_since(t) >= Duration::from_secs(backoff_secs)
                        }) {
                            q.push_back(addr);
                            if q.len() >= 32 {
                                break;
                            }
                        }
                    }
                }
            }
            while to_dial.len() < budget {
                let Some(addr) = q.pop_front() else {
                    break;
                };
                if crate::net_guard::validate_peer_addr(addr, self.cfg.ssrf_mitigation).is_err() {
                    self.telemetry.ssrf_blocks.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
                if (ipv6_disabled && addr.is_ipv6())
                    || self.is_ip_banned(addr.ip())
                    || connected_addrs.contains(&addr)
                {
                    continue;
                }
                to_dial.push(addr);
            }
        }
        if to_dial.is_empty() {
            return;
        }
        if let Some(ref dl) = self.dial_limiter {
            let granted = dl.try_take(to_dial.len());
            if granted < to_dial.len() {
                if let Ok(mut q) = entry.peer_candidates.lock() {
                    for &addr in to_dial[granted..].iter().rev() {
                        q.push_front(addr);
                    }
                }
                to_dial.truncate(granted);
            }
        }
        if to_dial.is_empty() {
            return;
        }

        let mut scheduled: Vec<(SocketAddr, Option<tokio::sync::OwnedSemaphorePermit>)> =
            Vec::with_capacity(to_dial.len());
        let mut unscheduled_idx = None;
        for (i, &addr) in to_dial.iter().enumerate() {
            if let Some(ref sem) = self.half_open_sem {
                match sem.clone().try_acquire_owned() {
                    Ok(permit) => scheduled.push((addr, Some(permit))),
                    Err(_) => {
                        unscheduled_idx = Some(i);
                        break;
                    }
                }
            } else {
                scheduled.push((addr, None));
            }
        }
        if let Some(idx) = unscheduled_idx {
            if let Ok(mut q) = entry.peer_candidates.lock() {
                for &addr in to_dial[idx..].iter().rev() {
                    q.push_front(addr);
                }
            }
        }

        if let Ok(mut known) = entry.known_peers.lock() {
            for &(addr, _) in &scheduled {
                known
                    .entry(addr)
                    .and_modify(|e| e.0 = Some(now))
                    .or_insert((Some(now), 0));
            }
        }

        let cold_start = connected_count < 10;
        for (addr, permit) in scheduled {
            let coord = self.clone();
            let ent = Arc::clone(entry);
            let tok = swarm_cancel.clone();
            tokio::spawn(async move {
                coord
                    .connect_outbound(ent, addr, tok, permit, cold_start)
                    .await;
            });
        }
    }

    /// Happy Eyeballs (RFC 8305 style) staggered TCP -> uTP race: starts TCP immediately,
    /// launches uTP after `HAPPY_EYEBALLS_STAGGER` (200ms) or immediately upon early TCP error,
    /// cancels the losing transport, and measures `connect_rtt_ms` from the winning transport's
    /// own start timestamp.
    async fn dial_raw_happy_eyeballs(
        &self,
        addr: SocketAddr,
        utp_mux: Option<UtpMux>,
        connect_timeout: Duration,
    ) -> std::result::Result<(RawPeerStream, bool, u32), monarr_core::MonarrError> {
        let tcp_started = Instant::now();
        let Some(mux) = utp_mux else {
            let s = crate::net_guard::connect_tcp_stream(addr, &self.cfg, connect_timeout).await?;
            let _ = s.set_nodelay(true);
            let rtt = tcp_started.elapsed().as_millis().min(u32::MAX as u128) as u32;
            return Ok((RawPeerStream::Tcp(s), false, rtt));
        };

        let tcp_fut = crate::net_guard::connect_tcp_stream(addr, &self.cfg, connect_timeout);
        tokio::pin!(tcp_fut);
        let stagger = tokio::time::sleep(HAPPY_EYEBALLS_STAGGER.min(connect_timeout));
        tokio::pin!(stagger);

        let tcp_early_err = tokio::select! {
            res = &mut tcp_fut => match res {
                Ok(s) => {
                    let _ = s.set_nodelay(true);
                    let rtt = tcp_started.elapsed().as_millis().min(u32::MAX as u128) as u32;
                    return Ok((RawPeerStream::Tcp(s), false, rtt));
                }
                Err(e) => Some(e),
            },
            _ = &mut stagger => None,
        };

        let utp_started = Instant::now();
        if let Some(tcp_err) = tcp_early_err {
            return match mux.connect(addr, connect_timeout).await {
                Ok(utp_stream) => {
                    self.telemetry
                        .utp_dials_succeeded
                        .fetch_add(1, Ordering::Relaxed);
                    let rtt = utp_started.elapsed().as_millis().min(u32::MAX as u128) as u32;
                    Ok((RawPeerStream::Utp(utp_stream), true, rtt))
                }
                Err(_) => Err(tcp_err),
            };
        }

        let utp_fut = mux.connect(addr, connect_timeout);
        tokio::pin!(utp_fut);

        tokio::select! {
            tcp_res = &mut tcp_fut => match tcp_res {
                Ok(s) => {
                    let _ = s.set_nodelay(true);
                    let rtt = tcp_started.elapsed().as_millis().min(u32::MAX as u128) as u32;
                    Ok((RawPeerStream::Tcp(s), false, rtt))
                }
                Err(tcp_err) => match utp_fut.await {
                    Ok(utp_stream) => {
                        self.telemetry
                            .utp_dials_succeeded
                            .fetch_add(1, Ordering::Relaxed);
                        let rtt = utp_started.elapsed().as_millis().min(u32::MAX as u128) as u32;
                        Ok((RawPeerStream::Utp(utp_stream), true, rtt))
                    }
                    Err(_) => Err(tcp_err),
                },
            },
            utp_res = &mut utp_fut => match utp_res {
                Ok(utp_stream) => {
                    self.telemetry
                        .utp_dials_succeeded
                        .fetch_add(1, Ordering::Relaxed);
                    let rtt = utp_started.elapsed().as_millis().min(u32::MAX as u128) as u32;
                    Ok((RawPeerStream::Utp(utp_stream), true, rtt))
                }
                Err(_) => match tcp_fut.await {
                    Ok(s) => {
                        let _ = s.set_nodelay(true);
                        let rtt = tcp_started.elapsed().as_millis().min(u32::MAX as u128) as u32;
                        Ok((RawPeerStream::Tcp(s), false, rtt))
                    }
                    Err(tcp_err) => Err(tcp_err),
                },
            },
        }
    }

    async fn connect_outbound(
        &self,
        entry: Arc<TorrentRuntimeEntry>,
        addr: SocketAddr,
        swarm_cancel: CancellationToken,
        half_open_permit: Option<tokio::sync::OwnedSemaphorePermit>,
        cold_start: bool,
    ) {
        if swarm_cancel.is_cancelled() || self.is_ip_banned(addr.ip()) {
            return;
        }
        if crate::net_guard::validate_peer_addr(addr, self.cfg.ssrf_mitigation).is_err() {
            self.telemetry.ssrf_blocks.fetch_add(1, Ordering::Relaxed);
            return;
        }
        self.telemetry
            .outbound_dials_attempted
            .fetch_add(1, Ordering::Relaxed);
        let record_dial_failure = |addr: SocketAddr, penalty: u32| {
            if let Ok(mut known) = entry.known_peers.lock() {
                let remove = match known.get_mut(&addr) {
                    Some(slot) => {
                        slot.1 = slot.1.saturating_add(penalty);
                        slot.1 >= 5
                    }
                    None => false,
                };
                if remove {
                    known.remove(&addr);
                }
            }
        };

        let connect_timeout = Duration::from_millis(if cold_start {
            self.dials
                .cold_start_connect_timeout_ms
                .load(Ordering::Relaxed)
        } else {
            self.dials.steady_connect_timeout_ms.load(Ordering::Relaxed)
        });
        let mse_timeout = connect_timeout.max(MIN_MSE_HANDSHAKE_TIMEOUT);
        let meta = entry.metainfo_arc();
        let policy = entry.policy();
        let strict_now = self.strict_private_mode.load(Ordering::Relaxed);
        let utp_mux = if self.cfg.enable_utp
            && crate::net_guard::non_empty_opt(self.cfg.proxy_url.as_deref()).is_none()
        {
            self.utp_mux.lock().ok().and_then(|g| g.clone())
        } else {
            None
        };

        let (raw_stream, mut is_utp, mut connect_rtt_ms_val) = match self
            .dial_raw_happy_eyeballs(addr, utp_mux.clone(), connect_timeout)
            .await
        {
            Ok(v) => {
                // RFC-793 half-open SYN_SENT window ends as soon as handshake completes.
                drop(half_open_permit);
                v
            }
            Err(e) => {
                drop(half_open_permit);
                if is_vpn_kill_switch_error(&e) {
                    self.telemetry
                        .vpn_kill_switch_blocks
                        .fetch_add(1, Ordering::Relaxed);
                }
                let msg = e.to_string().to_ascii_lowercase();
                let is_timeout = msg.contains("timed out") || msg.contains("timeout");
                if is_timeout {
                    record_dial_failure(addr, 1);
                    self.telemetry
                        .dial_connect_timeouts
                        .fetch_add(1, Ordering::Relaxed);
                } else {
                    if addr.is_ipv6()
                        && (msg.contains("network is unreachable")
                            || msg.contains("address not available"))
                    {
                        self.mark_ipv6_unreachable();
                    }
                    let penalty = if msg.contains("connection refused") {
                        self.telemetry
                            .dial_conn_refused
                            .fetch_add(1, Ordering::Relaxed);
                        3
                    } else {
                        1
                    };
                    record_dial_failure(addr, penalty);
                }
                self.telemetry
                    .outbound_dials_failed
                    .fetch_add(1, Ordering::Relaxed);
                return;
            }
        };

        let mut stream: PeerStream = match self.cfg.encryption_mode {
            EncryptionMode::Require => {
                match tokio::time::timeout(
                    mse_timeout,
                    mse_connect_outbound(raw_stream, meta.info_hash_v1, EncryptionMode::Require),
                )
                .await
                {
                    Ok(Ok(s)) => {
                        self.telemetry
                            .mse_handshakes_succeeded
                            .fetch_add(1, Ordering::Relaxed);
                        if s.is_encrypted() {
                            self.telemetry
                                .mse_rc4_sessions
                                .fetch_add(1, Ordering::Relaxed);
                        }
                        PeerStream::Mse(Box::new(s))
                    }
                    _ => {
                        record_dial_failure(addr, 2);
                        self.telemetry
                            .handshake_failures
                            .fetch_add(1, Ordering::Relaxed);
                        return;
                    }
                }
            }
            EncryptionMode::Prefer => {
                // Attempt MSE first (advertising CRYPTO_RC4 | CRYPTO_PLAIN), falling back to
                // plaintext only if the remote peer rejects or does not speak MSE.
                match tokio::time::timeout(
                    mse_timeout,
                    mse_connect_outbound(raw_stream, meta.info_hash_v1, EncryptionMode::Prefer),
                )
                .await
                {
                    Ok(Ok(s)) => {
                        self.telemetry
                            .mse_handshakes_succeeded
                            .fetch_add(1, Ordering::Relaxed);
                        if s.is_encrypted() {
                            self.telemetry
                                .mse_rc4_sessions
                                .fetch_add(1, Ordering::Relaxed);
                        }
                        PeerStream::Mse(Box::new(s))
                    }
                    _ => {
                        let Ok((raw2, is_utp2, rtt2)) = self
                            .dial_raw_happy_eyeballs(addr, utp_mux.clone(), connect_timeout)
                            .await
                        else {
                            record_dial_failure(addr, 1);
                            self.telemetry
                                .handshake_failures
                                .fetch_add(1, Ordering::Relaxed);
                            return;
                        };
                        is_utp = is_utp2;
                        connect_rtt_ms_val = rtt2;
                        PeerStream::Plain(raw2)
                    }
                }
            }
            EncryptionMode::Allow | EncryptionMode::Disabled => PeerStream::Plain(raw_stream),
        };
        let connect_rtt_ms = Some(connect_rtt_ms_val);

        let hs_write_timeout = Duration::from_secs(if cold_start { 2 } else { 3 });
        let hs_read_timeout = Duration::from_millis(if cold_start {
            self.dials
                .cold_start_handshake_timeout_ms
                .load(Ordering::Relaxed)
        } else {
            self.dials
                .steady_handshake_timeout_ms
                .load(Ordering::Relaxed)
        });
        let allow_ext = policy.bep10_enabled && !strict_now;
        let enable_v2 = false;
        let hs = Handshake::new_with_v2_caps(
            meta.info_hash_v1,
            self.peer_id,
            allow_ext,
            true,
            enable_v2,
        );
        if tokio::time::timeout(hs_write_timeout, stream.write_all(&hs.encode()))
            .await
            .is_err()
        {
            record_dial_failure(addr, 1);
            self.telemetry
                .handshake_timeouts
                .fetch_add(1, Ordering::Relaxed);
            self.telemetry
                .handshake_failures
                .fetch_add(1, Ordering::Relaxed);
            return;
        }
        let _ = stream.flush().await;

        let remote_hs =
            match tokio::time::timeout(hs_read_timeout, Handshake::read_from(&mut stream)).await {
                Ok(Ok(r)) => r,
                _ => {
                    record_dial_failure(addr, 1);
                    self.telemetry
                        .handshake_timeouts
                        .fetch_add(1, Ordering::Relaxed);
                    self.telemetry
                        .handshake_failures
                        .fetch_add(1, Ordering::Relaxed);
                    return;
                }
            };
        if remote_hs.info_hash != meta.info_hash_v1 || remote_hs.peer_id == self.peer_id {
            record_dial_failure(addr, 1);
            self.telemetry
                .handshake_failures
                .fetch_add(1, Ordering::Relaxed);
            return;
        }
        if let Ok(mut known) = entry.known_peers.lock() {
            if let Some(slot) = known.get_mut(&addr) {
                slot.1 = 0;
            }
        }
        let Some(global_guard) = self.try_acquire_global_peer_slot(matches!(
            entry.current_state(),
            TransferState::Downloading | TransferState::FetchingMetadata
        )) else {
            return;
        };
        self.telemetry
            .outbound_dials_succeeded
            .fetch_add(1, Ordering::Relaxed);

        let is_enc = stream.is_encrypted();
        let conn_label = stream.connection_label(is_utp, is_enc);
        self.run_peer_session(
            entry,
            stream,
            conn_label,
            addr,
            remote_hs,
            swarm_cancel,
            false,
            connect_rtt_ms,
            global_guard,
            None,
        )
        .await;
    }

    fn maybe_send_super_seed_offer(
        &self,
        entry: &Arc<TorrentRuntimeEntry>,
        peer_key: u64,
        tx: &mpsc::Sender<OutboundWireItem>,
    ) {
        if !entry.super_seeding.load(Ordering::Relaxed)
            || entry.current_state() != TransferState::Seeding
        {
            return;
        }
        let existing_offer: Option<u32> = entry
            .super_seed_offered
            .lock()
            .ok()
            .and_then(|offered| offered.get(&peer_key).copied());
        if let Some(existing) = existing_offer {
            let propagated = entry
                .peers
                .lock()
                .map(|peers| {
                    peers
                        .values()
                        .any(|p| p.key != peer_key && p.peer_bf.has(existing))
                })
                .unwrap_or(false);
            if !propagated {
                return;
            }
        }
        let offered_piece: Option<u32> = {
            let Ok(pk) = entry.picker.lock() else {
                return;
            };
            let Ok(mut offered) = entry.super_seed_offered.lock() else {
                return;
            };
            if offered.get(&peer_key).copied() != existing_offer {
                return;
            }
            let already_offered: HashSet<u32> = offered.values().copied().collect();
            let avail = pk.piece_availability();
            let mut candidates: Vec<(u32, u32)> = avail
                .iter()
                .enumerate()
                .filter_map(|(idx, &cnt)| {
                    let idx_u32 = idx as u32;
                    if pk.have().has(idx_u32) && !already_offered.contains(&idx_u32) {
                        Some((cnt, idx_u32))
                    } else {
                        None
                    }
                })
                .collect();
            candidates.sort_unstable();
            if let Some((_, pick)) = candidates.first() {
                offered.insert(peer_key, *pick);
                Some(*pick)
            } else {
                None
            }
        };
        if let Some(piece_idx) = offered_piece {
            let _ = tx.try_send(OutboundWireItem::control(PeerMessage::Have(piece_idx)));
        }
    }

    pub async fn run_global_choker(&self, opt_tick: usize) {
        let entries: Vec<Arc<TorrentRuntimeEntry>> = {
            let g = self.entries.read().await;
            g.values().cloned().collect()
        };
        for entry in entries {
            self.run_choker(&entry, opt_tick);
        }
    }

    fn run_choker(&self, entry: &Arc<TorrentRuntimeEntry>, opt_tick: usize) {
        let is_seeding = entry.current_state() == TransferState::Seeding;
        let now_ms = entry.epoch.elapsed().as_millis() as u64;
        let now_inst = Instant::now();
        type ChokeUpdate = (mpsc::Sender<OutboundWireItem>, bool, Vec<(u32, u32, u32)>);
        let mut updates: Vec<ChokeUpdate> = Vec::new();
        {
            let Ok(mut peers) = entry.peers.lock() else {
                return;
            };
            let max_unchoked =
                (self.dials.max_unchoked_peers.load(Ordering::Relaxed) as usize).clamp(2, 32);
            let regular_slots = max_unchoked.saturating_sub(1);
            let mut unchoke_set: HashSet<u64> = HashSet::new();

            if is_seeding {
                // Seeding mode: anti-starvation round-robin / fastest-upload hybrid.
                // Rotate out peers unchoked >= 30s when choked leechers are waiting, and reserve
                // the optimistic slot for round-robin rotation across waiting leechers.
                let mut waiting: Vec<u64> = peers
                    .values()
                    .filter(|p| p.peer_interested && p.am_choking)
                    .map(|p| p.key)
                    .collect();
                waiting.sort_unstable();

                let mut interested: Vec<(u64, u64, u64)> = peers
                    .values()
                    .filter(|p| p.peer_interested)
                    .map(|p| {
                        let unchoked_secs = p
                            .unchoked_since
                            .map(|t| now_inst.saturating_duration_since(t).as_secs())
                            .unwrap_or(0);
                        // Peers unchoked for >= 30s yield priority to fresher / waiting peers
                        // on rotation ticks so no leecher starves behind quick_unchoke peers.
                        let stale_bucket = u64::from(!waiting.is_empty() && unchoked_secs >= 30);
                        (p.key, stale_bucket, p.ul_meter.rate_bps())
                    })
                    .collect();
                interested.sort_by(|a, b| {
                    a.1.cmp(&b.1)
                        .then_with(|| b.2.cmp(&a.2))
                        .then_with(|| a.0.cmp(&b.0))
                });

                for &(k, _, _) in interested.iter().take(regular_slots) {
                    unchoke_set.insert(k);
                }
                let remaining: Vec<u64> = interested
                    .iter()
                    .map(|(k, _, _)| *k)
                    .filter(|k| !unchoke_set.contains(k))
                    .collect();
                if !remaining.is_empty() {
                    let pick = remaining[opt_tick % remaining.len()];
                    unchoke_set.insert(pick);
                }
            } else {
                // Leeching mode (BEP-3 Tit-for-Tat): rank strictly by `dl_meter` (never `ul_meter`)
                // and exclude snubbed peers (idle > 60s without sending a block) from regular slots.
                let mut regular_cands: Vec<(u64, u64)> = Vec::new();
                let mut snubbed_cands: Vec<u64> = Vec::new();
                for p in peers.values().filter(|p| p.peer_interested) {
                    let dl_rate = p.dl_meter.rate_bps();
                    let last_rx = p.last_block_rx_ms.load(Ordering::Relaxed);
                    let idle_ms = now_ms.saturating_sub(last_rx);
                    let is_snubbed = dl_rate == 0 && idle_ms > SNUB_IDLE_MS;
                    if is_snubbed {
                        snubbed_cands.push(p.key);
                    } else {
                        regular_cands.push((p.key, dl_rate));
                    }
                }
                regular_cands.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
                for &(k, _) in regular_cands.iter().take(regular_slots) {
                    unchoke_set.insert(k);
                }
                let mut remaining: Vec<u64> = regular_cands
                    .iter()
                    .skip(regular_slots)
                    .map(|(k, _)| *k)
                    .collect();
                snubbed_cands.sort_unstable();
                remaining.extend(snubbed_cands);
                if !remaining.is_empty() {
                    let pick = remaining[(opt_tick / 3) % remaining.len()];
                    unchoke_set.insert(pick);
                }
            }

            for p in peers.values_mut() {
                let should_unchoke = unchoke_set.contains(&p.key);
                let target_choke = !should_unchoke;
                if p.am_choking != target_choke {
                    p.am_choking = target_choke;
                    let mut rejects = Vec::new();
                    if target_choke {
                        p.unchoked_since = None;
                        if let Ok(mut pending) = p.pending_uploads.lock() {
                            for ((idx, begin), (len, tok)) in pending.drain() {
                                tok.cancel();
                                if p.peer_supports_fast {
                                    rejects.push((idx, begin, len));
                                }
                            }
                        }
                    } else {
                        p.unchoked_since = Some(now_inst);
                    }
                    updates.push((p.ctrl_tx.clone(), target_choke, rejects));
                }
            }
        }
        for (ctrl_tx, choke, rejects) in updates {
            let msg = if choke {
                PeerMessage::Choke
            } else {
                PeerMessage::Unchoke
            };
            let _ = ctrl_tx.try_send(OutboundWireItem::control(msg));
            for (index, begin, length) in rejects {
                let _ = ctrl_tx.try_send(OutboundWireItem::control(PeerMessage::RejectRequest {
                    index,
                    begin,
                    length,
                }));
            }
        }
    }

    /// Re-evaluate peer interest and emit `PeerMessage::NotInterested` (flipping
    /// `am_interested = false`) for every peer whose bitfield is now a subset of our verified +
    /// skipped pieces. Strictly respects lock order (never acquires `peers` while holding `picker`).
    pub fn refresh_peer_interest(&self, entry: &Arc<TorrentRuntimeEntry>) {
        self.check_and_emit_not_interested(entry, None);
    }

    fn check_and_emit_not_interested(
        &self,
        entry: &Arc<TorrentRuntimeEntry>,
        peer_key_filter: Option<u64>,
    ) {
        let (wanted_complete, have_bf, prios) = {
            let Ok(pk) = entry.picker.lock() else {
                return;
            };
            if pk.is_wanted_complete() {
                (true, Bitfield::new(0), Vec::new())
            } else {
                (false, pk.have().clone(), pk.piece_priorities().to_vec())
            }
        };
        let mut to_notify: Vec<mpsc::Sender<OutboundWireItem>> = Vec::new();
        {
            let Ok(mut peers) = entry.peers.lock() else {
                return;
            };
            for p in peers.values_mut() {
                if peer_key_filter.is_some_and(|k| p.key != k) {
                    continue;
                }
                if !p.am_interested {
                    continue;
                }
                let still_wants = if wanted_complete {
                    false
                } else {
                    let n = p.peer_bf.piece_count().min(have_bf.piece_count());
                    (0..n).any(|idx| {
                        let p_idx = idx as u32;
                        prios.get(idx).copied().unwrap_or(1) > 0
                            && p.peer_bf.has(p_idx)
                            && !have_bf.has(p_idx)
                    })
                };
                if !still_wants {
                    p.am_interested = false;
                    to_notify.push(p.ctrl_tx.clone());
                }
            }
        }
        for ctrl_tx in to_notify {
            let _ = ctrl_tx.try_send(OutboundWireItem::control(PeerMessage::NotInterested));
        }
    }

    #[cfg(feature = "bt-public-discovery")]
    fn pump_metadata_requests(&self, entry: &Arc<TorrentRuntimeEntry>) {
        let policy = entry.policy();
        if policy.is_private
            || self.strict_private_mode.load(Ordering::Relaxed)
            || !entry.is_fetching_metadata()
        {
            return;
        }
        let eligible_peers: Vec<(u64, u8, mpsc::Sender<OutboundWireItem>)> = entry
            .peers
            .lock()
            .ok()
            .map(|peers| {
                peers
                    .values()
                    .filter_map(|p| {
                        let ext_id = p.peer_ut_metadata_id.load(Ordering::Relaxed);
                        if ext_id > 0 {
                            Some((p.key, ext_id, p.ctrl_tx.clone()))
                        } else {
                            None
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
        if eligible_peers.is_empty() {
            return;
        }

        let mut to_send: Vec<(mpsc::Sender<OutboundWireItem>, u8, u32)> = Vec::new();
        {
            let Ok(mut mf_guard) = entry.metadata_fetch.lock() else {
                return;
            };
            let Some(mf) = mf_guard.as_mut() else {
                return;
            };
            let now = Instant::now();
            if now.saturating_duration_since(mf.started_at) >= Duration::from_secs(90) {
                mf.assembler.reset();
                mf.in_flight.clear();
                mf.rejected_by.clear();
                mf.started_at = now;
                mf.reset_count = mf.reset_count.saturating_add(1);
            }
            mf.in_flight
                .retain(|_, (_, ts)| now.saturating_duration_since(*ts) < Duration::from_secs(10));

            let missing = mf.assembler.missing_pieces();
            if missing.is_empty() {
                return;
            }
            let mut per_peer_counts: HashMap<u64, usize> = HashMap::new();
            for &(pk, _) in mf.in_flight.values() {
                *per_peer_counts.entry(pk).or_insert(0) += 1;
            }

            for piece in missing {
                if mf.in_flight.contains_key(&piece) {
                    continue;
                }
                let pick = eligible_peers.iter().find(|(pk, _, _)| {
                    per_peer_counts.get(pk).copied().unwrap_or(0) < 4
                        && !mf
                            .rejected_by
                            .get(&piece)
                            .is_some_and(|set| set.contains(pk))
                });
                if let Some((pk, ext_id, tx)) = pick {
                    mf.in_flight.insert(piece, (*pk, now));
                    *per_peer_counts.entry(*pk).or_insert(0) += 1;
                    to_send.push((tx.clone(), *ext_id, piece));
                }
            }
        }

        for (tx, ext_id, piece) in to_send {
            if let Ok(payload) = encode_ut_metadata(&UtMetadataMessage::Request { piece }) {
                let _ = tx.try_send(OutboundWireItem::control(PeerMessage::Extended {
                    ext_id,
                    payload,
                }));
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_peer_session(
        &self,
        entry: Arc<TorrentRuntimeEntry>,
        stream: PeerStream,
        connection_label: &'static str,
        addr: SocketAddr,
        remote_hs: Handshake,
        swarm_cancel: CancellationToken,
        is_inbound: bool,
        connect_rtt_ms: Option<u32>,
        _global_peer_guard: GlobalPeerGuard,
        _inbound_ip_guard: Option<InboundIpGuard>,
    ) {
        let peer_supports_fast = remote_hs.supports_fast();
        let peer_key = entry.next_peer_key.fetch_add(1, Ordering::Relaxed);
        let peer_cancel = swarm_cancel.child_token();
        let lean_buffers = entry.current_state() != TransferState::Downloading
            || self.global_active_peers.load(Ordering::Relaxed) > 64;
        let max_depth_dial =
            (self.dials.max_pipeline_depth.load(Ordering::Relaxed) as usize).clamp(256, 1536);
        let piece_tx_cap = (self
            .dials
            .max_pending_uploads_per_peer
            .load(Ordering::Relaxed) as usize)
            .clamp(16, 256);
        let (ctrl_cap, msg_cap, writer_cap, reader_cap) = if lean_buffers {
            // Writer buffer >= 32 KiB even in lean mode so a 13 B Piece header + 16 KiB block
            // (16,397 B) coalesces in one write without small-packet header splits.
            (256, 32, 32 * 1024, 16 * 1024)
        } else {
            (max_depth_dial.max(1024), 128, 32 * 1024, 64 * 1024)
        };
        let (ctrl_tx, mut ctrl_rx) = mpsc::channel::<OutboundWireItem>(ctrl_cap);
        let (piece_tx, mut piece_rx) = mpsc::channel::<OutboundWireItem>(piece_tx_cap);
        let meta = entry.metainfo_arc();
        let policy = entry.policy();
        let mut piece_count = entry.total_piece_count();
        let mut waiting_for_metadata = piece_count == 0;

        if !waiting_for_metadata {
            if entry.super_seeding.load(Ordering::Relaxed)
                && entry.current_state() == TransferState::Seeding
            {
                if remote_hs.supports_fast() {
                    let _ = ctrl_tx.try_send(OutboundWireItem::control(PeerMessage::HaveNone));
                }
                self.maybe_send_super_seed_offer(&entry, peer_key, &ctrl_tx);
            } else {
                let initial_bf = entry
                    .picker
                    .lock()
                    .map(|p| p.have().clone())
                    .unwrap_or_else(|_| Bitfield::new(piece_count));
                if remote_hs.supports_fast() {
                    if initial_bf.is_complete() && piece_count > 0 {
                        let _ = ctrl_tx.try_send(OutboundWireItem::control(PeerMessage::HaveAll));
                    } else if initial_bf.count_ones() == 0 {
                        let _ = ctrl_tx.try_send(OutboundWireItem::control(PeerMessage::HaveNone));
                    } else {
                        let _ = ctrl_tx.try_send(OutboundWireItem::control(PeerMessage::Bitfield(
                            initial_bf.as_bytes().to_vec(),
                        )));
                    }
                } else if initial_bf.count_ones() > 0 {
                    let _ = ctrl_tx.try_send(OutboundWireItem::control(PeerMessage::Bitfield(
                        initial_bf.as_bytes().to_vec(),
                    )));
                }
            }
        } else if remote_hs.supports_fast() {
            let _ = ctrl_tx.try_send(OutboundWireItem::control(PeerMessage::HaveNone));
        }

        let now_ms = entry.epoch.elapsed().as_millis() as u64;
        let peer_dl_meter = Arc::new(RateMeter::with_dials(Arc::clone(&self.dials)));
        // Default to 250 when remote BEP-10 `reqq` is absent (especially private torrents) so we
        // do not overrun rTorrent/uTorrent 250-256 request queues.
        let initial_reqq = self
            .dials
            .default_peer_reqq
            .load(Ordering::Relaxed)
            .min(u64::from(DEFAULT_UNNEGOTIATED_REQQ))
            .clamp(64, u64::from(DEFAULT_UNNEGOTIATED_REQQ)) as u32;
        let peer_reqq = Arc::new(AtomicU32::new(initial_reqq));
        let peer_last_block_rx_ms = Arc::new(AtomicU64::new(now_ms));
        let peer_downloaded = Arc::new(AtomicU64::new(0));
        let last_wire_tx_ms = Arc::new(AtomicU64::new(now_ms));
        let mut hot = PeerHotState {
            dl_meter: Arc::clone(&peer_dl_meter),
            peer_reqq: Arc::clone(&peer_reqq),
            last_block_rx_ms: Arc::clone(&peer_last_block_rx_ms),
            downloaded: Arc::clone(&peer_downloaded),
            in_flight_blocks: Arc::new(AtomicU32::new(0)),
            connect_rtt_ms,
            ewma_rtt_ms: connect_rtt_ms.map(f64::from),
            peer_choking: true,
            choked_since: None,
        };
        let handle = PeerHandle {
            key: peer_key,
            addr,
            client: decode_peer_client(&remote_hs.peer_id),
            connection_label: connection_label.to_string(),
            peer_bf: Bitfield::new(piece_count),
            am_choking: true,
            am_interested: false,
            peer_choking: true,
            peer_interested: false,
            peer_supports_fast,
            unchoked_since: None,
            downloaded_from_peer: peer_downloaded,
            uploaded_to_peer: 0,
            dl_meter: peer_dl_meter,
            ul_meter: Arc::new(RateMeter::with_dials(Arc::clone(&self.dials))),
            peer_reqq,
            peer_ut_pex_id: Arc::new(AtomicU8::new(0)),
            peer_ut_metadata_id: Arc::new(AtomicU8::new(0)),
            last_block_rx_ms: peer_last_block_rx_ms,
            connected_at_ms: now_ms,
            is_inbound,
            connect_rtt_ms,
            have_rx_count: Arc::new(AtomicU64::new(0)),
            pending_uploads: Arc::new(Mutex::new(HashMap::new())),
            ctrl_tx: ctrl_tx.clone(),
            cancel: peer_cancel.clone(),
        };

        if let Ok(mut g) = entry.peers.lock() {
            g.insert(peer_key, handle);
            entry.set_connected_peers_count(g.len());
        }
        self.choke_scheduler.mark_has_peers(&meta.info_hash_v1_hex);

        let strict_now = self.strict_private_mode.load(Ordering::Relaxed);
        #[cfg(feature = "bt-public-discovery")]
        if remote_hs.supports_extensions() && policy.bep10_enabled && !strict_now {
            let allow_pex = policy.pex_enabled && !strict_now;
            let raw_info_size = if !policy.is_private {
                entry
                    .raw_info_bytes
                    .lock()
                    .ok()
                    .and_then(|g| g.as_ref().map(|v| v.len() as u64))
            } else {
                None
            };
            let allow_metadata = (raw_info_size.is_some() || waiting_for_metadata)
                && policy.metadata_exchange_enabled
                && !strict_now;
            let max_depth = self
                .dials
                .max_pipeline_depth
                .load(Ordering::Relaxed)
                .clamp(MIN_PIPELINE_DEPTH as u64, 1536) as u32;
            let _ = ctrl_tx.try_send(OutboundWireItem::control(PeerMessage::Extended {
                ext_id: 0,
                payload: encode_ext_handshake_with_caps(
                    allow_pex,
                    allow_metadata,
                    raw_info_size,
                    max_depth,
                ),
            }));
        }
        #[cfg(not(feature = "bt-public-discovery"))]
        let _ = (strict_now, &policy);

        let (read_half, write_half) = stream.into_split();
        let writer_cancel = peer_cancel.clone();
        let writer_entry = Arc::clone(&entry);
        let writer_telemetry = Arc::clone(&self.telemetry);
        let writer_last_tx_ms = Arc::clone(&last_wire_tx_ms);
        let writer_task = tokio::spawn(async move {
            let mut writer = BufWriter::with_capacity(writer_cap, write_half);
            let record_uploaded = |bytes: u64, pieces: u64| {
                if bytes == 0 {
                    return;
                }
                writer_entry
                    .uploaded_bytes
                    .fetch_add(bytes, Ordering::Relaxed);
                writer_entry.ul_meter.record(bytes);
                writer_telemetry
                    .total_flushed_uploaded_bytes
                    .fetch_add(bytes, Ordering::Relaxed);
                writer_telemetry
                    .total_wire_tx_bytes
                    .fetch_add(bytes, Ordering::Relaxed);
                writer_telemetry
                    .total_pieces_served
                    .fetch_add(pieces, Ordering::Relaxed);
                if let Ok(mut tr) = writer_entry.tracker.lock() {
                    tr.record_uploaded(bytes);
                }
                if let Ok(mut peers) = writer_entry.peers.lock() {
                    if let Some(p) = peers.get_mut(&peer_key) {
                        p.uploaded_to_peer = p.uploaded_to_peer.saturating_add(bytes);
                        p.ul_meter.record(bytes);
                    }
                }
            };
            let mut batch = Vec::with_capacity(MAX_WRITER_DRAIN_BATCH);
            loop {
                let first_item = tokio::select! {
                    biased;
                    _ = writer_cancel.cancelled() => break,
                    m = ctrl_rx.recv() => match m {
                        Some(m) => m,
                        None => break,
                    },
                    m = piece_rx.recv() => match m {
                        Some(m) => m,
                        None => break,
                    },
                };
                batch.push(first_item);
                while batch.len() < MAX_WRITER_DRAIN_BATCH {
                    if let Ok(c) = ctrl_rx.try_recv() {
                        batch.push(c);
                    } else if let Ok(p) = piece_rx.try_recv() {
                        batch.push(p);
                    } else {
                        break;
                    }
                }
                let mut buffered_upload_bytes: u64 = 0;
                let mut buffered_pieces: u64 = 0;
                let mut write_failed = false;
                for item in batch.drain(..) {
                    let item_bytes = item.upload_payload_bytes;
                    let item_pieces = u64::from(item_bytes > 0);
                    let prev_buf_len = writer.buffer().len();
                    let write_res = tokio::select! {
                        biased;
                        _ = writer_cancel.cancelled() => {
                            write_failed = true;
                            break;
                        }
                        r = tokio::time::timeout(WRITER_IO_TIMEOUT, item.msg.write_no_flush(&mut writer)) => r,
                    };
                    if !matches!(write_res, Ok(Ok(()))) {
                        write_failed = true;
                        break;
                    }
                    // If `BufWriter` flushed earlier buffered items to the OS socket while
                    // writing this item, account those earlier flushed bytes immediately so
                    // partial batch failures never drop upload accounting.
                    if writer.buffer().len() < prev_buf_len && buffered_upload_bytes > 0 {
                        record_uploaded(buffered_upload_bytes, buffered_pieces);
                        buffered_upload_bytes = 0;
                        buffered_pieces = 0;
                        writer_last_tx_ms.store(
                            writer_entry.epoch.elapsed().as_millis() as u64,
                            Ordering::Relaxed,
                        );
                    }
                    buffered_upload_bytes = buffered_upload_bytes.saturating_add(item_bytes);
                    buffered_pieces = buffered_pieces.saturating_add(item_pieces);
                }
                if write_failed {
                    break;
                }
                let flush_res = tokio::select! {
                    biased;
                    _ = writer_cancel.cancelled() => break,
                    r = tokio::time::timeout(WRITER_IO_TIMEOUT, writer.flush()) => r,
                };
                if !matches!(flush_res, Ok(Ok(()))) {
                    break;
                }
                writer_last_tx_ms.store(
                    writer_entry.epoch.elapsed().as_millis() as u64,
                    Ordering::Relaxed,
                );
                record_uploaded(buffered_upload_bytes, buffered_pieces);
            }
        });

        let (msg_tx, mut msg_rx) = mpsc::channel::<Result<PeerMessage>>(msg_cap);
        let reader_cancel = peer_cancel.clone();
        let reader_task = tokio::spawn(async move {
            let mut reader = BufReader::with_capacity(reader_cap, read_half);
            let mut scratch = BytesMut::with_capacity(64);
            loop {
                let msg_res = tokio::select! {
                    _ = reader_cancel.cancelled() => break,
                    res = tokio::time::timeout(
                        PEER_READ_TIMEOUT,
                        PeerMessage::read_from_buf(&mut reader, &mut scratch),
                    ) => res,
                };
                match msg_res {
                    Ok(res) => {
                        let is_err = res.is_err();
                        if msg_tx.send(res).await.is_err() || is_err {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        });

        let mut have_rx = entry.subscribe_have();
        let mut keepalive_tick = tokio::time::interval_at(
            tokio::time::Instant::now() + Duration::from_secs(15),
            Duration::from_secs(15),
        );
        keepalive_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let pump_tick_ms = self.dials.pump_tick_ms.load(Ordering::Relaxed).max(50);
        let mut pump_tick = tokio::time::interval(Duration::from_millis(pump_tick_ms));
        pump_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut pex_tick = tokio::time::interval(Duration::from_secs(60));
        pex_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        pex_tick.tick().await;
        let mut local_peer_bf = Bitfield::new(piece_count);
        let mut pending_wire_bf: Option<PendingPeerBitfield> = None;
        let mut pending_haves: Vec<u32> = Vec::new();
        let mut in_flight_map: HashMap<(u32, u32), (Instant, u32)> = HashMap::new();
        let mut recently_cancelled: HashMap<(u32, u32), Instant> = HashMap::new();
        let mut last_pex_rx: Option<Instant> = None;
        let mut idle_backoff_until: Option<Instant> = None;

        loop {
            let is_downloading_now = entry.current_state() == TransferState::Downloading;
            tokio::select! {
                _ = peer_cancel.cancelled() => break,
                _ = entry.metadata_ready_notify.notified(), if waiting_for_metadata => {
                    let resolved_count = entry.total_piece_count();
                    if resolved_count > 0 {
                        waiting_for_metadata = false;
                        piece_count = resolved_count;
                        local_peer_bf = match pending_wire_bf.take() {
                            Some(PendingPeerBitfield::HaveAll) => Bitfield::full(piece_count),
                            Some(PendingPeerBitfield::HaveNone) => Bitfield::new(piece_count),
                            Some(PendingPeerBitfield::Bitfield(raw)) => {
                                Bitfield::from_wire_bytes(&raw, piece_count)
                                    .unwrap_or_else(|_| Bitfield::new(piece_count))
                            }
                            None => Bitfield::new(piece_count),
                        };
                        for idx in pending_haves.drain(..) {
                            local_peer_bf.set(idx);
                        }
                        if local_peer_bf.count_ones() > 0 {
                            self.update_peer_bitfield(&entry, peer_key, local_peer_bf.clone(), &ctrl_tx);
                            idle_backoff_until = None;
                            let pushed = self.pump_requests(
                                &entry,
                                peer_key,
                                &hot,
                                &local_peer_bf,
                                &ctrl_tx,
                                &mut in_flight_map,
                                true,
                            );
                            if pushed == 0 && in_flight_map.is_empty() {
                                idle_backoff_until = Some(Instant::now() + Duration::from_secs(2));
                            }
                        }
                    } else if matches!(entry.current_state(), TransferState::Error) {
                        break;
                    }
                }
                _ = keepalive_tick.tick() => {
                    let cur_ms = entry.epoch.elapsed().as_millis() as u64;
                    let last_tx = last_wire_tx_ms.load(Ordering::Relaxed);
                    if cur_ms.saturating_sub(last_tx) >= KEEPALIVE_IDLE_MS {
                        match ctrl_tx.try_send(OutboundWireItem::control(PeerMessage::KeepAlive)) {
                            Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => {}
                            Err(mpsc::error::TrySendError::Closed(_)) => break,
                        }
                    }
                }
                _ = entry.piece_slot_notify.notified(), if is_downloading_now && !waiting_for_metadata && !hot.peer_choking => {
                    idle_backoff_until = None;
                    let pushed = self.pump_requests(
                        &entry,
                        peer_key,
                        &hot,
                        &local_peer_bf,
                        &ctrl_tx,
                        &mut in_flight_map,
                        false,
                    );
                    if pushed == 0 && in_flight_map.is_empty() {
                        idle_backoff_until = Some(Instant::now() + Duration::from_secs(2));
                    }
                }
                _ = pump_tick.tick(), if is_downloading_now => {
                    if hot.peer_choking {
                        if !in_flight_map.is_empty()
                            && hot
                                .choked_since
                                .is_some_and(|t| t.elapsed() >= Duration::from_secs(3))
                        {
                            let now = Instant::now();
                            if let Ok(mut pk) = entry.picker.lock() {
                                pk.on_peer_choked(peer_key);
                            }
                            for (k, _) in in_flight_map.drain() {
                                if recently_cancelled.len() < 512 {
                                    recently_cancelled.insert(k, now);
                                }
                            }
                            hot.in_flight_blocks.store(0, Ordering::Relaxed);
                        }
                        continue;
                    }
                    let now = Instant::now();
                    recently_cancelled
                        .retain(|_, ts| now.saturating_duration_since(*ts) <= Duration::from_secs(5));
                    let before_len = in_flight_map.len();
                    if before_len > 0 {
                        let expiry = entry
                            .picker
                            .lock()
                            .map(|pk| pk.effective_expiry_for_peer())
                            .unwrap_or(Duration::from_secs(30));
                        let mut expired: Vec<(u32, u32, u32)> = Vec::new();
                        in_flight_map.retain(|&(p_idx, begin), &mut (ts, len)| {
                            if now.saturating_duration_since(ts) <= expiry {
                                true
                            } else {
                                expired.push((p_idx, begin, len));
                                false
                            }
                        });
                        if !expired.is_empty() {
                            if let Ok(mut pk) = entry.picker.lock() {
                                for &(p_idx, begin, _) in &expired {
                                    pk.on_request_rejected(peer_key, p_idx, begin);
                                }
                            }
                            for (p_idx, begin, len) in expired {
                                if recently_cancelled.len() < 512 {
                                    recently_cancelled.insert((p_idx, begin), now);
                                }
                                let _ = ctrl_tx.try_send(OutboundWireItem::control(
                                    PeerMessage::Cancel {
                                        index: p_idx,
                                        begin,
                                        length: len,
                                    },
                                ));
                            }
                            hot.backoff_reqq(in_flight_map.len());
                        }
                        hot.in_flight_blocks.store(in_flight_map.len() as u32, Ordering::Relaxed);
                    }
                    let min_depth = (self.dials.min_pipeline_depth.load(Ordering::Relaxed) as usize)
                        .clamp(16, MAX_PIPELINE_DEPTH);
                    let expired_any = in_flight_map.len() < before_len;
                    let backoff_elapsed = idle_backoff_until.is_none_or(|t| now >= t);
                    if expired_any || (in_flight_map.len() < min_depth && backoff_elapsed) {
                        let pushed = self.pump_requests(&entry, peer_key, &hot, &local_peer_bf, &ctrl_tx, &mut in_flight_map, true);
                        if pushed > 0 {
                            idle_backoff_until = None;
                        } else if in_flight_map.is_empty() {
                            idle_backoff_until = Some(now + Duration::from_secs(2));
                        }
                    }
                }
                _ = pex_tick.tick(), if crate::PUBLIC_DISCOVERY_COMPILED => {
                    #[cfg(feature = "bt-public-discovery")]
                    {
                        let cur_policy = entry.policy();
                        if cur_policy.bep10_enabled
                            && cur_policy.pex_enabled
                            && !self.strict_private_mode.load(Ordering::Relaxed)
                        {
                            let pex_payload = entry.peers.lock().ok().and_then(|peers| {
                                let remote_id = peers.get(&peer_key)?.peer_ut_pex_id.load(Ordering::Relaxed);
                                if remote_id == 0 {
                                    return None;
                                }
                                let addrs: Vec<SocketAddr> = peers
                                    .values()
                                    .filter(|p| p.key != peer_key)
                                    .take(MAX_PEX_PEERS_PER_MSG)
                                    .map(|p| p.addr)
                                    .collect();
                                if addrs.is_empty() {
                                    None
                                } else {
                                    Some((remote_id, encode_ut_pex(&addrs)))
                                }
                            });
                            if let Some((remote_id, payload)) = pex_payload {
                                if ctrl_tx
                                    .try_send(OutboundWireItem::control(PeerMessage::Extended {
                                        ext_id: remote_id,
                                        payload,
                                    }))
                                    .is_ok()
                                {
                                    self.telemetry.pex_messages_tx.fetch_add(1, Ordering::Relaxed);
                                }
                            }
                        }
                    }
                }
                hv = async {
                    match have_rx.as_mut() {
                        Some(rx) => rx.recv().await,
                        None => std::future::pending().await,
                    }
                } => {
                    if let Ok(idx) = hv {
                        let now = Instant::now();
                        in_flight_map.retain(|&(p_idx, begin), _| {
                            if p_idx == idx {
                                if recently_cancelled.len() < 512 {
                                    recently_cancelled.insert((p_idx, begin), now);
                                }
                                false
                            } else {
                                true
                            }
                        });
                        hot.in_flight_blocks
                            .store(in_flight_map.len() as u32, Ordering::Relaxed);
                        if !local_peer_bf.has(idx) {
                            let _ = ctrl_tx.try_send(OutboundWireItem::control(PeerMessage::Have(idx)));
                        }
                    }
                }
                maybe_msg = msg_rx.recv() => {
                    let mut next_res = maybe_msg;
                    let mut saw_piece = false;
                    let mut broken = false;
                    let burst_limit = (self.dials.msg_burst_drain_limit.load(Ordering::Relaxed) as usize)
                        .clamp(4, 64);
                    for burst_idx in 0..burst_limit {
                        let msg = match next_res {
                            Some(Ok(m)) => m,
                            Some(Err(monarr_core::MonarrError::Parse(err))) => {
                                self.telemetry.protocol_errors.fetch_add(1, Ordering::Relaxed);
                                let hash_hex = entry.metainfo_arc().info_hash_v1_hex.clone();
                                self.telemetry.record_security_event(
                                    "protocol_error",
                                    "info",
                                    Some(addr.ip()),
                                    Some(&hash_hex),
                                    format!("malformed peer-wire message: {err}"),
                                );
                                broken = true;
                                break;
                            }
                            Some(Err(_)) | None => {
                                broken = true;
                                break;
                            }
                        };
                        if matches!(msg, PeerMessage::Piece { .. }) {
                            saw_piece = true;
                        }
                        if !self
                            .handle_peer_message(
                                &entry,
                                peer_key,
                                addr,
                                msg,
                                &ctrl_tx,
                                &piece_tx,
                                &peer_cancel,
                                peer_supports_fast,
                                &mut hot,
                                &mut local_peer_bf,
                                &mut pending_wire_bf,
                                &mut pending_haves,
                                &mut in_flight_map,
                                &mut recently_cancelled,
                                &mut last_pex_rx,
                                true,
                            )
                            .await
                        {
                            broken = true;
                            break;
                        }
                        if burst_idx + 1 == burst_limit {
                            break;
                        }
                        match msg_rx.try_recv() {
                            Ok(res) => next_res = Some(res),
                            Err(_) => break,
                        }
                    }
                    if broken {
                        break;
                    }
                    if saw_piece {
                        idle_backoff_until = None;
                        let pushed = self.pump_requests(
                            &entry,
                            peer_key,
                            &hot,
                            &local_peer_bf,
                            &ctrl_tx,
                            &mut in_flight_map,
                            false,
                        );
                        if pushed == 0 && in_flight_map.is_empty() {
                            idle_backoff_until = Some(Instant::now() + Duration::from_secs(2));
                        }
                    }
                    if have_rx.is_some() && !waiting_for_metadata && local_peer_bf.is_complete() {
                        have_rx = None;
                    }
                }
            }
        }

        peer_cancel.cancel();
        let _ = writer_task.await;
        let _ = reader_task.await;

        let (removed_bf, remaining_peers) = entry
            .peers
            .lock()
            .ok()
            .map(|mut g| {
                let bf = g.remove(&peer_key).map(|p| p.peer_bf);
                let len = g.len();
                entry.set_connected_peers_count(len);
                (bf, len)
            })
            .unwrap_or((None, 0));
        if remaining_peers == 0 {
            self.choke_scheduler.mark_no_peers(&meta.info_hash_v1_hex);
        }
        if let Some(bf) = removed_bf {
            let reassigned_parole = self.advance_parole_on_disconnect(&entry, peer_key);
            if let Ok(mut picker) = entry.picker.lock() {
                picker.on_peer_disconnected(peer_key, &bf);
                for (p_idx, next_suspect) in reassigned_parole {
                    match next_suspect {
                        Some(next_pk) => picker.set_piece_parole(p_idx, next_pk),
                        None => picker.clear_piece_parole(p_idx),
                    }
                }
            }
            entry.piece_slot_notify.notify_waiters();
        }
    }

    fn advance_parole_on_disconnect(
        &self,
        entry: &Arc<TorrentRuntimeEntry>,
        disconnected_peer: u64,
    ) -> Vec<(u32, Option<u64>)> {
        let connected: HashSet<u64> = entry
            .peers
            .lock()
            .map(|g| g.keys().copied().collect())
            .unwrap_or_default();
        let Ok(mut parole) = entry.parole.lock() else {
            return Vec::new();
        };
        let mut updates = Vec::new();
        let affected: Vec<u32> = parole
            .active
            .iter()
            .filter_map(|(&p_idx, a)| (a.current_peer == disconnected_peer).then_some(p_idx))
            .collect();
        for p_idx in affected {
            if let Some(assign) = parole.active.get_mut(&p_idx) {
                let mut next_pk = None;
                while let Some(cand) = assign.remaining_suspects.pop_front() {
                    if connected.contains(&cand) {
                        next_pk = Some(cand);
                        break;
                    }
                }
                if let Some(pk) = next_pk {
                    assign.current_peer = pk;
                    updates.push((p_idx, Some(pk)));
                } else {
                    parole.active.remove(&p_idx);
                    updates.push((p_idx, None));
                }
            }
        }
        updates
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_peer_message(
        &self,
        entry: &Arc<TorrentRuntimeEntry>,
        peer_key: u64,
        addr: SocketAddr,
        msg: PeerMessage,
        tx: &mpsc::Sender<OutboundWireItem>,
        piece_tx: &mpsc::Sender<OutboundWireItem>,
        peer_cancel: &CancellationToken,
        peer_supports_fast: bool,
        hot: &mut PeerHotState,
        local_peer_bf: &mut Bitfield,
        pending_wire_bf: &mut Option<PendingPeerBitfield>,
        pending_haves: &mut Vec<u32>,
        in_flight_map: &mut HashMap<(u32, u32), (Instant, u32)>,
        recently_cancelled: &mut HashMap<(u32, u32), Instant>,
        last_pex_rx: &mut Option<Instant>,
        defer_piece_pump: bool,
    ) -> bool {
        match msg {
            PeerMessage::KeepAlive
            | PeerMessage::Port(_)
            | PeerMessage::SuggestPiece(_)
            | PeerMessage::AllowedFast(_) => {}
            PeerMessage::Extended { ext_id, payload } => {
                let meta = entry.metainfo_arc();
                let policy = entry.policy();
                // Layer 1-3 BTN guard: strictly drop all BEP-10 frames when disabled, not compiled, or in strict mode.
                if !crate::PUBLIC_DISCOVERY_COMPILED
                    || !policy.bep10_enabled
                    || self.strict_private_mode.load(Ordering::Relaxed)
                {
                    let _ = (ext_id, payload, last_pex_rx);
                    self.telemetry
                        .bep10_private_drops
                        .fetch_add(1, Ordering::Relaxed);
                    self.telemetry.record_security_event(
                        "bep10_private_dropped",
                        "warn",
                        Some(addr.ip()),
                        Some(&meta.info_hash_v1_hex),
                        "dropped BEP-10 extended frame on strict/private torrent",
                    );
                    debug!(peer = %addr, "ignoring BEP-10 extended message on strict/private torrent");
                    return true;
                }
                #[cfg(feature = "bt-public-discovery")]
                if ext_id == 0 {
                    if let Ok(hs) = parse_ext_handshake(&payload) {
                        let got_reqq = hs.reqq.is_some();
                        let got_ut_meta = hs.ut_metadata_id.is_some();
                        if let Some(meta_size) = hs.metadata_size {
                            if entry.is_fetching_metadata() {
                                if let Ok(mut mf_g) = entry.metadata_fetch.lock() {
                                    if let Some(mf) = mf_g.as_mut() {
                                        if mf.assembler.total_size().is_none() {
                                            let _ = mf.assembler.set_total_size(meta_size as usize);
                                        }
                                    }
                                }
                            }
                        }
                        if let Ok(peers) = entry.peers.lock() {
                            if let Some(p) = peers.get(&peer_key) {
                                if let Some(reqq) = hs.reqq {
                                    p.peer_reqq.store(
                                        reqq.min(MAX_PIPELINE_DEPTH as u32),
                                        Ordering::Relaxed,
                                    );
                                }
                                if policy.pex_enabled {
                                    if let Some(pex_id) = hs.ut_pex_id {
                                        p.peer_ut_pex_id.store(pex_id, Ordering::Relaxed);
                                    }
                                }
                                if !policy.is_private {
                                    if let Some(meta_id) = hs.ut_metadata_id {
                                        p.peer_ut_metadata_id.store(meta_id, Ordering::Relaxed);
                                    }
                                }
                            }
                        }
                        if got_ut_meta && entry.is_fetching_metadata() {
                            self.pump_metadata_requests(entry);
                        }
                        if got_reqq && entry.total_piece_count() > 0 {
                            self.pump_requests(
                                entry,
                                peer_key,
                                hot,
                                local_peer_bf,
                                tx,
                                in_flight_map,
                                true,
                            );
                        }
                    }
                } else if ext_id == OUR_UT_METADATA_ID {
                    if policy.is_private || self.strict_private_mode.load(Ordering::Relaxed) {
                        self.telemetry
                            .bep9_private_drops
                            .fetch_add(1, Ordering::Relaxed);
                        self.telemetry.record_security_event(
                            "bep9_private_dropped",
                            "warn",
                            Some(addr.ip()),
                            Some(&meta.info_hash_v1_hex),
                            "dropped BEP-9 ut_metadata frame on private/strict torrent",
                        );
                        return true;
                    }
                    if let Ok(ut_msg) = parse_ut_metadata(&payload) {
                        match ut_msg {
                            UtMetadataMessage::Request { piece } => {
                                let remote_meta_id = entry
                                    .peers
                                    .lock()
                                    .ok()
                                    .and_then(|peers| {
                                        peers
                                            .get(&peer_key)
                                            .map(|p| p.peer_ut_metadata_id.load(Ordering::Relaxed))
                                    })
                                    .unwrap_or(0);
                                if remote_meta_id > 0 {
                                    let resp_msg = match entry.raw_info_bytes.lock().ok() {
                                        Some(guard) => match guard.as_deref() {
                                            Some(raw_info) => {
                                                build_ut_metadata_response(raw_info, piece)
                                            }
                                            None => UtMetadataMessage::Reject { piece },
                                        },
                                        None => UtMetadataMessage::Reject { piece },
                                    };
                                    if let Ok(resp_payload) = encode_ut_metadata(&resp_msg) {
                                        let _ = tx.try_send(OutboundWireItem::control(
                                            PeerMessage::Extended {
                                                ext_id: remote_meta_id,
                                                payload: resp_payload,
                                            },
                                        ));
                                    }
                                }
                            }
                            UtMetadataMessage::Data {
                                piece,
                                total_size,
                                data,
                            } => {
                                self.handle_ut_metadata_data(
                                    entry, peer_key, addr, piece, total_size, data,
                                )
                                .await;
                            }
                            UtMetadataMessage::Reject { piece } => {
                                if let Ok(mut mf_g) = entry.metadata_fetch.lock() {
                                    if let Some(mf) = mf_g.as_mut() {
                                        mf.in_flight.remove(&piece);
                                        mf.rejected_by.entry(piece).or_default().insert(peer_key);
                                    }
                                }
                                self.pump_metadata_requests(entry);
                            }
                        }
                    }
                } else if ext_id == OUR_UT_PEX_ID && policy.pex_enabled {
                    let now = Instant::now();
                    if last_pex_rx
                        .is_some_and(|t| now.saturating_duration_since(t) < Duration::from_secs(60))
                    {
                        return true;
                    }
                    *last_pex_rx = Some(now);
                    if let Ok(addrs) = parse_ut_pex(&payload) {
                        self.telemetry
                            .pex_messages_rx
                            .fetch_add(1, Ordering::Relaxed);
                        let filtered: Vec<SocketAddr> = addrs
                            .into_iter()
                            .filter(|a| {
                                match crate::net_guard::validate_peer_addr(
                                    *a,
                                    self.cfg.ssrf_mitigation,
                                ) {
                                    Ok(()) => true,
                                    Err(_) => {
                                        self.telemetry.ssrf_blocks.fetch_add(1, Ordering::Relaxed);
                                        false
                                    }
                                }
                            })
                            .collect();
                        let added = entry.merge_peer_candidates_with_priority(
                            &filtered,
                            self.effective_listen_port(),
                            true,
                        );
                        if added > 0 {
                            self.telemetry
                                .pex_peers_discovered
                                .fetch_add(added as u64, Ordering::Relaxed);
                        }
                    }
                }
            }
            PeerMessage::Bitfield(raw) => {
                let piece_count = entry.total_piece_count();
                if piece_count == 0 {
                    if raw.len() <= 64 * 1024 {
                        *pending_wire_bf = Some(PendingPeerBitfield::Bitfield(raw));
                    }
                    return true;
                }
                let Ok(bf) = Bitfield::from_wire_bytes(&raw, piece_count) else {
                    self.telemetry
                        .protocol_errors
                        .fetch_add(1, Ordering::Relaxed);
                    return false;
                };
                if entry.current_state() == TransferState::Seeding && bf.is_complete() {
                    return false;
                }
                *local_peer_bf = bf.clone();
                self.update_peer_bitfield(entry, peer_key, bf, tx);
                self.pump_requests(entry, peer_key, hot, local_peer_bf, tx, in_flight_map, true);
            }
            PeerMessage::HaveAll => {
                let piece_count = entry.total_piece_count();
                if piece_count == 0 {
                    *pending_wire_bf = Some(PendingPeerBitfield::HaveAll);
                    return true;
                }
                if entry.current_state() == TransferState::Seeding {
                    return false;
                }
                let full = Bitfield::full(piece_count);
                *local_peer_bf = full.clone();
                self.update_peer_bitfield(entry, peer_key, full, tx);
                self.pump_requests(entry, peer_key, hot, local_peer_bf, tx, in_flight_map, true);
            }
            PeerMessage::HaveNone => {
                let piece_count = entry.total_piece_count();
                if piece_count == 0 {
                    *pending_wire_bf = Some(PendingPeerBitfield::HaveNone);
                    return true;
                }
                let empty = Bitfield::new(piece_count);
                *local_peer_bf = empty.clone();
                self.update_peer_bitfield(entry, peer_key, empty, tx);
            }
            PeerMessage::Have(idx) => {
                let piece_count = entry.total_piece_count();
                if piece_count == 0 {
                    if pending_haves.len() < 4096 {
                        pending_haves.push(idx);
                    }
                    return true;
                }
                local_peer_bf.set(idx);
                let want = {
                    let Ok(mut peers) = entry.peers.lock() else {
                        return false;
                    };
                    let Some(p) = peers.get_mut(&peer_key) else {
                        return false;
                    };
                    p.have_rx_count.fetch_add(1, Ordering::Relaxed);
                    if !p.peer_bf.has(idx) {
                        p.peer_bf.set(idx);
                        if let Ok(mut picker) = entry.picker.lock() {
                            picker.on_peer_have(idx);
                        }
                    }
                    let need = entry
                        .picker
                        .lock()
                        .map(|pk| !pk.have().has(idx))
                        .unwrap_or(false);
                    if need && !p.am_interested {
                        p.am_interested = true;
                        true
                    } else {
                        false
                    }
                };
                if want {
                    let _ = tx.try_send(OutboundWireItem::control(PeerMessage::Interested));
                }
                if entry.super_seeding.load(Ordering::Relaxed)
                    && entry.current_state() == TransferState::Seeding
                {
                    let peer_keys_to_offer: Vec<(u64, mpsc::Sender<OutboundWireItem>)> = entry
                        .peers
                        .lock()
                        .ok()
                        .map(|peers| {
                            peers
                                .values()
                                .filter(|p| p.key != peer_key)
                                .map(|p| (p.key, p.ctrl_tx.clone()))
                                .collect()
                        })
                        .unwrap_or_default();
                    for (other_key, other_tx) in peer_keys_to_offer {
                        let was_offered = entry
                            .super_seed_offered
                            .lock()
                            .ok()
                            .and_then(|g| g.get(&other_key).copied())
                            == Some(idx);
                        if was_offered {
                            self.maybe_send_super_seed_offer(entry, other_key, &other_tx);
                        }
                    }
                }
                self.pump_requests(entry, peer_key, hot, local_peer_bf, tx, in_flight_map, true);
            }
            PeerMessage::Choke => {
                hot.peer_choking = true;
                hot.choked_since = Some(Instant::now());
                if let Ok(mut peers) = entry.peers.lock() {
                    if let Some(p) = peers.get_mut(&peer_key) {
                        p.peer_choking = true;
                    }
                }
                // Under BEP-6 Fast Extension, Choke does NOT cancel pending requests; peers
                // still serve them as Piece frames or reject them explicitly via RejectRequest.
                if !peer_supports_fast {
                    let now = Instant::now();
                    if let Ok(mut pk) = entry.picker.lock() {
                        pk.on_peer_choked(peer_key);
                    }
                    for (k, _) in in_flight_map.drain() {
                        if recently_cancelled.len() < 512 {
                            recently_cancelled.insert(k, now);
                        }
                    }
                    hot.in_flight_blocks.store(0, Ordering::Relaxed);
                }
            }
            PeerMessage::Unchoke => {
                hot.peer_choking = false;
                hot.choked_since = None;
                hot.last_block_rx_ms
                    .store(entry.epoch.elapsed().as_millis() as u64, Ordering::Relaxed);
                if let Ok(mut peers) = entry.peers.lock() {
                    if let Some(p) = peers.get_mut(&peer_key) {
                        p.peer_choking = false;
                    }
                }
                self.pump_requests(entry, peer_key, hot, local_peer_bf, tx, in_flight_map, true);
            }
            PeerMessage::Interested => {
                let quick_unchoke = {
                    let Ok(mut peers) = entry.peers.lock() else {
                        return false;
                    };
                    let max_unchoked = (self.dials.max_unchoked_peers.load(Ordering::Relaxed)
                        as usize)
                        .clamp(2, 32);
                    let unchoked_now = peers.values().filter(|p| !p.am_choking).count();
                    let Some(p) = peers.get_mut(&peer_key) else {
                        return false;
                    };
                    p.peer_interested = true;
                    if p.am_choking && unchoked_now < max_unchoked {
                        p.am_choking = false;
                        p.unchoked_since = Some(Instant::now());
                        true
                    } else {
                        false
                    }
                };
                if quick_unchoke {
                    let _ = tx.try_send(OutboundWireItem::control(PeerMessage::Unchoke));
                }
            }
            PeerMessage::NotInterested => {
                if let Ok(mut peers) = entry.peers.lock() {
                    if let Some(p) = peers.get_mut(&peer_key) {
                        p.peer_interested = false;
                    }
                }
            }
            PeerMessage::RejectRequest { index, begin, .. } => {
                if let Ok(mut pk) = entry.picker.lock() {
                    pk.on_request_rejected(peer_key, index, begin);
                }
                let removed = in_flight_map.remove(&(index, begin)).is_some();
                hot.in_flight_blocks
                    .store(in_flight_map.len() as u32, Ordering::Relaxed);
                if removed {
                    hot.backoff_reqq(in_flight_map.len());
                }
                self.pump_requests(entry, peer_key, hot, local_peer_bf, tx, in_flight_map, true);
            }
            PeerMessage::Request {
                index,
                begin,
                length,
            } => {
                let reject = |sender: &tokio::sync::mpsc::Sender<OutboundWireItem>| {
                    if peer_supports_fast {
                        let _ = sender.try_send(OutboundWireItem::control(
                            PeerMessage::RejectRequest {
                                index,
                                begin,
                                length,
                            },
                        ));
                    }
                };
                let pending_uploads = {
                    let Ok(g) = entry.peers.lock() else {
                        return false;
                    };
                    let Some(p) = g.get(&peer_key) else {
                        return false;
                    };
                    if p.am_choking {
                        None
                    } else {
                        Some(Arc::clone(&p.pending_uploads))
                    }
                };
                let Some(pending_uploads) = pending_uploads else {
                    reject(tx);
                    return true;
                };
                if length == 0 || length > BLOCK_SIZE * 2 {
                    reject(tx);
                    return true;
                }
                let have_piece = entry
                    .picker
                    .lock()
                    .map(|pk| pk.have().has(index))
                    .unwrap_or(false);
                if !have_piece {
                    reject(tx);
                    return true;
                }
                let req_cancel = peer_cancel.child_token();
                let max_pending_uploads = (self
                    .dials
                    .max_pending_uploads_per_peer
                    .load(Ordering::Relaxed) as usize)
                    .clamp(16, 256);
                let inserted = {
                    let Ok(mut pending) = pending_uploads.lock() else {
                        reject(tx);
                        return true;
                    };
                    if pending.len() >= max_pending_uploads {
                        false
                    } else {
                        if let Some((_, old)) =
                            pending.insert((index, begin), (length, req_cancel.clone()))
                        {
                            old.cancel();
                        }
                        true
                    }
                };
                if !inserted {
                    reject(tx);
                    return true;
                }
                let ent_meta = entry.metainfo_arc();
                let ent_map = entry.piece_map_arc();
                let prios_arc = entry.file_priorities_arc();
                let has_skipped = prios_arc.contains(&TransferFilePriority::DoNotDownload);
                let partfile = has_skipped.then(|| {
                    (
                        Arc::clone(&self.partfile),
                        ent_meta.info_hash_v1_hex.clone(),
                    )
                });
                let opt_prios = has_skipped.then_some(prios_arc);
                let disk = self.disk.clone();
                let info_hash_v1 = ent_meta.info_hash_v1;

                // Cache hits resolve on the first poll. If pending, the spawned task
                // polls again with its own waker.
                let mut read_fut = Box::pin(async move {
                    disk.read_block_shared(
                        info_hash_v1,
                        ent_map,
                        index,
                        begin,
                        length,
                        opt_prios,
                        partfile,
                    )
                    .await
                });
                let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
                match std::future::Future::poll(read_fut.as_mut(), &mut cx) {
                    std::task::Poll::Ready(Ok(block)) => {
                        if !req_cancel.is_cancelled()
                            && entry.ul_limit.limit_bps() == 0
                            && self.global_ul_limit.limit_bps() == 0
                        {
                            match piece_tx.try_send(OutboundWireItem::piece(index, begin, block)) {
                                Ok(()) => {
                                    entry.touch_activity();
                                    if let Ok(mut pending) = pending_uploads.lock() {
                                        pending.remove(&(index, begin));
                                    }
                                    return true;
                                }
                                Err(mpsc::error::TrySendError::Full(item)) => {
                                    let ent = Arc::clone(entry);
                                    let ptx = piece_tx.clone();
                                    tokio::spawn(async move {
                                        if !req_cancel.is_cancelled() {
                                            tokio::select! {
                                                biased;
                                                _ = req_cancel.cancelled() => {}
                                                res = ptx.send(item) => {
                                                    if res.is_ok() {
                                                        ent.touch_activity();
                                                    }
                                                }
                                            }
                                        }
                                        if let Ok(mut pending) = pending_uploads.lock() {
                                            pending.remove(&(index, begin));
                                        }
                                    });
                                    return true;
                                }
                                Err(mpsc::error::TrySendError::Closed(_)) => {
                                    if let Ok(mut pending) = pending_uploads.lock() {
                                        pending.remove(&(index, begin));
                                    }
                                    return false;
                                }
                            }
                        }
                        let coord = self.clone();
                        let ent = Arc::clone(entry);
                        let ptx = piece_tx.clone();
                        tokio::spawn(async move {
                            if !req_cancel.is_cancelled() {
                                let len = block.len();
                                ent.ul_limit.consume(len, &req_cancel).await;
                                coord.global_ul_limit.consume(len, &req_cancel).await;
                                if !req_cancel.is_cancelled() {
                                    tokio::select! {
                                        biased;
                                        _ = req_cancel.cancelled() => {}
                                        res = ptx.send(OutboundWireItem::piece(index, begin, block)) => {
                                            if res.is_ok() {
                                                ent.touch_activity();
                                            }
                                        }
                                    }
                                }
                            }
                            if let Ok(mut pending) = pending_uploads.lock() {
                                pending.remove(&(index, begin));
                            }
                        });
                    }
                    std::task::Poll::Ready(Err(_)) => {
                        self.telemetry
                            .total_disk_read_errors
                            .fetch_add(1, Ordering::Relaxed);
                        if peer_supports_fast && !req_cancel.is_cancelled() {
                            reject(tx);
                        }
                        if let Ok(mut pending) = pending_uploads.lock() {
                            pending.remove(&(index, begin));
                        }
                    }
                    std::task::Poll::Pending => {
                        let coord = self.clone();
                        let ent = Arc::clone(entry);
                        let ptx = piece_tx.clone();
                        let ctx = tx.clone();
                        tokio::spawn(async move {
                            let res = tokio::select! {
                                biased;
                                _ = req_cancel.cancelled() => {
                                    if let Ok(mut pending) = pending_uploads.lock() {
                                        pending.remove(&(index, begin));
                                    }
                                    return;
                                }
                                r = read_fut => r,
                            };
                            if let Ok(block) = res {
                                if !req_cancel.is_cancelled() {
                                    let len = block.len();
                                    ent.ul_limit.consume(len, &req_cancel).await;
                                    coord.global_ul_limit.consume(len, &req_cancel).await;
                                    if !req_cancel.is_cancelled() {
                                        tokio::select! {
                                            biased;
                                            _ = req_cancel.cancelled() => {}
                                            res = ptx.send(OutboundWireItem::piece(index, begin, block)) => {
                                                if res.is_ok() {
                                                    ent.touch_activity();
                                                }
                                            }
                                        }
                                    }
                                }
                            } else {
                                coord
                                    .telemetry
                                    .total_disk_read_errors
                                    .fetch_add(1, Ordering::Relaxed);
                                if peer_supports_fast && !req_cancel.is_cancelled() {
                                    let _ = ctx.try_send(OutboundWireItem::control(
                                        PeerMessage::RejectRequest {
                                            index,
                                            begin,
                                            length,
                                        },
                                    ));
                                }
                            }
                            if let Ok(mut pending) = pending_uploads.lock() {
                                pending.remove(&(index, begin));
                            }
                        });
                    }
                }
            }
            PeerMessage::Piece {
                index,
                begin,
                block,
            } => {
                let len = block.len();
                let now = Instant::now();
                let Some((req_sent_ts, expected_len)) = in_flight_map.remove(&(index, begin))
                else {
                    // Benign late arrival of a block we recently cancelled in endgame/have-purge:
                    // drop silently without crediting dl_meter or consuming dl_limit.
                    if let Some(cancel_ts) = recently_cancelled.remove(&(index, begin)) {
                        if now.saturating_duration_since(cancel_ts) <= Duration::from_secs(5)
                            && len <= (BLOCK_SIZE as usize) * 2
                        {
                            self.telemetry
                                .total_duplicate_block_bytes
                                .fetch_add(len as u64, Ordering::Relaxed);
                            return true;
                        }
                    }
                    // Truly unsolicited Piece frame: reject BEFORE consuming rate limiters or
                    // crediting dl_meter so attackers cannot game tit-for-tat or DoS global budget.
                    self.telemetry
                        .protocol_errors
                        .fetch_add(1, Ordering::Relaxed);
                    self.telemetry.record_security_event(
                        "unsolicited_piece_rejected",
                        "warn",
                        Some(addr.ip()),
                        Some(&entry.metainfo_arc().info_hash_v1_hex),
                        format!("rejected unsolicited Piece({index}, {begin}, len={len})"),
                    );
                    return false;
                };
                hot.in_flight_blocks
                    .store(in_flight_map.len() as u32, Ordering::Relaxed);
                if len == 0 || len > (BLOCK_SIZE as usize) * 2 || len != expected_len as usize {
                    self.telemetry
                        .protocol_errors
                        .fetch_add(1, Ordering::Relaxed);
                    return false;
                }
                hot.choked_since = None;
                let sample_rtt_ms =
                    now.saturating_duration_since(req_sent_ts).as_secs_f64() * 1000.0;
                hot.record_block_rtt(sample_rtt_ms);

                entry.dl_limit.consume(len, peer_cancel).await;
                self.global_dl_limit.consume(len, peer_cancel).await;
                if peer_cancel.is_cancelled() {
                    return false;
                }

                let d_len = len as u64;
                let now_ms = entry.epoch.elapsed().as_millis() as u64;
                entry.dl_meter.record(d_len);
                self.telemetry
                    .total_wire_rx_bytes
                    .fetch_add(d_len, Ordering::Relaxed);
                hot.downloaded.fetch_add(d_len, Ordering::Relaxed);
                hot.dl_meter.record(d_len);
                hot.last_block_rx_ms.store(now_ms, Ordering::Relaxed);

                let outcome = match entry.picker.lock() {
                    Ok(mut pk) => pk.on_block_at(peer_key, index, begin, &block, now),
                    Err(_) => return false,
                };

                match outcome {
                    BlockOutcome::Pending { cancel_peers } => {
                        self.send_cancels_simple(entry, index, begin, len as u32, &cancel_peers);
                    }
                    BlockOutcome::Duplicate { cancel_peers } => {
                        self.telemetry
                            .total_duplicate_block_bytes
                            .fetch_add(d_len, Ordering::Relaxed);
                        self.send_cancels_simple(entry, index, begin, len as u32, &cancel_peers);
                    }
                    BlockOutcome::PieceReady {
                        index: p_idx,
                        data,
                        contributors,
                        cancel_peers,
                    } => {
                        for (cp_key, c_begin, c_len) in cancel_peers {
                            self.send_cancels_simple(entry, p_idx, c_begin, c_len, &[cp_key]);
                        }
                        let piece_bytes = data.len() as u64;
                        let wait_start = Instant::now();
                        let budget_res = tokio::select! {
                            biased;
                            _ = peer_cancel.cancelled() => {
                                if let Ok(mut pk) = entry.picker.lock() {
                                    pk.fail_piece(p_idx);
                                }
                                entry.piece_slot_notify.notify_waiters();
                                return false;
                            }
                            r = self.disk.acquire_write_budget(data.len()) => r,
                        };
                        match budget_res {
                            Ok(permit) => {
                                let wait_us = wait_start.elapsed().as_micros() as u64;
                                if wait_us >= 500 {
                                    self.telemetry
                                        .write_budget_wait_count
                                        .fetch_add(1, Ordering::Relaxed);
                                    self.telemetry
                                        .write_budget_wait_us_total
                                        .fetch_add(wait_us, Ordering::Relaxed);
                                }
                                self.telemetry
                                    .write_queue_pending_bytes
                                    .fetch_add(piece_bytes, Ordering::Relaxed);
                                let coord = self.clone();
                                let ent = Arc::clone(entry);
                                let write_epoch = ent.lifecycle_epoch.load(Ordering::Acquire);
                                tokio::spawn(async move {
                                    let _permit = permit;
                                    let ent_meta = ent.metainfo_arc();
                                    let ent_map = ent.piece_map_arc();
                                    let prios_arc = ent.file_priorities_arc();
                                    let opt_prios = prios_arc
                                        .contains(&TransferFilePriority::DoNotDownload)
                                        .then(|| prios_arc.to_vec());
                                    let res = coord
                                        .disk
                                        .write_verified_piece_with_partfile(
                                            ent_meta.info_hash_v1,
                                            ent_map,
                                            p_idx,
                                            data,
                                            Some(Arc::clone(&ent.piece_buf_pool)),
                                            Some(Arc::clone(&ent.files_deleted)),
                                            opt_prios,
                                            Some((
                                                Arc::clone(&coord.partfile),
                                                ent_meta.info_hash_v1_hex.clone(),
                                            )),
                                        )
                                        .await;
                                    drop(_permit);
                                    coord
                                        .telemetry
                                        .write_queue_pending_bytes
                                        .fetch_sub(piece_bytes, Ordering::Relaxed);
                                    coord
                                        .finish_piece_write(
                                            &ent,
                                            p_idx,
                                            piece_bytes,
                                            contributors,
                                            write_epoch,
                                            res,
                                        )
                                        .await;
                                });
                            }
                            Err(_) => {
                                if let Ok(mut pk) = entry.picker.lock() {
                                    pk.fail_piece(p_idx);
                                }
                                entry.piece_slot_notify.notify_waiters();
                            }
                        }
                    }
                }
                if !defer_piece_pump {
                    self.pump_requests(
                        entry,
                        peer_key,
                        hot,
                        local_peer_bf,
                        tx,
                        in_flight_map,
                        false,
                    );
                }
            }
            PeerMessage::Cancel {
                index,
                begin,
                length,
            } => {
                let removed = entry.peers.lock().ok().and_then(|peers| {
                    peers.get(&peer_key).and_then(|p| {
                        p.pending_uploads
                            .lock()
                            .ok()
                            .and_then(|mut pending| pending.remove(&(index, begin)))
                    })
                });
                if let Some((orig_len, tok)) = removed {
                    tok.cancel();
                    if peer_supports_fast {
                        let _ =
                            tx.try_send(OutboundWireItem::control(PeerMessage::RejectRequest {
                                index,
                                begin,
                                length: if length > 0 { length } else { orig_len },
                            }));
                    }
                }
            }
            PeerMessage::HashRequest {
                pieces_root,
                base_layer,
                index,
                length,
                proof_layers,
            } => {
                let _ = tx.try_send(OutboundWireItem::control(PeerMessage::HashReject {
                    pieces_root,
                    base_layer,
                    index,
                    length,
                    proof_layers,
                }));
            }
            PeerMessage::Hashes { .. } | PeerMessage::HashReject { .. } => {}
        }
        true
    }

    #[cfg(feature = "bt-public-discovery")]
    pub(crate) async fn handle_ut_metadata_data(
        &self,
        entry: &Arc<TorrentRuntimeEntry>,
        peer_key: u64,
        addr: SocketAddr,
        piece: u32,
        total_size: usize,
        data: Vec<u8>,
    ) {
        if !entry.is_fetching_metadata() {
            return;
        }
        let expected_v2 = entry.metainfo_arc().info_hash_v2;
        let mut strike_invalid_sender = false;
        let completed_result = {
            let Ok(mut mf_g) = entry.metadata_fetch.lock() else {
                return;
            };
            let Some(mf) = mf_g.as_mut() else {
                return;
            };
            if expected_v2.is_some() && mf.assembler.expected_info_hash_v2().is_none() {
                mf.assembler.set_expected_info_hash_v2(expected_v2);
            }
            mf.in_flight.remove(&piece);
            match mf.assembler.push_piece(piece, total_size, &data) {
                Ok(true) => {
                    let trackers = mf.trackers.clone();
                    match (
                        mf.assembler.verify_info_bytes().map(|b| b.to_vec()),
                        mf.assembler.into_metainfo(&trackers),
                    ) {
                        (Ok(raw_info), Ok(meta)) => Some(Ok((raw_info, meta, trackers))),
                        (Err(e), _) | (_, Err(e)) => {
                            mf.assembler.reset();
                            mf.in_flight.clear();
                            Some(Err(e))
                        }
                    }
                }
                Ok(false) => None,
                Err(e) => {
                    // Drop ONLY the invalid single piece and strike the sender instead of
                    // resetting the entire MetadataAssembler (prevents single-peer DoS).
                    warn!(
                        peer = %addr,
                        piece,
                        error = %e,
                        "BEP-9 metadata piece invalid; dropping piece and striking sender"
                    );
                    mf.rejected_by.entry(piece).or_default().insert(peer_key);
                    strike_invalid_sender = true;
                    None
                }
            }
        };

        if strike_invalid_sender {
            let peer_tok = entry
                .peers
                .lock()
                .ok()
                .and_then(|g| g.get(&peer_key).map(|p| (p.addr.ip(), p.cancel.clone())));
            let (strike_ip, cancel_opt) = match peer_tok {
                Some((ip, tok)) => (ip, Some(tok)),
                None => (addr.ip(), None),
            };
            if self.record_corrupt_strike(strike_ip) {
                if let Some(tok) = cancel_opt {
                    tok.cancel();
                }
            }
        }

        let Some(res) = completed_result else {
            self.pump_metadata_requests(entry);
            return;
        };

        let (raw_info, mut new_meta, trackers) = match res {
            Ok(v) => v,
            Err(e) => {
                warn!(peer = %addr, error = %e, "BEP-9 metadata SHA-1 verification failed; retrying");
                if let Some(ip) = entry
                    .peers
                    .lock()
                    .ok()
                    .and_then(|g| g.get(&peer_key).map(|p| p.addr.ip()))
                {
                    let _ = self.record_corrupt_strike(ip);
                }
                self.pump_metadata_requests(entry);
                return;
            }
        };

        let strict_now = self.strict_private_mode.load(Ordering::Relaxed);
        let policy_cfg = self.policy_cfg();
        let whitelist_err = crate::policy::check_tracker_policy(&new_meta, &policy_cfg).err();
        let quarantine_err = check_public_discovery_quarantine(&new_meta).err();
        if whitelist_err.is_some() || quarantine_err.is_some() || new_meta.is_private {
            if let Ok(mut mf_g) = entry.metadata_fetch.lock() {
                *mf_g = None;
            }
            if let Ok(mut st) = entry.state.lock() {
                *st = TransferState::Error;
                entry.sync_state_atomic(TransferState::Error);
            }
            entry.mark_dirty();
            let reason_msg = whitelist_err
                .as_ref()
                .map(ToString::to_string)
                .unwrap_or_else(|| {
                    "BEP-9 magnet resolved to private=1 torrent (BEP-27 blocked)".to_string()
                });
            if let Ok(mut ts) = entry.tracker_status.lock() {
                *ts = Some(format!("error: {reason_msg}"));
            }
            if new_meta.is_private {
                self.telemetry
                    .bep9_private_drops
                    .fetch_add(1, Ordering::Relaxed);
            }
            if whitelist_err.is_some() {
                self.telemetry
                    .strict_whitelist_blocks
                    .fetch_add(1, Ordering::Relaxed);
            }
            self.telemetry.record_security_event(
                "magnet_private_interlock_blocked",
                "warn",
                Some(addr.ip()),
                Some(&new_meta.info_hash_v1_hex),
                reason_msg,
            );
            entry.metadata_ready_notify.notify_waiters();
            self.stop_swarm_detached(entry, false);
            return;
        }

        // The metadata response gives a magnet its first path claims.
        let admission = self.path_changes.write().await;
        if !entry.is_fetching_metadata() {
            return; // Removed while we were waiting for a path change.
        }
        let save_path = entry.save_path_buf();
        let layout = entry.content_layout_val();
        let shared_pieces_v1: Arc<[[u8; 20]]> =
            Arc::from(std::mem::take(&mut new_meta.pieces_v1).into_boxed_slice());
        let pieces_v1_opt = (!shared_pieces_v1.is_empty()).then(|| Arc::clone(&shared_pieces_v1));
        let new_map = Arc::new(PieceMap::from_metainfo_with_layout_and_pieces(
            &new_meta,
            &save_path,
            layout,
            Some(shared_pieces_v1),
        ));
        let (verified, claims) = match self
            .verify_shared_admission(Arc::clone(&new_map), None)
            .await
        {
            Ok((bits, claims)) => (
                bits.unwrap_or_else(|| Bitfield::new(new_map.piece_count)),
                claims,
            ),
            Err(error) => {
                // Keep the unresolved magnet out of the allocation, picker and
                // resume paths. No payload or conflicting metainfo is published.
                if let Ok(mut fetch) = entry.metadata_fetch.lock() {
                    *fetch = None;
                }
                if let Ok(mut state) = entry.state.lock() {
                    *state = TransferState::Error;
                    entry.sync_state_atomic(TransferState::Error);
                }
                if let Ok(mut status) = entry.tracker_status.lock() {
                    *status = Some(format!("metadata admission failed: {error}"));
                }
                entry.mark_dirty();
                entry.metadata_ready_notify.notify_waiters();
                self.stop_swarm_detached(entry, false);
                return;
            }
        };
        let complete = new_map.piece_count > 0 && verified.is_complete();
        entry
            .downloaded_bytes
            .store(new_map.verified_bytes(&verified), Ordering::Release);
        if complete {
            if let Ok(mut completed) = entry.completed_at.lock() {
                *completed = Some(Utc::now());
            }
            if let Ok(mut tracker) = entry.tracker.lock() {
                tracker.completed_sent = true;
            }
        }
        let new_policy = SwarmPolicy::derive_with_strict(&new_meta, &self.cfg, strict_now);
        let announce_tiers: Vec<Vec<String>> = trackers.iter().map(|t| vec![t.clone()]).collect();
        let raw_torrent = build_torrent_bytes_from_raw_info(
            &raw_info,
            trackers.first().map(String::as_str),
            &announce_tiers,
        );
        let resume_dir = self.cfg.resume_dir.clone();
        let hash_hex = new_meta.info_hash_v1_hex.clone();
        let raw_clone = raw_torrent.clone();
        if matches!(
            tokio::task::spawn_blocking(move || {
                save_torrent_bytes(&resume_dir, &hash_hex, &raw_clone)
            })
            .await,
            Ok(Ok(()))
        ) {
            entry.has_torrent_file.store(true, Ordering::Release);
        }

        let mut prios = vec![TransferFilePriority::Normal; new_meta.files.len()];
        if let Ok(init_g) = entry.initial_file_priorities.lock() {
            if let Some(init_map) = init_g.as_ref() {
                for (&idx, &prio) in init_map {
                    if let Some(slot) = prios.get_mut(idx) {
                        *slot = prio;
                    }
                }
            }
        }
        if let Ok(mut fp_g) = entry.file_priorities.lock() {
            *fp_g = prios.clone();
        }
        let piece_prios = compute_piece_priorities(
            &new_map,
            &prios,
            entry.first_last_piece_prio.load(Ordering::Relaxed),
        );
        {
            if let Ok(mut pk) = entry.picker.lock() {
                let mut new_pk = PiecePicker::new(verified, &new_map);
                new_pk.set_runtime_hooks(
                    Arc::clone(&self.dials),
                    Arc::clone(&self.telemetry),
                    Arc::clone(&entry.piece_buf_pool),
                );
                new_pk.set_active_downloading_swarms(Arc::clone(&self.active_downloading_swarms));
                new_pk.set_sequential(entry.sequential_download.load(Ordering::Relaxed));
                new_pk
                    .set_first_last_piece_prio(entry.first_last_piece_prio.load(Ordering::Relaxed));
                new_pk.set_piece_priorities(piece_prios);
                *pk = new_pk;
            }
        }
        if let Ok(mut raw_g) = entry.raw_info_bytes.lock() {
            *raw_g = Some(raw_info);
        }
        self.disk
            .shared_paths
            .register(new_meta.info_hash_v1, claims);
        entry.set_total_size_bytes(new_meta.total_size);
        if let Ok(mut pv1) = entry.pieces_v1.write() {
            *pv1 = pieces_v1_opt;
        }
        if let Ok(mut g) = entry.metainfo.write() {
            *g = Arc::new(new_meta.clone());
        }
        if let Ok(mut g) = entry.policy.write() {
            *g = new_policy;
        }
        if let Ok(mut g) = entry.piece_map.write() {
            *g = Arc::clone(&new_map);
        }
        if let Ok(mut mf_g) = entry.metadata_fetch.lock() {
            *mf_g = None;
        }
        let start_paused = entry.start_paused_after_metadata.load(Ordering::Relaxed);
        let mut low_disk_space_pause_msg: Option<String> = None;
        if !start_paused && !complete {
            let min_free_gib = self.cfg.min_free_disk_gib;
            if min_free_gib.is_finite() && min_free_gib > 0.0 && new_meta.total_size > 0 {
                let reserve_f64 = min_free_gib * 1024.0 * 1024.0 * 1024.0;
                let reserve_bytes = if reserve_f64 >= u64::MAX as f64 {
                    u64::MAX
                } else {
                    reserve_f64 as u64
                };
                let file_paths_for_space =
                    new_meta.resolved_file_paths_with_layout(&save_path, layout);
                let total_size = new_meta.total_size;
                let save_path_c = save_path.clone();
                if let Ok(Ok(Some(msg))) =
                    tokio::task::spawn_blocking(move || -> Result<Option<String>> {
                        let existing_bytes: u64 = file_paths_for_space
                            .iter()
                            .filter_map(|(p, _)| std::fs::metadata(p).ok().map(|m| m.len()))
                            .sum();
                        let remaining_needed = total_size.saturating_sub(existing_bytes);
                        let avail = crate::storage_io::available_disk_bytes(&save_path_c)?;
                        let required = remaining_needed.saturating_add(reserve_bytes);
                        if avail < required {
                            Ok(Some(format!(
                                "paused: low free disk space ({} MiB available < {} MiB required: {} MiB torrent + {} MiB reserve)",
                                avail / (1024 * 1024),
                                required / (1024 * 1024),
                                remaining_needed / (1024 * 1024),
                                reserve_bytes / (1024 * 1024),
                            )))
                        } else {
                            Ok(None)
                        }
                    })
                    .await
                {
                    low_disk_space_pause_msg = Some(msg);
                }
            }
        }
        if let Some(msg) = low_disk_space_pause_msg {
            if let Ok(mut st) = entry.state.lock() {
                *st = TransferState::Paused;
                entry.sync_state_atomic(TransferState::Paused);
            }
            if let Ok(mut ts) = entry.tracker_status.lock() {
                *ts = Some(msg.clone());
            }
            self.telemetry.record_security_event(
                "low_disk_space_auto_pause",
                "warn",
                None,
                Some(&new_meta.info_hash_v1_hex),
                msg,
            );
            entry.mark_dirty();
            let snapshot = entry.to_compact_state();
            let resume_dir = self.cfg.resume_dir.clone();
            if matches!(
                tokio::task::spawn_blocking(move || save_compact_state(&resume_dir, &snapshot))
                    .await,
                Ok(Ok(()))
            ) {
                let _ = entry.take_dirty();
            }
            entry.metadata_ready_notify.notify_waiters();
            self.stop_swarm_detached(entry, true);
            return;
        }
        if !start_paused && !complete {
            let _ = self
                .disk
                .preallocate_files_filtered(Arc::clone(&new_map), prios)
                .await;
            if let Ok(mut st) = entry.state.lock() {
                *st = TransferState::Downloading;
                entry.sync_state_atomic(TransferState::Downloading);
            }
            self.dial_scheduler
                .register_downloading(&new_meta.info_hash_v1_hex);
            self.set_swarm_downloading(&new_meta.info_hash_v1_hex, true);
        } else if let Ok(mut st) = entry.state.lock() {
            *st = if start_paused {
                TransferState::Paused
            } else {
                TransferState::Seeding
            };
            entry.sync_state_atomic(*st);
        }
        entry.mark_dirty();
        let snapshot = entry.to_compact_state();
        let resume_dir = self.cfg.resume_dir.clone();
        if matches!(
            tokio::task::spawn_blocking(move || save_compact_state(&resume_dir, &snapshot)).await,
            Ok(Ok(()))
        ) {
            let _ = entry.take_dirty();
        }
        drop(admission);
        entry.metadata_ready_notify.notify_waiters();
        if start_paused {
            self.stop_swarm_detached(entry, true);
        } else {
            entry.notify_dial();
            let already_started = entry.tracker.lock().is_ok_and(|tr| tr.session_started);
            if !already_started {
                let _ = self
                    .announce_event(entry, AnnounceEvent::Started, true)
                    .await;
            }
        }
    }

    pub(crate) async fn finish_piece_write(
        &self,
        entry: &Arc<TorrentRuntimeEntry>,
        p_idx: u32,
        piece_bytes: u64,
        contributors: Vec<u64>,
        write_epoch: u64,
        res: Result<()>,
    ) {
        match res {
            Ok(()) => {
                if entry.lifecycle_epoch.load(Ordering::Acquire) != write_epoch
                    || matches!(
                        entry.current_state(),
                        TransferState::Paused | TransferState::Checking | TransferState::Error
                    )
                {
                    if let Ok(mut pk) = entry.picker.lock() {
                        pk.fail_piece(p_idx);
                    }
                    return;
                }
                let (newly_committed, now_complete) = {
                    let Ok(mut pk) = entry.picker.lock() else {
                        return;
                    };
                    let newly_committed = pk.commit_verified_piece(p_idx);
                    let verified_bytes = pk.verified_bytes();
                    entry
                        .downloaded_bytes
                        .store(verified_bytes, Ordering::Release);
                    (newly_committed, pk.is_wanted_complete())
                };
                entry.touch_activity();
                if let Ok(mut df) = entry.disk_fault.lock() {
                    df.consecutive = 0;
                    df.recurrences = 0;
                }
                if newly_committed {
                    if let Ok(mut tr) = entry.tracker.lock() {
                        tr.record_downloaded(piece_bytes);
                    }
                    self.telemetry
                        .total_verified_downloaded_bytes
                        .fetch_add(piece_bytes, Ordering::Relaxed);
                    self.telemetry
                        .total_pieces_verified
                        .fetch_add(1, Ordering::Relaxed);
                }
                // If this piece was under parole verification, exonerate the passing suspect so
                // future parole selections prioritize the remaining suspects.
                if let Ok(mut parole) = entry.parole.lock() {
                    if let Some(assign) = parole.active.remove(&p_idx) {
                        for (orig_pk, orig_ip) in assign.original_contributors {
                            if orig_pk == assign.current_peer {
                                if let Some(s) = parole.ip_suspicion.get_mut(&orig_ip) {
                                    *s = s.saturating_sub(1);
                                }
                            } else {
                                let e = parole.ip_suspicion.entry(orig_ip).or_insert(0);
                                *e = e.saturating_add(1);
                            }
                        }
                    }
                }
                if newly_committed {
                    entry.mark_dirty();
                    entry.broadcast_have(p_idx);
                    self.check_and_emit_not_interested(entry, None);
                }

                if now_complete
                    && (newly_committed || entry.current_state() == TransferState::Downloading)
                {
                    self.on_download_completed(entry, write_epoch).await;
                } else if newly_committed {
                    entry.piece_slot_notify.notify_waiters();
                    let now = Instant::now();
                    let should_save = entry
                        .last_state_save
                        .lock()
                        .map(|g| {
                            g.is_none_or(|t| {
                                now.saturating_duration_since(t) >= Duration::from_secs(30)
                            })
                        })
                        .unwrap_or(false);
                    if should_save {
                        if let Ok(mut g) = entry.last_state_save.lock() {
                            *g = Some(now);
                        }
                        let resume_dir = self.cfg.resume_dir.clone();
                        let snapshot = entry.to_compact_state();
                        let del_gate = Arc::clone(&entry.files_deleted);
                        tokio::task::spawn_blocking(move || {
                            let Ok(g) = del_gate.read() else {
                                return;
                            };
                            if *g {
                                return;
                            }
                            let _ = save_compact_state(&resume_dir, &snapshot);
                        });
                    }
                }
            }
            Err(e) => {
                if is_hash_mismatch_error(&e) {
                    warn!(piece = p_idx, error = %e, "piece hash verification failed");
                    self.telemetry
                        .total_corrupt_pieces
                        .fetch_add(1, Ordering::Relaxed);
                    self.telemetry
                        .total_corrupt_bytes
                        .fetch_add(piece_bytes, Ordering::Relaxed);
                    if let Ok(mut tr) = entry.tracker.lock() {
                        tr.record_corrupt(piece_bytes);
                    }
                    let mut unique_contributors: Vec<u64> = Vec::new();
                    for c_key in contributors {
                        if !unique_contributors.contains(&c_key) {
                            unique_contributors.push(c_key);
                        }
                    }
                    let contributor_infos: Vec<(u64, IpAddr, CancellationToken)> = entry
                        .peers
                        .lock()
                        .ok()
                        .map(|peers| {
                            unique_contributors
                                .iter()
                                .filter_map(|c_key| {
                                    peers
                                        .get(c_key)
                                        .map(|p| (*c_key, p.addr.ip(), p.cancel.clone()))
                                })
                                .collect()
                        })
                        .unwrap_or_default();

                    if unique_contributors.len() <= 1 {
                        // Single-contributor failure (either direct or during single-peer parole):
                        // unambiguously attribute and strike that peer.
                        if let Ok(mut parole) = entry.parole.lock() {
                            parole.active.remove(&p_idx);
                        }
                        if let Ok(mut pk) = entry.picker.lock() {
                            pk.fail_piece(p_idx);
                        }
                        for (_, ip, tok) in contributor_infos {
                            if self.record_corrupt_strike(ip) {
                                tok.cancel();
                            }
                        }
                    } else {
                        // Multi-contributor SHA-1 failure: enter parole mode and re-fetch this
                        // piece from ONE suspect peer at a time before issuing any strike so a
                        // single malicious peer cannot cause honest seeders to be banned.
                        let next_parole_peer: Option<u64> = if let Ok(mut parole) =
                            entry.parole.lock()
                        {
                            for &(_, ip, _) in &contributor_infos {
                                let s = parole.ip_suspicion.entry(ip).or_insert(0);
                                *s = s.saturating_add(1);
                            }
                            let mut ranked: Vec<(u64, IpAddr, u32)> = contributor_infos
                                .iter()
                                .map(|&(pk, ip, _)| {
                                    let score = parole.ip_suspicion.get(&ip).copied().unwrap_or(1);
                                    (pk, ip, score)
                                })
                                .collect();
                            ranked.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.0.cmp(&b.0)));
                            if let Some(&(first_pk, _, _)) = ranked.first() {
                                let remaining: VecDeque<u64> =
                                    ranked.iter().skip(1).map(|&(pk, _, _)| pk).collect();
                                let orig: Vec<(u64, IpAddr)> =
                                    ranked.iter().map(|&(pk, ip, _)| (pk, ip)).collect();
                                parole.active.insert(
                                    p_idx,
                                    ParoleAssignment {
                                        current_peer: first_pk,
                                        remaining_suspects: remaining,
                                        original_contributors: orig,
                                    },
                                );
                                Some(first_pk)
                            } else {
                                None
                            }
                        } else {
                            None
                        };
                        if let Ok(mut pk) = entry.picker.lock() {
                            pk.fail_piece(p_idx);
                            if let Some(suspect_pk) = next_parole_peer {
                                pk.set_piece_parole(p_idx, suspect_pk);
                            }
                        }
                    }
                    entry.piece_slot_notify.notify_waiters();
                } else if is_malformed_torrent_error(&e) {
                    // The piece passed hash verification, so its senders are honest and the
                    // bytes are not corrupt. The torrent itself cannot be stored or served
                    // faithfully; no retry can change that.
                    warn!(piece = p_idx, error = %e, "torrent is malformed; stopping it");
                    self.telemetry
                        .malformed_torrent_stops
                        .fetch_add(1, Ordering::Relaxed);
                    if let Ok(mut pk) = entry.picker.lock() {
                        pk.fail_piece(p_idx);
                    }
                    self.stop_on_local_fault(
                        entry,
                        "malformed_torrent_stop",
                        format!("error: {}", redact_error_urls(&e.to_string())),
                    );
                } else {
                    warn!(piece = p_idx, error = %e, "piece disk write failed");
                    self.telemetry
                        .total_disk_write_errors
                        .fetch_add(1, Ordering::Relaxed);
                    if let Ok(mut pk) = entry.picker.lock() {
                        pk.fail_piece(p_idx);
                    }
                    self.on_piece_write_failed(entry, &e);
                    entry.piece_slot_notify.notify_waiters();
                }
            }
        }
    }

    /// Move a downloading torrent to `Error`, tear down its swarm and tell the tracker
    /// `stopped`. Returns `false` when the torrent was not downloading (nothing done).
    pub(crate) fn stop_on_local_fault(
        &self,
        entry: &Arc<TorrentRuntimeEntry>,
        event: &str,
        status: String,
    ) -> bool {
        {
            let Ok(mut st) = entry.state.lock() else {
                return false;
            };
            if *st != TransferState::Downloading {
                return false;
            }
            *st = TransferState::Error;
            entry.sync_state_atomic(TransferState::Error);
            entry.advance_lifecycle_epoch();
        }
        entry.mark_dirty();
        if let Ok(mut ts) = entry.tracker_status.lock() {
            *ts = Some(status.clone());
        }
        let meta = entry.metainfo_arc();
        self.telemetry.record_security_event(
            event,
            "warn",
            None,
            Some(meta.info_hash_v1_hex.as_str()),
            status,
        );
        self.stop_swarm_detached(entry, true);
        true
    }

    pub(crate) fn invalidate_entry_disk_state(&self, entry: &TorrentRuntimeEntry) {
        let meta = entry.metainfo_arc();
        let map = entry.piece_map_arc();
        let paths: Vec<PathBuf> = map
            .files
            .iter()
            .filter(|f| !f.is_padding)
            .map(|f| f.path.clone())
            .collect();
        self.disk.invalidate_torrent(&meta.info_hash_v1, &paths);
    }

    fn send_cancels_simple(
        &self,
        entry: &Arc<TorrentRuntimeEntry>,
        index: u32,
        begin: u32,
        length: u32,
        peer_keys: &[u64],
    ) {
        if peer_keys.is_empty() {
            return;
        }
        let txs: Vec<mpsc::Sender<OutboundWireItem>> = {
            let Ok(peers) = entry.peers.lock() else {
                return;
            };
            peer_keys
                .iter()
                .filter_map(|k| peers.get(k).map(|p| p.ctrl_tx.clone()))
                .collect()
        };
        for ptx in txs {
            let _ = ptx.try_send(OutboundWireItem::control(PeerMessage::Cancel {
                index,
                begin,
                length,
            }));
        }
    }

    fn update_peer_bitfield(
        &self,
        entry: &Arc<TorrentRuntimeEntry>,
        peer_key: u64,
        bf: Bitfield,
        tx: &mpsc::Sender<OutboundWireItem>,
    ) {
        let interest_msg = {
            let Ok(mut peers) = entry.peers.lock() else {
                return;
            };
            let Some(p) = peers.get_mut(&peer_key) else {
                return;
            };
            p.peer_bf = bf.clone();
            let mut want = false;
            if let Ok(mut picker) = entry.picker.lock() {
                picker.on_peer_bitfield(&bf);
                let prios = picker.piece_priorities();
                for idx in 0..bf.piece_count() {
                    if prios.get(idx).copied().unwrap_or(1) > 0
                        && bf.has(idx as u32)
                        && !picker.have().has(idx as u32)
                    {
                        want = true;
                        break;
                    }
                }
            }
            if want && !p.am_interested {
                p.am_interested = true;
                Some(PeerMessage::Interested)
            } else if !want && p.am_interested {
                p.am_interested = false;
                Some(PeerMessage::NotInterested)
            } else {
                None
            }
        };
        if let Some(msg) = interest_msg {
            let _ = tx.try_send(OutboundWireItem::control(msg));
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn pump_requests(
        &self,
        entry: &Arc<TorrentRuntimeEntry>,
        peer_key: u64,
        hot: &PeerHotState,
        peer_bf: &Bitfield,
        tx: &mpsc::Sender<OutboundWireItem>,
        in_flight_map: &mut HashMap<(u32, u32), (Instant, u32)>,
        force: bool,
    ) -> usize {
        if hot.peer_choking || entry.current_state() != TransferState::Downloading {
            return 0;
        }
        let rate_bps = hot.dl_meter.rate_bps();
        let min_depth = self
            .dials
            .min_pipeline_depth
            .load(Ordering::Relaxed)
            .clamp(16, 128);
        let max_depth_dial =
            (self.dials.max_pipeline_depth.load(Ordering::Relaxed) as usize).clamp(256, 1536);
        let max_reqq = hot.peer_reqq.load(Ordering::Relaxed) as usize;
        let max_cap = max_reqq.min(max_depth_dial) as u64;
        let rtt_ms = hot.effective_rtt_ms();
        let (target_depth, clamped_by_reqq) =
            compute_bdp_target_depth(rate_bps, rtt_ms, min_depth, max_cap);
        if clamped_by_reqq {
            self.telemetry
                .pipeline_reqq_clamped_hits
                .fetch_add(1, Ordering::Relaxed);
        }
        let fast_pct = self.dials.refill_watermark_fast_pct.load(Ordering::Relaxed) as usize;
        let std_pct = self.dials.refill_watermark_std_pct.load(Ordering::Relaxed) as usize;
        let refill_watermark = if rate_bps >= 4 * 1024 * 1024 {
            (target_depth * fast_pct) / 100
        } else {
            (target_depth * std_pct) / 100
        };
        if !force && target_depth >= 32 && in_flight_map.len() > refill_watermark {
            return 0;
        }
        let current_in_flight = in_flight_map.len();
        if current_in_flight == 0 && rate_bps >= 256 * 1024 {
            self.telemetry
                .pipeline_empty_stalls
                .fetch_add(1, Ordering::Relaxed);
        }
        if current_in_flight >= target_depth {
            return 0;
        }
        // Selection immediately reserves the blocks in the picker. Avoid
        // reserving more than the writer can accept at this point.
        let room = (target_depth - current_in_flight).min(tx.capacity());
        if room == 0 || tx.is_closed() {
            return 0;
        }
        // The torrent meter starts before the peer meter. Around a window
        // boundary their rates can differ enough to defer a whole piece to
        // a faster peer that doesn't exist, starving the only source.
        let swarm_rate_bps = if entry.connected_peers_count() == 1 {
            rate_bps
        } else {
            entry.dl_meter.rate_bps()
        };
        let now = Instant::now();
        let (reqs, timeout_cancels, wanted_complete) = match entry.picker.lock() {
            Ok(mut pk) => {
                let reqs = pk.next_requests_with_swarm_context(
                    peer_key,
                    peer_bf,
                    room,
                    now,
                    rate_bps,
                    swarm_rate_bps,
                    Some(current_in_flight),
                );
                let cancels = pk.take_timeout_cancels();
                (reqs, cancels, pk.is_wanted_complete())
            }
            Err(_) => return 0,
        };
        if wanted_complete {
            self.check_and_emit_not_interested(entry, Some(peer_key));
        }
        for (cp_key, c_idx, c_begin, c_len) in timeout_cancels {
            self.send_cancels_simple(entry, c_idx, c_begin, c_len, &[cp_key]);
        }
        let mut pushed = 0usize;
        for r in &reqs {
            if tx
                .try_send(OutboundWireItem::control(PeerMessage::Request {
                    index: r.index,
                    begin: r.begin,
                    length: r.length,
                }))
                .is_ok()
            {
                in_flight_map.insert((r.index, r.begin), (now, r.length));
                pushed += 1;
            } else {
                // Cancels above and concurrent control messages take priority.
                // Allow the next pump to select every unsent block immediately.
                if let Ok(mut pk) = entry.picker.lock() {
                    for unsent in &reqs[pushed..] {
                        pk.on_request_rejected(peer_key, unsent.index, unsent.begin);
                    }
                }
                self.telemetry
                    .tx_channel_full_drops
                    .fetch_add(1, Ordering::Relaxed);
                break;
            }
        }
        hot.in_flight_blocks
            .store(in_flight_map.len() as u32, Ordering::Relaxed);
        pushed
    }

    fn sweep_seeding_peers(&self, entry: &Arc<TorrentRuntimeEntry>) {
        if entry.current_state() != TransferState::Seeding {
            return;
        }
        let max_peers = (self.dials.max_peers_per_torrent.load(Ordering::Relaxed) as usize).max(1);
        let seeding_cap = (max_peers / 4).clamp(4, 16);
        let to_cancel: Vec<CancellationToken> = entry
            .peers
            .lock()
            .ok()
            .map(|peers| {
                let mut cancel_list = Vec::new();
                let mut leechers: Vec<(bool, u64, u64, CancellationToken)> = Vec::new();
                for p in peers.values() {
                    if p.cancel.is_cancelled() {
                        continue;
                    }
                    if p.peer_bf.is_complete() {
                        cancel_list.push(p.cancel.clone());
                    } else {
                        leechers.push((
                            p.peer_interested,
                            p.ul_meter.rate_bps(),
                            p.connected_at_ms,
                            p.cancel.clone(),
                        ));
                    }
                }
                if leechers.len() > seeding_cap {
                    // Keep interested / actively uploading leechers; shed idle uninterested peers first.
                    leechers.sort_by(|a, b| {
                        b.0.cmp(&a.0)
                            .then_with(|| b.1.cmp(&a.1))
                            .then_with(|| b.2.cmp(&a.2))
                    });
                    for (_, _, _, tok) in leechers.into_iter().skip(seeding_cap) {
                        cancel_list.push(tok);
                    }
                }
                cancel_list
            })
            .unwrap_or_default();
        for tok in to_cancel {
            tok.cancel();
        }
    }

    async fn on_download_completed(&self, entry: &Arc<TorrentRuntimeEntry>, expected_epoch: u64) {
        let meta = entry.metainfo_arc();
        let count = entry.total_piece_count();
        let fully_complete = {
            let Ok(mut st) = entry.state.lock() else {
                return;
            };
            if entry.lifecycle_epoch.load(Ordering::Acquire) != expected_epoch
                || entry.missing_files.load(Ordering::Acquire)
                || matches!(
                    *st,
                    TransferState::Seeding
                        | TransferState::Paused
                        | TransferState::Checking
                        | TransferState::Error
                )
            {
                return;
            }
            // Recheck the selection under the lifecycle lock before reporting
            // completion. Priorities can change after the final piece write.
            let Ok(pk) = entry.picker.lock() else {
                return;
            };
            if count == 0 || pk.have().piece_count() != count || !pk.is_wanted_complete() {
                return;
            }
            let verified = pk.verified_bytes();
            if verified == 0 || verified > meta.total_size {
                return;
            }
            entry.downloaded_bytes.store(verified, Ordering::Release);
            *st = TransferState::Seeding;
            entry.sync_state_atomic(TransferState::Seeding);
            pk.is_complete() && verified == meta.total_size
        };
        entry.mark_dirty();
        if let Ok(mut c) = entry.completed_at.lock() {
            if c.is_none() {
                *c = Some(Utc::now());
            }
        }
        let save_path = entry.save_path_buf();
        entry.piece_buf_pool.clear();
        if let Ok(mut q) = entry.peer_candidates.lock() {
            q.clear();
            q.shrink_to_fit();
        }
        if let Ok(mut km) = entry.known_peers.lock() {
            km.clear();
            km.shrink_to_fit();
        }
        self.dial_scheduler.unregister(&meta.info_hash_v1_hex);
        self.check_and_emit_not_interested(entry, None);
        self.sweep_seeding_peers(entry);
        entry.notify_dial();
        self.set_swarm_downloading(&meta.info_hash_v1_hex, false);

        if self.cfg.fsync_on_complete {
            if let Err(e) = self.disk.sync_torrent_files(entry.piece_map_arc()).await {
                warn!(
                    info_hash = %meta.info_hash_v1_hex,
                    error = %e,
                    "pre-completion sync_data failed"
                );
            }
        }

        if fully_complete {
            let _ = self
                .announce_event(entry, AnnounceEvent::Completed, true)
                .await;
            let _ = entry.compact_for_cold_seeding(&self.cfg.resume_dir);
        }
        let resume_dir = self.cfg.resume_dir.clone();
        let snapshot = entry.to_compact_state();
        if matches!(
            tokio::task::spawn_blocking(move || save_compact_state(&resume_dir, &snapshot)).await,
            Ok(Ok(()))
        ) {
            let _ = entry.take_dirty();
        }
        info!(
            info_hash = %meta.info_hash_v1_hex,
            name = %meta.name,
            "native_bt transfer completed and verified"
        );
        let layout = entry.content_layout_val();
        let completed_save_path =
            if meta.is_single_file && layout != TransferContentLayout::Subfolder {
                meta.resolved_file_paths_with_layout(&save_path, layout)
                    .into_iter()
                    .next()
                    .map(|(p, _)| p)
                    .unwrap_or_else(|| save_path.join(&meta.name))
            } else {
                save_path.join(&meta.name)
            };
        self.events.publish(MonarrEvent::TransferCompleted {
            info_hash: meta.info_hash_v1_hex.clone(),
            name: meta.name.clone(),
            backend: TransferBackendKind::MonarrSwarm,
            save_path: completed_save_path,
            at: Utc::now(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk_recovery::MAX_TRANSIENT_DISK_FAULTS;
    use crate::storage_io::DiskFaultKind;

    fn dummy_runtime_entry_with_hashes(
        dir: &std::path::Path,
        piece_hashes: &[[u8; 20]],
    ) -> TorrentRuntimeEntry {
        dummy_runtime_entry_with_piece_len(dir, piece_hashes, 16_384)
    }

    fn dummy_torrent_bytes(piece_hashes: &[[u8; 20]], piece_len: i64, announce: &[u8]) -> Vec<u8> {
        let piece_count = piece_hashes.len();
        let pieces: Vec<u8> = piece_hashes
            .iter()
            .flat_map(|h| h.iter().copied())
            .collect();
        let mut info = std::collections::BTreeMap::new();
        info.insert(
            b"length".to_vec(),
            crate::bencode::BencodeValue::Int((piece_count as i64) * piece_len),
        );
        info.insert(
            b"name".to_vec(),
            crate::bencode::BencodeValue::Bytes(b"sample.bin".to_vec()),
        );
        info.insert(
            b"piece length".to_vec(),
            crate::bencode::BencodeValue::Int(piece_len),
        );
        info.insert(
            b"pieces".to_vec(),
            crate::bencode::BencodeValue::Bytes(pieces),
        );
        let mut root = std::collections::BTreeMap::new();
        root.insert(
            b"announce".to_vec(),
            crate::bencode::BencodeValue::Bytes(announce.to_vec()),
        );
        root.insert(b"info".to_vec(), crate::bencode::BencodeValue::Dict(info));
        crate::bencode::BencodeValue::Dict(root).encode()
    }

    fn dummy_runtime_entry_with_piece_len(
        dir: &std::path::Path,
        piece_hashes: &[[u8; 20]],
        piece_len: i64,
    ) -> TorrentRuntimeEntry {
        let piece_count = piece_hashes.len();
        let url = b"http://127.0.0.1:9999/announce";
        let meta_bytes = dummy_torrent_bytes(piece_hashes, piece_len, url);
        let metainfo = TorrentMetainfo::from_bytes(&meta_bytes).unwrap();
        let policy = SwarmPolicy::derive_with_strict(&metainfo, &BtNativeConfig::default(), false);
        TorrentRuntimeEntry::new(
            metainfo,
            policy,
            dir.to_path_buf(),
            None,
            Vec::new(),
            TransferState::Downloading,
            Bitfield::new(piece_count),
            0,
            0,
            0,
            None,
            Utc::now(),
            None,
            0,
            0,
            false,
        )
    }

    fn dummy_runtime_entry(dir: &std::path::Path) -> TorrentRuntimeEntry {
        dummy_runtime_entry_with_hashes(dir, &[[0xABu8; 20]])
    }

    #[test]
    fn cold_reload_pins_info_dictionary_but_allows_tracker_edits() {
        let dir = tempfile::tempdir().unwrap();
        let entry = dummy_runtime_entry(dir.path());
        let hash = entry.metainfo_arc().info_hash_v1_hex.clone();
        let save = |piece| {
            let raw = dummy_torrent_bytes(&[[piece; 20]], 16_384, b"http://127.0.0.1:8888/new");
            crate::resume::save_torrent_bytes(dir.path(), &hash, &raw).unwrap();
        };
        save(0xab);
        *entry.state.lock().unwrap() = TransferState::Seeding;
        *entry.picker.lock().unwrap() = PiecePicker::new(Bitfield::full(1), &entry.piece_map_arc());
        assert!(entry.compact_for_cold_seeding(dir.path()));

        // Identical filename, piece count and length. Only the piece hash differs.
        save(0xcd);
        assert!(entry.ensure_pieces_v1_loaded(dir.path()).is_err());
        assert!(entry.pieces_v1_arc().is_none());
        assert!(entry.piece_map_arc().pieces_v1.is_empty());

        save(0xab);
        let restored = entry.ensure_pieces_v1_loaded(dir.path()).unwrap();
        assert_eq!(&*restored.pieces_v1, &[[0xab; 20]]);
        assert_eq!(entry.current_state(), TransferState::Seeding);
    }

    #[test]
    fn merge_peer_candidates_front_prioritizes_ipv4_ahead_of_ipv6() {
        let dir = tempfile::tempdir().unwrap();
        let entry = Arc::new(dummy_runtime_entry(dir.path()));
        let v4_1: SocketAddr = "1.1.1.1:6881".parse().unwrap();
        let v4_2: SocketAddr = "2.2.2.2:6882".parse().unwrap();
        let v6_1: SocketAddr = "[2001:db8::1]:6881".parse().unwrap();
        let v6_2: SocketAddr = "[2001:db8::2]:6882".parse().unwrap();
        entry.merge_peer_candidates_with_priority(&[v4_1, v4_2, v6_1, v6_2], 6881, true);
        let queued: Vec<SocketAddr> = entry
            .peer_candidates
            .lock()
            .unwrap()
            .iter()
            .copied()
            .collect();
        assert_eq!(queued, vec![v4_1, v4_2, v6_1, v6_2]);
    }

    #[cfg(feature = "bt-public-discovery")]
    #[test]
    fn merge_dht_candidates_interleaves_behind_priority_front() {
        let dir = tempfile::tempdir().unwrap();
        let entry = Arc::new(dummy_runtime_entry(dir.path()));
        let trk: SocketAddr = "10.0.0.1:6881".parse().unwrap();
        let pex: SocketAddr = "10.0.0.2:6881".parse().unwrap();
        let mut stale_dht = Vec::new();
        for i in 1..=20u8 {
            stale_dht.push(format!("192.0.2.{i}:6881").parse::<SocketAddr>().unwrap());
        }
        entry.merge_peer_candidates(&stale_dht, 6881);
        entry.merge_peer_candidates_with_priority(&[trk, pex], 6881, true);

        let fresh_dht: Vec<SocketAddr> = (1..=8u8)
            .map(|i| format!("198.51.100.{i}:6881").parse().unwrap())
            .collect();
        entry.merge_dht_candidates(&fresh_dht, 6881, 4);

        let queued: Vec<SocketAddr> = entry
            .peer_candidates
            .lock()
            .unwrap()
            .iter()
            .copied()
            .collect();
        // Priority tracker/PEX entries remain at the very front ahead of interleaved DHT peers.
        assert_eq!(queued[0], trk);
        assert_eq!(queued[1], pex);
        // 4 fresh DHT peers are interleaved right after the priority front (indices 8..12).
        let front_slice = &queued[2..16];
        let interleaved_count = fresh_dht.iter().filter(|a| front_slice.contains(a)).count();
        assert_eq!(interleaved_count, 4);
    }

    #[tokio::test]
    async fn global_peer_guard_enforces_cap_reserves_download_headroom_and_releases_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let dials = Arc::new(BtTuningDials::default());
        dials.max_global_peers.store(50, Ordering::Relaxed);
        let coord = SwarmCoordinator::new(
            BtNativeConfig {
                resume_dir: dir.path().to_path_buf(),
                ..Default::default()
            },
            [0u8; 20],
            Client::new(),
            DiskIoEngine::new(64 * 1024),
            EventBus::default(),
            Arc::new(tokio::sync::RwLock::new(HashMap::new())),
            Arc::new(BtTelemetryCounters::default()),
            Arc::clone(&dials),
            Arc::new(BandwidthLimiter::new(0)),
            Arc::new(BandwidthLimiter::new(0)),
            Arc::new(AtomicBool::new(false)),
        );

        // Seeding torrents stop at 80% of max_global_peers (50 - 10 = 40), reserving 10 slots for downloaders.
        let mut seed_guards = Vec::new();
        for _ in 0..45 {
            if let Some(g) = coord.try_acquire_global_peer_slot(false) {
                seed_guards.push(g);
            }
        }
        assert_eq!(seed_guards.len(), 40);
        assert_eq!(coord.global_active_peers.load(Ordering::Relaxed), 40);

        // Downloading torrents can still claim the remaining 10 reserved slots up to 50.
        let mut dl_guards = Vec::new();
        for _ in 0..15 {
            if let Some(g) = coord.try_acquire_global_peer_slot(true) {
                dl_guards.push(g);
            }
        }
        assert_eq!(dl_guards.len(), 10);
        assert_eq!(coord.global_active_peers.load(Ordering::Relaxed), 50);

        // Dropping guards restores counter cleanly to zero.
        drop(seed_guards);
        drop(dl_guards);
        assert_eq!(coord.global_active_peers.load(Ordering::Relaxed), 0);
        let _ = dir;
    }

    #[tokio::test]
    async fn piece_buf_pool_cleared_on_stop_swarm() {
        let dir = tempfile::tempdir().unwrap();
        let entry = Arc::new(dummy_runtime_entry(dir.path()));
        let buf = entry.piece_buf_pool.acquire(16_384);
        entry.piece_buf_pool.release(buf);
        assert_eq!(entry.piece_buf_pool.len(), 1);

        let coord = SwarmCoordinator::new(
            BtNativeConfig {
                resume_dir: dir.path().to_path_buf(),
                ..Default::default()
            },
            [0u8; 20],
            Client::new(),
            DiskIoEngine::new(64 * 1024),
            EventBus::default(),
            Arc::new(tokio::sync::RwLock::new(HashMap::new())),
            Arc::new(BtTelemetryCounters::default()),
            Arc::new(BtTuningDials::default()),
            Arc::new(BandwidthLimiter::new(0)),
            Arc::new(BandwidthLimiter::new(0)),
            Arc::new(AtomicBool::new(false)),
        );
        coord.stop_swarm(&entry, false).await;
        assert!(entry.piece_buf_pool.is_empty());
    }

    #[test]
    fn inbound_per_ip_guard_enforces_limit_and_cleans_up_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let coord = SwarmCoordinator::new(
            BtNativeConfig {
                resume_dir: dir.path().to_path_buf(),
                ..Default::default()
            },
            [0u8; 20],
            Client::new(),
            DiskIoEngine::new(64 * 1024),
            EventBus::default(),
            Arc::new(tokio::sync::RwLock::new(HashMap::new())),
            Arc::new(BtTelemetryCounters::default()),
            Arc::new(BtTuningDials::default()),
            Arc::new(BandwidthLimiter::new(0)),
            Arc::new(BandwidthLimiter::new(0)),
            Arc::new(AtomicBool::new(false)),
        );
        let ip: IpAddr = "203.0.113.42".parse().unwrap();
        let mut guards = Vec::new();
        for _ in 0..MAX_INBOUND_CONNS_PER_IP {
            guards.push(
                coord
                    .try_acquire_inbound_ip_slot(ip)
                    .expect("slot within per-IP limit"),
            );
        }
        assert!(coord.try_acquire_inbound_ip_slot(ip).is_none());
        drop(guards);
        assert!(
            coord.inbound_per_ip_counts.lock().unwrap().is_empty(),
            "dropping guards must remove zeroed IP entries without leaking map memory"
        );
        assert!(coord.try_acquire_inbound_ip_slot(ip).is_some());
    }

    #[cfg(not(feature = "bt-public-discovery"))]
    #[tokio::test]
    async fn send_parked_stop_retires_immediately_on_retry_never_and_410() {
        use crate::bencode::BencodeValue;
        use crate::tracker::ParkedStopOutcome;
        use axum::{http::StatusCode, routing::get, Router};
        use tokio::net::TcpListener;

        let never_hits = Arc::new(AtomicUsize::new(0));
        let gone_hits = Arc::new(AtomicUsize::new(0));
        let ok_hits = Arc::new(AtomicUsize::new(0));
        let (never_c, gone_c, ok_c) = (
            Arc::clone(&never_hits),
            Arc::clone(&gone_hits),
            Arc::clone(&ok_hits),
        );

        let app = Router::new()
            .route(
                "/never",
                get(move || {
                    let h = Arc::clone(&never_c);
                    async move {
                        h.fetch_add(1, Ordering::SeqCst);
                        let mut d = BTreeMap::new();
                        d.insert(
                            b"failure reason".to_vec(),
                            BencodeValue::Bytes(b"Unregistered torrent".to_vec()),
                        );
                        d.insert(b"retry in".to_vec(), BencodeValue::Bytes(b"never".to_vec()));
                        (StatusCode::OK, BencodeValue::Dict(d).encode())
                    }
                }),
            )
            .route(
                "/gone",
                get(move || {
                    let h = Arc::clone(&gone_c);
                    async move {
                        h.fetch_add(1, Ordering::SeqCst);
                        (StatusCode::GONE, b"gone".to_vec())
                    }
                }),
            )
            .route(
                "/ok",
                get(move || {
                    let h = Arc::clone(&ok_c);
                    async move {
                        h.fetch_add(1, Ordering::SeqCst);
                        (StatusCode::OK, b"d8:intervali120e5:peers0:e".to_vec())
                    }
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let dir = tempfile::tempdir().unwrap();
        let entry = Arc::new(dummy_runtime_entry(dir.path()));
        let meta = entry.metainfo_arc();
        let coord = SwarmCoordinator::new(
            BtNativeConfig {
                resume_dir: dir.path().to_path_buf(),
                ssrf_mitigation: false,
                announce_dual_stack_ip: false,
                ..Default::default()
            },
            [0u8; 20],
            Client::builder().no_proxy().build().unwrap(),
            DiskIoEngine::new(64 * 1024),
            EventBus::default(),
            Arc::new(tokio::sync::RwLock::new(HashMap::new())),
            Arc::new(BtTelemetryCounters::default()),
            Arc::new(BtTuningDials::default()),
            Arc::new(BandwidthLimiter::new(0)),
            Arc::new(BandwidthLimiter::new(0)),
            Arc::new(AtomicBool::new(false)),
        );

        let never_url = format!("http://{addr}/never");
        let gone_url = format!("http://{addr}/gone");
        let ok_url = format!("http://{addr}/ok");
        let make_owed = |url: &str| ParkedStop {
            announce_url: url.to_string(),
            uploaded: 512,
            downloaded: 0,
            corrupt: 0,
            left: 0,
            key: "11223344".to_string(),
            tracker_id: None,
            attempts: 0,
        };

        let mut owed_never = make_owed(&never_url);
        let out_never = coord
            .send_parked_stop(&meta, 6881, &mut owed_never, Duration::from_secs(2))
            .await;
        assert_eq!(out_never, ParkedStopOutcome::PermanentReject);
        assert_eq!(owed_never.attempts, 1);

        let mut owed_gone = make_owed(&gone_url);
        let out_gone = coord
            .send_parked_stop(&meta, 6881, &mut owed_gone, Duration::from_secs(2))
            .await;
        assert_eq!(out_gone, ParkedStopOutcome::PermanentReject);
        assert_eq!(owed_gone.attempts, 1);
        assert_eq!(
            coord
                .telemetry
                .parked_stops_abandoned
                .load(Ordering::Relaxed),
            2
        );

        // deliver_parked_stops retires permanent rejections on the first pass and drops any
        // parked stop matching active_identity without hitting that tracker.
        {
            let mut tr = entry.tracker.lock().unwrap();
            tr.push_parked_stop(make_owed(&never_url));
            tr.push_parked_stop(make_owed(&gone_url));
            tr.push_parked_stop(make_owed(&ok_url));
        }
        let active_id = tracker_identity(&ok_url);
        coord
            .deliver_parked_stops(&entry, &meta, 6881, Some(active_id.as_str()))
            .await;
        assert!(entry.tracker.lock().unwrap().parked_stops.is_empty());
        assert_eq!(never_hits.load(Ordering::SeqCst), 2);
        assert_eq!(gone_hits.load(Ordering::SeqCst), 2);
        assert_eq!(ok_hits.load(Ordering::SeqCst), 0);
        assert_eq!(
            coord
                .telemetry
                .parked_stops_abandoned
                .load(Ordering::Relaxed),
            4
        );
    }

    #[tokio::test]
    async fn tracker_host_health_ignores_stale_sibling_before_dormant_since() {
        use crate::tracker::AnnounceResponse;

        let dir = tempfile::tempdir().unwrap();
        let target = Arc::new(dummy_runtime_entry(dir.path()));
        let sibling = Arc::new(dummy_runtime_entry(dir.path()));
        let url = "http://127.0.0.1:9999/announce";
        let ok_resp = AnnounceResponse {
            interval: 1800,
            min_interval: Some(60),
            complete: Some(1),
            incomplete: Some(0),
            peers: Vec::new(),
            warning_message: None,
            tracker_id: None,
        };

        let t_ok = Instant::now();
        {
            let mut tr = sibling.tracker.lock().unwrap();
            let p = tr
                .plan_announce(AnnounceEvent::Started, 0, true, t_ok, true)
                .unwrap();
            tr.commit_announce_success(url, &p, &ok_resp, 5, t_ok);
        }

        let entries = Arc::new(tokio::sync::RwLock::new(HashMap::new()));
        {
            let mut g = entries.write().await;
            g.insert("aa".repeat(20), Arc::clone(&target));
            g.insert("bb".repeat(20), Arc::clone(&sibling));
        }
        let coord = SwarmCoordinator::new(
            BtNativeConfig {
                resume_dir: dir.path().to_path_buf(),
                ..Default::default()
            },
            [0u8; 20],
            Client::new(),
            DiskIoEngine::new(64 * 1024),
            EventBus::default(),
            entries,
            Arc::new(BtTelemetryCounters::default()),
            Arc::new(BtTuningDials::default()),
            Arc::new(BandwidthLimiter::new(0)),
            Arc::new(BandwidthLimiter::new(0)),
            Arc::new(AtomicBool::new(false)),
        );

        // Without dormant_since, the sibling counts as healthy.
        assert_eq!(coord.tracker_host_health(&target, url, None).healthy, 1);

        // With dormant_since newer than sibling.last_ok_instant, stale sibling is ignored.
        let dormant_since = t_ok + Duration::from_secs(10);
        assert_eq!(
            coord
                .tracker_host_health(&target, url, Some(dormant_since))
                .healthy,
            0
        );

        // Once sibling succeeds at/after dormant_since, it counts as healthy again.
        let t_fresh = t_ok + Duration::from_secs(20);
        {
            let mut tr = sibling.tracker.lock().unwrap();
            let p = tr
                .plan_announce(AnnounceEvent::None, 0, true, t_fresh, true)
                .unwrap();
            tr.commit_announce_success(url, &p, &ok_resp, 5, t_fresh);
        }
        assert_eq!(
            coord
                .tracker_host_health(&target, url, Some(dormant_since))
                .healthy,
            1
        );
    }

    #[tokio::test]
    async fn stop_swarm_drains_picker_availability_to_zero() {
        let dir = tempfile::tempdir().unwrap();
        let entry = Arc::new(dummy_runtime_entry(dir.path()));
        let piece_count = entry.total_piece_count();
        let peer_bf = Bitfield::full(piece_count);
        {
            let mut pk = entry.picker.lock().unwrap();
            pk.on_peer_bitfield(&peer_bf);
            assert!(pk.piece_availability().iter().all(|&a| a == 1));
        }
        let (tx, _rx) = mpsc::channel(4);
        entry.peers.lock().unwrap().insert(
            1,
            PeerHandle {
                key: 1,
                addr: "127.0.0.1:6881".parse().unwrap(),
                client: "Test".into(),
                connection_label: "tcp".into(),
                peer_bf,
                am_choking: true,
                am_interested: false,
                peer_choking: true,
                peer_interested: false,
                peer_supports_fast: false,
                unchoked_since: None,
                downloaded_from_peer: Arc::new(AtomicU64::new(0)),
                uploaded_to_peer: 0,
                dl_meter: Arc::new(RateMeter::new()),
                ul_meter: Arc::new(RateMeter::new()),
                peer_reqq: Arc::new(AtomicU32::new(16)),
                peer_ut_pex_id: Arc::new(AtomicU8::new(0)),
                peer_ut_metadata_id: Arc::new(AtomicU8::new(0)),
                last_block_rx_ms: Arc::new(AtomicU64::new(0)),
                connected_at_ms: 0,
                is_inbound: false,
                connect_rtt_ms: None,
                have_rx_count: Arc::new(AtomicU64::new(0)),
                pending_uploads: Arc::new(Mutex::new(HashMap::new())),
                ctrl_tx: tx,
                cancel: CancellationToken::new(),
            },
        );
        let coord = SwarmCoordinator::new(
            BtNativeConfig {
                resume_dir: dir.path().to_path_buf(),
                ..Default::default()
            },
            [0u8; 20],
            Client::new(),
            DiskIoEngine::new(64 * 1024),
            EventBus::default(),
            Arc::new(tokio::sync::RwLock::new(HashMap::new())),
            Arc::new(BtTelemetryCounters::default()),
            Arc::new(BtTuningDials::default()),
            Arc::new(BandwidthLimiter::new(0)),
            Arc::new(BandwidthLimiter::new(0)),
            Arc::new(AtomicBool::new(false)),
        );
        coord.stop_swarm(&entry, false).await;
        assert!(entry.peers.lock().unwrap().is_empty());
        let pk = entry.picker.lock().unwrap();
        assert!(
            pk.piece_availability().iter().all(|&a| a == 0),
            "stop_swarm must decrement picker availability cleanly: {:?}",
            pk.piece_availability()
        );
    }

    #[tokio::test]
    async fn stale_verified_piece_write_cannot_resurrect_paused_torrent() {
        let dir = tempfile::tempdir().unwrap();
        let entry = Arc::new(dummy_runtime_entry(dir.path()));
        let stale_epoch = entry.lifecycle_epoch.load(Ordering::Acquire);
        *entry.state.lock().unwrap() = TransferState::Paused;
        entry.advance_lifecycle_epoch();

        let coord = SwarmCoordinator::new(
            BtNativeConfig {
                resume_dir: dir.path().to_path_buf(),
                ..Default::default()
            },
            [0u8; 20],
            Client::new(),
            DiskIoEngine::new(64 * 1024),
            EventBus::default(),
            Arc::new(tokio::sync::RwLock::new(HashMap::new())),
            Arc::new(BtTelemetryCounters::default()),
            Arc::new(BtTuningDials::default()),
            Arc::new(BandwidthLimiter::new(0)),
            Arc::new(BandwidthLimiter::new(0)),
            Arc::new(AtomicBool::new(false)),
        );

        coord
            .finish_piece_write(&entry, 0, 16_384, vec![1], stale_epoch, Ok(()))
            .await;

        assert_eq!(entry.current_state(), TransferState::Paused);
        assert_eq!(entry.downloaded_bytes.load(Ordering::Relaxed), 0);
        assert!(!entry.picker.lock().unwrap().have().has(0));
    }

    #[tokio::test]
    async fn fair_half_open_throttling_reserves_slots_for_cold_start_swarms() {
        let dir = tempfile::tempdir().unwrap();
        let warm = Arc::new(dummy_runtime_entry(dir.path()));
        let cold = Arc::new(dummy_runtime_entry(dir.path()));
        // Give warm torrent 12 connected peers; leave cold torrent at 0 peers.
        {
            let mut peers = warm.peers.lock().unwrap();
            for i in 1..=12u16 {
                let (tx, _rx) = tokio::sync::mpsc::channel(1);
                let cancel = CancellationToken::new();
                let addr: SocketAddr = format!("198.51.100.{i}:6881").parse().unwrap();
                peers.insert(
                    i as u64,
                    PeerHandle {
                        key: i as u64,
                        addr,
                        client: "test".into(),
                        connection_label: "tcp".into(),
                        peer_bf: Bitfield::new(1),
                        am_choking: true,
                        am_interested: false,
                        peer_choking: false,
                        peer_interested: false,
                        peer_supports_fast: false,
                        unchoked_since: None,
                        downloaded_from_peer: Arc::new(AtomicU64::new(0)),
                        uploaded_to_peer: 0,
                        dl_meter: Arc::new(RateMeter::new()),
                        ul_meter: Arc::new(RateMeter::new()),
                        peer_reqq: Arc::new(AtomicU32::new(64)),
                        peer_ut_pex_id: Arc::new(AtomicU8::new(0)),
                        peer_ut_metadata_id: Arc::new(AtomicU8::new(0)),
                        last_block_rx_ms: Arc::new(AtomicU64::new(0)),
                        connected_at_ms: 0,
                        is_inbound: false,
                        connect_rtt_ms: None,
                        have_rx_count: Arc::new(AtomicU64::new(0)),
                        pending_uploads: Arc::new(Mutex::new(HashMap::new())),
                        ctrl_tx: tx,
                        cancel,
                    },
                );
            }
        }
        {
            let mut q = warm.peer_candidates.lock().unwrap();
            q.push_back("203.0.113.10:6881".parse().unwrap());
        }
        {
            let mut q = cold.peer_candidates.lock().unwrap();
            q.push_back("203.0.113.11:6881".parse().unwrap());
        }

        let cfg = BtNativeConfig {
            resume_dir: dir.path().to_path_buf(),
            max_half_open_connections: 30,
            ..Default::default()
        };
        let entries = Arc::new(tokio::sync::RwLock::new(HashMap::new()));
        {
            let mut g = entries.write().await;
            g.insert("aa".repeat(20), Arc::clone(&warm));
            g.insert("bb".repeat(20), Arc::clone(&cold));
        }
        let tel = Arc::new(BtTelemetryCounters::default());
        let coord = SwarmCoordinator::new(
            cfg,
            [0u8; 20],
            Client::new(),
            DiskIoEngine::new(64 * 1024),
            EventBus::default(),
            entries,
            Arc::clone(&tel),
            Arc::new(BtTuningDials::default()),
            Arc::new(BandwidthLimiter::new(0)),
            Arc::new(BandwidthLimiter::new(0)),
            Arc::new(AtomicBool::new(false)),
        );

        // Hold 20 of 30 permits so only 10 remain (== (30/3).max(4) reservation threshold).
        let sem = coord.half_open_sem.as_ref().unwrap().clone();
        let _held = sem.acquire_many(20).await.unwrap();
        let cancel = CancellationToken::new();

        // Warm swarm (>=10 peers) must hold back without incrementing half_open_saturated_count.
        coord.dial_candidates(&warm, &cancel).await;
        assert_eq!(warm.peer_candidates.lock().unwrap().len(), 1);
        assert_eq!(tel.half_open_saturated_count.load(Ordering::Relaxed), 0);

        // Cold-start swarm (<10 peers) is still allowed to consume from the reserved pool.
        coord.dial_candidates(&cold, &cancel).await;
        assert_eq!(cold.peer_candidates.lock().unwrap().len(), 0);
        cancel.cancel();
    }

    #[tokio::test]
    async fn check_low_disk_space_and_pause_transitions_downloading_to_paused() {
        let dir = tempfile::tempdir().unwrap();
        let entry = Arc::new(dummy_runtime_entry(dir.path()));
        *entry.state.lock().unwrap() = TransferState::Downloading;
        let epoch_before = entry.lifecycle_epoch.load(Ordering::Acquire);
        let key = entry.metainfo_arc().info_hash_v1_hex.clone();

        let entries = Arc::new(tokio::sync::RwLock::new(HashMap::new()));
        entries.write().await.insert(key, Arc::clone(&entry));
        let tel = Arc::new(BtTelemetryCounters::default());
        let coord = SwarmCoordinator::new(
            BtNativeConfig {
                resume_dir: dir.path().to_path_buf(),
                min_free_disk_gib: 1_000_000.0,
                ..Default::default()
            },
            [0u8; 20],
            Client::new(),
            DiskIoEngine::new(64 * 1024),
            EventBus::default(),
            entries,
            Arc::clone(&tel),
            Arc::new(BtTuningDials::default()),
            Arc::new(BandwidthLimiter::new(0)),
            Arc::new(BandwidthLimiter::new(0)),
            Arc::new(AtomicBool::new(false)),
        );

        assert!(coord.check_low_disk_space_and_pause(&entry).await);
        assert_eq!(entry.current_state(), TransferState::Paused);
        assert!(entry.lifecycle_epoch.load(Ordering::Acquire) > epoch_before);
        let status = entry
            .tracker_status
            .lock()
            .unwrap()
            .clone()
            .unwrap_or_default();
        assert!(
            status.contains("low free disk space"),
            "unexpected status: {status}"
        );
        assert!(tel
            .recent_security_events_snapshot()
            .iter()
            .any(|ev| ev.event == "low_disk_space_auto_pause"));
        coord.drain_detached_stops(Duration::from_secs(2)).await;
    }

    #[tokio::test]
    async fn on_download_completed_drops_seed_peers_and_clears_candidates() {
        let dir = tempfile::tempdir().unwrap();
        let entry = Arc::new(dummy_runtime_entry(dir.path()));
        assert!(entry.picker.lock().unwrap().commit_verified_piece(0));
        let epoch = entry.lifecycle_epoch.load(Ordering::Acquire);
        let seed_cancel = CancellationToken::new();
        let leech_cancel = CancellationToken::new();
        {
            let mut peers = entry.peers.lock().unwrap();
            let (tx1, _rx1) = tokio::sync::mpsc::channel(1);
            peers.insert(
                1,
                PeerHandle {
                    key: 1,
                    addr: "198.51.100.10:6881".parse().unwrap(),
                    client: "seed".into(),
                    connection_label: "tcp".into(),
                    peer_bf: Bitfield::full(1),
                    am_choking: true,
                    am_interested: false,
                    peer_choking: false,
                    peer_interested: false,
                    peer_supports_fast: false,
                    unchoked_since: None,
                    downloaded_from_peer: Arc::new(AtomicU64::new(0)),
                    uploaded_to_peer: 0,
                    dl_meter: Arc::new(RateMeter::new()),
                    ul_meter: Arc::new(RateMeter::new()),
                    peer_reqq: Arc::new(AtomicU32::new(64)),
                    peer_ut_pex_id: Arc::new(AtomicU8::new(0)),
                    peer_ut_metadata_id: Arc::new(AtomicU8::new(0)),
                    last_block_rx_ms: Arc::new(AtomicU64::new(0)),
                    connected_at_ms: 0,
                    is_inbound: false,
                    connect_rtt_ms: None,
                    have_rx_count: Arc::new(AtomicU64::new(0)),
                    pending_uploads: Arc::new(Mutex::new(HashMap::new())),
                    ctrl_tx: tx1,
                    cancel: seed_cancel.clone(),
                },
            );
            let (tx2, _rx2) = tokio::sync::mpsc::channel(1);
            peers.insert(
                2,
                PeerHandle {
                    key: 2,
                    addr: "198.51.100.11:6881".parse().unwrap(),
                    client: "leech".into(),
                    connection_label: "tcp".into(),
                    peer_bf: Bitfield::new(1),
                    am_choking: false,
                    am_interested: false,
                    peer_choking: true,
                    peer_interested: true,
                    peer_supports_fast: false,
                    unchoked_since: None,
                    downloaded_from_peer: Arc::new(AtomicU64::new(0)),
                    uploaded_to_peer: 0,
                    dl_meter: Arc::new(RateMeter::new()),
                    ul_meter: Arc::new(RateMeter::new()),
                    peer_reqq: Arc::new(AtomicU32::new(64)),
                    peer_ut_pex_id: Arc::new(AtomicU8::new(0)),
                    peer_ut_metadata_id: Arc::new(AtomicU8::new(0)),
                    last_block_rx_ms: Arc::new(AtomicU64::new(0)),
                    connected_at_ms: 0,
                    is_inbound: true,
                    connect_rtt_ms: None,
                    have_rx_count: Arc::new(AtomicU64::new(0)),
                    pending_uploads: Arc::new(Mutex::new(HashMap::new())),
                    ctrl_tx: tx2,
                    cancel: leech_cancel.clone(),
                },
            );
        }
        entry.merge_peer_candidates(&["203.0.113.50:6881".parse().unwrap()], 6881);
        assert_eq!(entry.candidate_peers_count(), 1);

        let cfg = BtNativeConfig {
            resume_dir: dir.path().to_path_buf(),
            ..Default::default()
        };
        let entries = Arc::new(tokio::sync::RwLock::new(HashMap::new()));
        let coord = SwarmCoordinator::new(
            cfg,
            [0u8; 20],
            Client::new(),
            DiskIoEngine::new(64 * 1024),
            EventBus::default(),
            entries,
            Arc::new(BtTelemetryCounters::default()),
            Arc::new(BtTuningDials::default()),
            Arc::new(BandwidthLimiter::new(0)),
            Arc::new(BandwidthLimiter::new(0)),
            Arc::new(AtomicBool::new(false)),
        );

        coord.on_download_completed(&entry, epoch).await;
        assert_eq!(entry.current_state(), TransferState::Seeding);
        assert!(
            seed_cancel.is_cancelled(),
            "seed-to-seed peer must be disconnected"
        );
        assert!(
            !leech_cancel.is_cancelled(),
            "interested leecher must remain connected"
        );
        assert_eq!(entry.candidate_peers_count(), 0);
        assert!(entry.peer_candidates.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn finish_piece_write_distinguishes_hash_mismatch_from_disk_io_error() {
        let dir = tempfile::tempdir().unwrap();
        let entry = Arc::new(dummy_runtime_entry(dir.path()));
        let epoch = entry.lifecycle_epoch.load(Ordering::Acquire);
        let cfg = BtNativeConfig {
            resume_dir: dir.path().to_path_buf(),
            ..Default::default()
        };
        let coord = SwarmCoordinator::new(
            cfg,
            [0u8; 20],
            Client::new(),
            DiskIoEngine::new(64 * 1024),
            EventBus::default(),
            Arc::new(tokio::sync::RwLock::new(HashMap::new())),
            Arc::new(BtTelemetryCounters::default()),
            Arc::new(BtTuningDials::default()),
            Arc::new(BandwidthLimiter::new(0)),
            Arc::new(BandwidthLimiter::new(0)),
            Arc::new(AtomicBool::new(false)),
        );

        // Local disk I/O error (e.g. ENOSPC) must NOT inflate &corrupt= or strike peers.
        coord
            .finish_piece_write(
                &entry,
                0,
                16_384,
                vec![],
                epoch,
                Err(monarr_core::MonarrError::Storage("ENOSPC".into())),
            )
            .await;
        assert_eq!(
            coord
                .telemetry
                .total_disk_write_errors
                .load(Ordering::Relaxed),
            1
        );
        assert_eq!(
            coord.telemetry.total_corrupt_pieces.load(Ordering::Relaxed),
            0
        );
        assert_eq!(entry.tracker.lock().unwrap().session_corrupt, 0);

        // Hash mismatch MUST increment total_corrupt_pieces, total_corrupt_bytes, and session_corrupt.
        coord
            .finish_piece_write(
                &entry,
                0,
                16_384,
                vec![],
                epoch,
                Err(monarr_core::MonarrError::Transfer {
                    backend: "native_bt".into(),
                    message: "SHA-1 mismatch on piece 0".into(),
                }),
            )
            .await;
        assert_eq!(
            coord.telemetry.total_corrupt_pieces.load(Ordering::Relaxed),
            1
        );
        assert_eq!(
            coord.telemetry.total_corrupt_bytes.load(Ordering::Relaxed),
            16_384
        );
        assert_eq!(entry.tracker.lock().unwrap().session_corrupt, 16_384);
    }
    fn fault_test_coordinator(dir: &std::path::Path) -> SwarmCoordinator {
        SwarmCoordinator::new(
            BtNativeConfig {
                resume_dir: dir.join("resume"),
                min_free_disk_gib: 0.0,
                ..Default::default()
            },
            [0u8; 20],
            Client::new(),
            DiskIoEngine::new(64 * 1024),
            EventBus::default(),
            Arc::new(tokio::sync::RwLock::new(HashMap::new())),
            Arc::new(BtTelemetryCounters::default()),
            Arc::new(BtTuningDials::default()),
            Arc::new(BandwidthLimiter::new(0)),
            Arc::new(BandwidthLimiter::new(0)),
            Arc::new(AtomicBool::new(false)),
        )
    }

    #[tokio::test]
    async fn malformed_torrent_stops_without_corrupt_bytes_or_peer_strikes() {
        let dir = tempfile::tempdir().unwrap();
        let entry = Arc::new(dummy_runtime_entry(dir.path()));
        let epoch = entry.lifecycle_epoch.load(Ordering::Acquire);
        let coord = fault_test_coordinator(dir.path());
        let honest: IpAddr = "203.0.113.7".parse().unwrap();

        coord
            .finish_piece_write(
                &entry,
                0,
                16_384,
                vec![],
                epoch,
                Err(monarr_core::MonarrError::Transfer {
                    backend: "native_bt".into(),
                    message: "malformed torrent: BEP-47 padding in piece 0 is not zero-filled"
                        .into(),
                }),
            )
            .await;

        assert_eq!(entry.current_state(), TransferState::Error);
        let tel = &coord.telemetry;
        assert_eq!(tel.malformed_torrent_stops.load(Ordering::Relaxed), 1);
        assert_eq!(tel.total_corrupt_pieces.load(Ordering::Relaxed), 0);
        assert_eq!(tel.total_corrupt_bytes.load(Ordering::Relaxed), 0);
        assert_eq!(tel.total_disk_write_errors.load(Ordering::Relaxed), 0);
        assert_eq!(entry.tracker.lock().unwrap().session_corrupt, 0);
        assert!(!coord.is_ip_banned(honest));
        let status = entry.tracker_status.lock().unwrap().clone().unwrap();
        assert!(status.contains("malformed torrent"), "status: {status}");
        // No recovery probe: a malformed torrent never heals.
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert_eq!(entry.current_state(), TransferState::Error);
        coord.drain_detached_stops(Duration::from_secs(2)).await;
    }

    #[tokio::test]
    async fn transient_disk_errors_are_bounded_then_stop_the_torrent() {
        let dir = tempfile::tempdir().unwrap();
        // Save path beneath a regular file: the recovery probe can never succeed.
        let blocker = dir.path().join("blocker");
        std::fs::write(&blocker, b"x").unwrap();
        let entry = Arc::new(dummy_runtime_entry(&blocker.join("dl")));
        let epoch = entry.lifecycle_epoch.load(Ordering::Acquire);
        let coord = fault_test_coordinator(dir.path());
        let eio = || {
            Err(monarr_core::MonarrError::Io(std::io::Error::other(
                "simulated EIO",
            )))
        };

        for _ in 0..(MAX_TRANSIENT_DISK_FAULTS - 1) {
            coord
                .finish_piece_write(&entry, 0, 16_384, vec![], epoch, eio())
                .await;
            assert_eq!(entry.current_state(), TransferState::Downloading);
        }
        coord
            .finish_piece_write(&entry, 0, 16_384, vec![], epoch, eio())
            .await;
        assert_eq!(entry.current_state(), TransferState::Error);
        let tel = &coord.telemetry;
        assert_eq!(tel.disk_fault_stops.load(Ordering::Relaxed), 1);
        assert_eq!(
            tel.total_disk_write_errors.load(Ordering::Relaxed),
            u64::from(MAX_TRANSIENT_DISK_FAULTS)
        );
        assert_eq!(tel.total_corrupt_pieces.load(Ordering::Relaxed), 0);
        assert_eq!(entry.tracker.lock().unwrap().session_corrupt, 0);

        // Late write results for the stopped torrent neither restart it nor stop it twice.
        coord
            .finish_piece_write(&entry, 0, 16_384, vec![], epoch, eio())
            .await;
        assert_eq!(tel.disk_fault_stops.load(Ordering::Relaxed), 1);

        // Storage stays broken: probes keep failing, torrent stays stopped.
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!(entry.current_state(), TransferState::Error);
        assert_eq!(tel.disk_fault_recoveries.load(Ordering::Relaxed), 0);
        coord.drain_detached_stops(Duration::from_secs(2)).await;
    }

    #[tokio::test]
    async fn hard_disk_fault_stops_at_once_and_resumes_when_storage_recovers() {
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("mount");
        std::fs::write(&blocker, b"x").unwrap();
        let entry = Arc::new(dummy_runtime_entry(&blocker.join("dl")));
        let epoch = entry.lifecycle_epoch.load(Ordering::Acquire);
        let coord = fault_test_coordinator(dir.path());

        coord
            .finish_piece_write(
                &entry,
                0,
                16_384,
                vec![],
                epoch,
                Err(monarr_core::MonarrError::Io(std::io::Error::new(
                    std::io::ErrorKind::StorageFull,
                    "simulated ENOSPC",
                ))),
            )
            .await;
        assert_eq!(entry.current_state(), TransferState::Error);
        let status = entry.tracker_status.lock().unwrap().clone().unwrap();
        assert!(status.contains("disk full"), "status: {status}");
        assert_eq!(coord.telemetry.disk_fault_stops.load(Ordering::Relaxed), 1);

        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(entry.current_state(), TransferState::Error);

        // "Remount": the save location becomes a writable directory again.
        std::fs::remove_file(&blocker).unwrap();
        std::fs::create_dir_all(blocker.join("dl")).unwrap();
        let mut resumed = false;
        for _ in 0..100 {
            if entry.current_state() == TransferState::Downloading {
                resumed = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(resumed, "torrent did not resume after storage recovered");
        assert_eq!(
            coord
                .telemetry
                .disk_fault_recoveries
                .load(Ordering::Relaxed),
            1
        );
        assert!(entry.disk_fault.lock().unwrap().stopped_on.is_none());
        assert!(entry.disk_fault.lock().unwrap().owner_epoch.is_none());
        assert!(coord
            .telemetry
            .recent_security_events_snapshot()
            .iter()
            .any(|ev| ev.event == "disk_fault_recovered"));

        // An operator pause during a fault is never overridden by the probe.
        std::fs::write(&blocker, b"x").unwrap_or(());
        coord.begin_shutdown();
        SwarmCoordinator::cancel_swarm_and_peers(&entry);
        coord.drain_detached_stops(Duration::from_secs(2)).await;
    }

    #[tokio::test]
    async fn manual_resume_after_disk_fault_re_stops_immediately_if_still_broken() {
        use monarr_core::{DeletePolicy, TransferAction, TransferBackend};

        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("mount");
        std::fs::write(&blocker, b"x").unwrap();
        let dl_dir = blocker.join("dl");

        let db = monarr_db::Database::open_in_memory().unwrap();
        let storage = monarr_storage::StorageEngine::new(db.clone());
        let cfg = BtNativeConfig {
            download_dir: dl_dir.clone(),
            resume_dir: dir.path().join("resume"),
            min_free_disk_gib: 0.0,
            ssrf_mitigation: false,
            ..Default::default()
        };
        let engine = crate::NativeBtEngine::new(cfg, db, storage, EventBus::default()).unwrap();
        let entry = Arc::new(dummy_runtime_entry(&dl_dir));
        let info_hash = entry.metainfo_arc().info_hash_v1_hex.clone();
        engine
            .entries
            .write()
            .await
            .insert(info_hash.clone(), Arc::clone(&entry));

        let epoch1 = entry.lifecycle_epoch.load(Ordering::Acquire);
        engine
            .coordinator
            .finish_piece_write(
                &entry,
                0,
                16_384,
                vec![],
                epoch1,
                Err(monarr_core::MonarrError::Io(std::io::Error::new(
                    std::io::ErrorKind::StorageFull,
                    "simulated ENOSPC 1",
                ))),
            )
            .await;
        assert_eq!(entry.current_state(), TransferState::Error);
        let fault_epoch_1 = entry.lifecycle_epoch.load(Ordering::Acquire);
        {
            let df = entry.disk_fault.lock().unwrap();
            assert_eq!(df.stopped_on, Some(DiskFaultKind::Full));
            assert_eq!(df.owner_epoch, Some(fault_epoch_1));
            assert_eq!(df.recurrences, 1);
        }

        // Manual Resume clears disk_fault (including recurrences) and sets Downloading.
        engine
            .control_transfer(
                &info_hash,
                TransferAction::Resume,
                DeletePolicy::TorrentOnly,
            )
            .await
            .unwrap();
        assert_eq!(entry.current_state(), TransferState::Downloading);
        {
            let df = entry.disk_fault.lock().unwrap();
            assert_eq!(df.consecutive, 0);
            assert!(df.stopped_on.is_none());
            assert!(df.owner_epoch.is_none());
            assert_eq!(df.recurrences, 0);
        }

        // If storage is still broken, the next piece write fault re-stops immediately.
        let resume_epoch = entry.lifecycle_epoch.load(Ordering::Acquire);
        assert!(resume_epoch > fault_epoch_1);
        engine
            .coordinator
            .finish_piece_write(
                &entry,
                0,
                16_384,
                vec![],
                resume_epoch,
                Err(monarr_core::MonarrError::Io(std::io::Error::new(
                    std::io::ErrorKind::StorageFull,
                    "simulated ENOSPC 2",
                ))),
            )
            .await;
        assert_eq!(entry.current_state(), TransferState::Error);
        assert_eq!(
            engine
                .coordinator
                .telemetry
                .disk_fault_stops
                .load(Ordering::Relaxed),
            2
        );
        let fault_epoch_2 = entry.lifecycle_epoch.load(Ordering::Acquire);
        assert!(fault_epoch_2 > resume_epoch);
        {
            let df = entry.disk_fault.lock().unwrap();
            assert_eq!(df.stopped_on, Some(DiskFaultKind::Full));
            assert_eq!(df.owner_epoch, Some(fault_epoch_2));
            assert_eq!(df.recurrences, 1);
        }

        // Manual Pause also clears disk_fault stop state cleanly.
        engine
            .control_transfer(&info_hash, TransferAction::Pause, DeletePolicy::TorrentOnly)
            .await
            .unwrap();
        assert_eq!(entry.current_state(), TransferState::Paused);
        {
            let df = entry.disk_fault.lock().unwrap();
            assert_eq!(df.consecutive, 0);
            assert!(df.stopped_on.is_none());
            assert!(df.owner_epoch.is_none());
        }

        // Manual Recheck also clears disk_fault stop state cleanly.
        {
            let mut df = entry.disk_fault.lock().unwrap();
            df.consecutive = 2;
            df.stopped_on = Some(DiskFaultKind::Transient);
            df.owner_epoch = Some(999);
        }
        engine
            .control_transfer(
                &info_hash,
                TransferAction::Recheck,
                DeletePolicy::TorrentOnly,
            )
            .await
            .unwrap();
        {
            let df = entry.disk_fault.lock().unwrap();
            assert_eq!(df.consecutive, 0);
            assert!(df.stopped_on.is_none());
            assert!(df.owner_epoch.is_none());
        }

        engine.coordinator.begin_shutdown();
        SwarmCoordinator::cancel_swarm_and_peers(&entry);
        engine
            .coordinator
            .drain_detached_stops(Duration::from_secs(2))
            .await;
    }

    #[tokio::test]
    async fn stale_recovery_probe_cannot_wipe_newer_fault_state() {
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("mount");
        std::fs::write(&blocker, b"x").unwrap();
        let entry = Arc::new(dummy_runtime_entry(&blocker.join("dl")));
        let coord = fault_test_coordinator(dir.path());

        let epoch0 = entry.lifecycle_epoch.load(Ordering::Acquire);
        coord
            .finish_piece_write(
                &entry,
                0,
                16_384,
                vec![],
                epoch0,
                Err(monarr_core::MonarrError::Io(std::io::Error::new(
                    std::io::ErrorKind::StorageFull,
                    "fault 1",
                ))),
            )
            .await;
        assert_eq!(entry.current_state(), TransferState::Error);
        let fault_epoch_1 = entry.lifecycle_epoch.load(Ordering::Acquire);

        // Simulate manual resume + an immediate second fault with distinct fault kind.
        let resume_epoch = entry.advance_lifecycle_epoch();
        if let Ok(mut st) = entry.state.lock() {
            *st = TransferState::Downloading;
            entry.disk_fault.lock().unwrap().clear_stop(true);
        }
        coord
            .finish_piece_write(
                &entry,
                0,
                16_384,
                vec![],
                resume_epoch,
                Err(monarr_core::MonarrError::Io(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "fault 2",
                ))),
            )
            .await;
        let fault_epoch_2 = entry.lifecycle_epoch.load(Ordering::Acquire);
        assert!(fault_epoch_2 > fault_epoch_1);

        // Explicitly spawn an extra stale probe against fault_epoch_1 while fault_epoch_2 owns it.
        coord.spawn_disk_fault_recovery(&entry, fault_epoch_1);

        // Let stale probes wake up (> DISK_FAULT_PROBE_BASE = 50ms); fault 2 state must stay intact.
        tokio::time::sleep(Duration::from_millis(160)).await;
        assert_eq!(entry.current_state(), TransferState::Error);
        assert_eq!(
            coord
                .telemetry
                .disk_fault_recoveries
                .load(Ordering::Relaxed),
            0
        );
        {
            let df = entry.disk_fault.lock().unwrap();
            assert_eq!(df.stopped_on, Some(DiskFaultKind::Denied));
            assert_eq!(df.owner_epoch, Some(fault_epoch_2));
            assert_eq!(df.recurrences, 1);
        }

        // Now heal storage; the live fault_epoch_2 probe must still recover cleanly.
        std::fs::remove_file(&blocker).unwrap();
        std::fs::create_dir_all(blocker.join("dl")).unwrap();
        let mut resumed = false;
        for _ in 0..100 {
            if entry.current_state() == TransferState::Downloading {
                resumed = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(resumed, "active fault_epoch_2 probe failed to recover");
        assert_eq!(
            coord
                .telemetry
                .disk_fault_recoveries
                .load(Ordering::Relaxed),
            1
        );
        {
            let df = entry.disk_fault.lock().unwrap();
            assert!(df.stopped_on.is_none());
            assert!(df.owner_epoch.is_none());
        }

        coord.begin_shutdown();
        SwarmCoordinator::cancel_swarm_and_peers(&entry);
        coord.drain_detached_stops(Duration::from_secs(2)).await;
    }

    #[tokio::test]
    async fn shutdown_cancels_disk_fault_recovery_probe() {
        let dir = tempfile::tempdir().unwrap();
        let save_dir = dir.path().join("dl");
        std::fs::create_dir_all(&save_dir).unwrap();
        let entry = Arc::new(dummy_runtime_entry(&save_dir));
        let epoch = entry.lifecycle_epoch.load(Ordering::Acquire);
        let coord = fault_test_coordinator(dir.path());

        coord
            .finish_piece_write(
                &entry,
                0,
                16_384,
                vec![],
                epoch,
                Err(monarr_core::MonarrError::Io(std::io::Error::new(
                    std::io::ErrorKind::StorageFull,
                    "simulated transient ENOSPC",
                ))),
            )
            .await;
        assert_eq!(entry.current_state(), TransferState::Error);
        let fault_epoch = entry.lifecycle_epoch.load(Ordering::Acquire);

        // Even though save_dir is writable, begin_shutdown cancels the probe before it fires.
        coord.begin_shutdown();
        tokio::time::sleep(Duration::from_millis(200)).await;

        assert_eq!(entry.current_state(), TransferState::Error);
        assert_eq!(
            coord
                .telemetry
                .disk_fault_recoveries
                .load(Ordering::Relaxed),
            0
        );
        {
            let df = entry.disk_fault.lock().unwrap();
            assert_eq!(df.stopped_on, Some(DiskFaultKind::Full));
            assert_eq!(df.owner_epoch, Some(fault_epoch));
        }

        coord.drain_detached_stops(Duration::from_secs(2)).await;
    }

    #[tokio::test]
    async fn disk_fault_evicts_stale_fd_and_cache_and_saves_state_on_recovery() {
        use sha1::{Digest, Sha1};

        let dir = tempfile::tempdir().unwrap();
        let save_dir = dir.path().join("dl");
        std::fs::create_dir_all(&save_dir).unwrap();
        let piece0: Vec<u8> = (0..16_384usize).map(|i| (i % 251) as u8).collect();
        let piece1: Vec<u8> = (0..16_384usize).map(|i| ((i + 7) % 241) as u8).collect();
        let h0: [u8; 20] = Sha1::digest(&piece0).into();
        let h1: [u8; 20] = Sha1::digest(&piece1).into();
        let entry = Arc::new(dummy_runtime_entry_with_hashes(&save_dir, &[h0, h1]));
        let epoch = entry.lifecycle_epoch.load(Ordering::Acquire);
        let coord = fault_test_coordinator(dir.path());
        let meta = entry.metainfo_arc();
        let map = entry.piece_map_arc();
        coord
            .disk
            .write_verified_piece(meta.info_hash_v1, Arc::clone(&map), 0, piece0.clone())
            .await
            .unwrap();
        let cached = coord
            .disk
            .read_block(meta.info_hash_v1, Arc::clone(&map), 0, 0, 16_384)
            .await
            .unwrap();
        assert_eq!(cached.as_ref(), &piece0[..]);
        assert!(coord.disk.cache_stats().entry_count > 0);

        // Unlink the underlying file while FileHandlePool holds an open writable FD to it.
        let file_path = save_dir.join("sample.bin");
        std::fs::remove_file(&file_path).unwrap();
        assert!(!file_path.exists());

        coord
            .finish_piece_write(
                &entry,
                1,
                16_384,
                vec![],
                epoch,
                Err(monarr_core::MonarrError::Io(std::io::Error::new(
                    std::io::ErrorKind::StorageFull,
                    "simulated disk fault",
                ))),
            )
            .await;
        assert_eq!(entry.current_state(), TransferState::Error);
        // Cached blocks and stale FDs were evicted on fault stop.
        assert_eq!(coord.disk.cache_stats().entry_count, 0);

        // Wait for recovery probe to resume the torrent.
        let mut resumed = false;
        for _ in 0..100 {
            if entry.current_state() == TransferState::Downloading {
                resumed = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(resumed, "torrent did not recover");
        assert_eq!(
            coord
                .telemetry
                .disk_fault_recoveries
                .load(Ordering::Relaxed),
            1
        );

        // Compact state must be saved asynchronously on recovery.
        let mut saved_downloading = false;
        for _ in 0..40 {
            if let Ok(states) = crate::resume::load_all_states(&coord.cfg.resume_dir) {
                if states.iter().any(|(_, st)| {
                    st.info_hash == meta.info_hash_v1_hex && st.state == TransferState::Downloading
                }) {
                    saved_downloading = true;
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(
            saved_downloading,
            "compact resume state not saved on recovery"
        );

        // Writing piece 1 after recovery must recreate sample.bin rather than writing to the old unlinked FD.
        coord
            .disk
            .write_verified_piece(meta.info_hash_v1, map, 1, piece1.clone())
            .await
            .unwrap();
        assert!(file_path.exists());
        let written = std::fs::read(&file_path).unwrap();
        assert_eq!(&written[16_384..], &piece1[..]);

        coord.begin_shutdown();
        SwarmCoordinator::cancel_swarm_and_peers(&entry);
        coord.drain_detached_stops(Duration::from_secs(2)).await;
    }

    #[tokio::test]
    async fn super_seed_offer_no_ab_ba_deadlock_under_concurrent_have_and_offer() {
        let dir = tempfile::tempdir().unwrap();
        let entry = Arc::new(dummy_runtime_entry(dir.path()));
        entry.super_seeding.store(true, Ordering::Relaxed);
        *entry.state.lock().unwrap() = TransferState::Seeding;
        {
            let mut pk = entry.picker.lock().unwrap();
            pk.commit_verified_piece(0);
        }
        let mut txs = Vec::new();
        {
            let mut peers = entry.peers.lock().unwrap();
            for key in 1..=4u64 {
                let (tx, _rx) = tokio::sync::mpsc::channel(64);
                txs.push((key, tx.clone()));
                peers.insert(
                    key,
                    PeerHandle {
                        key,
                        addr: format!("198.51.100.{key}:6881").parse().unwrap(),
                        client: "peer".into(),
                        connection_label: "tcp".into(),
                        peer_bf: Bitfield::new(1),
                        am_choking: false,
                        am_interested: false,
                        peer_choking: false,
                        peer_interested: true,
                        peer_supports_fast: false,
                        unchoked_since: None,
                        downloaded_from_peer: Arc::new(AtomicU64::new(0)),
                        uploaded_to_peer: 0,
                        dl_meter: Arc::new(RateMeter::new()),
                        ul_meter: Arc::new(RateMeter::new()),
                        peer_reqq: Arc::new(AtomicU32::new(64)),
                        peer_ut_pex_id: Arc::new(AtomicU8::new(0)),
                        peer_ut_metadata_id: Arc::new(AtomicU8::new(0)),
                        last_block_rx_ms: Arc::new(AtomicU64::new(0)),
                        connected_at_ms: 0,
                        is_inbound: false,
                        connect_rtt_ms: None,
                        have_rx_count: Arc::new(AtomicU64::new(0)),
                        pending_uploads: Arc::new(Mutex::new(HashMap::new())),
                        ctrl_tx: tx,
                        cancel: CancellationToken::new(),
                    },
                );
            }
        }
        let coord = SwarmCoordinator::new(
            BtNativeConfig {
                resume_dir: dir.path().to_path_buf(),
                ..Default::default()
            },
            [0u8; 20],
            Client::builder().no_proxy().build().unwrap(),
            DiskIoEngine::new(64 * 1024),
            EventBus::default(),
            Arc::new(tokio::sync::RwLock::new(HashMap::new())),
            Arc::new(BtTelemetryCounters::default()),
            Arc::new(BtTuningDials::default()),
            Arc::new(BandwidthLimiter::new(0)),
            Arc::new(BandwidthLimiter::new(0)),
            Arc::new(AtomicBool::new(false)),
        );

        let done = tokio::time::timeout(Duration::from_secs(3), async move {
            let mut handles = Vec::new();
            for (key, tx) in txs {
                let c = coord.clone();
                let e = Arc::clone(&entry);
                handles.push(tokio::task::spawn_blocking(move || {
                    for i in 0..400usize {
                        c.maybe_send_super_seed_offer(&e, key, &tx);
                        // Concurrent Order B (peers -> picker), matching PeerMessage::Have / update_peer_bitfield.
                        if let Ok(mut peers) = e.peers.lock() {
                            if let Some(p) = peers.get_mut(&key) {
                                if i % 2 == 0 {
                                    p.peer_bf.set(0);
                                }
                            }
                            if let Ok(mut pk) = e.picker.lock() {
                                pk.on_peer_have(0);
                            }
                        }
                    }
                }));
            }
            for h in handles {
                h.await.unwrap();
            }
        })
        .await;
        assert!(done.is_ok(), "AB-BA deadlock detected in super-seeding");
    }

    #[tokio::test]
    async fn completion_requires_current_selection_and_verified_data() {
        let dir = tempfile::tempdir().unwrap();
        let coord = make_test_coord(dir.path());
        let entry = Arc::new(dummy_runtime_entry_with_hashes(dir.path(), &[[1; 20]; 2]));
        let epoch = entry.lifecycle_epoch.load(Ordering::Acquire);

        // Selecting nothing is vacuously complete. Re-enabling a missing
        // piece after the callback was queued also invalidates completion.
        entry
            .picker
            .lock()
            .unwrap()
            .set_piece_priorities(vec![0, 0]);
        coord.on_download_completed(&entry, epoch).await;
        assert_eq!(entry.current_state(), TransferState::Downloading);
        {
            let mut pk = entry.picker.lock().unwrap();
            pk.set_piece_priorities(vec![1, 0]);
            assert!(pk.commit_verified_piece(0));
            pk.set_piece_priorities(vec![1, 1]);
        }
        coord.on_download_completed(&entry, epoch).await;
        assert_eq!(entry.current_state(), TransferState::Downloading);
        assert!(entry.completed_at.lock().unwrap().is_none());
    }

    #[tokio::test]
    async fn poisoned_picker_cannot_complete_announce_or_resume_as_full() {
        let dir = tempfile::tempdir().unwrap();
        let coord = make_test_coord(dir.path());
        let entry = Arc::new(dummy_runtime_entry(dir.path()));
        let epoch = entry.lifecycle_epoch.load(Ordering::Acquire);
        entry.uploaded_bytes.store(987, Ordering::Release);
        entry.tracker.lock().unwrap().record_uploaded(321);
        assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _picker = entry.picker.lock().unwrap();
            panic!("simulate a failed picker update");
        }))
        .is_err());
        coord.on_download_completed(&entry, epoch).await;
        assert_eq!(entry.current_state(), TransferState::Downloading);
        assert!(entry.completed_at.lock().unwrap().is_none());
        assert_eq!(entry.downloaded_bytes.load(Ordering::Acquire), 0);

        // Even if a previous session said "full", this session cannot
        // substantiate it. Neither the tracker nor the next boot may infer it.
        entry.downloaded_bytes.store(16_384, Ordering::Release);
        *entry.state.lock().unwrap() = TransferState::Seeding;
        assert_eq!(entry.tracker_bytes_left(16_384), 16_384);
        let saved = entry.to_compact_state();
        assert_eq!(saved.state, TransferState::Error);
        assert_eq!(saved.verified_bitfield_hex, "00");
        assert_eq!(saved.downloaded_bytes, 0);
        assert_eq!(saved.uploaded_bytes, 987);
        assert_eq!(entry.tracker.lock().unwrap().session_uploaded, 321);
    }

    #[tokio::test]
    async fn partial_file_completion_gates_completed_event_strictly_on_left_zero() {
        use crate::bencode::BencodeValue;
        use sha1::{Digest, Sha1};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let trk_addr = listener.local_addr().unwrap();
        let observed: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let observed_c = Arc::clone(&observed);
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                if let Some(first_line) = req.lines().next() {
                    observed_c.lock().unwrap().push(first_line.to_string());
                }
                let body = b"d8:intervali1800e5:peers0:e";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.write_all(body).await;
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let piece0 = vec![0x11u8; 16_384];
        let piece1 = vec![0x22u8; 16_384];
        let mut pieces_hash = Vec::new();
        pieces_hash.extend_from_slice(&Sha1::digest(&piece0));
        pieces_hash.extend_from_slice(&Sha1::digest(&piece1));

        let mut f1 = BTreeMap::new();
        f1.insert(b"length".to_vec(), BencodeValue::Int(16_384));
        f1.insert(
            b"path".to_vec(),
            BencodeValue::List(vec![BencodeValue::Bytes(b"file1.bin".to_vec())]),
        );
        let mut f2 = BTreeMap::new();
        f2.insert(b"length".to_vec(), BencodeValue::Int(16_384));
        f2.insert(
            b"path".to_vec(),
            BencodeValue::List(vec![BencodeValue::Bytes(b"file2.bin".to_vec())]),
        );
        let mut info = BTreeMap::new();
        info.insert(b"name".to_vec(), BencodeValue::Bytes(b"pack".to_vec()));
        info.insert(b"piece length".to_vec(), BencodeValue::Int(16_384));
        info.insert(b"pieces".to_vec(), BencodeValue::Bytes(pieces_hash));
        info.insert(
            b"private".to_vec(),
            BencodeValue::Int(if crate::PUBLIC_DISCOVERY_COMPILED {
                0
            } else {
                1
            }),
        );
        info.insert(
            b"files".to_vec(),
            BencodeValue::List(vec![BencodeValue::Dict(f1), BencodeValue::Dict(f2)]),
        );
        let mut root = BTreeMap::new();
        root.insert(
            b"announce".to_vec(),
            BencodeValue::Bytes(format!("http://{trk_addr}/announce").into_bytes()),
        );
        root.insert(b"info".to_vec(), BencodeValue::Dict(info));
        let meta = TorrentMetainfo::from_bytes(&BencodeValue::Dict(root).encode()).unwrap();

        let cfg = BtNativeConfig {
            resume_dir: dir.path().to_path_buf(),
            ssrf_mitigation: false,
            fsync_on_complete: false,
            ..Default::default()
        };
        let policy = SwarmPolicy::derive(&meta, &cfg);
        let entry = Arc::new(TorrentRuntimeEntry::new(
            meta,
            policy,
            dir.path().to_path_buf(),
            None,
            vec![],
            TransferState::Downloading,
            Bitfield::new(2),
            0,
            0,
            0,
            None,
            Utc::now(),
            None,
            0,
            0,
            false,
        ));
        // Mark file 2 (piece 1) as DoNotDownload.
        entry
            .picker
            .lock()
            .unwrap()
            .set_piece_priorities(vec![1, 0]);

        let coord = SwarmCoordinator::new(
            cfg,
            *b"-MN0100-123456789012",
            Client::builder().no_proxy().build().unwrap(),
            DiskIoEngine::new(64 * 1024),
            EventBus::default(),
            Arc::new(tokio::sync::RwLock::new(HashMap::new())),
            Arc::new(BtTelemetryCounters::default()),
            Arc::new(BtTuningDials::default()),
            Arc::new(BandwidthLimiter::new(0)),
            Arc::new(BandwidthLimiter::new(0)),
            Arc::new(AtomicBool::new(false)),
        );

        // Initial started announce.
        let _ = coord
            .announce_event(&entry, AnnounceEvent::Started, true)
            .await;

        // Finish piece 0 (file 1): wanted_complete == true, is_complete == false -> 0 event=completed!
        let epoch = entry.lifecycle_epoch.load(Ordering::Acquire);
        coord
            .finish_piece_write(&entry, 0, 16_384, vec![], epoch, Ok(()))
            .await;
        assert_eq!(entry.current_state(), TransferState::Seeding);
        assert_eq!(entry.downloaded_bytes.load(Ordering::Relaxed), 16_384);
        // A stale resume counter on a locally finished selection must not
        // upgrade the tracker claim or change actual session byte counts.
        entry.downloaded_bytes.store(32_768, Ordering::Release);
        entry.tracker.lock().unwrap().record_uploaded(123);
        coord
            .announce_event(&entry, AnnounceEvent::Completed, true)
            .await;
        coord
            .announce_event(&entry, AnnounceEvent::None, true)
            .await;
        {
            let reqs = observed.lock().unwrap();
            let update = reqs.last().unwrap();
            assert!(update.contains("left=16384"), "{update}");
            assert!(update.contains("downloaded=16384"), "{update}");
            assert!(update.contains("uploaded=123"), "{update}");
            assert!(
                !reqs.iter().any(|r| r.contains("event=completed")),
                "partial-file completion must NOT send event=completed; got: {reqs:?}"
            );
        }

        // Re-enable file 2 (piece 1), resume downloading, and finish piece 1 -> exactly 1 event=completed&left=0!
        entry
            .picker
            .lock()
            .unwrap()
            .set_piece_priorities(vec![1, 1]);
        *entry.state.lock().unwrap() = TransferState::Downloading;
        coord
            .finish_piece_write(&entry, 1, 16_384, vec![], epoch, Ok(()))
            .await;
        assert_eq!(entry.current_state(), TransferState::Seeding);
        assert_eq!(entry.downloaded_bytes.load(Ordering::Relaxed), 32_768);
        {
            let reqs = observed.lock().unwrap();
            let completed: Vec<&String> = reqs
                .iter()
                .filter(|r| r.contains("event=completed"))
                .collect();
            assert_eq!(
                completed.len(),
                1,
                "expected exactly 1 event=completed after 100% completion, got: {reqs:?}"
            );
            assert!(
                completed[0].contains("left=0"),
                "event=completed must report left=0, got: {}",
                completed[0]
            );
        }
    }

    #[test]
    fn start_lsd_respects_enable_flag_and_vpn_proxy_kill_switches() {
        let dir = tempfile::tempdir().unwrap();
        let mk =
            |enable_lsd_public: bool, proxy_url: Option<&str>, bind_interface: Option<&str>| {
                let cfg = BtNativeConfig {
                    resume_dir: dir.path().to_path_buf(),
                    private_tracker_mode: PrivateTrackerMode::PublicAllowed,
                    enable_lsd_public,
                    proxy_url: proxy_url.map(ToString::to_string),
                    bind_interface: bind_interface.map(ToString::to_string),
                    ..Default::default()
                };
                SwarmCoordinator::new(
                    cfg,
                    [0u8; 20],
                    Client::builder().no_proxy().build().unwrap(),
                    DiskIoEngine::new(64 * 1024),
                    EventBus::default(),
                    Arc::new(tokio::sync::RwLock::new(HashMap::new())),
                    Arc::new(BtTelemetryCounters::default()),
                    Arc::new(BtTuningDials::default()),
                    Arc::new(BandwidthLimiter::new(0)),
                    Arc::new(BandwidthLimiter::new(0)),
                    Arc::new(AtomicBool::new(false)),
                )
            };
        assert!(!mk(false, None, None).start_lsd());
        assert!(!mk(true, Some("socks5h://127.0.0.1:1080"), None).start_lsd());
        assert!(!mk(true, None, Some("wg0")).start_lsd());
    }

    #[cfg(feature = "bt-public-discovery")]
    #[tokio::test]
    async fn bep9_resolution_to_private_stops_swarm_and_disconnects_peers() {
        use crate::bencode::BencodeValue;
        use crate::public_discovery::metadata_exchange::{MetadataAssembler, METADATA_PIECE_SIZE};
        use sha1::{Digest, Sha1};

        let dir = tempfile::tempdir().unwrap();
        // Build raw private=1 info dict.
        let mut info = BTreeMap::new();
        info.insert(b"name".to_vec(), BencodeValue::Bytes(b"priv.bin".to_vec()));
        info.insert(b"length".to_vec(), BencodeValue::Int(16_384));
        info.insert(b"piece length".to_vec(), BencodeValue::Int(16_384));
        info.insert(
            b"pieces".to_vec(),
            BencodeValue::Bytes(Sha1::digest(vec![0xAAu8; 16_384]).to_vec()),
        );
        info.insert(b"private".to_vec(), BencodeValue::Int(1));
        let raw_info = BencodeValue::Dict(info).encode();
        let hash_v1: [u8; 20] = Sha1::digest(&raw_info).into();

        // Start with magnet placeholder entry.
        let mut placeholder =
            crate::parse_magnet_uri(&format!("magnet:?xt=urn:btih:{}", hex::encode(hash_v1)))
                .unwrap()
                .0;
        placeholder.is_private = false;
        let cfg = BtNativeConfig {
            resume_dir: dir.path().to_path_buf(),
            private_tracker_mode: PrivateTrackerMode::PublicAllowed,
            ..Default::default()
        };
        let policy = SwarmPolicy::derive_with_strict(&placeholder, &cfg, false);
        let entry = Arc::new(TorrentRuntimeEntry::new(
            placeholder,
            policy,
            dir.path().to_path_buf(),
            None,
            vec![],
            TransferState::FetchingMetadata,
            Bitfield::new(0),
            0,
            0,
            0,
            None,
            Utc::now(),
            None,
            0,
            0,
            false,
        ));
        let swarm_tok = CancellationToken::new();
        *entry.swarm_cancel.lock().unwrap() = Some(swarm_tok.clone());
        let peer_tok = swarm_tok.child_token();
        let (tx, _rx) = tokio::sync::mpsc::channel(4);
        entry.peers.lock().unwrap().insert(
            1,
            PeerHandle {
                key: 1,
                addr: "198.51.100.99:6881".parse().unwrap(),
                client: "peer".into(),
                connection_label: "tcp".into(),
                peer_bf: Bitfield::new(0),
                am_choking: true,
                am_interested: false,
                peer_choking: true,
                peer_interested: false,
                peer_supports_fast: false,
                unchoked_since: None,
                downloaded_from_peer: Arc::new(AtomicU64::new(0)),
                uploaded_to_peer: 0,
                dl_meter: Arc::new(RateMeter::new()),
                ul_meter: Arc::new(RateMeter::new()),
                peer_reqq: Arc::new(AtomicU32::new(64)),
                peer_ut_pex_id: Arc::new(AtomicU8::new(0)),
                peer_ut_metadata_id: Arc::new(AtomicU8::new(1)),
                last_block_rx_ms: Arc::new(AtomicU64::new(0)),
                connected_at_ms: 0,
                is_inbound: false,
                connect_rtt_ms: None,
                have_rx_count: Arc::new(AtomicU64::new(0)),
                pending_uploads: Arc::new(Mutex::new(HashMap::new())),
                ctrl_tx: tx,
                cancel: peer_tok.clone(),
            },
        );
        *entry.metadata_fetch.lock().unwrap() = Some(MetadataFetchState {
            assembler: MetadataAssembler::new(hash_v1),
            trackers: vec!["http://tracker.example/announce".into()],
            in_flight: HashMap::new(),
            rejected_by: HashMap::new(),
            started_at: Instant::now(),
            reset_count: 0,
            _permit: None,
        });

        let coord = SwarmCoordinator::new(
            cfg,
            *b"-MN0100-123456789012",
            Client::builder().no_proxy().build().unwrap(),
            DiskIoEngine::new(64 * 1024),
            EventBus::default(),
            Arc::new(tokio::sync::RwLock::new(HashMap::new())),
            Arc::new(BtTelemetryCounters::default()),
            Arc::new(BtTuningDials::default()),
            Arc::new(BandwidthLimiter::new(0)),
            Arc::new(BandwidthLimiter::new(0)),
            Arc::new(AtomicBool::new(false)),
        );

        assert!(raw_info.len() <= METADATA_PIECE_SIZE);
        coord
            .handle_ut_metadata_data(
                &entry,
                1,
                "198.51.100.99:6881".parse().unwrap(),
                0,
                raw_info.len(),
                raw_info,
            )
            .await;

        assert_eq!(entry.current_state(), TransferState::Error);
        assert!(
            swarm_tok.is_cancelled(),
            "BEP-9 resolution to private=1 must stop the swarm"
        );
        assert!(
            peer_tok.is_cancelled(),
            "BEP-9 resolution to private=1 must disconnect active peers"
        );
        assert_eq!(
            coord.telemetry.bep9_private_drops.load(Ordering::Relaxed),
            1
        );
    }

    fn make_test_peer_handle(
        key: u64,
        ip: &str,
        piece_count: usize,
        supports_fast: bool,
        ctrl_tx: mpsc::Sender<OutboundWireItem>,
    ) -> PeerHandle {
        PeerHandle {
            key,
            addr: format!("{ip}:6881").parse().unwrap(),
            client: "test".into(),
            connection_label: "tcp".into(),
            peer_bf: Bitfield::full(piece_count),
            am_choking: true,
            am_interested: false,
            peer_choking: false,
            peer_interested: true,
            peer_supports_fast: supports_fast,
            unchoked_since: None,
            downloaded_from_peer: Arc::new(AtomicU64::new(0)),
            uploaded_to_peer: 0,
            dl_meter: Arc::new(RateMeter::new()),
            ul_meter: Arc::new(RateMeter::new()),
            peer_reqq: Arc::new(AtomicU32::new(DEFAULT_UNNEGOTIATED_REQQ)),
            peer_ut_pex_id: Arc::new(AtomicU8::new(0)),
            peer_ut_metadata_id: Arc::new(AtomicU8::new(0)),
            last_block_rx_ms: Arc::new(AtomicU64::new(0)),
            connected_at_ms: 0,
            is_inbound: false,
            connect_rtt_ms: None,
            have_rx_count: Arc::new(AtomicU64::new(0)),
            pending_uploads: Arc::new(Mutex::new(HashMap::new())),
            ctrl_tx,
            cancel: CancellationToken::new(),
        }
    }

    fn make_test_coord(dir: &std::path::Path) -> SwarmCoordinator {
        SwarmCoordinator::new(
            BtNativeConfig {
                resume_dir: dir.to_path_buf(),
                ssrf_mitigation: false,
                ..Default::default()
            },
            *b"-MN0100-123456789012",
            Client::builder().no_proxy().build().unwrap(),
            DiskIoEngine::new(256 * 1024),
            EventBus::default(),
            Arc::new(tokio::sync::RwLock::new(HashMap::new())),
            Arc::new(BtTelemetryCounters::default()),
            Arc::new(BtTuningDials::default()),
            Arc::new(BandwidthLimiter::new(0)),
            Arc::new(BandwidthLimiter::new(0)),
            Arc::new(AtomicBool::new(false)),
        )
    }

    #[tokio::test]
    async fn unsolicited_piece_rejected_before_rate_limiter_and_dl_meter() {
        let dir = tempfile::tempdir().unwrap();
        let entry = Arc::new(dummy_runtime_entry(dir.path()));
        // Set a tiny 1 KiB/s download limit so if unsolicited Piece hit dl_limit, it would block for minutes.
        entry.dl_limit.set_limit_bps(1024);
        let coord = make_test_coord(dir.path());
        coord.global_dl_limit.set_limit_bps(1024);

        let (ctrl_tx, _ctrl_rx) = mpsc::channel(16);
        let (piece_tx, _piece_rx) = mpsc::channel(16);
        let peer_cancel = CancellationToken::new();
        let mut hot = PeerHotState {
            dl_meter: Arc::new(RateMeter::new()),
            peer_reqq: Arc::new(AtomicU32::new(DEFAULT_UNNEGOTIATED_REQQ)),
            last_block_rx_ms: Arc::new(AtomicU64::new(0)),
            downloaded: Arc::new(AtomicU64::new(0)),
            in_flight_blocks: Arc::new(AtomicU32::new(0)),
            connect_rtt_ms: None,
            ewma_rtt_ms: None,
            peer_choking: false,
            choked_since: None,
        };
        let mut local_bf = Bitfield::full(1);
        let mut pending_bf = None;
        let mut pending_haves = Vec::new();
        let mut in_flight_map = HashMap::new(); // EMPTY -> unsolicited!
        let mut recently_cancelled = HashMap::new();
        let mut last_pex = None;

        let t0 = Instant::now();
        let ok = coord
            .handle_peer_message(
                &entry,
                1,
                "198.51.100.55:6881".parse().unwrap(),
                PeerMessage::Piece {
                    index: 0,
                    begin: 0,
                    block: Bytes::from(vec![0xAA; 1024 * 1024]),
                },
                &ctrl_tx,
                &piece_tx,
                &peer_cancel,
                true,
                &mut hot,
                &mut local_bf,
                &mut pending_bf,
                &mut pending_haves,
                &mut in_flight_map,
                &mut recently_cancelled,
                &mut last_pex,
                true,
            )
            .await;

        assert!(!ok, "unsolicited Piece must disconnect malicious peer");
        assert!(
            t0.elapsed() < Duration::from_millis(200),
            "unsolicited Piece must not block on dl_limit"
        );
        assert_eq!(hot.dl_meter.rate_bps(), 0);
        assert_eq!(hot.downloaded.load(Ordering::Relaxed), 0);
        assert_eq!(entry.dl_meter.rate_bps(), 0);
        assert_eq!(coord.telemetry.protocol_errors.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn multi_peer_parole_attributes_corrupt_peer_without_banning_honest_seeders() {
        let dir = tempfile::tempdir().unwrap();
        let entry = Arc::new(dummy_runtime_entry_with_hashes(
            dir.path(),
            &[[0x11; 20], [0x22; 20], [0x33; 20]],
        ));
        let coord = make_test_coord(dir.path());
        let epoch = entry.lifecycle_epoch.load(Ordering::Acquire);

        let mal_ip: IpAddr = "198.51.100.66".parse().unwrap();
        let h1_ip: IpAddr = "198.51.100.1".parse().unwrap();
        let h2_ip: IpAddr = "198.51.100.2".parse().unwrap();

        let (tx1, _rx1) = mpsc::channel(16);
        let (tx2, _rx2) = mpsc::channel(16);
        let (tx3, _rx3) = mpsc::channel(16);
        {
            let mut peers = entry.peers.lock().unwrap();
            peers.insert(1, make_test_peer_handle(1, "198.51.100.1", 3, true, tx1));
            peers.insert(2, make_test_peer_handle(2, "198.51.100.2", 3, true, tx2));
            peers.insert(3, make_test_peer_handle(3, "198.51.100.66", 3, true, tx3));
        }

        // Simulate 3 multi-peer hash failures involving malicious peer #3 + honest peers #1/#2.
        for p_idx in 0..3u32 {
            let make_hash_err = |idx: u32| -> Result<()> {
                Err(monarr_core::MonarrError::Transfer {
                    backend: "native_bt".into(),
                    message: format!("SHA-1 mismatch on piece {idx}"),
                })
            };
            // Initial multi-contributor failure -> enters parole, 0 strikes issued yet!
            coord
                .finish_piece_write(
                    &entry,
                    p_idx,
                    16_384,
                    vec![1, 2, 3],
                    epoch,
                    make_hash_err(p_idx),
                )
                .await;
            assert!(!coord.is_ip_banned(h1_ip));
            assert!(!coord.is_ip_banned(h2_ip));

            let suspect = entry
                .picker
                .lock()
                .unwrap()
                .piece_parole_peer(p_idx)
                .expect("parole suspect assigned");
            if suspect == 3 {
                // Solo re-fetch from malicious peer #3 fails -> strike attributed solely to #3.
                coord
                    .finish_piece_write(&entry, p_idx, 16_384, vec![3], epoch, make_hash_err(p_idx))
                    .await;
            } else {
                // Solo re-fetch from honest suspect succeeds -> exonerated, malicious suspicion rises!
                coord
                    .finish_piece_write(&entry, p_idx, 16_384, vec![suspect], epoch, Ok(()))
                    .await;
                // Re-trigger with remaining suspect (malicious peer #3) on another piece failure.
                coord
                    .finish_piece_write(&entry, p_idx, 16_384, vec![3], epoch, make_hash_err(p_idx))
                    .await;
            }
        }

        assert!(
            coord.is_ip_banned(mal_ip),
            "malicious peer must be auto-banned after 3 attributed strikes"
        );
        assert!(
            !coord.is_ip_banned(h1_ip) && !coord.is_ip_banned(h2_ip),
            "honest seeders must never be banned during multi-peer corruption"
        );
        let strikes = coord.corrupt_strikes.lock().unwrap();
        assert_eq!(strikes.get(&h1_ip).copied().unwrap_or(0), 0);
        assert_eq!(strikes.get(&h2_ip).copied().unwrap_or(0), 0);
        assert_eq!(strikes.get(&mal_ip).copied().unwrap_or(0), 3);
    }

    #[test]
    fn banned_ip_map_enforces_10k_lru_cap_and_24h_ttl() {
        let mut map = BannedIpMap::default();
        let t0 = Instant::now();
        for i in 0..(MAX_BANNED_IPS + 25) {
            let ip = IpAddr::V4(std::net::Ipv4Addr::new(
                10,
                ((i >> 16) & 0xFF) as u8,
                ((i >> 8) & 0xFF) as u8,
                (i & 0xFF) as u8,
            ));
            map.insert_at(ip, t0 + Duration::from_millis(i as u64));
        }
        assert_eq!(map.len(), MAX_BANNED_IPS);
        // Earliest inserted IPs were evicted via LRU.
        let evicted = IpAddr::V4(std::net::Ipv4Addr::new(10, 0, 0, 0));
        assert!(!map.contains_at(&evicted, t0 + Duration::from_secs(60)));

        // After 24h TTL, even the newest entry expires cleanly.
        let newest = IpAddr::V4(std::net::Ipv4Addr::new(
            10,
            (((MAX_BANNED_IPS + 24) >> 16) & 0xFF) as u8,
            (((MAX_BANNED_IPS + 24) >> 8) & 0xFF) as u8,
            ((MAX_BANNED_IPS + 24) & 0xFF) as u8,
        ));
        assert!(map.contains_at(&newest, t0 + Duration::from_secs(60)));
        assert!(!map.contains_at(&newest, t0 + BAN_TTL + Duration::from_secs(60)));
    }

    #[tokio::test]
    async fn leecher_choker_rejects_free_rider_and_emits_bep6_reject_request_on_choke() {
        let dir = tempfile::tempdir().unwrap();
        let entry = Arc::new(dummy_runtime_entry(dir.path()));
        let coord = make_test_coord(dir.path());
        // 2 slots total: 1 regular + 1 optimistic.
        coord.dials.max_unchoked_peers.store(2, Ordering::Relaxed);

        let (tx_recip, mut rx_recip) = mpsc::channel(16);
        let (tx_free, mut rx_free) = mpsc::channel(16);
        let (tx_other, mut rx_other) = mpsc::channel(16);

        let mut p_recip = make_test_peer_handle(1, "198.51.100.1", 1, true, tx_recip);
        p_recip.dl_meter.record(1_000_000); // 1 MB/s upload TO us (reciprocating!)
        p_recip.am_choking = true;

        let mut p_free = make_test_peer_handle(2, "198.51.100.2", 1, true, tx_free);
        p_free.ul_meter.record(5_000_000); // 5 MB/s download FROM us, 0 B/s to us (free-rider!)
        p_free.am_choking = false;
        // Give free-rider 4 pending uploads; choking it MUST emit Choke + 4 BEP-6 RejectRequest!
        {
            let mut pu = p_free.pending_uploads.lock().unwrap();
            for b in 0..4u32 {
                pu.insert((0, b * BLOCK_SIZE), (BLOCK_SIZE, CancellationToken::new()));
            }
        }

        let mut p_other = make_test_peer_handle(3, "198.51.100.3", 1, true, tx_other);
        p_other.dl_meter.record(500_000); // 500 KB/s to us -> beats free-rider!
        p_other.am_choking = true;

        {
            let mut peers = entry.peers.lock().unwrap();
            peers.insert(1, p_recip);
            peers.insert(2, p_free);
            peers.insert(3, p_other);
        }

        // opt_tick = 0 picks remaining[0] = peer 3 (500 KB/s), so regular=peer 1, opt=peer 3, free-rider=choked!
        coord.run_choker(&entry, 0);

        {
            let peers = entry.peers.lock().unwrap();
            assert!(
                !peers.get(&1).unwrap().am_choking,
                "reciprocating peer must get regular slot"
            );
            assert!(
                !peers.get(&3).unwrap().am_choking,
                "second reciprocating peer beats free-rider"
            );
            assert!(
                peers.get(&2).unwrap().am_choking,
                "0-dl high-ul free-rider must be choked"
            );
        }

        // Verify peer 1 and 3 received Unchoke.
        assert_eq!(rx_recip.try_recv().unwrap().msg, PeerMessage::Unchoke);
        assert_eq!(rx_other.try_recv().unwrap().msg, PeerMessage::Unchoke);

        // Verify BEP-6 free-rider received Choke + 4 exact RejectRequest frames!
        assert_eq!(rx_free.try_recv().unwrap().msg, PeerMessage::Choke);
        let mut rejected_begins = Vec::new();
        while let Ok(item) = rx_free.try_recv() {
            match item.msg {
                PeerMessage::RejectRequest {
                    index: 0,
                    begin,
                    length,
                } => {
                    assert_eq!(length, BLOCK_SIZE);
                    rejected_begins.push(begin);
                }
                other => panic!("unexpected control message after Choke: {other:?}"),
            }
        }
        rejected_begins.sort_unstable();
        assert_eq!(
            rejected_begins,
            vec![0, BLOCK_SIZE, 2 * BLOCK_SIZE, 3 * BLOCK_SIZE]
        );
    }

    #[tokio::test]
    async fn not_interested_emitted_when_have_covers_peer_bitfield() {
        let dir = tempfile::tempdir().unwrap();
        let entry = Arc::new(dummy_runtime_entry(dir.path()));
        let coord = make_test_coord(dir.path());
        let epoch = entry.lifecycle_epoch.load(Ordering::Acquire);

        let (tx, mut rx) = mpsc::channel(16);
        let mut peer = make_test_peer_handle(1, "198.51.100.9", 1, true, tx);
        peer.am_interested = true;
        entry.peers.lock().unwrap().insert(1, peer);

        // Committing the final piece transitions to Seeding and MUST emit NotInterested + clear am_interested.
        coord
            .finish_piece_write(&entry, 0, 16_384, vec![1], epoch, Ok(()))
            .await;

        assert!(
            !entry.peers.lock().unwrap().get(&1).unwrap().am_interested,
            "am_interested must flip to false once our have covers peer_bf"
        );
        assert_eq!(rx.try_recv().unwrap().msg, PeerMessage::NotInterested);
    }

    #[test]
    fn bdp_target_depth_scales_with_ewma_rtt_and_private_reqq_caps_at_250() {
        let rate_12_5_mib = 12_500_000u64;
        // 20ms RTT -> window_ms = (2.5 * 20).clamp(150, 1500) = 150ms -> ~114 blocks
        let (d_20ms, _) = compute_bdp_target_depth(rate_12_5_mib, 20.0, 16, 1024);
        // 200ms RTT -> window_ms = (2.5 * 200).clamp(150, 1500) = 500ms -> ~381 blocks
        let (d_200ms, _) = compute_bdp_target_depth(rate_12_5_mib, 200.0, 16, 1024);
        assert!(d_20ms < d_200ms);
        assert!(
            d_20ms <= 128,
            "20ms RTT depth should stay tight, got {d_20ms}"
        );
        assert!(
            (340..=420).contains(&d_200ms),
            "200ms RTT @ 12.5 MB/s expected ~380 blocks, got {d_200ms}"
        );

        // Private / unnegotiated peer capped at DEFAULT_UNNEGOTIATED_REQQ (250).
        let (d_priv, clamped) = compute_bdp_target_depth(
            rate_12_5_mib,
            200.0,
            16,
            u64::from(DEFAULT_UNNEGOTIATED_REQQ),
        );
        assert_eq!(d_priv, 250);
        assert!(clamped);

        // Adaptive backoff on RejectRequest shrinks peer_reqq below 250.
        let hot = PeerHotState {
            dl_meter: Arc::new(RateMeter::new()),
            peer_reqq: Arc::new(AtomicU32::new(DEFAULT_UNNEGOTIATED_REQQ)),
            last_block_rx_ms: Arc::new(AtomicU64::new(0)),
            downloaded: Arc::new(AtomicU64::new(0)),
            in_flight_blocks: Arc::new(AtomicU32::new(0)),
            connect_rtt_ms: Some(40),
            ewma_rtt_ms: Some(40.0),
            peer_choking: false,
            choked_since: None,
        };
        hot.backoff_reqq(100);
        assert!(hot.peer_reqq.load(Ordering::Relaxed) <= 100);

        for advertised in [0, 1, 8] {
            hot.peer_reqq.store(advertised, Ordering::Relaxed);
            hot.backoff_reqq(0);
            let limit = hot.peer_reqq.load(Ordering::Relaxed);
            assert!(limit <= advertised);
            assert_eq!(
                compute_bdp_target_depth(0, 20.0, 48, u64::from(limit)).0,
                limit as usize
            );
        }
    }

    fn unchoked_hot_state(peer: &PeerHandle) -> PeerHotState {
        PeerHotState {
            dl_meter: Arc::clone(&peer.dl_meter),
            peer_reqq: Arc::clone(&peer.peer_reqq),
            last_block_rx_ms: Arc::clone(&peer.last_block_rx_ms),
            downloaded: Arc::clone(&peer.downloaded_from_peer),
            in_flight_blocks: Arc::new(AtomicU32::new(0)),
            connect_rtt_ms: None,
            ewma_rtt_ms: None,
            peer_choking: false,
            choked_since: None,
        }
    }

    #[tokio::test]
    async fn sole_peer_keeps_downloading_when_rate_windows_are_out_of_phase() {
        let dir = tempfile::tempdir().unwrap();
        let entry = Arc::new(dummy_runtime_entry_with_piece_len(
            dir.path(),
            &[[0xAB; 20]; 2],
            1024 * 1024,
        ));
        let coord = make_test_coord(dir.path());
        let (tx, _rx) = mpsc::channel(8);
        let peer = make_test_peer_handle(1, "192.0.2.1", 2, true, tx.clone());
        let hot = unchoked_hot_state(&peer);
        entry.peers.lock().unwrap().insert(1, peer);
        entry.set_connected_peers_count(1);
        let bf = Bitfield::full(2);
        entry.picker.lock().unwrap().on_peer_bitfield(&bf);

        // The torrent has crossed its first 500 ms window, but the newer peer
        // meter still reports the rate inferred from the first 16 KiB block.
        for meter in [&entry.dl_meter, &hot.dl_meter] {
            meter.record_at(u64::from(BLOCK_SIZE), 0);
        }
        entry.dl_meter.record_at(1 << 30, 500);
        hot.dl_meter.record_at(1 << 30, 499);
        assert!(entry.dl_meter.rate_bps() > hot.dl_meter.rate_bps() * 2);
        let mut in_flight = HashMap::new();
        let pushed = coord.pump_requests(&entry, 1, &hot, &bf, &tx, &mut in_flight, true);
        assert_eq!(pushed, 8);
    }

    #[tokio::test]
    async fn pump_preserves_cancels_and_releases_unsent_requests_when_queue_fills() {
        let dir = tempfile::tempdir().unwrap();
        let entry = Arc::new(dummy_runtime_entry_with_hashes(
            dir.path(),
            &[[0xAB; 20]; 5],
        ));
        let coord = make_test_coord(dir.path());
        let (tx, mut rx) = mpsc::channel(3);
        let peer = make_test_peer_handle(1, "192.0.2.1", 5, true, tx.clone());
        let hot = unchoked_hot_state(&peer);
        entry.peers.lock().unwrap().insert(1, peer);
        let bf = Bitfield::full(5);
        let mut priorities = vec![1; 5];
        {
            let mut pk = entry.picker.lock().unwrap();
            pk.on_peer_bitfield(&bf);
            let old = pk.next_requests(1, &bf, 2, Instant::now());
            assert_eq!(old.len(), 2);
            for req in old {
                priorities[req.index as usize] = 0;
            }
            pk.set_piece_priorities(priorities.clone());
        }
        let mut in_flight = HashMap::new();
        let pump = |map: &mut _| coord.pump_requests(&entry, 1, &hot, &bf, &tx, map, true);
        // A full writer must leave pending cancels in the picker.
        for _ in 0..3 {
            tx.try_send(OutboundWireItem::control(PeerMessage::KeepAlive))
                .unwrap();
        }
        assert_eq!(pump(&mut in_flight), 0);
        for _ in 0..3 {
            assert_eq!(rx.try_recv().unwrap().msg, PeerMessage::KeepAlive);
        }
        // The two cancels occupy slots after selection, leaving only one
        // request writable. Both unsent blocks must be eligible immediately.
        assert_eq!(pump(&mut in_flight), 1);
        for _ in 0..2 {
            assert!(
                matches!(rx.try_recv().unwrap().msg, PeerMessage::Cancel { index, .. } if priorities[index as usize] == 0)
            );
        }
        assert!(matches!(
            rx.try_recv().unwrap().msg,
            PeerMessage::Request { .. }
        ));
        hot.peer_reqq.store(2, Ordering::Relaxed);
        assert_eq!(pump(&mut in_flight), 1);
        assert_eq!(pump(&mut in_flight), 0);
        hot.peer_reqq.store(3, Ordering::Relaxed);
        assert_eq!(pump(&mut in_flight), 1);
        assert_eq!(in_flight.len(), 3);
        assert!(in_flight
            .keys()
            .all(|&(idx, _)| priorities[idx as usize] == 1));
    }

    #[tokio::test]
    async fn gcra_bandwidth_limiter_delivers_high_fairness_across_32_tasks() {
        let limiter = Arc::new(BandwidthLimiter::new(1024 * 1024)); // 1 MiB/s
        let cancel = CancellationToken::new();
        let counts: Arc<Vec<AtomicU64>> = Arc::new((0..32).map(|_| AtomicU64::new(0)).collect());
        let mut handles = Vec::new();
        for i in 0..32usize {
            let lim = Arc::clone(&limiter);
            let tok = cancel.clone();
            let cnts = Arc::clone(&counts);
            handles.push(tokio::spawn(async move {
                while !tok.is_cancelled() {
                    lim.consume(8192, &tok).await;
                    if !tok.is_cancelled() {
                        cnts[i].fetch_add(1, Ordering::Relaxed);
                    }
                }
            }));
        }
        tokio::time::sleep(Duration::from_millis(600)).await;
        cancel.cancel();
        for h in handles {
            let _ = h.await;
        }
        let samples: Vec<f64> = counts
            .iter()
            .map(|c| c.load(Ordering::Relaxed) as f64)
            .collect();
        let sum: f64 = samples.iter().sum();
        let sum_sq: f64 = samples.iter().map(|v| v * v).sum();
        assert!(sum > 32.0, "expected >32 blocks served in 600ms, got {sum}");
        let jain = (sum * sum) / (32.0 * sum_sq);
        assert!(
            jain >= 0.95,
            "GCRA Jain fairness index across 32 tasks must be >= 0.95, got {jain:.4}"
        );
    }

    #[tokio::test]
    async fn ctrl_data_split_prioritizes_control_and_survives_700ms_flush_delay() {
        use std::future::Future;
        use std::pin::Pin;
        use std::task::{Context, Poll};

        // Custom AsyncWrite wrapper that injects a 700ms delay on flush() (previously fatal
        // under the old 500ms timeout) and records every written frame.
        struct SlowFlushStream {
            duplex: tokio::io::DuplexStream,
            flush_delay: Duration,
            pending_sleep: Option<Pin<Box<tokio::time::Sleep>>>,
        }
        impl tokio::io::AsyncRead for SlowFlushStream {
            fn poll_read(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
                buf: &mut tokio::io::ReadBuf<'_>,
            ) -> Poll<std::io::Result<()>> {
                Pin::new(&mut self.duplex).poll_read(cx, buf)
            }
        }
        impl tokio::io::AsyncWrite for SlowFlushStream {
            fn poll_write(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
                buf: &[u8],
            ) -> Poll<std::io::Result<usize>> {
                Pin::new(&mut self.duplex).poll_write(cx, buf)
            }
            fn poll_flush(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
            ) -> Poll<std::io::Result<()>> {
                if self.pending_sleep.is_none() {
                    self.pending_sleep = Some(Box::pin(tokio::time::sleep(self.flush_delay)));
                }
                if let Some(ref mut slp) = self.pending_sleep {
                    match slp.as_mut().poll(cx) {
                        Poll::Pending => return Poll::Pending,
                        Poll::Ready(()) => {
                            self.pending_sleep = None;
                        }
                    }
                }
                Pin::new(&mut self.duplex).poll_flush(cx)
            }
            fn poll_shutdown(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
            ) -> Poll<std::io::Result<()>> {
                Pin::new(&mut self.duplex).poll_shutdown(cx)
            }
        }

        let (a, mut b) = tokio::io::duplex(256 * 1024);
        let slow = SlowFlushStream {
            duplex: a,
            flush_delay: Duration::from_millis(700),
            pending_sleep: None,
        };

        let (ctrl_tx, mut ctrl_rx) = mpsc::channel::<OutboundWireItem>(32);
        let (piece_tx, mut piece_rx) = mpsc::channel::<OutboundWireItem>(8);
        let cancel = CancellationToken::new();

        // Fill piece_tx to capacity BEFORE queueing a control message, proving ctrl_tx is
        // prioritized ahead of saturated data frames and survives 700ms flush().
        for i in 0..8u32 {
            piece_tx
                .try_send(OutboundWireItem::piece(
                    0,
                    i * BLOCK_SIZE,
                    Bytes::from(vec![0x33; BLOCK_SIZE as usize]),
                ))
                .unwrap();
        }
        ctrl_tx
            .try_send(OutboundWireItem::control(PeerMessage::Choke))
            .unwrap();
        ctrl_tx
            .try_send(OutboundWireItem::control(PeerMessage::KeepAlive))
            .unwrap();

        let w_cancel = cancel.clone();
        let writer = tokio::spawn(async move {
            let mut bw = BufWriter::with_capacity(32 * 1024, slow);
            let mut total_uploaded = 0u64;
            loop {
                let first = tokio::select! {
                    biased;
                    _ = w_cancel.cancelled() => break,
                    m = ctrl_rx.recv() => match m { Some(m) => m, None => break },
                    m = piece_rx.recv() => match m { Some(m) => m, None => break },
                };
                let mut batch = vec![first];
                while batch.len() < MAX_WRITER_DRAIN_BATCH {
                    if let Ok(c) = ctrl_rx.try_recv() {
                        batch.push(c);
                    } else if let Ok(p) = piece_rx.try_recv() {
                        batch.push(p);
                    } else {
                        break;
                    }
                }
                let mut b_bytes = 0u64;
                for item in batch {
                    b_bytes += item.upload_payload_bytes;
                    tokio::time::timeout(WRITER_IO_TIMEOUT, item.msg.write_no_flush(&mut bw))
                        .await
                        .unwrap()
                        .unwrap();
                }
                tokio::time::timeout(WRITER_IO_TIMEOUT, bw.flush())
                    .await
                    .unwrap()
                    .unwrap();
                total_uploaded += b_bytes;
                if total_uploaded == 8 * u64::from(BLOCK_SIZE) {
                    break;
                }
            }
            total_uploaded
        });

        // Read back frames from peer side: Choke and KeepAlive MUST arrive FIRST ahead of Piece!
        let m1 = PeerMessage::read_from(&mut b).await.unwrap();
        let m2 = PeerMessage::read_from(&mut b).await.unwrap();
        assert_eq!(m1, PeerMessage::Choke);
        assert_eq!(m2, PeerMessage::KeepAlive);
        for _ in 0..8 {
            assert!(matches!(
                PeerMessage::read_from(&mut b).await.unwrap(),
                PeerMessage::Piece { .. }
            ));
        }
        let uploaded = writer.await.unwrap();
        assert_eq!(uploaded, 8 * u64::from(BLOCK_SIZE));
    }

    #[tokio::test]
    async fn saturated_write_budget_wait_cancels_cleanly_on_peer_cancel() {
        let dir = tempfile::tempdir().unwrap();
        let entry = Arc::new(dummy_runtime_entry(dir.path()));
        let coord = make_test_coord(dir.path());
        // Drain the entire write budget (48 MiB) so acquire_write_budget would block forever.
        let mut held = Vec::new();
        while let Ok(Ok(p)) = tokio::time::timeout(
            Duration::from_millis(5),
            coord.disk.acquire_write_budget(1024 * 1024),
        )
        .await
        {
            held.push(p);
        }
        assert!(!held.is_empty());

        let (ctrl_tx, _ctrl_rx) = mpsc::channel(16);
        let (piece_tx, _piece_rx) = mpsc::channel(16);
        let peer_cancel = CancellationToken::new();
        let mut hot = PeerHotState {
            dl_meter: Arc::new(RateMeter::new()),
            peer_reqq: Arc::new(AtomicU32::new(64)),
            last_block_rx_ms: Arc::new(AtomicU64::new(0)),
            downloaded: Arc::new(AtomicU64::new(0)),
            in_flight_blocks: Arc::new(AtomicU32::new(1)),
            connect_rtt_ms: None,
            ewma_rtt_ms: None,
            peer_choking: false,
            choked_since: None,
        };
        let mut local_bf = Bitfield::full(1);
        {
            let mut pk = entry.picker.lock().unwrap();
            pk.on_peer_bitfield(&local_bf);
            let reqs = pk.next_requests(1, &local_bf, 1, Instant::now());
            assert_eq!(reqs.len(), 1);
        }
        let mut pending_bf = None;
        let mut pending_haves = Vec::new();
        let mut in_flight_map = HashMap::new();
        in_flight_map.insert((0u32, 0u32), (Instant::now(), BLOCK_SIZE));
        let mut recently_cancelled = HashMap::new();
        let mut last_pex = None;

        let cancel_trigger = peer_cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            cancel_trigger.cancel();
        });

        let t0 = Instant::now();
        let keep_alive = coord
            .handle_peer_message(
                &entry,
                1,
                "198.51.100.7:6881".parse().unwrap(),
                PeerMessage::Piece {
                    index: 0,
                    begin: 0,
                    block: Bytes::from(vec![0x77; BLOCK_SIZE as usize]),
                },
                &ctrl_tx,
                &piece_tx,
                &peer_cancel,
                true,
                &mut hot,
                &mut local_bf,
                &mut pending_bf,
                &mut pending_haves,
                &mut in_flight_map,
                &mut recently_cancelled,
                &mut last_pex,
                true,
            )
            .await;

        assert!(!keep_alive, "cancelled peer must exit cleanly");
        assert!(
            t0.elapsed() < Duration::from_millis(200),
            "peer task must exit promptly on cancel while write budget is saturated"
        );
        drop(held);
    }

    #[cfg(feature = "bt-public-discovery")]
    #[tokio::test]
    async fn bep9_handle_ut_metadata_data_survives_single_bad_piece_and_strikes_sender() {
        use crate::bencode::BencodeValue;
        use crate::public_discovery::metadata_exchange::{
            build_ut_metadata_response, MetadataAssembler, METADATA_PIECE_SIZE,
        };
        use sha1::{Digest, Sha1};

        // Construct a 2-piece (> 16 KiB) public info dict.
        let piece_len = 16_384i64;
        let num_pieces = 1_000usize;
        let total_len = (piece_len as usize * num_pieces) as i64;
        let piece_hash = Sha1::digest(vec![0x22; piece_len as usize]);
        let mut pieces = Vec::with_capacity(num_pieces * 20);
        for _ in 0..num_pieces {
            pieces.extend_from_slice(&piece_hash);
        }
        let mut info = BTreeMap::new();
        info.insert(b"length".to_vec(), BencodeValue::Int(total_len));
        info.insert(
            b"name".to_vec(),
            BencodeValue::Bytes(b"pub-bep9.bin".to_vec()),
        );
        info.insert(b"piece length".to_vec(), BencodeValue::Int(piece_len));
        info.insert(b"pieces".to_vec(), BencodeValue::Bytes(pieces));
        let raw_info = BencodeValue::Dict(info).encode();
        assert!(raw_info.len() > METADATA_PIECE_SIZE);

        let digest = Sha1::digest(&raw_info);
        let mut hash_v1 = [0u8; 20];
        hash_v1.copy_from_slice(&digest);
        let hash_hex = hex::encode(hash_v1);

        let dir = tempfile::tempdir().unwrap();
        let cfg = BtNativeConfig {
            resume_dir: dir.path().to_path_buf(),
            private_tracker_mode: PrivateTrackerMode::PublicAllowed,
            ssrf_mitigation: false,
            ..Default::default()
        };
        let placeholder_meta = TorrentMetainfo {
            info_hash_v1: hash_v1,
            info_hash_v1_hex: hash_hex,
            info_hash_v2_hex: None,
            protocol_version: crate::metainfo::TorrentVersion::V1,
            info_hash_v2: None,
            piece_layers: BTreeMap::new(),
            name: "magnet".into(),
            piece_length: 16_384,
            pieces_v1: Vec::new(),
            files: Vec::new(),
            total_size: 0,
            is_single_file: false,
            is_private: false,
            announce: None,
            announce_list: Vec::new(),
            url_list: Vec::new(),
            source: None,
            comment: None,
            created_by: None,
        };
        let policy = SwarmPolicy::derive_with_strict(&placeholder_meta, &cfg, false);
        let entry = Arc::new(TorrentRuntimeEntry::new(
            placeholder_meta,
            policy,
            dir.path().to_path_buf(),
            None,
            Vec::new(),
            TransferState::FetchingMetadata,
            Bitfield::new(0),
            0,
            0,
            0,
            None,
            Utc::now(),
            None,
            0,
            0,
            false,
        ));
        entry
            .start_paused_after_metadata
            .store(true, Ordering::Relaxed);
        let (tx_a, _rx_a) = mpsc::channel(8);
        let (tx_b, _rx_b) = mpsc::channel(8);
        let bad_ip: IpAddr = "198.51.100.88".parse().unwrap();
        {
            let mut peers = entry.peers.lock().unwrap();
            peers.insert(1, make_test_peer_handle(1, "198.51.100.10", 0, true, tx_a));
            peers.insert(2, make_test_peer_handle(2, "198.51.100.88", 0, true, tx_b));
        }
        *entry.metadata_fetch.lock().unwrap() = Some(MetadataFetchState {
            assembler: MetadataAssembler::new(hash_v1),
            trackers: Vec::new(),
            in_flight: HashMap::new(),
            rejected_by: HashMap::new(),
            started_at: Instant::now(),
            reset_count: 0,
            _permit: None,
        });
        let coord = make_test_coord(dir.path());

        // Peer A sends valid piece 0.
        let UtMetadataMessage::Data {
            total_size,
            data: p0_data,
            ..
        } = build_ut_metadata_response(&raw_info, 0)
        else {
            panic!("expected Data");
        };
        coord
            .handle_ut_metadata_data(
                &entry,
                1,
                "198.51.100.10:6881".parse().unwrap(),
                0,
                total_size,
                p0_data,
            )
            .await;
        assert_eq!(
            entry
                .metadata_fetch
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .assembler
                .received_pieces(),
            1
        );

        // Peer B sends a malformed piece 1 (wrong length) -> piece 0 MUST survive & Peer B gets struck!
        coord
            .handle_ut_metadata_data(
                &entry,
                2,
                "198.51.100.88:6881".parse().unwrap(),
                1,
                total_size,
                vec![0xFF; 12],
            )
            .await;
        assert_eq!(
            entry
                .metadata_fetch
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .assembler
                .received_pieces(),
            1,
            "invalid piece from peer B must NOT reset assembler"
        );
        assert_eq!(
            coord.corrupt_strikes.lock().unwrap().get(&bad_ip).copied(),
            Some(1),
            "bad BEP-9 sender must receive a corrupt strike"
        );

        // Peer A delivers valid piece 1 -> metadata assembly completes!
        let UtMetadataMessage::Data { data: p1_data, .. } =
            build_ut_metadata_response(&raw_info, 1)
        else {
            panic!("expected Data");
        };
        coord
            .handle_ut_metadata_data(
                &entry,
                1,
                "198.51.100.10:6881".parse().unwrap(),
                1,
                total_size,
                p1_data,
            )
            .await;
        assert!(!entry.is_fetching_metadata());
        assert_eq!(entry.metainfo_arc().name, "pub-bep9.bin");
    }

    #[tokio::test]
    async fn mse_inbound_rejects_req2_infohash_mismatch_and_prefer_attempts_mse_first() {
        let dir = tempfile::tempdir().unwrap();
        let entry_a = Arc::new(dummy_runtime_entry_with_hashes(dir.path(), &[[0x11; 20]]));
        let entry_b = Arc::new(dummy_runtime_entry_with_hashes(dir.path(), &[[0x22; 20]]));
        let hash_a = entry_a.metainfo_arc().info_hash_v1;
        let hash_b = entry_b.metainfo_arc().info_hash_v1;
        assert_ne!(hash_a, hash_b);

        let entries = Arc::new(tokio::sync::RwLock::new(HashMap::new()));
        entries.write().await.insert(
            entry_a.metainfo_arc().info_hash_v1_hex.clone(),
            Arc::clone(&entry_a),
        );
        entries.write().await.insert(
            entry_b.metainfo_arc().info_hash_v1_hex.clone(),
            Arc::clone(&entry_b),
        );

        let coord = SwarmCoordinator::new(
            BtNativeConfig {
                resume_dir: dir.path().to_path_buf(),
                ssrf_mitigation: false,
                encryption_mode: EncryptionMode::Prefer,
                enable_utp: false,
                ..Default::default()
            },
            *b"-MN0100-123456789012",
            Client::builder().no_proxy().build().unwrap(),
            DiskIoEngine::new(64 * 1024),
            EventBus::default(),
            entries,
            Arc::new(BtTelemetryCounters::default()),
            Arc::new(BtTuningDials::default()),
            Arc::new(BandwidthLimiter::new(0)),
            Arc::new(BandwidthLimiter::new(0)),
            Arc::new(AtomicBool::new(false)),
        );
        coord.register_torrent_index(&entry_a.metainfo_arc());
        coord.register_torrent_index(&entry_b.metainfo_arc());

        // 1. Inbound MSE negotiated with hash_a, then BT handshake sends hash_b -> MUST reject!
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let c_in = coord.clone();
        let srv = tokio::spawn(async move {
            let (sock, peer_addr) = listener.accept().await.unwrap();
            c_in.handle_inbound_raw(RawPeerStream::Tcp(sock), peer_addr)
                .await;
        });
        let client_sock = tokio::net::TcpStream::connect(addr).await.unwrap();
        let mut mse = mse_connect_outbound(
            RawPeerStream::Tcp(client_sock),
            hash_a,
            EncryptionMode::Require,
        )
        .await
        .unwrap();
        let mismatched_hs = Handshake::new(hash_b, *b"-UT0001-000000000001", false);
        mse.write_all(&mismatched_hs.encode()).await.unwrap();
        mse.flush().await.unwrap();
        let _ = srv.await;
        assert!(
            coord.telemetry.handshake_failures.load(Ordering::Relaxed) >= 1,
            "MSE req2 vs BT handshake info_hash mismatch must be rejected"
        );

        // 2. Outbound under EncryptionMode::Prefer sends non-plaintext MSE bytes first,
        //    then falls back to plaintext if remote rejects MSE.
        let listener2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr2 = listener2.local_addr().unwrap();
        let probe = tokio::spawn(async move {
            // First connection MUST start with MSE DH Ya (not 0x13 "BitTorrent protocol").
            let (mut s1, _) = listener2.accept().await.unwrap();
            let mut p1 = [0u8; 20];
            s1.read_exact(&mut p1).await.unwrap();
            assert_ne!(&p1, b"\x13BitTorrent protocol");
            drop(s1); // Reject MSE immediately -> triggers plaintext fallback!

            // Second connection MUST fall back to plaintext BT handshake.
            let (mut s2, _) = listener2.accept().await.unwrap();
            let mut p2 = [0u8; 20];
            s2.read_exact(&mut p2).await.unwrap();
            assert_eq!(&p2, b"\x13BitTorrent protocol");
        });
        let tok = CancellationToken::new();
        coord
            .connect_outbound(Arc::clone(&entry_a), addr2, tok, None, true)
            .await;
        probe.await.unwrap();
    }

    #[tokio::test]
    async fn dead_telemetry_counters_all_increment_on_real_runtime_paths() {
        let dir = tempfile::tempdir().unwrap();
        let entry_a = Arc::new(dummy_runtime_entry_with_hashes(dir.path(), &[[0x11; 20]]));
        let hash_a = entry_a.metainfo_arc().info_hash_v1;
        *entry_a.state.lock().unwrap() = TransferState::Seeding;
        entry_a.sync_state_atomic(TransferState::Seeding);
        *entry_a.swarm_cancel.lock().unwrap() = Some(CancellationToken::new());

        // 1. Real loopback MSE RC4 handshake (inbound + outbound) increments
        //    mse_handshakes_succeeded >= 1 and mse_rc4_sessions >= 1.
        let entries = Arc::new(tokio::sync::RwLock::new(HashMap::new()));
        entries
            .write()
            .await
            .insert(hex::encode(hash_a), Arc::clone(&entry_a));
        let mut cfg = BtNativeConfig {
            resume_dir: dir.path().join("resume_mse"),
            download_dir: dir.path().to_path_buf(),
            listen_addr: "127.0.0.1:0".to_string(),
            encryption_mode: EncryptionMode::Require,
            ssrf_mitigation: false,
            enable_utp: true,
            ..BtNativeConfig::default()
        };
        let coord = SwarmCoordinator::new(
            cfg.clone(),
            *b"-MN0001-000000000081",
            reqwest::Client::new(),
            DiskIoEngine::new(1024 * 1024),
            EventBus::new(16),
            Arc::clone(&entries),
            Arc::new(BtTelemetryCounters::default()),
            Arc::new(BtTuningDials::default()),
            Arc::new(BandwidthLimiter::new(0)),
            Arc::new(BandwidthLimiter::new(0)),
            Arc::new(AtomicBool::new(false)),
        );
        coord.register_torrent_index(&entry_a.metainfo_arc());
        let cancel_srv = CancellationToken::new();
        let bound_addr = coord.start_listener(cancel_srv.clone()).await.unwrap();

        let client_sock = tokio::net::TcpStream::connect(bound_addr).await.unwrap();
        let mut mse_out = mse_connect_outbound(
            RawPeerStream::Tcp(client_sock),
            hash_a,
            EncryptionMode::Require,
        )
        .await
        .unwrap();
        let hs = Handshake::new(hash_a, *b"-MN0002-000000000082", false);
        mse_out.write_all(&hs.encode()).await.unwrap();
        mse_out.flush().await.unwrap();
        let _remote_hs =
            tokio::time::timeout(Duration::from_secs(2), Handshake::read_from(&mut mse_out))
                .await
                .unwrap()
                .unwrap();
        drop(mse_out);

        assert!(
            coord
                .telemetry
                .mse_handshakes_succeeded
                .load(Ordering::Relaxed)
                >= 1,
            "mse_handshakes_succeeded must increment on inbound MSE handshake"
        );
        assert!(
            coord.telemetry.mse_rc4_sessions.load(Ordering::Relaxed) >= 1,
            "mse_rc4_sessions must increment when MSE negotiates RC4"
        );

        // 2. Real loopback uTP dial + inbound uTP accept increments
        //    utp_dials_succeeded >= 1 and utp_connections_accepted >= 1.
        let mut cfg_utp_client = cfg.clone();
        cfg_utp_client.encryption_mode = EncryptionMode::Allow;
        cfg_utp_client.listen_addr = "127.0.0.1:0".to_string();
        let coord_cli = SwarmCoordinator::new(
            cfg_utp_client,
            *b"-MN0003-000000000083",
            reqwest::Client::new(),
            DiskIoEngine::new(1024 * 1024),
            EventBus::new(16),
            Arc::new(tokio::sync::RwLock::new(HashMap::new())),
            Arc::new(BtTelemetryCounters::default()),
            Arc::new(BtTuningDials::default()),
            Arc::new(BandwidthLimiter::new(0)),
            Arc::new(BandwidthLimiter::new(0)),
            Arc::new(AtomicBool::new(false)),
        );
        let cancel_cli = CancellationToken::new();
        let _cli_addr = coord_cli.start_listener(cancel_cli.clone()).await.unwrap();
        let cli_mux = coord_cli.utp_mux.lock().unwrap().clone().unwrap();

        // Bind a uTP-only listener (no TCP on the same port) so Happy Eyeballs wins via uTP.
        let cancel_utp_srv = CancellationToken::new();
        let mut cfg_utp_srv = cfg.clone();
        cfg_utp_srv.encryption_mode = EncryptionMode::Allow;
        let coord_utp_srv = SwarmCoordinator::new(
            cfg_utp_srv,
            *b"-MN0004-000000000084",
            reqwest::Client::new(),
            DiskIoEngine::new(1024 * 1024),
            EventBus::new(16),
            Arc::clone(&entries),
            Arc::new(BtTelemetryCounters::default()),
            Arc::new(BtTuningDials::default()),
            Arc::new(BandwidthLimiter::new(0)),
            Arc::new(BandwidthLimiter::new(0)),
            Arc::new(AtomicBool::new(false)),
        );
        let (_srv_mux, mut srv_accept_rx, utp_srv_addr) = UtpMux::bind_with_interface(
            "127.0.0.1:0".parse().unwrap(),
            32,
            None,
            cancel_utp_srv.clone(),
        )
        .await
        .unwrap();
        let srv_c = coord_utp_srv.clone();
        let accept_task = tokio::spawn(async move {
            if let Some(s) = srv_accept_rx.recv().await {
                let peer_addr = s.peer_addr();
                srv_c
                    .handle_inbound_raw(RawPeerStream::Utp(s), peer_addr)
                    .await;
            }
        });

        let (mut raw_utp, is_utp, _rtt) = coord_cli
            .dial_raw_happy_eyeballs(utp_srv_addr, Some(cli_mux), Duration::from_secs(2))
            .await
            .unwrap();
        assert!(is_utp, "expected Happy Eyeballs to connect over uTP");
        let hs_u = Handshake::new(hash_a, *b"-MN0003-000000000083", false);
        raw_utp.write_all(&hs_u.encode()).await.unwrap();
        raw_utp.flush().await.unwrap();
        let _remote_u =
            tokio::time::timeout(Duration::from_secs(2), Handshake::read_from(&mut raw_utp))
                .await
                .unwrap()
                .unwrap();
        drop(raw_utp);
        let _ = tokio::time::timeout(Duration::from_secs(2), accept_task).await;

        assert!(
            coord_cli
                .telemetry
                .utp_dials_succeeded
                .load(Ordering::Relaxed)
                >= 1,
            "utp_dials_succeeded must increment on successful uTP dial"
        );
        assert!(
            coord_utp_srv
                .telemetry
                .utp_connections_accepted
                .load(Ordering::Relaxed)
                >= 1,
            "utp_connections_accepted must increment on accepted inbound uTP connection"
        );
        cancel_srv.cancel();
        cancel_cli.cancel();
        cancel_utp_srv.cancel();

        // 3. Real VPN kill-switch block increments vpn_kill_switch_blocks >= 1.
        cfg.bind_interface = Some("nonexistent_wg_killswitch99".to_string());
        let coord_vpn = SwarmCoordinator::new(
            cfg,
            *b"-MN0005-000000000085",
            reqwest::Client::new(),
            DiskIoEngine::new(1024 * 1024),
            EventBus::new(16),
            Arc::new(tokio::sync::RwLock::new(HashMap::new())),
            Arc::new(BtTelemetryCounters::default()),
            Arc::new(BtTuningDials::default()),
            Arc::new(BandwidthLimiter::new(0)),
            Arc::new(BandwidthLimiter::new(0)),
            Arc::new(AtomicBool::new(false)),
        );
        let err = coord_vpn.start_listener(CancellationToken::new()).await;
        assert!(err.is_err(), "nonexistent bind_interface must fail closed");
        assert!(
            coord_vpn
                .telemetry
                .vpn_kill_switch_blocks
                .load(Ordering::Relaxed)
                >= 1,
            "vpn_kill_switch_blocks must increment when VPN kill-switch blocks bind"
        );
    }

    #[tokio::test]
    async fn active_downloading_swarms_tracks_lifecycle_incrementally() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = BtNativeConfig {
            resume_dir: dir.path().join("resume"),
            download_dir: dir.path().join("dl"),
            listen_addr: "127.0.0.1:0".into(),
            enable_utp: false,
            enable_port_mapping: false,
            ssrf_mitigation: false,
            ..Default::default()
        };
        let entries: Arc<tokio::sync::RwLock<HashMap<String, Arc<TorrentRuntimeEntry>>>> =
            Arc::new(tokio::sync::RwLock::new(HashMap::new()));
        let coord = SwarmCoordinator::new(
            cfg.clone(),
            *b"-MN0006-000000000099",
            reqwest::Client::new(),
            DiskIoEngine::new(1024 * 1024),
            EventBus::new(16),
            Arc::clone(&entries),
            Arc::new(BtTelemetryCounters::default()),
            Arc::new(BtTuningDials::default()),
            Arc::new(BandwidthLimiter::new(0)),
            Arc::new(BandwidthLimiter::new(0)),
            Arc::new(AtomicBool::new(false)),
        );

        let make_entry = |name: &str, state: TransferState| {
            let mut info = std::collections::BTreeMap::new();
            info.insert(
                b"length".to_vec(),
                crate::bencode::BencodeValue::Int(16_384),
            );
            info.insert(
                b"name".to_vec(),
                crate::bencode::BencodeValue::Bytes(name.as_bytes().to_vec()),
            );
            info.insert(
                b"piece length".to_vec(),
                crate::bencode::BencodeValue::Int(16_384),
            );
            info.insert(
                b"pieces".to_vec(),
                crate::bencode::BencodeValue::Bytes(vec![0xAB; 20]),
            );
            let mut root = std::collections::BTreeMap::new();
            root.insert(
                b"announce".to_vec(),
                crate::bencode::BencodeValue::Bytes(b"http://127.0.0.1:9/announce".to_vec()),
            );
            root.insert(b"info".to_vec(), crate::bencode::BencodeValue::Dict(info));
            let raw = crate::bencode::BencodeValue::Dict(root).encode();
            let meta = TorrentMetainfo::from_bytes(&raw).unwrap();
            let policy = SwarmPolicy::derive(&meta, &cfg);
            let bf = if state == TransferState::Seeding {
                Bitfield::full(1)
            } else {
                Bitfield::new(1)
            };
            let hash = meta.info_hash_v1_hex.clone();
            let entry = Arc::new(TorrentRuntimeEntry::new(
                meta,
                policy,
                dir.path().join("dl"),
                None,
                Vec::new(),
                state,
                bf,
                0,
                0,
                0,
                None,
                Utc::now(),
                None,
                0,
                0,
                false,
            ));
            (hash, entry)
        };

        let (h_dl1, dl1) = make_entry("dl1.bin", TransferState::Downloading);
        let (h_dl2, dl2) = make_entry("dl2.bin", TransferState::Downloading);
        let (h_seed, seed) = make_entry("seed.bin", TransferState::Seeding);
        {
            let mut g = entries.write().await;
            g.insert(h_dl1.clone(), Arc::clone(&dl1));
            g.insert(h_dl2.clone(), Arc::clone(&dl2));
            g.insert(h_seed.clone(), Arc::clone(&seed));
        }

        assert_eq!(coord.active_downloading_swarms.load(Ordering::Relaxed), 0);

        coord
            .start_swarm_with_delay(Arc::clone(&seed), Duration::from_secs(600))
            .await;
        assert_eq!(coord.active_downloading_swarms.load(Ordering::Relaxed), 0);

        coord
            .start_swarm_with_delay(Arc::clone(&dl1), Duration::from_secs(600))
            .await;
        assert_eq!(coord.active_downloading_swarms.load(Ordering::Relaxed), 1);

        coord
            .start_swarm_with_delay(Arc::clone(&dl2), Duration::from_secs(600))
            .await;
        assert_eq!(coord.active_downloading_swarms.load(Ordering::Relaxed), 2);

        coord.stop_swarm(&dl1, false).await;
        assert_eq!(coord.active_downloading_swarms.load(Ordering::Relaxed), 1);

        coord.stop_swarm_detached(&dl2, false);
        assert_eq!(coord.active_downloading_swarms.load(Ordering::Relaxed), 0);

        // Stopping a seeding torrent leaves count at 0 without underflow.
        coord.stop_swarm(&seed, false).await;
        assert_eq!(coord.active_downloading_swarms.load(Ordering::Relaxed), 0);

        // Explicit refresh resyncs from entry fast_state.
        assert_eq!(coord.refresh_active_downloading_swarms(), 2);
        assert_eq!(coord.active_downloading_swarms.load(Ordering::Relaxed), 2);

        coord.begin_shutdown();
        assert_eq!(coord.active_downloading_swarms.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn proxy_url_blocks_listener_inbound_and_returns_port_zero() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = BtNativeConfig {
            resume_dir: dir.path().join("resume"),
            download_dir: dir.path().join("dl"),
            listen_addr: "127.0.0.1:6881".into(),
            proxy_url: Some("socks5h://127.0.0.1:1080".into()),
            enable_utp: false,
            enable_port_mapping: false,
            ssrf_mitigation: false,
            ..Default::default()
        };
        let coord = SwarmCoordinator::new(
            cfg,
            *b"-MN0006-000000000101",
            Client::builder().no_proxy().build().unwrap(),
            DiskIoEngine::new(64 * 1024),
            EventBus::default(),
            Arc::new(tokio::sync::RwLock::new(HashMap::new())),
            Arc::new(BtTelemetryCounters::default()),
            Arc::new(BtTuningDials::default()),
            Arc::new(BandwidthLimiter::new(0)),
            Arc::new(BandwidthLimiter::new(0)),
            Arc::new(AtomicBool::new(false)),
        );
        assert_eq!(coord.effective_listen_port(), 0);
        let err = coord
            .start_listener(CancellationToken::new())
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)));
        assert_eq!(coord.bound_port.load(Ordering::SeqCst), 0);
        assert!(!coord.listener_running.load(Ordering::SeqCst));

        // Guard inbound handler: even if passed an accepted stream, it drops immediately.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (cli, srv) = tokio::join!(tokio::net::TcpStream::connect(addr), listener.accept());
        let _cli = cli.unwrap();
        let (srv_stream, peer_addr) = srv.unwrap();
        coord
            .handle_inbound_raw(RawPeerStream::Tcp(srv_stream), peer_addr)
            .await;
        assert_eq!(
            coord
                .telemetry
                .inbound_connections_accepted
                .load(Ordering::Relaxed),
            0
        );
        assert_eq!(
            coord.telemetry.handshake_failures.load(Ordering::Relaxed),
            0
        );
    }

    #[test]
    fn start_dht_returns_false_when_enable_dht_public_is_false() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = BtNativeConfig {
            resume_dir: dir.path().to_path_buf(),
            private_tracker_mode: PrivateTrackerMode::PublicAllowed,
            enable_dht_public: false,
            enable_lsd_public: false,
            ..Default::default()
        };
        let coord = SwarmCoordinator::new(
            cfg,
            *b"-MN0006-000000000102",
            Client::builder().no_proxy().build().unwrap(),
            DiskIoEngine::new(64 * 1024),
            EventBus::default(),
            Arc::new(tokio::sync::RwLock::new(HashMap::new())),
            Arc::new(BtTelemetryCounters::default()),
            Arc::new(BtTuningDials::default()),
            Arc::new(BandwidthLimiter::new(0)),
            Arc::new(BandwidthLimiter::new(0)),
            Arc::new(AtomicBool::new(false)),
        );
        assert!(!coord.start_dht());
        assert!(!coord.is_dht_running());
    }

    #[tokio::test]
    async fn start_swarm_skips_duplicate_started_when_already_started() {
        use axum::{extract::RawQuery, routing::get, Router};

        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_srv = Arc::clone(&seen);
        let app = Router::new().route(
            "/announce",
            get(move |RawQuery(q): RawQuery| {
                let seen_srv = Arc::clone(&seen_srv);
                async move {
                    seen_srv.lock().unwrap().push(q.unwrap_or_default());
                    b"d8:intervali1800e5:peers0:e".to_vec()
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let dir = tempfile::tempdir().unwrap();
        let mut info = std::collections::BTreeMap::new();
        info.insert(
            b"length".to_vec(),
            crate::bencode::BencodeValue::Int(16_384),
        );
        info.insert(
            b"name".to_vec(),
            crate::bencode::BencodeValue::Bytes(b"nodup.bin".to_vec()),
        );
        info.insert(
            b"piece length".to_vec(),
            crate::bencode::BencodeValue::Int(16_384),
        );
        info.insert(
            b"pieces".to_vec(),
            crate::bencode::BencodeValue::Bytes(vec![0xAA; 20]),
        );
        let mut root = std::collections::BTreeMap::new();
        root.insert(
            b"announce".to_vec(),
            crate::bencode::BencodeValue::Bytes(format!("http://{addr}/announce").into_bytes()),
        );
        root.insert(b"info".to_vec(), crate::bencode::BencodeValue::Dict(info));
        let meta = TorrentMetainfo::from_bytes(&crate::bencode::BencodeValue::Dict(root).encode())
            .unwrap();

        let cfg = BtNativeConfig {
            resume_dir: dir.path().join("resume"),
            download_dir: dir.path().join("dl"),
            ssrf_mitigation: false,
            private_tracker_mode: PrivateTrackerMode::PublicAllowed,
            ..Default::default()
        };
        let policy = SwarmPolicy::derive_with_strict(&meta, &cfg, false);
        let hash = meta.info_hash_v1_hex.clone();
        let entry = Arc::new(TorrentRuntimeEntry::new(
            meta,
            policy,
            dir.path().join("dl"),
            None,
            vec![],
            TransferState::Downloading,
            Bitfield::new(1),
            0,
            0,
            0,
            None,
            Utc::now(),
            None,
            0,
            0,
            false,
        ));
        {
            let mut tr = entry.tracker.lock().unwrap();
            tr.session_started = true;
            tr.next_announce_at = Some(Instant::now() + Duration::from_secs(600));
        }
        let entries = Arc::new(tokio::sync::RwLock::new(HashMap::new()));
        entries
            .write()
            .await
            .insert(hash.clone(), Arc::clone(&entry));
        let coord = SwarmCoordinator::new(
            cfg,
            *b"-MN0006-000000000103",
            Client::builder().no_proxy().build().unwrap(),
            DiskIoEngine::new(64 * 1024),
            EventBus::default(),
            entries,
            Arc::new(BtTelemetryCounters::default()),
            Arc::new(BtTuningDials::default()),
            Arc::new(BandwidthLimiter::new(0)),
            Arc::new(BandwidthLimiter::new(0)),
            Arc::new(AtomicBool::new(false)),
        );
        coord.start_swarm(Arc::clone(&entry)).await;
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(
            seen.lock().unwrap().is_empty(),
            "start_swarm must NOT emit duplicate started when session_started=true"
        );
        coord.begin_shutdown();
        srv.abort();
    }

    #[tokio::test]
    async fn inflight_started_cancel_allows_stopped_and_failure_restores_pending_stopped() {
        use axum::{extract::RawQuery, http::StatusCode, routing::get, Router};

        let events = Arc::new(Mutex::new(Vec::<String>::new()));
        let started_hit = Arc::new(Notify::new());
        let gate = Arc::new(Notify::new());
        let fail_mode = Arc::new(AtomicBool::new(false));
        let events_srv = Arc::clone(&events);
        let started_srv = Arc::clone(&started_hit);
        let gate_srv = Arc::clone(&gate);
        let fail_srv = Arc::clone(&fail_mode);

        let app = Router::new().route(
            "/announce",
            get(move |RawQuery(q): RawQuery| {
                let events_srv = Arc::clone(&events_srv);
                let started_srv = Arc::clone(&started_srv);
                let gate_srv = Arc::clone(&gate_srv);
                let fail_srv = Arc::clone(&fail_srv);
                async move {
                    let q_str = q.unwrap_or_default();
                    let ev = q_str
                        .split('&')
                        .find_map(|p| {
                            p.split_once('=')
                                .filter(|(k, _)| *k == "event")
                                .map(|(_, v)| v.to_string())
                        })
                        .unwrap_or_else(|| "none".into());
                    events_srv.lock().unwrap().push(ev.clone());
                    if fail_srv.load(Ordering::Relaxed) {
                        return (StatusCode::INTERNAL_SERVER_ERROR, b"fail".to_vec());
                    }
                    if ev == "started" {
                        started_srv.notify_one();
                        gate_srv.notified().await;
                    }
                    (StatusCode::OK, b"d8:intervali1800e5:peers0:e".to_vec())
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let dir = tempfile::tempdir().unwrap();
        let mut info = std::collections::BTreeMap::new();
        info.insert(
            b"length".to_vec(),
            crate::bencode::BencodeValue::Int(16_384),
        );
        info.insert(
            b"name".to_vec(),
            crate::bencode::BencodeValue::Bytes(b"inflight.bin".to_vec()),
        );
        info.insert(
            b"piece length".to_vec(),
            crate::bencode::BencodeValue::Int(16_384),
        );
        info.insert(
            b"pieces".to_vec(),
            crate::bencode::BencodeValue::Bytes(vec![0xAA; 20]),
        );
        let mut root = std::collections::BTreeMap::new();
        root.insert(
            b"announce".to_vec(),
            crate::bencode::BencodeValue::Bytes(format!("http://{addr}/announce").into_bytes()),
        );
        root.insert(b"info".to_vec(), crate::bencode::BencodeValue::Dict(info));
        let meta = TorrentMetainfo::from_bytes(&crate::bencode::BencodeValue::Dict(root).encode())
            .unwrap();

        let cfg = BtNativeConfig {
            resume_dir: dir.path().join("resume"),
            download_dir: dir.path().join("dl"),
            ssrf_mitigation: false,
            private_tracker_mode: PrivateTrackerMode::PublicAllowed,
            ..Default::default()
        };
        let policy = SwarmPolicy::derive_with_strict(&meta, &cfg, false);
        let entry = Arc::new(TorrentRuntimeEntry::new(
            meta,
            policy,
            dir.path().join("dl"),
            None,
            vec![],
            TransferState::Downloading,
            Bitfield::new(1),
            0,
            0,
            0,
            None,
            Utc::now(),
            None,
            0,
            0,
            false,
        ));
        let coord = SwarmCoordinator::new(
            cfg,
            *b"-MN0006-000000000104",
            Client::builder().no_proxy().build().unwrap(),
            DiskIoEngine::new(64 * 1024),
            EventBus::default(),
            Arc::new(tokio::sync::RwLock::new(HashMap::new())),
            Arc::new(BtTelemetryCounters::default()),
            Arc::new(BtTuningDials::default()),
            Arc::new(BandwidthLimiter::new(0)),
            Arc::new(BandwidthLimiter::new(0)),
            Arc::new(AtomicBool::new(false)),
        );

        // 1. Cancel `Started` mid-flight -> `pending_stopped` remains true -> `stop_swarm` emits `stopped`!
        let swarm_tok = CancellationToken::new();
        *entry.swarm_cancel.lock().unwrap() = Some(swarm_tok.clone());
        let c1 = coord.clone();
        let e1 = Arc::clone(&entry);
        let tok_c = swarm_tok.clone();
        let ann_task = tokio::spawn(async move {
            tokio::select! {
                _ = tok_c.cancelled() => {},
                _ = c1.announce_event(&e1, AnnounceEvent::Started, true) => {},
            }
        });
        started_hit.notified().await;
        assert!(entry.tracker.lock().unwrap().pending_stopped);
        coord.stop_swarm(&entry, true).await;
        let _ = ann_task.await;
        gate.notify_waiters();
        assert!(
            events.lock().unwrap().contains(&"stopped".to_string()),
            "mid-flight canceled Started must still permit stop_swarm to emit stopped: {:?}",
            *events.lock().unwrap()
        );

        // 2. Clean non-cancelled 500 failure on Started restores `pending_stopped` to false.
        fail_mode.store(true, Ordering::Relaxed);
        let _ = coord
            .announce_event(&entry, AnnounceEvent::Started, true)
            .await;
        assert!(!entry.tracker.lock().unwrap().pending_stopped);
        assert!(entry.tracker.lock().unwrap().pending_started);
        srv.abort();
    }

    #[tokio::test]
    async fn fetching_metadata_announces_left_16384_and_is_seeding_false() {
        use axum::{extract::RawQuery, routing::get, Router};

        let queries = Arc::new(Mutex::new(Vec::<String>::new()));
        let queries_srv = Arc::clone(&queries);
        let app = Router::new().route(
            "/announce",
            get(move |RawQuery(q): RawQuery| {
                let queries_srv = Arc::clone(&queries_srv);
                async move {
                    queries_srv.lock().unwrap().push(q.unwrap_or_default());
                    b"d8:intervali1800e5:peers0:e".to_vec()
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let dir = tempfile::tempdir().unwrap();
        let mut meta = crate::parse_magnet_uri(&format!(
            "magnet:?xt=urn:btih:0102030405060708090a0b0c0d0e0f1011121314&tr=http%3A%2F%2F{addr}%2Fannounce"
        ))
        .unwrap()
        .0;
        meta.is_private = false;
        let cfg = BtNativeConfig {
            resume_dir: dir.path().join("resume"),
            download_dir: dir.path().join("dl"),
            ssrf_mitigation: false,
            private_tracker_mode: PrivateTrackerMode::PublicAllowed,
            ..Default::default()
        };
        let policy = SwarmPolicy::derive_with_strict(&meta, &cfg, false);
        let entry = Arc::new(TorrentRuntimeEntry::new(
            meta,
            policy,
            dir.path().join("dl"),
            None,
            vec![],
            TransferState::FetchingMetadata,
            Bitfield::new(0),
            0,
            0,
            0,
            None,
            Utc::now(),
            None,
            0,
            0,
            false,
        ));
        let coord = SwarmCoordinator::new(
            cfg,
            *b"-MN0006-000000000105",
            Client::builder().no_proxy().build().unwrap(),
            DiskIoEngine::new(64 * 1024),
            EventBus::default(),
            Arc::new(tokio::sync::RwLock::new(HashMap::new())),
            Arc::new(BtTelemetryCounters::default()),
            Arc::new(BtTuningDials::default()),
            Arc::new(BandwidthLimiter::new(0)),
            Arc::new(BandwidthLimiter::new(0)),
            Arc::new(AtomicBool::new(false)),
        );
        let _ = coord
            .announce_event(&entry, AnnounceEvent::Started, true)
            .await;
        let q = queries.lock().unwrap().pop().expect("announce recorded");
        assert!(
            q.contains("left=16384"),
            "FetchingMetadata must report left=16384, got: {q}"
        );
        assert!(
            !q.contains("numwant=0"),
            "FetchingMetadata must request peers (is_seeding=false), got: {q}"
        );
        srv.abort();
    }

    #[tokio::test]
    async fn finish_piece_write_duplicate_commit_does_not_double_count_downloaded() {
        let dir = tempfile::tempdir().unwrap();
        let entry = Arc::new(dummy_runtime_entry(dir.path()));
        let coord = SwarmCoordinator::new(
            BtNativeConfig {
                resume_dir: dir.path().to_path_buf(),
                min_free_disk_gib: 0.0,
                ..Default::default()
            },
            *b"-MN0006-000000000106",
            Client::builder().no_proxy().build().unwrap(),
            DiskIoEngine::new(64 * 1024),
            EventBus::default(),
            Arc::new(tokio::sync::RwLock::new(HashMap::new())),
            Arc::new(BtTelemetryCounters::default()),
            Arc::new(BtTuningDials::default()),
            Arc::new(BandwidthLimiter::new(0)),
            Arc::new(BandwidthLimiter::new(0)),
            Arc::new(AtomicBool::new(false)),
        );
        let epoch = entry.lifecycle_epoch.load(Ordering::Acquire);
        coord
            .finish_piece_write(&entry, 0, 16_384, vec![1], epoch, Ok(()))
            .await;
        // Simulate a late duplicate finish_piece_write for the same piece before epoch bump.
        coord
            .finish_piece_write(&entry, 0, 16_384, vec![2], epoch, Ok(()))
            .await;
        assert_eq!(entry.tracker.lock().unwrap().session_downloaded, 16_384);
        assert_eq!(
            coord
                .telemetry
                .total_verified_downloaded_bytes
                .load(Ordering::Relaxed),
            16_384
        );
        assert_eq!(
            coord
                .telemetry
                .total_pieces_verified
                .load(Ordering::Relaxed),
            1
        );
    }

    #[cfg(feature = "bt-public-discovery")]
    #[tokio::test]
    async fn bep9_handle_ut_metadata_data_enforces_disk_reserve_start_paused_and_no_dup_started() {
        use crate::bencode::BencodeValue;
        use crate::public_discovery::metadata_exchange::{MetadataAssembler, METADATA_PIECE_SIZE};
        use axum::{extract::RawQuery, routing::get, Router};
        use sha1::{Digest, Sha1};

        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_srv = Arc::clone(&seen);
        let app = Router::new().route(
            "/announce",
            get(move |RawQuery(q): RawQuery| {
                let seen_srv = Arc::clone(&seen_srv);
                async move {
                    seen_srv.lock().unwrap().push(q.unwrap_or_default());
                    b"d8:intervali1800e5:peers0:e".to_vec()
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let make_raw_info = |name: &str| -> (Vec<u8>, [u8; 20]) {
            let mut info = BTreeMap::new();
            info.insert(
                b"name".to_vec(),
                BencodeValue::Bytes(name.as_bytes().to_vec()),
            );
            info.insert(b"length".to_vec(), BencodeValue::Int(16_384));
            info.insert(b"piece length".to_vec(), BencodeValue::Int(16_384));
            info.insert(
                b"pieces".to_vec(),
                BencodeValue::Bytes(Sha1::digest(vec![0xCCu8; 16_384]).to_vec()),
            );
            let raw_info = BencodeValue::Dict(info).encode();
            let hash_v1: [u8; 20] = Sha1::digest(&raw_info).into();
            assert!(raw_info.len() <= METADATA_PIECE_SIZE);
            (raw_info, hash_v1)
        };

        let dir = tempfile::tempdir().unwrap();
        let dl_dir = dir.path().join("dl");
        std::fs::create_dir_all(&dl_dir).unwrap();

        let mk_entry = |hash_v1: [u8; 20], cfg: &BtNativeConfig, start_paused: bool| {
            let mut placeholder =
                crate::parse_magnet_uri(&format!("magnet:?xt=urn:btih:{}", hex::encode(hash_v1)))
                    .unwrap()
                    .0;
            placeholder.is_private = false;
            let policy = SwarmPolicy::derive_with_strict(&placeholder, cfg, false);
            let entry = Arc::new(TorrentRuntimeEntry::new(
                placeholder,
                policy,
                dl_dir.clone(),
                None,
                vec![],
                TransferState::FetchingMetadata,
                Bitfield::new(0),
                0,
                0,
                0,
                None,
                Utc::now(),
                None,
                0,
                0,
                false,
            ));
            entry
                .start_paused_after_metadata
                .store(start_paused, Ordering::Relaxed);
            *entry.metadata_fetch.lock().unwrap() = Some(MetadataFetchState {
                assembler: MetadataAssembler::new(hash_v1),
                trackers: vec![format!("http://{addr}/announce")],
                in_flight: HashMap::new(),
                rejected_by: HashMap::new(),
                started_at: Instant::now(),
                reset_count: 0,
                _permit: None,
            });
            entry
        };

        // 1. start_paused_after_metadata = true -> Paused, stops swarm, does NOT send Started.
        let cfg_paused = BtNativeConfig {
            resume_dir: dir.path().join("res1"),
            download_dir: dl_dir.clone(),
            private_tracker_mode: PrivateTrackerMode::PublicAllowed,
            ssrf_mitigation: false,
            min_free_disk_gib: 0.0,
            ..Default::default()
        };
        let coord1 = SwarmCoordinator::new(
            cfg_paused.clone(),
            *b"-MN0100-123456789021",
            Client::builder().no_proxy().build().unwrap(),
            DiskIoEngine::new(64 * 1024),
            EventBus::default(),
            Arc::new(tokio::sync::RwLock::new(HashMap::new())),
            Arc::new(BtTelemetryCounters::default()),
            Arc::new(BtTuningDials::default()),
            Arc::new(BandwidthLimiter::new(0)),
            Arc::new(BandwidthLimiter::new(0)),
            Arc::new(AtomicBool::new(false)),
        );
        let (raw1, h1) = make_raw_info("paused_mag.bin");
        let e1 = mk_entry(h1, &cfg_paused, true);
        let tok1 = CancellationToken::new();
        *e1.swarm_cancel.lock().unwrap() = Some(tok1.clone());
        coord1
            .handle_ut_metadata_data(
                &e1,
                1,
                "127.0.0.1:6881".parse().unwrap(),
                0,
                raw1.len(),
                raw1,
            )
            .await;
        assert_eq!(e1.current_state(), TransferState::Paused);
        assert!(tok1.is_cancelled());
        assert!(!dl_dir.join("paused_mag.bin").exists());
        assert!(
            seen.lock().unwrap().is_empty(),
            "start_paused must not announce Started"
        );

        // 2. min_free_disk_gib exceeded -> Paused, stops swarm, no preallocation.
        let cfg_lowdisk = BtNativeConfig {
            resume_dir: dir.path().join("res2"),
            download_dir: dl_dir.clone(),
            private_tracker_mode: PrivateTrackerMode::PublicAllowed,
            ssrf_mitigation: false,
            min_free_disk_gib: 1_000_000.0,
            ..Default::default()
        };
        let coord2 = SwarmCoordinator::new(
            cfg_lowdisk.clone(),
            *b"-MN0100-123456789022",
            Client::builder().no_proxy().build().unwrap(),
            DiskIoEngine::new(64 * 1024),
            EventBus::default(),
            Arc::new(tokio::sync::RwLock::new(HashMap::new())),
            Arc::new(BtTelemetryCounters::default()),
            Arc::new(BtTuningDials::default()),
            Arc::new(BandwidthLimiter::new(0)),
            Arc::new(BandwidthLimiter::new(0)),
            Arc::new(AtomicBool::new(false)),
        );
        let (raw2, h2) = make_raw_info("lowdisk_mag.bin");
        let e2 = mk_entry(h2, &cfg_lowdisk, false);
        let tok2 = CancellationToken::new();
        *e2.swarm_cancel.lock().unwrap() = Some(tok2.clone());
        coord2
            .handle_ut_metadata_data(
                &e2,
                1,
                "127.0.0.1:6881".parse().unwrap(),
                0,
                raw2.len(),
                raw2,
            )
            .await;
        assert_eq!(e2.current_state(), TransferState::Paused);
        assert!(tok2.is_cancelled());
        assert!(!dl_dir.join("lowdisk_mag.bin").exists());
        assert!(e2
            .tracker_status
            .lock()
            .unwrap()
            .as_deref()
            .unwrap_or("")
            .contains("low free disk space"));

        // 3. session_started = true already during FetchingMetadata -> Downloading without duplicate Started.
        let (raw3, h3) = make_raw_info("nodup_mag.bin");
        let e3 = mk_entry(h3, &cfg_paused, false);
        e3.tracker.lock().unwrap().session_started = true;
        coord1
            .handle_ut_metadata_data(
                &e3,
                1,
                "127.0.0.1:6881".parse().unwrap(),
                0,
                raw3.len(),
                raw3,
            )
            .await;
        assert_eq!(e3.current_state(), TransferState::Downloading);
        assert!(
            seen.lock().unwrap().is_empty(),
            "must not emit duplicate Started after BEP-9"
        );
        coord1.drain_detached_stops(Duration::from_secs(2)).await;
        coord2.drain_detached_stops(Duration::from_secs(2)).await;
        srv.abort();
    }

    #[cfg(not(feature = "bt-public-discovery"))]
    #[tokio::test]
    async fn swarm_announce_respects_dynamic_blocked_trackers_and_strict_whitelist_toggle() {
        use monarr_metainfo::bencode::BencodeValue;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let dir = tempfile::tempdir().unwrap();
        let socks_ln = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let socks_addr = socks_ln.local_addr().unwrap();
        let seen_hosts: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_hosts_c = Arc::clone(&seen_hosts);

        // Minimal SOCKS5h mock that answers HTTP 200 empty-peers bencode for allowed hosts
        // and HTTP 302 redirect to blocked.dynamic.example when path asks for redirect.
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = socks_ln.accept().await else {
                    break;
                };
                let seen_c = Arc::clone(&seen_hosts_c);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4];
                    if s.read_exact(&mut buf[..2]).await.is_err() {
                        return;
                    }
                    let nm = buf[1] as usize;
                    let mut methods = vec![0u8; nm];
                    let _ = s.read_exact(&mut methods).await;
                    let _ = s.write_all(&[0x05, 0x00]).await;

                    let mut hdr = [0u8; 4];
                    if s.read_exact(&mut hdr).await.is_err() {
                        return;
                    }
                    let target_host = match hdr[3] {
                        0x03 => {
                            let mut l = [0u8; 1];
                            let _ = s.read_exact(&mut l).await;
                            let mut dom = vec![0u8; l[0] as usize];
                            let _ = s.read_exact(&mut dom).await;
                            String::from_utf8_lossy(&dom).into_owned()
                        }
                        0x01 => {
                            let mut ip = [0u8; 4];
                            let _ = s.read_exact(&mut ip).await;
                            std::net::Ipv4Addr::from(ip).to_string()
                        }
                        _ => return,
                    };
                    let mut pbuf = [0u8; 2];
                    let _ = s.read_exact(&mut pbuf).await;
                    seen_c.lock().unwrap().push(target_host.clone());
                    let _ = s
                        .write_all(&[0x05, 0x00, 0x00, 0x01, 10, 0, 0, 2, 0x00, 0x50])
                        .await;

                    let mut req_buf = vec![0u8; 4096];
                    let n = s.read(&mut req_buf).await.unwrap_or(0);
                    let req_str = String::from_utf8_lossy(&req_buf[..n]);
                    if req_str.contains("GET /redirect?") || req_str.contains("GET /redirect ") {
                        let resp = "HTTP/1.1 302 Found\r\nLocation: http://blocked.dynamic.example:8080/announce\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                        let _ = s.write_all(resp.as_bytes()).await;
                    } else {
                        let body = b"d8:intervali1800e5:peers0:e";
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = s.write_all(resp.as_bytes()).await;
                        let _ = s.write_all(body).await;
                    }
                });
            }
        });

        let cfg = BtNativeConfig {
            resume_dir: dir.path().join("res"),
            download_dir: dir.path().join("dl"),
            private_tracker_mode: PrivateTrackerMode::AlwaysStrict,
            use_default_strict_whitelist: false,
            acknowledge_strict_whitelist_override: true,
            ssrf_mitigation: true,
            proxy_url: Some(format!("socks5h://{socks_addr}")),
            ..Default::default()
        };
        let coord = SwarmCoordinator::new(
            cfg.clone(),
            *b"-MN0100-123456789033",
            Client::builder().no_proxy().build().unwrap(),
            DiskIoEngine::new(64 * 1024),
            EventBus::default(),
            Arc::new(tokio::sync::RwLock::new(HashMap::new())),
            Arc::new(BtTelemetryCounters::default()),
            Arc::new(BtTuningDials::default()),
            Arc::new(BandwidthLimiter::new(0)),
            Arc::new(BandwidthLimiter::new(0)),
            Arc::new(AtomicBool::new(false)),
        );

        let build_entry = |url: &str, name: &str| {
            let mut info = BTreeMap::new();
            info.insert(
                b"name".to_vec(),
                BencodeValue::Bytes(name.as_bytes().to_vec()),
            );
            info.insert(b"length".to_vec(), BencodeValue::Int(16_384));
            info.insert(b"piece length".to_vec(), BencodeValue::Int(16_384));
            info.insert(b"pieces".to_vec(), BencodeValue::Bytes(vec![0xAA; 20]));
            info.insert(b"private".to_vec(), BencodeValue::Int(1));
            let mut root = BTreeMap::new();
            root.insert(
                b"announce".to_vec(),
                BencodeValue::Bytes(url.as_bytes().to_vec()),
            );
            root.insert(b"info".to_vec(), BencodeValue::Dict(info));
            let meta = TorrentMetainfo::from_bytes(&BencodeValue::Dict(root).encode()).unwrap();
            let policy = SwarmPolicy::derive(&meta, &cfg);
            Arc::new(TorrentRuntimeEntry::new(
                meta,
                policy,
                dir.path().join("dl"),
                None,
                vec![],
                TransferState::Downloading,
                Bitfield::new(1),
                0,
                0,
                0,
                None,
                Utc::now(),
                None,
                0,
                0,
                false,
            ))
        };

        // 1. BTN (landof.tv) remains immutably blocked even with use_default_strict_whitelist=false
        // + acknowledge_strict_whitelist_override=true, while non-BTN strict domain (passthepopcorn.me) succeeds via SOCKS5h.
        let e_btn = build_entry("http://landof.tv:8080/announce", "policy_btn_blocked");
        let res_btn = coord
            .announce_event(&e_btn, AnnounceEvent::Started, true)
            .await;
        assert!(
            res_btn.as_deref().is_some_and(|m| m.contains("BTN")),
            "expected immutable BTN block, got {res_btn:?}"
        );
        assert!(!seen_hosts.lock().unwrap().iter().any(|h| h == "landof.tv"));

        let e_ptp = build_entry("http://passthepopcorn.me:8080/announce", "policy_ptp");
        let res_ok = coord
            .announce_event(&e_ptp, AnnounceEvent::Started, true)
            .await;
        assert!(
            res_ok.as_deref().is_some_and(|s| s.starts_with("ok ")),
            "expected ok announce status, got {res_ok:?}"
        );
        assert!(seen_hosts
            .lock()
            .unwrap()
            .iter()
            .any(|h| h == "passthepopcorn.me"));

        // 2. Updating runtime_blocked_trackers dynamically blocks future announces AND parked stops AND SOCKS5 redirects!
        coord.update_runtime_blocked_trackers(vec!["blocked.dynamic.example".to_string()]);
        let e_redir = build_entry("http://good.public.example:8080/redirect", "policy_redir");
        let res_redir = coord
            .announce_event(&e_redir, AnnounceEvent::Started, true)
            .await;
        assert!(
            res_redir
                .as_deref()
                .is_some_and(|m| m.contains("blocked_trackers")),
            "expected SOCKS5 redirect to blocked.dynamic.example to fail, got {res_redir:?}"
        );

        let e_blk = build_entry(
            "http://sub.blocked.dynamic.example:8080/announce",
            "policy_blk",
        );
        let res_blk = coord
            .announce_event(&e_blk, AnnounceEvent::Started, true)
            .await;
        assert!(res_blk
            .as_deref()
            .is_some_and(|m| m.contains("blocked_trackers")));

        let mut owed = ParkedStop {
            announce_url: "http://passthepopcorn.me:8080/announce".to_string(),
            key: "k1".to_string(),
            tracker_id: None,
            uploaded: 0,
            downloaded: 0,
            left: 0,
            corrupt: 0,
            attempts: 0,
        };
        let stop_out = coord
            .send_parked_stop(
                &e_ptp.metainfo_arc(),
                6881,
                &mut owed,
                Duration::from_secs(2),
            )
            .await;
        assert_eq!(stop_out, crate::tracker::ParkedStopOutcome::Delivered);

        let mut owed_blocked = ParkedStop {
            announce_url: "http://blocked.dynamic.example:8080/announce".to_string(),
            key: "k2".to_string(),
            tracker_id: None,
            uploaded: 0,
            downloaded: 0,
            left: 0,
            corrupt: 0,
            attempts: 0,
        };
        let blocked_stop_out = coord
            .send_parked_stop(
                &e_ptp.metainfo_arc(),
                6881,
                &mut owed_blocked,
                Duration::from_secs(2),
            )
            .await;
        assert_eq!(
            blocked_stop_out,
            crate::tracker::ParkedStopOutcome::PermanentReject
        );

        srv.abort();
    }

    #[tokio::test]
    async fn public_stopped_announce_keeps_active_tier_affinity_without_secondary_clobber() {
        use monarr_metainfo::bencode::BencodeValue;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let ln1 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr1 = ln1.local_addr().unwrap();
        let hits1 = Arc::new(AtomicUsize::new(0));
        let hits1_c = Arc::clone(&hits1);
        let srv1 = tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = ln1.accept().await else {
                    break;
                };
                hits1_c.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 2048];
                let _ = s.read(&mut buf).await;
                let body = b"d8:intervali1800e8:completei10e5:peers0:e";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes()).await;
                let _ = s.write_all(body).await;
            }
        });

        let ln2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr2 = ln2.local_addr().unwrap();
        let hits2 = Arc::new(AtomicUsize::new(0));
        let hits2_c = Arc::clone(&hits2);
        let srv2 = tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = ln2.accept().await else {
                    break;
                };
                hits2_c.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 2048];
                let _ = s.read(&mut buf).await;
                let _ = s
                    .write_all(
                        b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .await;
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let cfg = BtNativeConfig {
            resume_dir: dir.path().join("res"),
            download_dir: dir.path().join("dl"),
            private_tracker_mode: PrivateTrackerMode::PublicAllowed,
            require_private_torrents: false,
            ssrf_mitigation: false,
            ..Default::default()
        };
        let coord = SwarmCoordinator::new(
            cfg.clone(),
            *b"-MN0100-123456789044",
            Client::builder().no_proxy().build().unwrap(),
            DiskIoEngine::new(64 * 1024),
            EventBus::default(),
            Arc::new(tokio::sync::RwLock::new(HashMap::new())),
            Arc::new(BtTelemetryCounters::default()),
            Arc::new(BtTuningDials::default()),
            Arc::new(BandwidthLimiter::new(0)),
            Arc::new(BandwidthLimiter::new(0)),
            Arc::new(AtomicBool::new(false)),
        );

        let url1 = format!("http://{addr1}/announce");
        let url2 = format!("http://{addr2}/announce");
        let mut info = BTreeMap::new();
        info.insert(
            b"name".to_vec(),
            BencodeValue::Bytes(b"pub-ubuntu.iso".to_vec()),
        );
        info.insert(b"length".to_vec(), BencodeValue::Int(16_384));
        info.insert(b"piece length".to_vec(), BencodeValue::Int(16_384));
        info.insert(b"pieces".to_vec(), BencodeValue::Bytes(vec![0xBB; 20]));
        let mut root = BTreeMap::new();
        root.insert(
            b"announce".to_vec(),
            BencodeValue::Bytes(url1.as_bytes().to_vec()),
        );
        root.insert(
            b"announce-list".to_vec(),
            BencodeValue::List(vec![
                BencodeValue::List(vec![BencodeValue::Bytes(url1.as_bytes().to_vec())]),
                BencodeValue::List(vec![BencodeValue::Bytes(url2.as_bytes().to_vec())]),
            ]),
        );
        root.insert(b"info".to_vec(), BencodeValue::Dict(info));
        let meta = TorrentMetainfo::from_bytes(&BencodeValue::Dict(root).encode()).unwrap();
        let policy = SwarmPolicy::derive(&meta, &cfg);
        let entry = Arc::new(TorrentRuntimeEntry::new(
            meta,
            policy,
            dir.path().join("dl"),
            None,
            vec![],
            TransferState::Downloading,
            Bitfield::new(1),
            0,
            0,
            0,
            None,
            Utc::now(),
            None,
            0,
            0,
            false,
        ));

        let st_res = coord
            .announce_event(&entry, AnnounceEvent::Started, true)
            .await;
        assert!(st_res.as_deref().is_some_and(|s| s.starts_with("ok ")));
        assert_eq!(hits1.load(Ordering::SeqCst), 1);
        assert_eq!(hits2.load(Ordering::SeqCst), 0);

        let stop_res = coord
            .announce_event(&entry, AnnounceEvent::Stopped, true)
            .await;
        assert!(
            stop_res.as_deref().is_some_and(|s| s.starts_with("ok ")),
            "Stopped should hit active tier 1 cleanly instead of tier 2, got {stop_res:?}"
        );
        assert_eq!(hits1.load(Ordering::SeqCst), 2);
        assert_eq!(hits2.load(Ordering::SeqCst), 0);

        srv1.abort();
        srv2.abort();
    }

    #[tokio::test]
    async fn bep52_handshake_clears_v2_bit_and_rejects_hash_request() {
        use crate::metainfo::TorrentVersion;
        use monarr_metainfo::bencode::BencodeValue;
        use monarr_metainfo::merkle;
        use sha1::{Digest, Sha1};

        let dir = tempfile::tempdir().unwrap();
        let piece_len = 16_384usize;
        let payload = vec![0x55u8; piece_len];
        let piece_root = merkle::compute_piece_merkle_root(&payload, piece_len);
        let file_root = merkle::compute_file_merkle_root(&[piece_root], piece_len);
        let v1_pieces = Sha1::digest(&payload).to_vec();

        let mut leaf_meta = BTreeMap::new();
        leaf_meta.insert(b"length".to_vec(), BencodeValue::Int(payload.len() as i64));
        leaf_meta.insert(
            b"pieces root".to_vec(),
            BencodeValue::Bytes(file_root.to_vec()),
        );
        let mut file_entry = BTreeMap::new();
        file_entry.insert(b"".to_vec(), BencodeValue::Dict(leaf_meta));
        let mut file_tree = BTreeMap::new();
        file_tree.insert(b"hybrid.bin".to_vec(), BencodeValue::Dict(file_entry));

        let mut info = BTreeMap::new();
        info.insert(b"file tree".to_vec(), BencodeValue::Dict(file_tree));
        info.insert(b"length".to_vec(), BencodeValue::Int(payload.len() as i64));
        info.insert(b"meta version".to_vec(), BencodeValue::Int(2));
        info.insert(
            b"name".to_vec(),
            BencodeValue::Bytes(b"hybrid.bin".to_vec()),
        );
        info.insert(
            b"piece length".to_vec(),
            BencodeValue::Int(piece_len as i64),
        );
        info.insert(b"pieces".to_vec(), BencodeValue::Bytes(v1_pieces));
        info.insert(b"private".to_vec(), BencodeValue::Int(0));

        let mut root = BTreeMap::new();
        root.insert(
            b"announce".to_vec(),
            BencodeValue::Bytes(b"http://127.0.0.1:9999/announce".to_vec()),
        );
        root.insert(b"info".to_vec(), BencodeValue::Dict(info));
        let raw_hybrid = BencodeValue::Dict(root).encode();
        let meta = TorrentMetainfo::from_bytes(&raw_hybrid).unwrap();
        assert_ne!(meta.protocol_version, TorrentVersion::V1);

        let cfg = BtNativeConfig {
            resume_dir: dir.path().join("resume"),
            download_dir: dir.path().join("dl"),
            listen_addr: "127.0.0.1:0".into(),
            encryption_mode: EncryptionMode::Allow,
            ssrf_mitigation: false,
            enable_utp: false,
            enable_port_mapping: false,
            ..Default::default()
        };
        let policy = SwarmPolicy::derive_with_strict(&meta, &cfg, false);
        assert!(!policy.is_private);
        let info_hash_v1 = meta.info_hash_v1;
        let info_hash_hex = meta.info_hash_v1_hex.clone();

        let entry = Arc::new(TorrentRuntimeEntry::new(
            meta,
            policy,
            dir.path().join("dl"),
            None,
            vec![],
            TransferState::Seeding,
            Bitfield::new(1),
            0,
            0,
            0,
            None,
            Utc::now(),
            None,
            0,
            0,
            false,
        ));
        {
            let mut pk = entry.picker.lock().unwrap();
            assert!(pk.commit_verified_piece(0));
        }
        let swarm_cancel = CancellationToken::new();
        *entry.swarm_cancel.lock().unwrap() = Some(swarm_cancel.clone());

        let entries = Arc::new(tokio::sync::RwLock::new(HashMap::new()));
        entries
            .write()
            .await
            .insert(info_hash_hex, Arc::clone(&entry));

        let coord = SwarmCoordinator::new(
            cfg,
            *b"-MN0100-525252525252",
            Client::builder().no_proxy().build().unwrap(),
            DiskIoEngine::new(64 * 1024),
            EventBus::default(),
            entries,
            Arc::new(BtTelemetryCounters::default()),
            Arc::new(BtTuningDials::default()),
            Arc::new(BandwidthLimiter::new(0)),
            Arc::new(BandwidthLimiter::new(0)),
            Arc::new(AtomicBool::new(false)),
        );

        // 1. Outbound handshake must clear BEP-52 v2 bit (reserved[7] & 0x10 == 0).
        let out_ln = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let out_addr = out_ln.local_addr().unwrap();
        let out_srv = tokio::spawn(async move {
            let (mut sock, _) = out_ln.accept().await.unwrap();
            let hs = tokio::time::timeout(Duration::from_secs(2), Handshake::read_from(&mut sock))
                .await
                .unwrap()
                .unwrap();
            assert!(
                !hs.supports_v2(),
                "outbound handshake must clear BEP-52 reserved[7] |= 0x10"
            );
            assert_eq!(hs.reserved[7] & 0x10, 0);
        });
        coord
            .connect_outbound(
                Arc::clone(&entry),
                out_addr,
                swarm_cancel.clone(),
                None,
                true,
            )
            .await;
        out_srv.await.unwrap();

        // 2. Inbound handshake must also clear BEP-52 v2 bit AND reply HashReject to HashRequest.
        let in_ln = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let in_addr = in_ln.local_addr().unwrap();
        let c_in = coord.clone();
        let in_srv = tokio::spawn(async move {
            let (sock, peer_addr) = in_ln.accept().await.unwrap();
            c_in.handle_inbound_raw(RawPeerStream::Tcp(sock), peer_addr)
                .await;
        });

        let mut peer = tokio::net::TcpStream::connect(in_addr).await.unwrap();
        let peer_hs =
            Handshake::new_with_v2_caps(info_hash_v1, *b"-LT2000-123456789012", false, true, true);
        peer.write_all(&peer_hs.encode()).await.unwrap();
        peer.flush().await.unwrap();

        let reply_hs =
            tokio::time::timeout(Duration::from_secs(2), Handshake::read_from(&mut peer))
                .await
                .unwrap()
                .unwrap();
        assert!(
            !reply_hs.supports_v2(),
            "inbound handshake must clear BEP-52 reserved[7] |= 0x10"
        );
        assert_eq!(reply_hs.reserved[7] & 0x10, 0);

        let expected_req = PeerMessage::HashRequest {
            pieces_root: file_root,
            base_layer: 0,
            index: 0,
            length: 2,
            proof_layers: 1,
        };
        expected_req.write_to(&mut peer).await.unwrap();
        peer.flush().await.unwrap();

        let got_reject = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match PeerMessage::read_from(&mut peer).await.unwrap() {
                    PeerMessage::HashReject {
                        pieces_root,
                        base_layer,
                        index,
                        length,
                        proof_layers,
                    } => {
                        return PeerMessage::HashReject {
                            pieces_root,
                            base_layer,
                            index,
                            length,
                            proof_layers,
                        };
                    }
                    _ => continue,
                }
            }
        })
        .await
        .expect("expected PeerMessage::HashReject reply to HashRequest");
        assert_eq!(
            got_reject,
            PeerMessage::HashReject {
                pieces_root: file_root,
                base_layer: 0,
                index: 0,
                length: 2,
                proof_layers: 1,
            }
        );

        drop(peer);
        swarm_cancel.cancel();
        let _ = in_srv.await;
    }
}
