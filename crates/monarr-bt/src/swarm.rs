use crate::metainfo::TorrentMetainfo;
use crate::piece_picker::{BlockOutcome, PiecePicker};
use crate::policy::SwarmPolicy;
use crate::resume::{save_compact_state, CompactTorrentState};
use crate::storage_io::{Bitfield, DiskIoEngine, PieceMap};
use crate::telemetry::BtTelemetryCounters;
use crate::tracker::{announce, redact_error_urls, AnnounceEvent, AnnounceParams, TrackerSession};
use crate::wire::{decode_peer_client, Handshake, PeerMessage, BLOCK_SIZE};
use chrono::{DateTime, Utc};
use monarr_core::config::BtNativeConfig;
use monarr_core::{
    EventBus, MonarrEvent, Result, TransferBackendKind, TransferPeerInfo, TransferState,
};
use reqwest::Client;
use std::collections::{HashMap, HashSet, VecDeque};
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncWriteExt, BufReader, BufWriter};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, mpsc};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

const PIPELINE_DEPTH: usize = 16;
const MAX_UNCHOKED_PEERS: usize = 5;
const STRIKES_BEFORE_BAN: u32 = 3;

#[derive(Debug)]
struct BucketInner {
    tokens: f64,
    last: Instant,
}

#[derive(Debug)]
pub struct BandwidthLimiter {
    limit_bps: AtomicU64,
    bucket: Mutex<BucketInner>,
}

impl BandwidthLimiter {
    pub fn new(limit_bps: u64) -> Self {
        Self {
            limit_bps: AtomicU64::new(limit_bps),
            bucket: Mutex::new(BucketInner {
                tokens: 65536.0,
                last: Instant::now(),
            }),
        }
    }

    pub fn set_limit_bps(&self, limit_bps: u64) {
        self.limit_bps.store(limit_bps, Ordering::Relaxed);
    }

    pub fn limit_bps(&self) -> u64 {
        self.limit_bps.load(Ordering::Relaxed)
    }

    pub async fn consume(&self, bytes: usize, cancel: &CancellationToken) {
        if bytes == 0 {
            return;
        }
        loop {
            let limit = self.limit_bps.load(Ordering::Relaxed);
            if limit == 0 {
                return;
            }
            let wait_dur = {
                let Ok(mut b) = self.bucket.lock() else {
                    return;
                };
                let now = Instant::now();
                let elapsed = now.saturating_duration_since(b.last).as_secs_f64();
                b.last = now;
                let cap = (limit as f64 * 0.5).max(65536.0);
                b.tokens = (b.tokens + elapsed * (limit as f64)).min(cap);
                let need = bytes as f64;
                if b.tokens >= need || b.tokens > 0.0 && need > cap {
                    b.tokens -= need;
                    return;
                }
                let deficit = need - b.tokens;
                Duration::from_secs_f64((deficit / (limit as f64)).clamp(0.005, 0.5))
            };
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = tokio::time::sleep(wait_dur) => {}
            }
        }
    }
}

#[derive(Debug)]
pub struct RateMeter {
    inner: Mutex<RateWindow>,
}

#[derive(Debug)]
struct RateWindow {
    window_start: Instant,
    window_bytes: u64,
    rate_bps: u64,
}

impl Default for RateMeter {
    fn default() -> Self {
        Self::new()
    }
}

impl RateMeter {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(RateWindow {
                window_start: Instant::now(),
                window_bytes: 0,
                rate_bps: 0,
            }),
        }
    }

    pub fn record(&self, bytes: u64) {
        if let Ok(mut w) = self.inner.lock() {
            let now = Instant::now();
            let elapsed = now.saturating_duration_since(w.window_start);
            if elapsed >= Duration::from_secs(2) {
                let secs = elapsed.as_secs_f64().max(0.1);
                w.rate_bps = (w.window_bytes as f64 / secs) as u64;
                w.window_start = now;
                w.window_bytes = bytes;
            } else {
                w.window_bytes = w.window_bytes.saturating_add(bytes);
                let secs = elapsed.as_secs_f64().max(0.25);
                w.rate_bps = (w.window_bytes as f64 / secs) as u64;
            }
        }
    }

    pub fn rate_bps(&self) -> u64 {
        let Ok(mut w) = self.inner.lock() else {
            return 0;
        };
        let elapsed = Instant::now().saturating_duration_since(w.window_start);
        if elapsed >= Duration::from_secs(5) {
            w.rate_bps = 0;
            w.window_bytes = 0;
            w.window_start = Instant::now();
        }
        w.rate_bps
    }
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

    fn piece(index: u32, begin: u32, block: Vec<u8>) -> Self {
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
pub(crate) struct PeerHandle {
    pub key: u64,
    pub addr: SocketAddr,
    pub client: String,
    pub peer_bf: Bitfield,
    pub am_choking: bool,
    pub am_interested: bool,
    pub peer_choking: bool,
    pub peer_interested: bool,
    pub downloaded_from_peer: u64,
    pub uploaded_to_peer: u64,
    pub dl_meter: Arc<RateMeter>,
    pub ul_meter: Arc<RateMeter>,
    pub tx: mpsc::Sender<OutboundWireItem>,
    pub cancel: CancellationToken,
}

pub struct TorrentRuntimeEntry {
    pub metainfo: TorrentMetainfo,
    pub policy: SwarmPolicy,
    pub piece_map: Arc<PieceMap>,
    pub save_path: PathBuf,
    pub category: Mutex<Option<String>>,
    pub tags: Mutex<Vec<String>>,
    pub state: Mutex<TransferState>,
    pub downloaded_bytes: AtomicU64,
    pub uploaded_bytes: AtomicU64,
    pub seed_time_secs: AtomicU64,
    pub tracker_status: Mutex<Option<String>>,
    pub added_at: DateTime<Utc>,
    pub completed_at: Mutex<Option<DateTime<Utc>>>,
    pub picker: Mutex<PiecePicker>,
    pub tracker: Mutex<TrackerSession>,
    pub(crate) peers: Mutex<HashMap<u64, PeerHandle>>,
    pub peer_candidates: Mutex<VecDeque<SocketAddr>>,
    pub known_peers: Mutex<HashMap<SocketAddr, (Option<Instant>, u32)>>,
    pub dl_limit: Arc<BandwidthLimiter>,
    pub ul_limit: Arc<BandwidthLimiter>,
    pub dl_meter: Arc<RateMeter>,
    pub ul_meter: Arc<RateMeter>,
    pub have_tx: broadcast::Sender<u32>,
    pub swarm_cancel: Mutex<Option<CancellationToken>>,
    pub last_state_save: Mutex<Option<Instant>>,
    next_peer_key: AtomicU64,
}

impl TorrentRuntimeEntry {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        metainfo: TorrentMetainfo,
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
        let piece_map = Arc::new(PieceMap::from_metainfo(&metainfo, &save_path));
        let picker = PiecePicker::new(bitfield, &piece_map);
        let (have_tx, _) = broadcast::channel(512);
        Self {
            metainfo,
            policy,
            piece_map,
            save_path,
            category: Mutex::new(category),
            tags: Mutex::new(tags),
            state: Mutex::new(state),
            downloaded_bytes: AtomicU64::new(downloaded_bytes),
            uploaded_bytes: AtomicU64::new(uploaded_bytes),
            seed_time_secs: AtomicU64::new(seed_time_secs),
            tracker_status: Mutex::new(tracker_status),
            added_at,
            completed_at: Mutex::new(completed_at),
            picker: Mutex::new(picker),
            tracker: Mutex::new(TrackerSession::new(completed_sent)),
            peers: Mutex::new(HashMap::new()),
            peer_candidates: Mutex::new(VecDeque::new()),
            known_peers: Mutex::new(HashMap::new()),
            dl_limit: Arc::new(BandwidthLimiter::new(dl_limit_bps.max(0) as u64)),
            ul_limit: Arc::new(BandwidthLimiter::new(ul_limit_bps.max(0) as u64)),
            dl_meter: Arc::new(RateMeter::new()),
            ul_meter: Arc::new(RateMeter::new()),
            have_tx,
            swarm_cancel: Mutex::new(None),
            last_state_save: Mutex::new(None),
            next_peer_key: AtomicU64::new(1),
        }
    }

    pub fn current_state(&self) -> TransferState {
        self.state
            .lock()
            .map(|g| *g)
            .unwrap_or(TransferState::Error)
    }

    pub fn to_compact_state(&self) -> CompactTorrentState {
        let bitfield_hex = self
            .picker
            .lock()
            .map(|p| p.have().to_hex())
            .unwrap_or_default();
        let completed_sent = self
            .tracker
            .lock()
            .map(|t| t.completed_sent)
            .unwrap_or(false);
        CompactTorrentState {
            info_hash: self.metainfo.info_hash_v1_hex.clone(),
            save_path: self.save_path.clone(),
            category: self.category.lock().ok().and_then(|g| g.clone()),
            tags: self.tags.lock().map(|g| g.clone()).unwrap_or_default(),
            state: self.current_state(),
            verified_bitfield_hex: bitfield_hex,
            downloaded_bytes: self.downloaded_bytes.load(Ordering::Relaxed),
            uploaded_bytes: self.uploaded_bytes.load(Ordering::Relaxed),
            seed_time_secs: self.seed_time_secs.load(Ordering::Relaxed),
            tracker_status: self.tracker_status.lock().ok().and_then(|g| g.clone()),
            added_at: self.added_at,
            completed_at: self.completed_at.lock().ok().and_then(|g| *g),
            download_limit_bps: self.dl_limit.limit_bps() as i64,
            upload_limit_bps: self.ul_limit.limit_bps() as i64,
            completed_sent,
            metainfo_fallback: Some(self.metainfo.clone()),
        }
    }

    pub fn peer_infos(&self) -> Vec<TransferPeerInfo> {
        let Ok(guard) = self.peers.lock() else {
            return Vec::new();
        };
        let total = self.metainfo.pieces_v1.len().max(1);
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
                    downloaded_bytes: p.downloaded_from_peer,
                    uploaded_bytes: p.uploaded_to_peer,
                    flags,
                    connection: "BT".to_string(),
                    country: None,
                }
            })
            .collect()
    }

    pub fn merge_peer_candidates(&self, addrs: &[SocketAddr], self_port: u16) {
        let connected: HashSet<SocketAddr> = self
            .peers
            .lock()
            .map(|g| g.values().map(|p| p.addr).collect())
            .unwrap_or_default();
        let Ok(mut q) = self.peer_candidates.lock() else {
            return;
        };
        let mut known = self.known_peers.lock().ok();
        for &addr in addrs {
            if addr.port() == 0 {
                continue;
            }
            if addr.port() == self_port && addr.ip().is_loopback() {
                continue;
            }
            // Evict previously failing stale ports on the same IP unless actively connected;
            // keep untried/healthy same-IP ports intact (shared seedboxes / loopback tests).
            let mut evicted_failed = HashSet::new();
            if let Some(ref mut km) = known {
                km.retain(|existing, slot| {
                    let drop_stale = existing.ip() == addr.ip()
                        && existing.port() != addr.port()
                        && slot.1 > 0
                        && !connected.contains(existing);
                    if drop_stale {
                        evicted_failed.insert(*existing);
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
            if !evicted_failed.is_empty() {
                q.retain(|existing| !evicted_failed.contains(existing));
            }
            if !q.contains(&addr) && q.len() < 512 {
                q.push_back(addr);
            }
        }
    }
}

#[derive(Clone)]
pub struct SwarmCoordinator {
    pub cfg: BtNativeConfig,
    pub peer_id: [u8; 20],
    pub http: Client,
    pub disk: DiskIoEngine,
    pub events: EventBus,
    pub entries: Arc<tokio::sync::RwLock<HashMap<String, Arc<TorrentRuntimeEntry>>>>,
    pub telemetry: Arc<BtTelemetryCounters>,
    pub banned_ips: Arc<Mutex<HashSet<IpAddr>>>,
    pub corrupt_strikes: Arc<Mutex<HashMap<IpAddr, u32>>>,
    pub global_dl_limit: Arc<BandwidthLimiter>,
    pub global_ul_limit: Arc<BandwidthLimiter>,
    pub alt_speed_enabled: Arc<AtomicBool>,
    pub bound_port: Arc<AtomicU16>,
    pub listener_running: Arc<AtomicBool>,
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
        global_dl_limit: Arc<BandwidthLimiter>,
        global_ul_limit: Arc<BandwidthLimiter>,
        alt_speed_enabled: Arc<AtomicBool>,
    ) -> Self {
        Self {
            cfg,
            peer_id,
            http,
            disk,
            events,
            entries,
            telemetry,
            banned_ips: Arc::new(Mutex::new(HashSet::new())),
            corrupt_strikes: Arc::new(Mutex::new(HashMap::new())),
            global_dl_limit,
            global_ul_limit,
            alt_speed_enabled,
            bound_port: Arc::new(AtomicU16::new(0)),
            listener_running: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn effective_listen_port(&self) -> u16 {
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
            .map(|g| g.contains(&ip))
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
            warn!(ip = %ip, strikes, "auto-banned peer after repeated corrupt pieces");
            return true;
        }
        false
    }

    pub async fn start_listener(&self, cancel: CancellationToken) -> Result<SocketAddr> {
        let listener = TcpListener::bind(&self.cfg.listen_addr).await?;
        let local = listener.local_addr()?;
        self.bound_port.store(local.port(), Ordering::Relaxed);
        self.listener_running.store(true, Ordering::Relaxed);
        let coord = self.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    res = listener.accept() => {
                        match res {
                            Ok((stream, addr)) => {
                                let c = coord.clone();
                                tokio::spawn(async move {
                                    c.handle_inbound(stream, addr).await;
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
            coord.listener_running.store(false, Ordering::Relaxed);
        });
        Ok(local)
    }

    async fn handle_inbound(&self, mut stream: TcpStream, addr: SocketAddr) {
        if self.is_ip_banned(addr.ip()) {
            self.telemetry
                .inbound_connections_rejected_banned
                .fetch_add(1, Ordering::Relaxed);
            return;
        }
        let Ok(Ok(remote_hs)) =
            tokio::time::timeout(Duration::from_secs(5), Handshake::read_from(&mut stream)).await
        else {
            self.telemetry
                .handshake_failures
                .fetch_add(1, Ordering::Relaxed);
            return;
        };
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
            return;
        };
        if matches!(
            entry.current_state(),
            TransferState::Paused | TransferState::Error
        ) {
            self.telemetry
                .inbound_connections_rejected_unknown
                .fetch_add(1, Ordering::Relaxed);
            return;
        }
        let swarm_cancel = match entry.swarm_cancel.lock() {
            Ok(g) => g.clone(),
            Err(_) => return,
        };
        let Some(swarm_cancel) = swarm_cancel else {
            return;
        };

        let hs = Handshake::new_with_caps(
            entry.metainfo.info_hash_v1,
            self.peer_id,
            !entry.policy.is_private,
            true,
        );
        if tokio::time::timeout(Duration::from_secs(5), stream.write_all(&hs.encode()))
            .await
            .is_err()
        {
            self.telemetry
                .handshake_failures
                .fetch_add(1, Ordering::Relaxed);
            return;
        }
        let _ = stream.flush().await;
        self.telemetry
            .inbound_connections_accepted
            .fetch_add(1, Ordering::Relaxed);

        self.run_peer_session(entry, stream, addr, remote_hs, swarm_cancel)
            .await;
    }

    pub async fn announce_event(
        &self,
        entry: &Arc<TorrentRuntimeEntry>,
        event: AnnounceEvent,
        force_ignore_min_interval: bool,
    ) -> Option<String> {
        let urls = entry.metainfo.all_announce_urls();
        if urls.is_empty() {
            return None;
        }
        let left = entry
            .metainfo
            .total_size
            .saturating_sub(entry.downloaded_bytes.load(Ordering::Relaxed));
        let is_seeding = entry.current_state() == TransferState::Seeding || left == 0;

        let prepared = {
            let Ok(tr) = entry.tracker.lock() else {
                return None;
            };
            tr.plan_announce(
                event,
                left,
                is_seeding,
                Instant::now(),
                force_ignore_min_interval,
            )
        };
        let Some(prepared) = prepared else {
            if event == AnnounceEvent::None {
                self.telemetry
                    .announces_suppressed_min_interval
                    .fetch_add(1, Ordering::Relaxed);
            }
            return None;
        };

        let timeout = if event == AnnounceEvent::Stopped {
            Duration::from_secs(self.cfg.shutdown_announce_timeout_secs.max(1))
        } else {
            Duration::from_secs(self.cfg.announce_timeout_secs.max(3))
        };
        let port = self.effective_listen_port();
        let start_tier = entry.tracker.lock().map(|t| t.tier_index).unwrap_or(0);

        let mut last_err = None;
        let mut last_url = urls[0].clone();
        let t_start = Instant::now();
        for offset in 0..urls.len() {
            let idx = (start_tier + offset) % urls.len();
            let url = urls[idx].clone();
            last_url = url.clone();
            self.telemetry
                .announces_total
                .fetch_add(1, Ordering::Relaxed);
            let params = AnnounceParams {
                announce_url: url.clone(),
                info_hash: entry.metainfo.info_hash_v1,
                peer_id: self.peer_id,
                port,
                uploaded: prepared.uploaded,
                downloaded: prepared.downloaded,
                left: prepared.left,
                event: prepared.event,
                numwant: prepared.numwant,
                key: Some(prepared.key.clone()),
            };
            match announce(&self.http, &params, timeout).await {
                Ok(resp) => {
                    let latency_ms = t_start.elapsed().as_millis() as u64;
                    entry.merge_peer_candidates(&resp.peers, port);
                    if let Ok(mut tr) = entry.tracker.lock() {
                        tr.tier_index = idx;
                        tr.commit_announce_success(
                            &url,
                            &prepared,
                            &resp,
                            latency_ms,
                            Instant::now(),
                        );
                    }
                    self.telemetry.announces_ok.fetch_add(1, Ordering::Relaxed);
                    match prepared.event {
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
                    if let Ok(mut st) = entry.tracker_status.lock() {
                        *st = Some(msg.clone());
                    }
                    return Some(msg);
                }
                Err(e) => {
                    last_err = Some(redact_error_urls(&e.to_string()));
                }
            }
        }

        let err_str = last_err.unwrap_or_else(|| "unknown".into());
        let latency_ms = t_start.elapsed().as_millis() as u64;
        if let Ok(mut tr) = entry.tracker.lock() {
            tr.commit_announce_failure(&last_url, &prepared, &err_str, latency_ms, Instant::now());
        }
        self.telemetry
            .announces_failed
            .fetch_add(1, Ordering::Relaxed);
        let err_msg = format!("error: {err_str}");
        if let Ok(mut st) = entry.tracker_status.lock() {
            *st = Some(err_msg.clone());
        }
        Some(err_msg)
    }

    pub async fn start_swarm(&self, entry: Arc<TorrentRuntimeEntry>) {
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

        let (init_tx, init_rx) = tokio::sync::oneshot::channel::<()>();
        let coord = self.clone();
        tokio::spawn(async move {
            tokio::select! {
                _ = token.cancelled() => return,
                _ = coord.announce_event(&entry, AnnounceEvent::Started, true) => {}
            }
            let _ = init_tx.send(());

            let mut dial_ticker = tokio::time::interval(Duration::from_millis(500));
            dial_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut choke_ticker = tokio::time::interval(Duration::from_secs(10));
            choke_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut announce_ticker = tokio::time::interval(Duration::from_secs(5));
            announce_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut opt_idx = 0usize;

            loop {
                tokio::select! {
                    _ = token.cancelled() => break,
                    _ = dial_ticker.tick() => {
                        coord.dial_candidates(&entry, &token).await;
                    }
                    _ = choke_ticker.tick() => {
                        opt_idx = opt_idx.wrapping_add(1);
                        coord.run_choker(&entry, opt_idx);
                    }
                    _ = announce_ticker.tick() => {
                        let due_ev = {
                            let tr_due = entry
                                .tracker
                                .lock()
                                .ok()
                                .and_then(|t| t.next_due_event(Instant::now()));
                            if tr_due.is_some() {
                                tr_due
                            } else if !entry.policy.is_private
                                && entry.current_state() == TransferState::Downloading
                                && entry.peers.lock().map(|g| g.is_empty()).unwrap_or(false)
                                && entry
                                    .peer_candidates
                                    .lock()
                                    .map(|g| g.is_empty())
                                    .unwrap_or(false)
                            {
                                entry.tracker.lock().ok().and_then(|t| {
                                    let refresh_secs = t.min_interval_secs.max(120);
                                    if t.session_started
                                        && t.last_announce_at.is_some_and(|last| {
                                            Instant::now().saturating_duration_since(last)
                                                >= Duration::from_secs(refresh_secs)
                                        })
                                    {
                                        Some(AnnounceEvent::None)
                                    } else {
                                        None
                                    }
                                })
                            } else {
                                None
                            }
                        };
                        if let Some(ev) = due_ev {
                            if ev != AnnounceEvent::None {
                                coord
                                    .telemetry
                                    .announces_retried_backoff
                                    .fetch_add(1, Ordering::Relaxed);
                            }
                            let _ = coord.announce_event(&entry, ev, ev != AnnounceEvent::None).await;
                        }
                    }
                }
            }
        });

        let _ = tokio::time::timeout(Duration::from_millis(500), init_rx).await;
    }

    pub async fn stop_swarm(&self, entry: &Arc<TorrentRuntimeEntry>, flush_stopped: bool) {
        let prev = entry.swarm_cancel.lock().ok().and_then(|mut g| g.take());
        if let Some(tok) = prev {
            tok.cancel();
        }
        if let Ok(mut peers) = entry.peers.lock() {
            for p in peers.values() {
                p.cancel.cancel();
            }
            peers.clear();
        }
        if flush_stopped {
            let _ = self
                .announce_event(entry, AnnounceEvent::Stopped, true)
                .await;
        }
    }

    async fn dial_candidates(
        &self,
        entry: &Arc<TorrentRuntimeEntry>,
        swarm_cancel: &CancellationToken,
    ) {
        if entry.current_state() != TransferState::Downloading {
            return;
        }
        let max_peers = self.cfg.max_peers_per_torrent.max(1);
        let (connected_count, connected_addrs): (usize, HashSet<SocketAddr>) = {
            let Ok(g) = entry.peers.lock() else {
                return;
            };
            (g.len(), g.values().map(|p| p.addr).collect())
        };
        if connected_count >= max_peers {
            return;
        }

        let now = Instant::now();
        let mut to_dial = Vec::new();
        let budget = (max_peers - connected_count).min(8);
        if let Ok(mut q) = entry.peer_candidates.lock() {
            if q.is_empty() && connected_count < 3 {
                if let Ok(known) = entry.known_peers.lock() {
                    for (&addr, &(last_try, failures)) in known.iter() {
                        if connected_addrs.contains(&addr)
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
                if self.is_ip_banned(addr.ip()) || connected_addrs.contains(&addr) {
                    continue;
                }
                to_dial.push(addr);
            }
        }

        if let Ok(mut known) = entry.known_peers.lock() {
            for &addr in &to_dial {
                known
                    .entry(addr)
                    .and_modify(|e| e.0 = Some(now))
                    .or_insert((Some(now), 0));
            }
        }

        for addr in to_dial {
            let coord = self.clone();
            let ent = Arc::clone(entry);
            let tok = swarm_cancel.clone();
            tokio::spawn(async move {
                coord.connect_outbound(ent, addr, tok).await;
            });
        }
    }

    async fn connect_outbound(
        &self,
        entry: Arc<TorrentRuntimeEntry>,
        addr: SocketAddr,
        swarm_cancel: CancellationToken,
    ) {
        if swarm_cancel.is_cancelled() || self.is_ip_banned(addr.ip()) {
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

        let mut stream =
            match tokio::time::timeout(Duration::from_secs(5), TcpStream::connect(addr)).await {
                Ok(Ok(s)) => s,
                Ok(Err(e)) => {
                    let penalty = if e.kind() == std::io::ErrorKind::ConnectionRefused {
                        3
                    } else {
                        1
                    };
                    record_dial_failure(addr, penalty);
                    self.telemetry
                        .outbound_dials_failed
                        .fetch_add(1, Ordering::Relaxed);
                    return;
                }
                Err(_) => {
                    record_dial_failure(addr, 1);
                    self.telemetry
                        .outbound_dials_failed
                        .fetch_add(1, Ordering::Relaxed);
                    return;
                }
            };

        let hs = Handshake::new_with_caps(
            entry.metainfo.info_hash_v1,
            self.peer_id,
            !entry.policy.is_private,
            true,
        );
        if tokio::time::timeout(Duration::from_secs(5), stream.write_all(&hs.encode()))
            .await
            .is_err()
        {
            record_dial_failure(addr, 1);
            self.telemetry
                .handshake_failures
                .fetch_add(1, Ordering::Relaxed);
            return;
        }
        let _ = stream.flush().await;

        let Ok(Ok(remote_hs)) =
            tokio::time::timeout(Duration::from_secs(5), Handshake::read_from(&mut stream)).await
        else {
            record_dial_failure(addr, 1);
            self.telemetry
                .handshake_failures
                .fetch_add(1, Ordering::Relaxed);
            return;
        };
        if remote_hs.info_hash != entry.metainfo.info_hash_v1 || remote_hs.peer_id == self.peer_id {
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
        self.telemetry
            .outbound_dials_succeeded
            .fetch_add(1, Ordering::Relaxed);

        self.run_peer_session(entry, stream, addr, remote_hs, swarm_cancel)
            .await;
    }

    fn run_choker(&self, entry: &Arc<TorrentRuntimeEntry>, opt_tick: usize) {
        let mut updates: Vec<(mpsc::Sender<OutboundWireItem>, bool)> = Vec::new();
        {
            let Ok(mut peers) = entry.peers.lock() else {
                return;
            };
            let mut interested: Vec<(u64, u64)> = peers
                .values()
                .filter(|p| p.peer_interested)
                .map(|p| {
                    let score = p.dl_meter.rate_bps().max(p.ul_meter.rate_bps());
                    (p.key, score)
                })
                .collect();
            interested.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

            let mut unchoke_set: HashSet<u64> = interested
                .iter()
                .take(MAX_UNCHOKED_PEERS.saturating_sub(1))
                .map(|(k, _)| *k)
                .collect();
            let remaining: Vec<u64> = interested
                .iter()
                .skip(MAX_UNCHOKED_PEERS.saturating_sub(1))
                .map(|(k, _)| *k)
                .collect();
            if !remaining.is_empty() {
                let pick = remaining[(opt_tick / 3) % remaining.len()];
                unchoke_set.insert(pick);
            }

            for p in peers.values_mut() {
                let should_unchoke = unchoke_set.contains(&p.key);
                let target_choke = !should_unchoke;
                if p.am_choking != target_choke {
                    p.am_choking = target_choke;
                    updates.push((p.tx.clone(), target_choke));
                }
            }
        }
        for (tx, choke) in updates {
            let msg = if choke {
                PeerMessage::Choke
            } else {
                PeerMessage::Unchoke
            };
            let _ = tx.try_send(OutboundWireItem::control(msg));
        }
    }

    async fn run_peer_session(
        &self,
        entry: Arc<TorrentRuntimeEntry>,
        stream: TcpStream,
        addr: SocketAddr,
        remote_hs: Handshake,
        swarm_cancel: CancellationToken,
    ) {
        let _ = stream.set_nodelay(true);
        let peer_key = entry.next_peer_key.fetch_add(1, Ordering::Relaxed);
        let peer_cancel = swarm_cancel.child_token();
        let (tx, mut rx) = mpsc::channel::<OutboundWireItem>(128);
        let piece_count = entry.metainfo.pieces_v1.len();

        let initial_bf = entry
            .picker
            .lock()
            .map(|p| p.have().clone())
            .unwrap_or_else(|_| Bitfield::new(piece_count));
        if remote_hs.supports_fast() {
            if initial_bf.is_complete() && piece_count > 0 {
                let _ = tx.try_send(OutboundWireItem::control(PeerMessage::HaveAll));
            } else if initial_bf.count_ones() == 0 {
                let _ = tx.try_send(OutboundWireItem::control(PeerMessage::HaveNone));
            } else {
                let _ = tx.try_send(OutboundWireItem::control(PeerMessage::Bitfield(
                    initial_bf.as_bytes().to_vec(),
                )));
            }
        } else if initial_bf.count_ones() > 0 {
            let _ = tx.try_send(OutboundWireItem::control(PeerMessage::Bitfield(
                initial_bf.as_bytes().to_vec(),
            )));
        }

        let handle = PeerHandle {
            key: peer_key,
            addr,
            client: decode_peer_client(&remote_hs.peer_id),
            peer_bf: Bitfield::new(piece_count),
            am_choking: true,
            am_interested: false,
            peer_choking: true,
            peer_interested: false,
            downloaded_from_peer: 0,
            uploaded_to_peer: 0,
            dl_meter: Arc::new(RateMeter::new()),
            ul_meter: Arc::new(RateMeter::new()),
            tx: tx.clone(),
            cancel: peer_cancel.clone(),
        };

        if let Ok(mut g) = entry.peers.lock() {
            g.insert(peer_key, handle);
        }

        let (read_half, write_half) = stream.into_split();
        let writer_cancel = peer_cancel.clone();
        let writer_entry = Arc::clone(&entry);
        let writer_telemetry = Arc::clone(&self.telemetry);
        let writer_task = tokio::spawn(async move {
            let mut writer = BufWriter::with_capacity(64 * 1024, write_half);
            loop {
                let item = tokio::select! {
                    _ = writer_cancel.cancelled() => break,
                    m = rx.recv() => match m {
                        Some(m) => m,
                        None => break,
                    }
                };
                let mut batch_upload_bytes = item.upload_payload_bytes;
                let mut batch_pieces = u64::from(item.upload_payload_bytes > 0);
                if item.msg.write_no_flush(&mut writer).await.is_err() {
                    break;
                }
                while let Ok(next_item) = rx.try_recv() {
                    batch_upload_bytes =
                        batch_upload_bytes.saturating_add(next_item.upload_payload_bytes);
                    batch_pieces =
                        batch_pieces.saturating_add(u64::from(next_item.upload_payload_bytes > 0));
                    if next_item.msg.write_no_flush(&mut writer).await.is_err() {
                        return;
                    }
                }
                if writer.flush().await.is_err() {
                    break;
                }
                if batch_upload_bytes > 0 {
                    writer_entry
                        .uploaded_bytes
                        .fetch_add(batch_upload_bytes, Ordering::Relaxed);
                    writer_entry.ul_meter.record(batch_upload_bytes);
                    writer_telemetry
                        .total_flushed_uploaded_bytes
                        .fetch_add(batch_upload_bytes, Ordering::Relaxed);
                    writer_telemetry
                        .total_wire_tx_bytes
                        .fetch_add(batch_upload_bytes, Ordering::Relaxed);
                    writer_telemetry
                        .total_pieces_served
                        .fetch_add(batch_pieces, Ordering::Relaxed);
                    if let Ok(mut tr) = writer_entry.tracker.lock() {
                        tr.record_uploaded(batch_upload_bytes);
                    }
                    if let Ok(mut peers) = writer_entry.peers.lock() {
                        if let Some(p) = peers.get_mut(&peer_key) {
                            p.uploaded_to_peer =
                                p.uploaded_to_peer.saturating_add(batch_upload_bytes);
                            p.ul_meter.record(batch_upload_bytes);
                        }
                    }
                }
            }
        });

        let (msg_tx, mut msg_rx) = mpsc::channel::<Result<PeerMessage>>(64);
        let reader_cancel = peer_cancel.clone();
        let reader_task = tokio::spawn(async move {
            let mut reader = BufReader::with_capacity(64 * 1024, read_half);
            loop {
                let msg_res = tokio::select! {
                    _ = reader_cancel.cancelled() => break,
                    res = tokio::time::timeout(
                        Duration::from_secs(120),
                        PeerMessage::read_from(&mut reader),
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

        let mut have_rx = entry.have_tx.subscribe();
        let mut keepalive_tick = tokio::time::interval(Duration::from_secs(90));
        keepalive_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut pump_tick = tokio::time::interval(Duration::from_secs(1));
        pump_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut peer_in_flight = 0usize;

        loop {
            tokio::select! {
                _ = peer_cancel.cancelled() => break,
                _ = keepalive_tick.tick() => {
                    if tx.try_send(OutboundWireItem::control(PeerMessage::KeepAlive)).is_err() {
                        break;
                    }
                }
                _ = pump_tick.tick() => {
                    self.pump_requests(&entry, peer_key, &tx, &mut peer_in_flight);
                }
                hv = have_rx.recv() => {
                    if let Ok(idx) = hv {
                        let _ = tx.try_send(OutboundWireItem::control(PeerMessage::Have(idx)));
                    }
                }
                maybe_msg = msg_rx.recv() => {
                    let msg = match maybe_msg {
                        Some(Ok(m)) => m,
                        Some(Err(monarr_core::MonarrError::Parse(_))) => {
                            self.telemetry.protocol_errors.fetch_add(1, Ordering::Relaxed);
                            break;
                        }
                        Some(Err(_)) | None => break,
                    };
                    if !self
                        .handle_peer_message(
                            &entry,
                            peer_key,
                            addr,
                            msg,
                            &tx,
                            &peer_cancel,
                            &mut peer_in_flight,
                        )
                        .await
                    {
                        break;
                    }
                }
            }
        }

        peer_cancel.cancel();
        let _ = writer_task.await;
        let _ = reader_task.await;

        let removed_bf = entry
            .peers
            .lock()
            .ok()
            .and_then(|mut g| g.remove(&peer_key))
            .map(|p| p.peer_bf);
        if let Some(bf) = removed_bf {
            if let Ok(mut picker) = entry.picker.lock() {
                picker.on_peer_disconnected(peer_key, &bf);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_peer_message(
        &self,
        entry: &Arc<TorrentRuntimeEntry>,
        peer_key: u64,
        addr: SocketAddr,
        msg: PeerMessage,
        tx: &mpsc::Sender<OutboundWireItem>,
        peer_cancel: &CancellationToken,
        peer_in_flight: &mut usize,
    ) -> bool {
        let piece_count = entry.metainfo.pieces_v1.len();
        match msg {
            PeerMessage::KeepAlive
            | PeerMessage::Port(_)
            | PeerMessage::SuggestPiece(_)
            | PeerMessage::AllowedFast(_) => {}
            PeerMessage::Extended { .. } => {
                // Strictly ignore all BEP-10 extended messages (e.g. PEX) on private torrents.
                if entry.policy.is_private {
                    self.telemetry
                        .bep10_private_drops
                        .fetch_add(1, Ordering::Relaxed);
                    debug!(peer = %addr, "ignoring BEP-10 extended message on private torrent");
                }
            }
            PeerMessage::Bitfield(raw) => {
                let Ok(bf) = Bitfield::from_wire_bytes(&raw, piece_count) else {
                    self.telemetry
                        .protocol_errors
                        .fetch_add(1, Ordering::Relaxed);
                    return false;
                };
                self.update_peer_bitfield(entry, peer_key, bf, tx);
                self.pump_requests(entry, peer_key, tx, peer_in_flight);
            }
            PeerMessage::HaveAll => {
                self.update_peer_bitfield(entry, peer_key, Bitfield::full(piece_count), tx);
                self.pump_requests(entry, peer_key, tx, peer_in_flight);
            }
            PeerMessage::HaveNone => {
                self.update_peer_bitfield(entry, peer_key, Bitfield::new(piece_count), tx);
            }
            PeerMessage::Have(idx) => {
                let want = {
                    let Ok(mut peers) = entry.peers.lock() else {
                        return false;
                    };
                    let Some(p) = peers.get_mut(&peer_key) else {
                        return false;
                    };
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
                self.pump_requests(entry, peer_key, tx, peer_in_flight);
            }
            PeerMessage::Choke => {
                if let Ok(mut peers) = entry.peers.lock() {
                    if let Some(p) = peers.get_mut(&peer_key) {
                        p.peer_choking = true;
                    }
                }
                if let Ok(mut pk) = entry.picker.lock() {
                    pk.on_peer_choked(peer_key);
                }
                *peer_in_flight = 0;
            }
            PeerMessage::Unchoke => {
                if let Ok(mut peers) = entry.peers.lock() {
                    if let Some(p) = peers.get_mut(&peer_key) {
                        p.peer_choking = false;
                    }
                }
                self.pump_requests(entry, peer_key, tx, peer_in_flight);
            }
            PeerMessage::Interested => {
                let quick_unchoke = {
                    let Ok(mut peers) = entry.peers.lock() else {
                        return false;
                    };
                    let unchoked_now = peers.values().filter(|p| !p.am_choking).count();
                    let Some(p) = peers.get_mut(&peer_key) else {
                        return false;
                    };
                    p.peer_interested = true;
                    if p.am_choking && unchoked_now < MAX_UNCHOKED_PEERS {
                        p.am_choking = false;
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
                *peer_in_flight = peer_in_flight.saturating_sub(1);
                self.pump_requests(entry, peer_key, tx, peer_in_flight);
            }
            PeerMessage::Request {
                index,
                begin,
                length,
            } => {
                let allowed = entry
                    .peers
                    .lock()
                    .ok()
                    .and_then(|g| g.get(&peer_key).map(|p| !p.am_choking))
                    .unwrap_or(false);
                if !allowed || length == 0 || length > BLOCK_SIZE * 2 {
                    return true;
                }
                let have_piece = entry
                    .picker
                    .lock()
                    .map(|pk| pk.have().has(index))
                    .unwrap_or(false);
                if !have_piece {
                    return true;
                }
                match self
                    .disk
                    .read_block(
                        entry.metainfo.info_hash_v1,
                        Arc::clone(&entry.piece_map),
                        index,
                        begin,
                        length,
                    )
                    .await
                {
                    Ok(block) => {
                        let len = block.len();
                        entry.ul_limit.consume(len, peer_cancel).await;
                        self.global_ul_limit.consume(len, peer_cancel).await;
                        if tx
                            .send(OutboundWireItem::piece(index, begin, block.to_vec()))
                            .await
                            .is_err()
                        {
                            return false;
                        }
                    }
                    Err(_) => {
                        self.telemetry
                            .total_disk_read_errors
                            .fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
            PeerMessage::Piece {
                index,
                begin,
                block,
            } => {
                let len = block.len();
                *peer_in_flight = peer_in_flight.saturating_sub(1);
                entry.dl_limit.consume(len, peer_cancel).await;
                self.global_dl_limit.consume(len, peer_cancel).await;

                let d_len = len as u64;
                entry.dl_meter.record(d_len);
                self.telemetry
                    .total_wire_rx_bytes
                    .fetch_add(d_len, Ordering::Relaxed);
                if let Ok(mut peers) = entry.peers.lock() {
                    if let Some(p) = peers.get_mut(&peer_key) {
                        p.downloaded_from_peer = p.downloaded_from_peer.saturating_add(d_len);
                        p.dl_meter.record(d_len);
                    }
                }

                let outcome = match entry.picker.lock() {
                    Ok(mut pk) => pk.on_block(peer_key, index, begin, &block),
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
                        match self
                            .disk
                            .write_verified_piece(
                                entry.metainfo.info_hash_v1,
                                Arc::clone(&entry.piece_map),
                                p_idx,
                                data,
                            )
                            .await
                        {
                            Ok(()) => {
                                let (verified_bytes, now_complete) = {
                                    let Ok(mut pk) = entry.picker.lock() else {
                                        return false;
                                    };
                                    pk.commit_verified_piece(p_idx);
                                    (pk.verified_bytes(), pk.is_complete())
                                };
                                entry
                                    .downloaded_bytes
                                    .store(verified_bytes, Ordering::Relaxed);
                                if let Ok(mut tr) = entry.tracker.lock() {
                                    tr.record_downloaded(piece_bytes);
                                }
                                self.telemetry
                                    .total_verified_downloaded_bytes
                                    .fetch_add(piece_bytes, Ordering::Relaxed);
                                self.telemetry
                                    .total_pieces_verified
                                    .fetch_add(1, Ordering::Relaxed);
                                let _ = entry.have_tx.send(p_idx);

                                if now_complete {
                                    self.on_download_completed(entry).await;
                                } else {
                                    let now = Instant::now();
                                    let should_save = entry
                                        .last_state_save
                                        .lock()
                                        .map(|g| {
                                            g.is_none_or(|t| {
                                                now.saturating_duration_since(t)
                                                    >= Duration::from_secs(10)
                                            })
                                        })
                                        .unwrap_or(false);
                                    if should_save {
                                        if let Ok(mut g) = entry.last_state_save.lock() {
                                            *g = Some(now);
                                        }
                                        let _ = save_compact_state(
                                            &self.cfg.resume_dir,
                                            &entry.to_compact_state(),
                                        );
                                    }
                                }
                            }
                            Err(e) => {
                                warn!(piece = p_idx, error = %e, "piece SHA-1 verification / disk write failed");
                                self.telemetry
                                    .total_corrupt_pieces
                                    .fetch_add(1, Ordering::Relaxed);
                                self.telemetry
                                    .total_corrupt_bytes
                                    .fetch_add(piece_bytes, Ordering::Relaxed);
                                if let Ok(mut pk) = entry.picker.lock() {
                                    pk.fail_piece(p_idx);
                                }
                                let mut to_ban_addrs = Vec::new();
                                if let Ok(peers) = entry.peers.lock() {
                                    for c_key in contributors {
                                        if let Some(p) = peers.get(&c_key) {
                                            to_ban_addrs.push((p.addr.ip(), p.cancel.clone()));
                                        }
                                    }
                                }
                                for (ip, tok) in to_ban_addrs {
                                    if self.record_corrupt_strike(ip) {
                                        tok.cancel();
                                    }
                                }
                            }
                        }
                    }
                }
                self.pump_requests(entry, peer_key, tx, peer_in_flight);
            }
            PeerMessage::Cancel { .. } => {}
        }
        true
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
                .filter_map(|k| peers.get(k).map(|p| p.tx.clone()))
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
        let send_interested = {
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
                for idx in 0..bf.piece_count() {
                    if bf.has(idx as u32) && !picker.have().has(idx as u32) {
                        want = true;
                        break;
                    }
                }
            }
            if want && !p.am_interested {
                p.am_interested = true;
                true
            } else {
                false
            }
        };
        if send_interested {
            let _ = tx.try_send(OutboundWireItem::control(PeerMessage::Interested));
        }
    }

    fn pump_requests(
        &self,
        entry: &Arc<TorrentRuntimeEntry>,
        peer_key: u64,
        tx: &mpsc::Sender<OutboundWireItem>,
        peer_in_flight: &mut usize,
    ) {
        if *peer_in_flight >= PIPELINE_DEPTH {
            return;
        }
        let (peer_choking, peer_bf) = {
            let Ok(peers) = entry.peers.lock() else {
                return;
            };
            let Some(p) = peers.get(&peer_key) else {
                return;
            };
            (p.peer_choking, p.peer_bf.clone())
        };
        if peer_choking {
            return;
        }
        let room = PIPELINE_DEPTH - *peer_in_flight;
        let reqs = match entry.picker.lock() {
            Ok(mut pk) => pk.next_requests(peer_key, &peer_bf, room, Instant::now()),
            Err(_) => return,
        };
        for r in reqs {
            if tx
                .try_send(OutboundWireItem::control(PeerMessage::Request {
                    index: r.index,
                    begin: r.begin,
                    length: r.length,
                }))
                .is_ok()
            {
                *peer_in_flight += 1;
            } else {
                break;
            }
        }
    }

    async fn on_download_completed(&self, entry: &Arc<TorrentRuntimeEntry>) {
        let transitioned = {
            let Ok(mut st) = entry.state.lock() else {
                return;
            };
            if *st == TransferState::Seeding {
                false
            } else {
                *st = TransferState::Seeding;
                true
            }
        };
        if !transitioned {
            return;
        }
        if let Ok(mut c) = entry.completed_at.lock() {
            if c.is_none() {
                *c = Some(Utc::now());
            }
        }
        entry
            .downloaded_bytes
            .store(entry.metainfo.total_size, Ordering::Relaxed);

        let _ = self
            .announce_event(entry, AnnounceEvent::Completed, true)
            .await;
        let _ = save_compact_state(&self.cfg.resume_dir, &entry.to_compact_state());
        info!(
            info_hash = %entry.metainfo.info_hash_v1_hex,
            name = %entry.metainfo.name,
            "native_bt transfer completed and verified"
        );
        self.events.publish(MonarrEvent::TransferCompleted {
            info_hash: entry.metainfo.info_hash_v1_hex.clone(),
            name: entry.metainfo.name.clone(),
            backend: TransferBackendKind::NativeBt,
            save_path: entry.save_path.clone(),
            at: Utc::now(),
        });
    }
}
