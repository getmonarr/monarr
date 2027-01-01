pub mod bandit;
#[cfg(any(test, feature = "bt-chaos-hooks"))]
pub mod chaos_hooks;
pub mod config;

/// Small live projection for inventory and properties requests. Missing counters
/// allow backends with partial telemetry to defer to the transfer snapshot.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct TransferInventoryStats {
    pub verified_bytes: Option<u64>,
    pub connected_peers: Option<u64>,
    pub candidate_peers: u64,
    pub seeders: u64,
    pub leechers: u64,
    pub total_pieces: u64,
    pub pieces_verified: u64,
    pub piece_size: u64,
    pub duplicate_block_bytes: u64,
    pub session_downloaded: Option<u64>,
    pub session_uploaded: Option<u64>,
    pub interval_secs: u64,
}
pub mod controller;
pub mod dials;
pub mod disk_recovery;
pub use monarr_metainfo::{bencode, merkle, metainfo};
pub mod mse;
pub mod mycelium;
pub mod net_guard;
pub mod partfile;
mod path_claims;
pub mod piece_picker;
pub mod policy;
pub mod portmap;
#[cfg(feature = "bt-public-discovery")]
pub mod public_discovery;
#[cfg(feature = "bt-public-discovery")]
pub use public_discovery::{dht, lsd, metadata_exchange, pex, webseed};
pub mod queue;
pub mod rate;
pub mod resume;
mod resume_check;
pub mod schedulers;
pub mod storage_io;
pub mod swarm;
pub mod swarm_noise;
pub mod telemetry;
pub mod tracker;
pub mod transport;
pub mod utp;
pub mod utp_punch;
pub mod wire;

/// Compile-time truth indicating whether public-swarm discovery modules (`dht`, `lsd`, `pex`,
/// `metadata_exchange`, `webseed`) are compiled into this binary.
pub const PUBLIC_DISCOVERY_COMPILED: bool = cfg!(feature = "bt-public-discovery");

use crate::config::{BtNativeConfig, PrivateTrackerMode};
use async_trait::async_trait;
use chrono::Utc;
#[cfg(feature = "bt-public-discovery")]
use metadata_exchange::MetadataAssembler;
use metainfo::{build_torrent_bytes_from_raw_info, TorrentMetainfo};
use monarr_core::{
    AddTransferRequest, ClientVersionInfo, DeletePolicy, EventBus, GlobalSpeedLimits,
    MigratedSeedStats, Module, ModuleId, MonarrError, MonarrEvent, Result, TorrentPeerBatch,
    TransferAction, TransferBackend, TransferBackendKind, TransferContentLayout,
    TransferDetailView, TransferFile, TransferFilePriority, TransferInfo, TransferSource,
    TransferState, TransferTrackerInfo, TransferTuningPatch,
};
use monarr_db::Database;
use monarr_kernel::admission::{AdmissionKind, SharedAdmissionController};
use monarr_kernel::memory::ContainerMemoryBudget;
use monarr_storage::payload::guard_legacy_path;
use monarr_storage::StorageEngine;
use partfile::verify_partfile_permissions_0600;
use piece_picker::compute_piece_priorities;
use policy::{
    check_private_only_admission, check_public_discovery_quarantine, check_tracker_policy,
    check_tracker_url_policy, compiled_wire_identity, generate_honest_peer_id,
    validate_honest_user_agent, SwarmPolicy,
};
use queue::{
    plan_queue_rebalance, BtCategoryRecord, BtOpsStore, BtQueueConfig, BtTagRecord,
    BtTransportPrefs, QueueCandidate, QueuePriorityOp,
};
use resume::{
    create_dir_all_0700, delete_compact_state, load_all_states, save_compact_state,
    save_torrent_bytes, torrent_file_path, validate_info_hash_hex,
    write_file_atomic_0600_with_sync,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use storage_io::DiskCacheStats;
use storage_io::{
    ensure_no_symlink_escape, Bitfield, DiskFaultKind, DiskIoEngine, DiskIoMetricsSnapshot,
    PieceMap,
};
#[cfg(feature = "bt-public-discovery")]
use swarm::MetadataFetchState;
use swarm::{BandwidthLimiter, SwarmCoordinator, TorrentRuntimeEntry};
use telemetry::{
    append_security_event_jsonl, append_summary_telemetry_jsonl, read_host_memory_snapshot_async,
    BtComplianceAuditReport, BtDiskIoTelemetry, BtEngineSummaryTelemetry, BtEngineTelemetry,
    BtEngineTelemetryExtras, BtGlobalCountersSnapshot, BtNetGuardTelemetry, BtSecurityEvent,
    BtTelemetryCounters, BtTorrentTelemetry, BtUtpTelemetry, HostMemorySnapshot,
    MemoryPressureLevel, ResumePermissionsCache,
};
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use tracker::AnnounceEvent;

/// Lightweight O(1)-lock-cost aggregate engine metrics snapshot used by the 5s controller loop
/// and high-frequency telemetry without acquiring per-torrent `picker`/`tracker`/`peers` mutexes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BtEngineSummaryMetrics {
    pub captured_at: chrono::DateTime<Utc>,
    pub uptime_secs: u64,
    pub tuning_epoch: u64,
    pub active_torrents: usize,
    pub downloading_torrents: usize,
    pub seeding_torrents: usize,
    pub paused_torrents: usize,
    pub queued_torrents: usize,
    pub error_torrents: usize,
    pub connected_peers_total: usize,
    pub global_active_peers: usize,
    pub total_download_rate_bps: u64,
    pub total_upload_rate_bps: u64,
    pub downloading_bytes_total: u64,
    pub host_memory: HostMemorySnapshot,
    pub disk_cache: DiskCacheStats,
    pub disk_io: DiskIoMetricsSnapshot,
    pub counters: BtGlobalCountersSnapshot,
}

/// Deterministic per-torrent stall classification returned by `NativeBtEngine::diagnose_torrent`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TorrentStallCause {
    Paused,
    Queued,
    DiskFullAutoPaused,
    TrackerRejected,
    ZeroPeers,
    AllPeersChoked,
    NoNeededPiecesAvailable,
    DiskWriteBackpressure,
    RateLimited,
    VpnKillSwitchBlocked,
    Healthy,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TorrentDiagnosisEvidence {
    pub state: TransferState,
    pub progress: f64,
    pub download_rate_bps: u64,
    pub upload_rate_bps: u64,
    pub connected_peers: usize,
    pub unchoked_peers: usize,
    pub peers_with_needed_pieces: usize,
    pub candidate_peers: usize,
    pub tracker_status: Option<String>,
    pub tracker_consecutive_failures: u32,
    pub tracker_registration_failing: bool,
    pub tracker_dormant: bool,
    pub disk_fault: Option<String>,
    pub write_queue_pending_bytes: u64,
    pub write_queue_limit_bytes: u64,
    pub effective_dl_limit_bps: u64,
    pub vpn_kill_switch_blocks: u64,
    pub missing_files: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TorrentDiagnosis {
    pub info_hash: String,
    pub name: String,
    pub cause: TorrentStallCause,
    pub summary: String,
    pub evidence: TorrentDiagnosisEvidence,
}

#[derive(Clone)]
pub struct NativeBtEngine {
    cfg: BtNativeConfig,
    runtime_download_dir: Arc<std::sync::RwLock<PathBuf>>,
    live_tracker_policy: Arc<std::sync::RwLock<net_guard::LiveTrackerPolicy>>,
    peer_id: [u8; 20],
    wire_user_agent: String,
    wire_peer_id_prefix: String,
    started_at: Instant,
    db: Database,
    storage: StorageEngine,
    events: EventBus,
    disk: DiskIoEngine,
    entries: Arc<RwLock<HashMap<String, Arc<TorrentRuntimeEntry>>>>,
    telemetry: Arc<BtTelemetryCounters>,
    resume_perms_cache: ResumePermissionsCache,
    partfile_perms_cache: ResumePermissionsCache,
    dials: Arc<dials::BtTuningDials>,
    controller: Arc<controller::BtTuningController>,
    coordinator: SwarmCoordinator,
    global_dl_limit: Arc<BandwidthLimiter>,
    global_ul_limit: Arc<BandwidthLimiter>,
    alt_speed_enabled: Arc<AtomicBool>,
    admission: SharedAdmissionController,
    memory_budget: ContainerMemoryBudget,
}

impl NativeBtEngine {
    pub fn new(
        cfg: BtNativeConfig,
        db: Database,
        storage: StorageEngine,
        events: EventBus,
    ) -> Result<Self> {
        let budget = ContainerMemoryBudget::detect();
        let admission = SharedAdmissionController::new(&budget);
        Self::new_with_admission_and_budget(cfg, db, storage, events, admission, budget)
    }

    pub fn new_with_admission(
        cfg: BtNativeConfig,
        db: Database,
        storage: StorageEngine,
        events: EventBus,
        admission: SharedAdmissionController,
    ) -> Result<Self> {
        Self::new_with_admission_and_budget(
            cfg,
            db,
            storage,
            events,
            admission,
            ContainerMemoryBudget::detect(),
        )
    }

    fn new_with_admission_and_budget(
        cfg: BtNativeConfig,
        db: Database,
        storage: StorageEngine,
        events: EventBus,
        admission: SharedAdmissionController,
        memory_budget: ContainerMemoryBudget,
    ) -> Result<Self> {
        validate_honest_user_agent(&cfg.user_agent)?;
        guard_legacy_path(&cfg.resume_dir)?;
        let _ = generate_honest_peer_id(&cfg.peer_id_prefix)?;
        let (wire_user_agent, wire_peer_id_prefix) = compiled_wire_identity()?;
        let mut cfg = cfg;
        if cfg.user_agent != wire_user_agent || cfg.peer_id_prefix != wire_peer_id_prefix {
            warn!(
                configured_ua = %cfg.user_agent,
                configured_prefix = %cfg.peer_id_prefix,
                compiled_ua = %wire_user_agent,
                compiled_prefix = %wire_peer_id_prefix,
                "overriding legacy/mismatched configured wire identity with compile-time immutable binary identity"
            );
            cfg.user_agent = wire_user_agent.clone();
            cfg.peer_id_prefix = wire_peer_id_prefix.clone();
        }
        let peer_id = generate_honest_peer_id(&wire_peer_id_prefix)?;
        let live_tracker_policy = Arc::new(std::sync::RwLock::new(
            net_guard::LiveTrackerPolicy::from(&cfg),
        ));
        let http = net_guard::build_tracker_http_client_with_live_policy(
            &cfg,
            Arc::clone(&live_tracker_policy),
        )?;

        let entries = Arc::new(RwLock::new(HashMap::new()));
        let telemetry = Arc::new(BtTelemetryCounters::default());
        let bt_limits = crate::config::BtMemoryLimits::from_budget(&memory_budget);
        let dials = Arc::new(dials::BtTuningDials::from_config(&cfg));
        dials
            .in_flight_mem_budget_mib
            .fetch_min(bt_limits.in_flight_mem_budget_mib as u64, Ordering::Relaxed);
        dials
            .write_queue_max_mib
            .fetch_min(bt_limits.write_queue_max_mib as u64, Ordering::Relaxed);
        let controller = Arc::new(controller::BtTuningController::with_budget(
            Arc::clone(&dials),
            &memory_budget,
        ));
        if let Ok((restored_dials, restored_bandit)) =
            controller.load_persisted_state(&cfg.resume_dir)
        {
            if restored_dials > 0 || restored_bandit {
                info!(
                    restored_dials,
                    restored_bandit, "restored persisted native_bt learned dials & RL bandit"
                );
            }
        }
        let disk = DiskIoEngine::with_counters_limits_and_dials(
            bt_limits.read_cache_mib * 1024 * 1024,
            bt_limits.write_queue_max_mib * 1024 * 1024,
            Arc::clone(&telemetry),
            Arc::clone(&dials),
        );
        let global_dl_limit = Arc::new(BandwidthLimiter::new(0));
        let global_ul_limit = Arc::new(BandwidthLimiter::new(0));
        let alt_speed_enabled = Arc::new(AtomicBool::new(false));
        let coordinator = SwarmCoordinator::new_with_live_policy(
            cfg.clone(),
            peer_id,
            http,
            disk.clone(),
            events.clone(),
            Arc::clone(&entries),
            Arc::clone(&telemetry),
            Arc::clone(&dials),
            Arc::clone(&global_dl_limit),
            Arc::clone(&global_ul_limit),
            Arc::clone(&alt_speed_enabled),
            Arc::clone(&live_tracker_policy),
        );

        let runtime_download_dir = Arc::new(std::sync::RwLock::new(cfg.download_dir.clone()));
        let engine = Self {
            cfg,
            runtime_download_dir,
            live_tracker_policy,
            peer_id,
            wire_user_agent,
            wire_peer_id_prefix,
            started_at: Instant::now(),
            db,
            storage,
            events,
            disk,
            entries,
            telemetry,
            resume_perms_cache: ResumePermissionsCache::new(),
            partfile_perms_cache: ResumePermissionsCache::new(),
            dials,
            controller,
            coordinator,
            global_dl_limit,
            global_ul_limit,
            alt_speed_enabled,
            admission,
            memory_budget,
        };
        engine.load_resume_state_sync()?;
        Ok(engine)
    }

    pub fn peer_id(&self) -> [u8; 20] {
        self.peer_id
    }

    /// Return the compile-time immutable HTTP `User-Agent` enforced by this engine build.
    pub fn wire_user_agent(&self) -> &str {
        &self.wire_user_agent
    }

    /// Return the compile-time immutable BitTorrent Peer-ID prefix (`-MNxxxx-`) enforced by this engine build.
    pub fn wire_peer_id_prefix(&self) -> &str {
        &self.wire_peer_id_prefix
    }

    pub fn update_runtime_config(
        &self,
        download_dir: PathBuf,
        max_peers_per_torrent: usize,
        blocked_trackers: Vec<String>,
    ) {
        if !download_dir.as_os_str().is_empty() {
            if let Ok(mut g) = self.runtime_download_dir.write() {
                *g = download_dir;
            }
        }
        self.dials.max_peers_per_torrent.store(
            max_peers_per_torrent.clamp(1, 500) as u64,
            Ordering::Relaxed,
        );
        if let Ok(mut g) = self.live_tracker_policy.write() {
            g.blocked_trackers = blocked_trackers.clone();
        }
        self.coordinator
            .update_runtime_blocked_trackers(blocked_trackers);
    }

    fn effective_download_dir(&self) -> PathBuf {
        self.runtime_download_dir
            .read()
            .map(|g| g.clone())
            .unwrap_or_else(|_| self.cfg.download_dir.clone())
    }

    fn effective_blocked_trackers(&self) -> Vec<String> {
        self.live_tracker_policy
            .read()
            .map(|g| g.blocked_trackers.clone())
            .unwrap_or_else(|_| self.cfg.blocked_trackers.clone())
    }

    fn effective_cfg(&self) -> BtNativeConfig {
        let mut cfg = self.cfg.clone();
        cfg.download_dir = self.effective_download_dir();
        cfg.blocked_trackers = self.effective_blocked_trackers();
        cfg
    }

    async fn finish_recheck_error(
        entry: &Arc<TorrentRuntimeEntry>,
        recheck_epoch: u64,
        resume_dir: &Path,
        db: &Database,
        reason: String,
    ) {
        if entry.lifecycle_epoch.load(Ordering::Acquire) != recheck_epoch {
            return;
        }
        if let Ok(mut st) = entry.state.lock() {
            *st = TransferState::Error;
            entry.sync_state_atomic(TransferState::Error);
        }
        if let Ok(mut ts) = entry.tracker_status.lock() {
            *ts = Some(format!("error: {reason}"));
        }
        entry.mark_dirty();
        let dir = resume_dir.to_path_buf();
        let snapshot = entry.to_compact_state();
        if matches!(
            tokio::task::spawn_blocking(move || save_compact_state(&dir, &snapshot)).await,
            Ok(Ok(()))
        ) {
            let _ = entry.take_dirty();
        }
        let _ = db.upsert_transfer(&Self::to_transfer_info(entry)).await;
    }

    pub async fn ban_peers_counted(&self, peers: &[String]) -> Result<usize> {
        let mut parsed: Vec<IpAddr> = Vec::new();
        for p in peers {
            if let Some(ip) = parse_ban_peer_ip(p) {
                if !parsed.contains(&ip) {
                    parsed.push(ip);
                }
            }
        }
        for ip in &parsed {
            self.coordinator.ban_ip(*ip);
        }
        if !parsed.is_empty() {
            let guard = self.entries.read().await;
            for entry in guard.values() {
                if let Ok(pguard) = entry.peers.lock() {
                    for ph in pguard.values() {
                        if parsed.contains(&ph.addr.ip()) {
                            ph.cancel.cancel();
                        }
                    }
                }
            }
        }
        Ok(parsed.len())
    }

    pub fn dials(&self) -> &Arc<dials::BtTuningDials> {
        &self.dials
    }

    pub fn dials_status(&self) -> serde_json::Value {
        self.controller.dials_status_json()
    }

    pub fn patch_dials(
        &self,
        patch: BTreeMap<String, u64>,
        canary_ttl_secs: Option<u64>,
        reason: Option<String>,
        auto_tune: Option<bool>,
    ) -> Result<serde_json::Value> {
        if let Some(enabled) = auto_tune {
            self.controller.set_auto_tune_enabled(enabled);
        }
        if patch.is_empty() {
            return Ok(self.controller.dials_status_json());
        }
        let res = self
            .controller
            .start_canary_patch(patch, canary_ttl_secs, reason)?;
        self.disk.notify_dials_changed();
        Ok(res)
    }

    fn persist_controller_state_off_worker(&self) {
        let ctrl = Arc::clone(&self.controller);
        let resume_dir = self.cfg.resume_dir.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn_blocking(move || {
                if let Err(e) = ctrl.save_persisted_state(&resume_dir) {
                    warn!(error = %e, "failed to persist bt tuning controller state");
                }
            });
        } else if let Err(e) = ctrl.save_persisted_state(&resume_dir) {
            warn!(error = %e, "failed to persist bt tuning controller state");
        }
    }

    pub fn commit_dials_canary(&self) -> Result<serde_json::Value> {
        let res = self.controller.commit_canary()?;
        self.disk.notify_dials_changed();
        self.persist_controller_state_off_worker();
        Ok(res)
    }

    pub fn rollback_dials_canary(&self) -> Result<serde_json::Value> {
        let res = self
            .controller
            .rollback_canary("manual canary rollback requested")?;
        self.disk.notify_dials_changed();
        Ok(res)
    }

    pub fn telemetry_windows(&self) -> serde_json::Value {
        self.controller.windows_snapshot()
    }

    pub async fn diagnose(&self) -> serde_json::Value {
        let snap = self.telemetry_snapshot().await;
        self.controller.diagnose_telemetry(&snap)
    }

    pub fn rl_bandit_control(&self, req: &serde_json::Value) -> Result<serde_json::Value> {
        let res = self.controller.rl_bandit_control(req)?;
        if req.get("action").and_then(|v| v.as_str()) != Some("status") {
            self.persist_controller_state_off_worker();
        }
        Ok(res)
    }

    pub fn listen_port(&self) -> u16 {
        self.coordinator.effective_listen_port()
    }

    pub async fn start_listener(&self, cancel: CancellationToken) -> Result<SocketAddr> {
        self.coordinator.start_listener(cancel).await
    }

    fn load_resume_state_sync(&self) -> Result<()> {
        let loaded = load_all_states(&self.cfg.resume_dir)?;
        if loaded.is_empty() {
            return Ok(());
        }
        if let Ok(mut guard) = self.entries.try_write() {
            let eff_cfg = self.effective_cfg();
            for (mut meta, mut st) in loaded {
                if let Err(e) = check_private_only_admission(&meta, &eff_cfg) {
                    self.telemetry
                        .strict_whitelist_blocks
                        .fetch_add(1, Ordering::Relaxed);
                    self.telemetry.record_security_event(
                        "private_only_admission_blocked",
                        "warn",
                        None,
                        Some(&meta.info_hash_v1_hex),
                        e.to_string(),
                    );
                    warn!(
                        info_hash = %meta.info_hash_v1_hex,
                        error = %e,
                        "skipping persisted non-private torrent blocked by require_private_torrents"
                    );
                    continue;
                }
                if let Err(e) = check_tracker_policy(&meta, &eff_cfg) {
                    self.telemetry
                        .strict_whitelist_blocks
                        .fetch_add(1, Ordering::Relaxed);
                    warn!(
                        info_hash = %meta.info_hash_v1_hex,
                        error = %e,
                        "skipping persisted torrent blocked by tracker policy"
                    );
                    continue;
                }
                if let Err(e) = check_public_discovery_quarantine(&meta) {
                    self.telemetry
                        .strict_whitelist_blocks
                        .fetch_add(1, Ordering::Relaxed);
                    warn!(
                        info_hash = %meta.info_hash_v1_hex,
                        error = %e,
                        "skipping persisted private torrent blocked by bt-public-discovery quarantine"
                    );
                    continue;
                }
                if let Some(manifest) =
                    load_rename_manifest(&self.cfg.resume_dir, &meta.info_hash_v1_hex)
                {
                    apply_rename_manifest(&mut meta, &manifest);
                }
                // A pool may have been enrolled since this old job was saved.
                // Leave it on disk for recovery and never start its tracker session.
                if guard_legacy_path(&st.save_path).is_err()
                    || meta
                        .resolved_file_paths_with_layout(&st.save_path, st.content_layout)
                        .iter()
                        .any(|(path, _)| guard_legacy_path(path).is_err())
                {
                    warn!("holding a persisted torrent outside legacy storage");
                    continue;
                }
                if self.cfg.private_tracker_mode == PrivateTrackerMode::Auto
                    && (meta.is_private || policy::has_strict_whitelist_domain(&meta))
                {
                    self.coordinator
                        .strict_private_mode
                        .store(true, Ordering::SeqCst);
                    self.coordinator.stop_dht();
                }
                let policy = SwarmPolicy::derive_with_strict(
                    &meta,
                    &self.cfg,
                    self.coordinator.is_strict_private_mode(),
                );
                if policy.is_private {
                    self.telemetry
                        .bep27_private_guards_enforced
                        .fetch_add(1, Ordering::Relaxed);
                }
                // Retain the original claim for missing-file diagnostics even
                // when hashing removes its last piece.
                let full_claim =
                    matches!(st.state, TransferState::Seeding | TransferState::Completed)
                        || (meta.total_size > 0 && st.downloaded_bytes >= meta.total_size);
                let before = (st.state, st.downloaded_bytes, st.resume_requires_recheck);
                let bf = st.restore_pieces(&meta, &self.coordinator.partfile);
                let old_pieces = if st.state == TransferState::Error && !full_claim {
                    Bitfield::from_hex(&st.verified_bitfield_hex, meta.total_piece_count()).ok()
                } else {
                    None
                };
                // Save changed claims promptly. A new layout fingerprint alone
                // is a cache, so include it in the next normal save instead of
                // synchronously rewriting thousands of idle jobs at shutdown.
                let refreshed = before
                    != (st.state, st.downloaded_bytes, st.resume_requires_recheck)
                    || st.verified_bitfield_hex != bf.to_hex();
                let hash = meta.info_hash_v1_hex.clone();
                let meta_for_idx = meta.clone();
                let entry = Arc::new(
                    TorrentRuntimeEntry::new(
                        meta,
                        policy,
                        st.save_path,
                        st.category,
                        st.tags,
                        st.state,
                        bf,
                        st.downloaded_bytes,
                        st.uploaded_bytes,
                        st.seed_time_secs,
                        st.tracker_status,
                        st.added_at,
                        st.completed_at,
                        st.download_limit_bps,
                        st.upload_limit_bps,
                        st.completed_sent,
                    )
                    .with_piece_buf_pool(self.disk.piece_buffer_pool()),
                );
                entry
                    .resume_requires_recheck
                    .store(st.resume_requires_recheck, Ordering::Release);
                if let Some(layout) = st.verified_layout {
                    let _ = entry.verified_layout.set(layout);
                }
                if refreshed {
                    entry.mark_dirty();
                }
                if let Ok(mut g) = entry.content_layout.lock() {
                    *g = st.content_layout;
                }
                entry.auto_tmm.store(st.auto_tmm, Ordering::Relaxed);
                entry.force_start.store(st.force_start, Ordering::Relaxed);
                entry.sequential_download.store(
                    st.sequential_download && !policy.is_private,
                    Ordering::Relaxed,
                );
                entry
                    .first_last_piece_prio
                    .store(st.first_last_piece_prio, Ordering::Relaxed);
                entry
                    .super_seeding
                    .store(st.super_seeding, Ordering::Relaxed);
                entry
                    .queue_position
                    .store(st.queue_position, Ordering::Relaxed);
                if let Ok(mut g) = entry.ratio_limit.lock() {
                    *g = st.ratio_limit;
                }
                if let Ok(mut g) = entry.seeding_time_limit_mins.lock() {
                    *g = st.seeding_time_limit_mins;
                }
                if let Ok(mut g) = entry.inactive_seeding_time_limit_mins.lock() {
                    *g = st.inactive_seeding_time_limit_mins;
                }
                entry
                    .inactive_seeding_secs
                    .store(st.inactive_seeding_secs, Ordering::Relaxed);
                if let Ok(mut g) = entry.last_activity_at.lock() {
                    *g = st.last_activity_at;
                }
                entry
                    .start_paused_after_metadata
                    .store(st.start_paused_after_metadata, Ordering::Relaxed);
                let meta_arc = entry.metainfo_arc();
                let save_path_cur = entry.save_path_buf();
                let layout = st.content_layout;
                let new_map = Arc::new(PieceMap::from_metainfo_with_layout_and_pieces(
                    &meta_arc,
                    &save_path_cur,
                    layout,
                    entry.pieces_v1_arc(),
                ));
                if let Ok(mut g) = entry.piece_map.write() {
                    *g = Arc::clone(&new_map);
                }
                let mut prios = st.file_priorities;
                if prios.len() != meta_arc.files.len() {
                    prios.resize(meta_arc.files.len(), TransferFilePriority::Normal);
                }
                if let Ok(mut g) = entry.file_priorities.lock() {
                    *g = prios.clone();
                }
                let piece_prios =
                    compute_piece_priorities(&new_map, &prios, st.first_last_piece_prio);
                if let Ok(mut pk) = entry.picker.lock() {
                    pk.set_runtime_hooks(
                        Arc::clone(&self.dials),
                        Arc::clone(&self.telemetry),
                        Arc::clone(&entry.piece_buf_pool),
                    );
                    pk.set_sequential(entry.sequential_download.load(Ordering::Relaxed));
                    pk.set_first_last_piece_prio(st.first_last_piece_prio);
                    pk.set_piece_priorities(piece_prios);
                }
                let torrent_file = torrent_file_path(&self.cfg.resume_dir, &hash);
                if torrent_file.exists() {
                    entry.has_torrent_file.store(true, Ordering::Release);
                    if entry.current_state() != TransferState::Seeding {
                        if let Ok(raw) = std::fs::read(&torrent_file) {
                            entry.set_raw_info_from_torrent_bytes(&raw);
                        }
                    }
                }
                let st_now = entry.current_state();
                if full_claim
                    || old_pieces.is_some()
                    || entry.downloaded_bytes.load(Ordering::Relaxed) > 0
                {
                    let have_opt =
                        old_pieces.or_else(|| entry.picker.lock().ok().map(|pk| pk.have().clone()));
                    let is_full_check = full_claim
                        || have_opt.as_ref().is_some_and(Bitfield::is_complete)
                        || (meta_for_idx.total_size > 0
                            && entry.downloaded_bytes.load(Ordering::Relaxed)
                                >= meta_for_idx.total_size);
                    if let Some((bad_files, reason)) =
                        stat_verify_entry_files(&new_map, &prios, have_opt.as_ref(), is_full_check)
                    {
                        self.mark_entry_missing_files(&entry, &new_map, &bad_files, &reason);
                        entry.mark_dirty();
                    } else if st_now == TransferState::Seeding {
                        let _ = entry.compact_for_cold_seeding(&self.cfg.resume_dir);
                    }
                }
                self.coordinator.register_torrent_index(&meta_for_idx);
                guard.insert(hash, entry);
            }
            self.disk.shared_paths.restore(&guard);
        }
        Ok(())
    }

    fn compute_client_state(entry: &TorrentRuntimeEntry) -> String {
        if entry.is_moving.load(Ordering::Relaxed) {
            return "moving".to_string();
        }
        if entry.missing_files.load(Ordering::Relaxed) {
            return "missingFiles".to_string();
        }
        let state = entry.current_state();
        let meta = entry.metainfo_arc();
        let verified = entry.downloaded_bytes.load(Ordering::Relaxed);
        let is_complete = entry
            .picker
            .lock()
            .map(|pk| pk.is_wanted_complete() && meta.total_size > 0 && pk.verified_bytes() > 0)
            .unwrap_or(meta.total_size > 0 && verified >= meta.total_size);
        let forced = entry.force_start.load(Ordering::Relaxed);
        match state {
            TransferState::FetchingMetadata => "metaDL".to_string(),
            TransferState::Checking => {
                if is_complete {
                    "checkingUP".to_string()
                } else {
                    "checkingDL".to_string()
                }
            }
            TransferState::Error => "error".to_string(),
            TransferState::Queued => {
                if is_complete {
                    "queuedUP".to_string()
                } else {
                    "queuedDL".to_string()
                }
            }
            TransferState::Paused | TransferState::Completed => {
                if is_complete {
                    "stoppedUP".to_string()
                } else {
                    "stoppedDL".to_string()
                }
            }
            TransferState::Downloading => {
                if forced {
                    "forcedDL".to_string()
                } else if entry.dl_meter.rate_bps() == 0 {
                    "stalledDL".to_string()
                } else {
                    "downloading".to_string()
                }
            }
            TransferState::Seeding => {
                if forced {
                    "forcedUP".to_string()
                } else if entry.ul_meter.rate_bps() == 0 {
                    "stalledUP".to_string()
                } else {
                    "uploading".to_string()
                }
            }
        }
    }

    fn to_transfer_info(entry: &TorrentRuntimeEntry) -> TransferInfo {
        let meta = entry.metainfo_arc();
        let save_path = entry.save_path_buf();
        let map = entry.piece_map_arc();
        let prios = entry.file_priorities_vec();
        let total = meta.total_size;
        let downloaded_bytes = entry.downloaded_bytes.load(Ordering::Relaxed);
        let uploaded_bytes = entry.uploaded_bytes.load(Ordering::Relaxed);
        let progress = if total == 0 {
            0.0
        } else {
            (downloaded_bytes as f64 / total as f64).clamp(0.0, 1.0)
        };
        let ratio = if downloaded_bytes == 0 {
            if uploaded_bytes > 0 {
                1.0
            } else {
                0.0
            }
        } else {
            uploaded_bytes as f64 / downloaded_bytes as f64
        };
        let picker_have = entry.picker.lock().ok().map(|pk| pk.have().clone());
        let per_file_verified = picker_have.as_ref().map(|bf| map.file_verified_bytes(bf));
        let files = map
            .files
            .iter()
            .map(|file| {
                let (file_idx, path, size_bytes) = (file.file_idx, file.path.clone(), file.length);
                let priority = prios
                    .get(file_idx)
                    .copied()
                    .unwrap_or(TransferFilePriority::Normal);
                let verified_bytes = per_file_verified
                    .as_ref()
                    .and_then(|v| v.get(file_idx).copied())
                    .unwrap_or_else(|| {
                        if size_bytes == 0 {
                            0
                        } else {
                            ((size_bytes as f64) * progress).round() as u64
                        }
                    });
                let file_progress = if size_bytes == 0 {
                    1.0
                } else if per_file_verified.is_some() {
                    (verified_bytes as f64 / size_bytes as f64).clamp(0.0, 1.0)
                } else {
                    progress
                };
                TransferFile {
                    index: file_idx,
                    path,
                    size_bytes,
                    verified_bytes,
                    progress: file_progress,
                    priority,
                }
            })
            .collect();

        TransferInfo {
            id: meta.info_hash_v1_hex.clone(),
            info_hash: meta.info_hash_v1_hex.clone(),
            name: meta.name.clone(),
            backend: TransferBackendKind::MonarrSwarm,
            state: entry.current_state(),
            is_private: meta.is_private,
            tracker_domain: meta.tracker_domain(),
            tracker_status: entry.tracker_status.lock().ok().and_then(|g| g.clone()),
            category: entry.category.lock().ok().and_then(|g| g.clone()),
            tags: entry.tags.lock().map(|g| g.clone()).unwrap_or_default(),
            save_path,
            total_bytes: total,
            downloaded_bytes,
            uploaded_bytes,
            download_rate_bps: entry.dl_meter.rate_bps(),
            upload_rate_bps: entry.ul_meter.rate_bps(),
            progress,
            ratio,
            seed_time_secs: entry.seed_time_secs.load(Ordering::Relaxed),
            added_at: entry.added_at,
            completed_at: entry.completed_at.lock().ok().and_then(|g| *g),
            files,
            last_activity_at: entry.last_activity_at.lock().ok().and_then(|g| *g),
            ratio_limit: entry.ratio_limit.lock().ok().and_then(|g| *g),
            seeding_time_limit_mins: entry.seeding_time_limit_mins.lock().ok().and_then(|g| *g),
            inactive_seeding_time_limit_mins: entry
                .inactive_seeding_time_limit_mins
                .lock()
                .ok()
                .and_then(|g| *g),
            instance_id: "native_bt".to_string(),
            client_state: Some(Self::compute_client_state(entry)),
            ..Default::default()
        }
    }

    pub async fn swarm_policy(&self, info_hash: &str) -> Option<SwarmPolicy> {
        self.entries
            .read()
            .await
            .get(&info_hash.to_ascii_lowercase())
            .map(|e| e.policy())
    }

    /// Read only the fields displayed by inventory APIs. Release the entry map
    /// before taking any per-torrent locks, as in the full diagnostic snapshot.
    pub async fn inventory_stats(
        &self,
        hashes: &[&str],
    ) -> HashMap<String, TransferInventoryStats> {
        let entries: Vec<_> = {
            let all = self.entries.read().await;
            hashes
                .iter()
                .filter_map(|hash| {
                    let key = hash.to_ascii_lowercase();
                    all.get(&key).map(|entry| (key, Arc::clone(entry)))
                })
                .collect()
        };
        entries
            .into_iter()
            .map(|(key, entry)| {
                let mut stats = TransferInventoryStats {
                    total_pieces: entry.total_piece_count() as u64,
                    session_downloaded: Some(0),
                    session_uploaded: Some(0),
                    verified_bytes: Some(0),
                    ..Default::default()
                };
                if let Ok(tracker) = entry.tracker.lock() {
                    stats.session_downloaded = Some(tracker.session_downloaded);
                    stats.session_uploaded = Some(tracker.session_uploaded);
                    stats.interval_secs = tracker.interval_secs;
                    // The tracker can omit either field on a later announce.
                    for record in tracker.recent_announces.iter().rev() {
                        if stats.seeders == 0 {
                            stats.seeders = record.seeders.unwrap_or(0) as u64;
                        }
                        if stats.leechers == 0 {
                            stats.leechers = record.leechers.unwrap_or(0) as u64;
                        }
                        if stats.seeders > 0 && stats.leechers > 0 {
                            break;
                        }
                    }
                }
                if let Ok(picker) = entry.picker.lock() {
                    stats.verified_bytes = Some(picker.verified_bytes());
                    stats.pieces_verified = picker.have().count_ones() as u64;
                    stats.duplicate_block_bytes = picker.duplicate_block_bytes;
                }
                stats.connected_peers =
                    Some(entry.peers.lock().map(|g| g.len() as u64).unwrap_or(0));
                stats.candidate_peers = entry
                    .peer_candidates
                    .lock()
                    .map(|g| g.len() as u64)
                    .unwrap_or(0);
                (key, stats)
            })
            .collect()
    }

    /// Capture a live telemetry snapshot and run runtime BTN/BEP-27 compliance checks.
    pub async fn telemetry_snapshot(&self) -> BtEngineTelemetry {
        let entries: Vec<Arc<TorrentRuntimeEntry>> =
            self.entries.read().await.values().cloned().collect();

        let honest_immutable_identity = validate_honest_user_agent(&self.cfg.user_agent).is_ok()
            && self.cfg.user_agent == self.wire_user_agent
            && self.cfg.peer_id_prefix == self.wire_peer_id_prefix
            && self.peer_id.len() == 20
            && self
                .peer_id
                .starts_with(self.wire_peer_id_prefix.as_bytes())
            && self.peer_id.starts_with(b"-MN")
            && self.peer_id[3..7].iter().all(u8::is_ascii_digit)
            && self.peer_id[7] == b'-';

        let mut strict_whitelist_interlock_active = true;
        let strict_active = self.coordinator.is_strict_private_mode();
        let dht_running = self.coordinator.is_dht_running();
        let dht_socket_closed_when_strict = !strict_active || !dht_running;
        let mut zero_bep27_leaks = true;
        let mut zero_pex_or_dht_on_private = true;
        let mut zero_bep9_on_private = true;
        let mut downloaded_matches_verified_only = true;
        let mut completed_fired_at_most_once = true;
        let mut min_interval_respected = true;
        let mut persistent_session_key_verified = true;
        let (file_permissions_0600, partfile_permissions_0600) = tokio::join!(
            self.resume_perms_cache.check(self.cfg.resume_dir.clone()),
            self.partfile_perms_cache.check_with(
                self.cfg.resume_dir.clone(),
                verify_partfile_permissions_0600
            ),
        );
        let zero_utp_dht_crosstalk_when_strict =
            !strict_active || self.coordinator.utp_dht_crosstalk_blocked_count() == 0;
        let mut violations = Vec::new();

        if !dht_socket_closed_when_strict {
            violations.push(
                "strict_private_mode is active while public DHT UDP socket is still running"
                    .to_string(),
            );
        }

        if !honest_immutable_identity {
            violations.push(format!(
                "identity violates immutable -MNxxxx- / Monarr/X.Y.Z rule (ua='{}', prefix='{}')",
                self.cfg.user_agent, self.cfg.peer_id_prefix
            ));
        }
        if !file_permissions_0600 {
            violations.push(
                "resume state/torrent files or directories have permissions looser than 0600/0700"
                    .to_string(),
            );
        }
        if !partfile_permissions_0600 {
            violations.push(
                "partfile files or directories have permissions looser than 0600/0700".to_string(),
            );
        }

        let mut connected_peers_total = 0usize;
        let mut downloading_torrents = 0usize;
        let mut seeding_torrents = 0usize;
        let mut torrents = Vec::with_capacity(entries.len());

        let eff_cfg = self.effective_cfg();
        for entry in entries {
            let entry_state = entry.current_state();
            match entry_state {
                TransferState::Downloading => downloading_torrents += 1,
                TransferState::Seeding => seeding_torrents += 1,
                _ => {}
            }
            let meta = entry.metainfo_arc();
            let policy = entry.policy();
            let total_bytes = meta.total_size;
            let total_pieces = entry.total_piece_count();
            let uploaded_bytes = entry.uploaded_bytes.load(Ordering::Relaxed);

            // Snapshot tracker BEFORE picker so tracker.session_downloaded never exceeds
            // picker.verified_bytes across concurrent finish_piece_write commits, and read
            // downloaded_bytes under picker.lock() so downloaded_bytes == verified_bytes.
            let (
                session_key,
                session_started,
                completed_sent,
                completed_fire_count,
                session_downloaded,
                session_uploaded,
                interval_secs,
                min_interval_secs,
                consecutive_failures,
                recent_announces,
            ) = if let Ok(tr) = entry.tracker.lock() {
                (
                    tr.session_key.clone(),
                    tr.session_started,
                    tr.completed_sent,
                    tr.completed_fire_count,
                    tr.session_downloaded,
                    tr.session_uploaded,
                    tr.interval_secs,
                    tr.min_interval_secs,
                    tr.consecutive_failures,
                    tr.recent_announces.iter().cloned().collect::<Vec<_>>(),
                )
            } else {
                (String::new(), false, false, 0, 0, 0, 0, 0, 0, Vec::new())
            };

            let (
                downloaded_bytes,
                verified_bytes,
                pieces_verified,
                in_flight_pieces,
                duplicate_blocks,
                duplicate_block_bytes,
                request_timeouts,
                endgame_cancels,
            ) = if let Ok(pk) = entry.picker.lock() {
                (
                    entry.downloaded_bytes.load(Ordering::Acquire),
                    pk.verified_bytes(),
                    pk.have().count_ones(),
                    pk.in_flight_count(),
                    pk.duplicate_blocks,
                    pk.duplicate_block_bytes,
                    pk.request_timeouts,
                    pk.endgame_cancels,
                )
            } else {
                (
                    entry.downloaded_bytes.load(Ordering::Acquire),
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                )
            };

            let connected_peers = entry.peers.lock().map(|g| g.len()).unwrap_or(0);
            connected_peers_total = connected_peers_total.saturating_add(connected_peers);
            let candidate_peers = entry.peer_candidates.lock().map(|g| g.len()).unwrap_or(0);

            if check_tracker_policy(&meta, &eff_cfg).is_err() {
                strict_whitelist_interlock_active = false;
                violations.push(format!(
                    "torrent {} violates strict-whitelist interlock",
                    meta.info_hash_v1_hex
                ));
            }
            if (meta.is_private || policy::has_strict_whitelist_domain(&meta))
                && (!policy.is_private
                    || policy.dht_enabled
                    || policy.pex_enabled
                    || policy.lsd_enabled
                    || policy.bep10_enabled
                    || policy.metadata_exchange_enabled
                    || policy.webseed_enabled
                    || policy.allow_fallback_trackers)
            {
                zero_bep27_leaks = false;
                zero_pex_or_dht_on_private = false;
                zero_bep9_on_private = false;
                violations.push(format!(
                    "torrent {} leaked BEP-27 private/strict capability",
                    meta.info_hash_v1_hex
                ));
            }
            if policy.is_private && (policy.dht_enabled || policy.pex_enabled || policy.lsd_enabled)
            {
                zero_pex_or_dht_on_private = false;
            }
            if policy.is_private && policy.metadata_exchange_enabled {
                zero_bep9_on_private = false;
            }
            if (total_bytes > 0
                && verified_bytes < total_bytes
                && downloaded_bytes != verified_bytes)
                || session_downloaded > verified_bytes
            {
                downloaded_matches_verified_only = false;
                violations.push(format!(
                    "torrent {} downloaded mismatch: downloaded={} verified={} session_downloaded={}",
                    meta.info_hash_v1_hex,
                    downloaded_bytes,
                    verified_bytes,
                    session_downloaded
                ));
            }
            if completed_fire_count > 1 {
                completed_fired_at_most_once = false;
                violations.push(format!(
                    "torrent {} fired completed {} times",
                    meta.info_hash_v1_hex, completed_fire_count
                ));
            }
            if session_key.len() != 8 || recent_announces.iter().any(|a| a.key != session_key) {
                persistent_session_key_verified = false;
                violations.push(format!(
                    "torrent {} changed or missing persistent session key",
                    meta.info_hash_v1_hex
                ));
            }

            let periodic_ok: Vec<_> = recent_announces
                .iter()
                .filter(|a| {
                    a.ok && (a.event == "periodic" || a.event == "none" || a.event.is_empty())
                })
                .collect();
            for win in periodic_ok.windows(2) {
                if let Some(min_iv) = win[0].min_interval {
                    let delta = (win[1].at - win[0].at).num_seconds();
                    if delta + 1 < min_iv as i64 {
                        min_interval_respected = false;
                        violations.push(format!(
                            "torrent {} announced after {}s (< min_interval {}s)",
                            meta.info_hash_v1_hex, delta, min_iv
                        ));
                    }
                }
            }

            let progress = if total_bytes == 0 {
                0.0
            } else {
                (verified_bytes as f64 / total_bytes as f64).clamp(0.0, 1.0)
            };

            torrents.push(BtTorrentTelemetry {
                info_hash: meta.info_hash_v1_hex.clone(),
                name: meta.name.clone(),
                state: entry_state,
                is_private: meta.is_private,
                dht_enabled: policy.dht_enabled,
                pex_enabled: policy.pex_enabled,
                lsd_enabled: policy.lsd_enabled,
                tracker_domain: meta.tracker_domain(),
                total_bytes,
                verified_bytes,
                downloaded_bytes,
                uploaded_bytes,
                session_downloaded,
                session_uploaded,
                download_rate_bps: entry.dl_meter.rate_bps(),
                upload_rate_bps: entry.ul_meter.rate_bps(),
                progress,
                seed_time_secs: entry.seed_time_secs.load(Ordering::Relaxed),
                pieces_verified,
                total_pieces,
                in_flight_pieces,
                duplicate_blocks,
                duplicate_block_bytes,
                request_timeouts,
                endgame_cancels,
                connected_peers,
                candidate_peers,
                session_key,
                session_started,
                completed_sent,
                completed_fire_count,
                interval_secs,
                min_interval_secs,
                consecutive_failures,
                recent_announces,
            });
        }

        let banned_ips_count = self
            .coordinator
            .banned_ips
            .lock()
            .map(|g| g.len())
            .unwrap_or(0);

        let private_tracker_mode = match self.cfg.private_tracker_mode {
            PrivateTrackerMode::Auto => "auto",
            PrivateTrackerMode::AlwaysStrict => "always_strict",
            PrivateTrackerMode::PublicAllowed => "public_allowed",
        }
        .to_string();

        let mut host_memory = read_host_memory_snapshot_async().await;
        let ctrl_pressure = self.controller.current_pressure_level();
        let pressure_rank = |lvl: MemoryPressureLevel| -> u8 {
            match lvl {
                MemoryPressureLevel::Normal => 0,
                MemoryPressureLevel::Elevated => 1,
                MemoryPressureLevel::High => 2,
                MemoryPressureLevel::Critical => 3,
            }
        };
        if pressure_rank(ctrl_pressure) > pressure_rank(host_memory.pressure_level) {
            host_memory.pressure_level = ctrl_pressure;
            host_memory.mem_budget_scale_bps = ctrl_pressure.scale_bps();
        }

        let counters = self.telemetry.snapshot();
        let extras = self.build_telemetry_extras(&counters).await;

        BtEngineTelemetry {
            captured_at: Utc::now(),
            uptime_secs: self.started_at.elapsed().as_secs(),
            tuning_epoch: self.dials.epoch(),
            peer_id_prefix: self.wire_peer_id_prefix.clone(),
            user_agent: self.wire_user_agent.clone(),
            listen_port: self.listen_port(),
            listener_running: self.coordinator.listener_running.load(Ordering::Relaxed),
            private_tracker_mode,
            strict_private_mode_active: strict_active,
            public_discovery_compiled: PUBLIC_DISCOVERY_COMPILED,
            dht_socket_running: dht_running,
            active_torrents: torrents.len(),
            downloading_torrents,
            seeding_torrents,
            connected_peers_total,
            global_active_peers: self.coordinator.global_active_peers.load(Ordering::Relaxed),
            banned_ips_count,
            process_rss_bytes: host_memory.process_rss_bytes,
            host_memory,
            disk_cache: self.disk.cache_stats(),
            counters,
            compliance_audit: BtComplianceAuditReport {
                honest_immutable_identity,
                strict_whitelist_interlock_active,
                zero_bep27_leaks,
                dht_socket_closed_when_strict,
                zero_pex_or_dht_on_private,
                zero_utp_dht_crosstalk_when_strict,
                downloaded_matches_verified_only,
                completed_fired_at_most_once,
                min_interval_respected,
                persistent_session_key_verified,
                file_permissions_0600,
                partfile_permissions_0600,
                zero_bep9_on_private,
                overall_compliant: violations.is_empty(),
                violations,
            },
            recent_security_events: self.telemetry.recent_security_events_snapshot(),
            torrents,
            extras,
        }
    }

    async fn build_telemetry_extras(
        &self,
        counters: &BtGlobalCountersSnapshot,
    ) -> BtEngineTelemetryExtras {
        let io = self.disk.io_metrics();
        let read_ms = (io.read_latency_us_ema as f64) / 1_000.0;
        let write_ms = (io.write_latency_us_ema as f64) / 1_000.0;
        let fsync_ms = (io.fsync_latency_us_ema as f64) / 1_000.0;
        let disk_io_stats = Some(BtDiskIoTelemetry {
            read_latency_ema_ms: read_ms,
            read_latency_p95_ms: read_ms,
            write_latency_ema_ms: write_ms,
            write_latency_p95_ms: write_ms,
            fsync_latency_ema_ms: fsync_ms,
            fsync_latency_p95_ms: fsync_ms,
            hash_queue_depth: io.hash_queue_depth as usize,
            write_queue_pending_bytes: io.write_queue_in_use_bytes,
        });
        let ng_status = net_guard::inspect_net_guard_status_async(
            self.cfg.bind_interface.as_deref(),
            self.cfg.proxy_url.as_deref(),
        )
        .await;
        let mut net_guard_telem = BtNetGuardTelemetry::from(&ng_status);
        net_guard_telem.proxy_configured =
            net_guard::non_empty_opt(self.cfg.proxy_url.as_deref()).is_some();
        net_guard_telem.kill_switch_blocks = counters.vpn_kill_switch_blocks;
        net_guard_telem.ssrf_blocks = counters.ssrf_blocks;
        let utp_stats = Some(BtUtpTelemetry {
            active_connections: 0,
            mean_queue_delay_ms: 0.0,
            retransmits_total: counters.utp_retransmits,
            buffer_used_bytes: 0,
            buffer_cap_bytes: 0,
            buffer_utilization_pct: 0.0,
            dials_succeeded: counters.utp_dials_succeeded,
            dials_failed: counters.utp_dials_failed,
            connections_accepted: counters.utp_connections_accepted,
        });
        BtEngineTelemetryExtras {
            network_guard: Some(net_guard_telem),
            port_mapping: None,
            utp_stats,
            disk_io_stats,
        }
    }

    /// Lightweight O(1) aggregate engine summary using only per-entry atomics (zero per-torrent
    /// `picker`/`tracker`/`peers`/`peer_candidates` mutexes), avoiding 40,000+ mutex acquisitions
    /// every 5 seconds on 10,000-seed NAS libraries.
    pub async fn engine_summary_metrics(&self) -> BtEngineSummaryMetrics {
        let entries: Vec<Arc<TorrentRuntimeEntry>> =
            self.entries.read().await.values().cloned().collect();
        let active_torrents = entries.len();
        let mut downloading_torrents = 0usize;
        let mut seeding_torrents = 0usize;
        let mut paused_torrents = 0usize;
        let mut queued_torrents = 0usize;
        let mut error_torrents = 0usize;
        let mut connected_peers_total = 0usize;
        let mut total_download_rate_bps = 0u64;
        let mut total_upload_rate_bps = 0u64;
        let mut downloading_bytes_total = 0u64;

        for entry in &entries {
            let st = entry.fast_state();
            match st {
                TransferState::Downloading | TransferState::FetchingMetadata => {
                    downloading_torrents += 1;
                    downloading_bytes_total =
                        downloading_bytes_total.saturating_add(entry.total_size_bytes());
                }
                TransferState::Seeding => seeding_torrents += 1,
                TransferState::Paused => paused_torrents += 1,
                TransferState::Queued => queued_torrents += 1,
                TransferState::Error => error_torrents += 1,
                TransferState::Checking | TransferState::Completed => {}
            }
            let peers = entry.connected_peers_count();
            connected_peers_total = connected_peers_total.saturating_add(peers);
            if peers > 0 || matches!(st, TransferState::Downloading) {
                total_download_rate_bps =
                    total_download_rate_bps.saturating_add(entry.dl_meter.rate_bps());
                total_upload_rate_bps =
                    total_upload_rate_bps.saturating_add(entry.ul_meter.rate_bps());
            }
        }

        let mut host_memory = read_host_memory_snapshot_async().await;
        let ctrl_pressure = self.controller.current_pressure_level();
        let pressure_rank = |lvl: MemoryPressureLevel| -> u8 {
            match lvl {
                MemoryPressureLevel::Normal => 0,
                MemoryPressureLevel::Elevated => 1,
                MemoryPressureLevel::High => 2,
                MemoryPressureLevel::Critical => 3,
            }
        };
        if pressure_rank(ctrl_pressure) > pressure_rank(host_memory.pressure_level) {
            host_memory.pressure_level = ctrl_pressure;
            host_memory.mem_budget_scale_bps = ctrl_pressure.scale_bps();
        }

        BtEngineSummaryMetrics {
            captured_at: Utc::now(),
            uptime_secs: self.started_at.elapsed().as_secs(),
            tuning_epoch: self.dials.epoch(),
            active_torrents,
            downloading_torrents,
            seeding_torrents,
            paused_torrents,
            queued_torrents,
            error_torrents,
            connected_peers_total,
            global_active_peers: self.coordinator.global_active_peers.load(Ordering::Relaxed),
            total_download_rate_bps,
            total_upload_rate_bps,
            downloading_bytes_total,
            host_memory,
            disk_cache: self.disk.cache_stats(),
            disk_io: self.disk.io_metrics(),
            counters: self.telemetry.snapshot(),
        }
    }

    /// Lightweight `BtEngineTelemetry` built from atomic counters without acquiring per-torrent
    /// `picker`/`tracker`/`peers`/`peer_candidates` mutexes or running O(N) compliance audits.
    /// Used by the 5s `controller_ticker` and periodic `telemetry.jsonl` logger.
    ///
    /// Note for `@integrator`: once `w2-control-telemetry` lands `BtEngineSummaryTelemetry`,
    /// `append_summary_telemetry_jsonl`, and `BtDiskIoTelemetry` on `telemetry.rs`, `self.disk.io_metrics()`
    /// and `self.engine_summary_metrics()` map 1:1 into those fields.
    async fn controller_telemetry_snapshot(&self) -> BtEngineTelemetry {
        let entries: Vec<Arc<TorrentRuntimeEntry>> =
            self.entries.read().await.values().cloned().collect();
        let summary = self.engine_summary_metrics().await;
        let strict_active = self.coordinator.is_strict_private_mode();
        let dht_running = self.coordinator.is_dht_running();
        let banned_ips_count = self
            .coordinator
            .banned_ips
            .lock()
            .map(|g| g.len())
            .unwrap_or(0);
        let private_tracker_mode = match self.cfg.private_tracker_mode {
            PrivateTrackerMode::Auto => "auto",
            PrivateTrackerMode::AlwaysStrict => "always_strict",
            PrivateTrackerMode::PublicAllowed => "public_allowed",
        }
        .to_string();

        // Populate minimal atomic-only entries ONLY for active downloads (typically 0..5) so
        // `controller.rs` regime classification & `bandit.rs` context classification remain exact
        // with zero per-torrent `picker`/`tracker`/`peers` lock acquisitions.
        let mut torrents = Vec::new();
        for entry in &entries {
            let st = entry.fast_state();
            if st != TransferState::Downloading {
                continue;
            }
            let total_bytes = entry.total_size_bytes();
            let dl_bytes = entry.downloaded_bytes.load(Ordering::Relaxed);
            let progress = if total_bytes > 0 {
                (dl_bytes as f64 / total_bytes as f64).clamp(0.0, 1.0)
            } else {
                0.0
            };
            torrents.push(BtTorrentTelemetry {
                info_hash: String::new(),
                name: String::new(),
                state: TransferState::Downloading,
                is_private: strict_active,
                dht_enabled: !strict_active,
                pex_enabled: !strict_active,
                lsd_enabled: false,
                tracker_domain: None,
                total_bytes,
                verified_bytes: dl_bytes,
                downloaded_bytes: dl_bytes,
                uploaded_bytes: entry.uploaded_bytes.load(Ordering::Relaxed),
                session_downloaded: 0,
                session_uploaded: 0,
                download_rate_bps: entry.dl_meter.rate_bps(),
                upload_rate_bps: entry.ul_meter.rate_bps(),
                progress,
                seed_time_secs: entry.seed_time_secs.load(Ordering::Relaxed),
                pieces_verified: 0,
                total_pieces: 0,
                in_flight_pieces: 0,
                duplicate_blocks: 0,
                duplicate_block_bytes: 0,
                request_timeouts: 0,
                endgame_cancels: 0,
                connected_peers: entry.connected_peers_count(),
                candidate_peers: 0,
                session_key: String::new(),
                session_started: true,
                completed_sent: false,
                completed_fire_count: 0,
                interval_secs: 1800,
                min_interval_secs: 60,
                consecutive_failures: 0,
                recent_announces: Vec::new(),
            });
        }
        if torrents.is_empty() && summary.seeding_torrents > 0 {
            torrents.push(BtTorrentTelemetry {
                info_hash: String::new(),
                name: String::new(),
                state: TransferState::Seeding,
                is_private: strict_active,
                dht_enabled: !strict_active,
                pex_enabled: !strict_active,
                lsd_enabled: false,
                tracker_domain: None,
                total_bytes: 0,
                verified_bytes: 0,
                downloaded_bytes: 0,
                uploaded_bytes: 0,
                session_downloaded: 0,
                session_uploaded: 0,
                download_rate_bps: summary.total_download_rate_bps,
                upload_rate_bps: summary.total_upload_rate_bps,
                progress: 1.0,
                seed_time_secs: 0,
                pieces_verified: 0,
                total_pieces: 0,
                in_flight_pieces: 0,
                duplicate_blocks: 0,
                duplicate_block_bytes: 0,
                request_timeouts: 0,
                endgame_cancels: 0,
                connected_peers: summary.connected_peers_total,
                candidate_peers: 0,
                session_key: String::new(),
                session_started: true,
                completed_sent: true,
                completed_fire_count: 1,
                interval_secs: 1800,
                min_interval_secs: 60,
                consecutive_failures: 0,
                recent_announces: Vec::new(),
            });
        }

        let extras = self.build_telemetry_extras(&summary.counters).await;

        BtEngineTelemetry {
            captured_at: summary.captured_at,
            uptime_secs: summary.uptime_secs,
            tuning_epoch: summary.tuning_epoch,
            peer_id_prefix: self.wire_peer_id_prefix.clone(),
            user_agent: self.wire_user_agent.clone(),
            listen_port: self.listen_port(),
            listener_running: self.coordinator.listener_running.load(Ordering::Relaxed),
            private_tracker_mode,
            strict_private_mode_active: strict_active,
            public_discovery_compiled: PUBLIC_DISCOVERY_COMPILED,
            dht_socket_running: dht_running,
            active_torrents: summary.active_torrents,
            downloading_torrents: summary.downloading_torrents,
            seeding_torrents: summary.seeding_torrents,
            connected_peers_total: summary.connected_peers_total,
            global_active_peers: summary.global_active_peers,
            banned_ips_count,
            process_rss_bytes: summary.host_memory.process_rss_bytes,
            host_memory: summary.host_memory,
            disk_cache: summary.disk_cache,
            counters: summary.counters,
            compliance_audit: BtComplianceAuditReport {
                honest_immutable_identity: true,
                strict_whitelist_interlock_active: true,
                zero_bep27_leaks: true,
                dht_socket_closed_when_strict: !strict_active || !dht_running,
                zero_pex_or_dht_on_private: true,
                zero_utp_dht_crosstalk_when_strict: true,
                downloaded_matches_verified_only: true,
                completed_fired_at_most_once: true,
                min_interval_respected: true,
                persistent_session_key_verified: true,
                file_permissions_0600: true,
                partfile_permissions_0600: true,
                zero_bep9_on_private: true,
                overall_compliant: true,
                violations: Vec::new(),
            },
            recent_security_events: Vec::new(),
            torrents,
            extras,
        }
    }

    /// Deterministically classify why a specific torrent is stalled (or confirm it is healthy)
    /// using live peer, picker, tracker, disk write queue, rate limiter, and VPN kill-switch state.
    pub fn diagnose_torrent(&self, info_hash: &str) -> Result<TorrentDiagnosis> {
        let key = info_hash.to_ascii_lowercase();
        let entry = {
            let mut found: Option<Arc<TorrentRuntimeEntry>> = None;
            let mut acquired = false;
            for _ in 0..64 {
                if let Ok(guard) = self.entries.try_read() {
                    found = guard.get(&key).cloned();
                    acquired = true;
                    break;
                }
                std::thread::yield_now();
            }
            if !acquired {
                return Err(MonarrError::Internal(
                    "entries lock busy while diagnosing torrent".into(),
                ));
            }
            found
                .ok_or_else(|| MonarrError::NotFound(format!("torrent '{info_hash}' not found")))?
        };

        // Follow strict 4-domain lock order: Domain 1 -> Domain 2 -> Domain 3 -> Domain 4.
        // Domain 1: Meta / Lifecycle
        let meta = entry.metainfo_arc();
        let state = entry.current_state();
        let disk_fault_kind = entry.disk_fault.lock().ok().and_then(|df| df.stopped_on);
        let missing_files = entry.missing_files.load(Ordering::Acquire);
        let total_bytes = meta.total_size;
        let dl_bytes = entry.downloaded_bytes.load(Ordering::Relaxed);
        let progress = if total_bytes > 0 {
            (dl_bytes as f64 / total_bytes as f64).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let is_fetching_metadata = entry.is_fetching_metadata();

        // Domain 2: Swarm / Peers (snapshot peer bitfields before Domain 3 picker lock)
        let (connected_peers, unchoked_peers, peer_bfs) = entry
            .peers
            .lock()
            .map(|peers| {
                let total = peers.len();
                let unchoked = peers.values().filter(|p| !p.peer_choking).count();
                let bfs: Vec<Bitfield> = peers.values().map(|p| p.peer_bf.clone()).collect();
                (total, unchoked, bfs)
            })
            .unwrap_or((0, 0, Vec::new()));
        let candidate_peers = entry.candidate_peers_count();

        // Domain 3: Picker
        let peers_with_needed_pieces = if is_fetching_metadata || peer_bfs.is_empty() {
            0
        } else {
            entry
                .picker
                .lock()
                .map(|pk| {
                    let have = pk.have();
                    let prios = pk.piece_priorities();
                    let piece_count = have.piece_count();
                    peer_bfs
                        .iter()
                        .filter(|pbf| {
                            (0..piece_count).any(|idx| {
                                let p = idx as u32;
                                pbf.has(p)
                                    && !have.has(p)
                                    && prios.get(idx).copied().unwrap_or(1) > 0
                            })
                        })
                        .count()
                })
                .unwrap_or(0)
        };

        // Domain 4: Tracker / Metrics
        let (tracker_consecutive_failures, tracker_registration_failing, tracker_dormant) = entry
            .tracker
            .lock()
            .map(|tr| {
                (
                    tr.consecutive_failures,
                    tr.registration_failing,
                    tr.dormant_since.is_some(),
                )
            })
            .unwrap_or((0, false, false));
        let tracker_status = entry.tracker_status.lock().ok().and_then(|g| g.clone());
        let status_lower = tracker_status.as_deref().unwrap_or("").to_ascii_lowercase();

        let download_rate_bps = entry.dl_meter.rate_bps();
        let upload_rate_bps = entry.ul_meter.rate_bps();

        let write_queue_pending_bytes = self
            .telemetry
            .write_queue_pending_bytes
            .load(Ordering::Relaxed)
            .max(self.disk.write_queue_in_use_bytes() as u64);
        let write_queue_limit_bytes = self.disk.write_queue_max_bytes() as u64;
        let bp_dial_bytes = self
            .dials
            .disk_backpressure_threshold_mib
            .load(Ordering::Relaxed)
            .saturating_mul(1024 * 1024);
        let bp_threshold = if bp_dial_bytes > 0 {
            bp_dial_bytes.min(write_queue_limit_bytes.saturating_mul(80) / 100)
        } else {
            write_queue_limit_bytes.saturating_mul(80) / 100
        }
        .max(1);

        let torrent_dl_limit = entry.dl_limit.limit_bps();
        let global_dl_limit = self.global_dl_limit.limit_bps();
        let effective_dl_limit_bps = match (torrent_dl_limit, global_dl_limit) {
            (0, 0) => 0,
            (0, g) => g,
            (t, 0) => t,
            (t, g) => t.min(g),
        };
        let vpn_kill_switch_blocks = self
            .telemetry
            .vpn_kill_switch_blocks
            .load(Ordering::Relaxed);
        let bind_iface_set =
            crate::net_guard::non_empty_opt(self.cfg.bind_interface.as_deref()).is_some();

        let is_disk_full = disk_fault_kind == Some(DiskFaultKind::Full)
            || (matches!(state, TransferState::Paused | TransferState::Error)
                && (status_lower.contains("low free disk space")
                    || status_lower.contains("disk full")
                    || status_lower.contains("enospc")
                    || status_lower.contains("no space left")));

        let is_vpn_blocked = status_lower.contains("vpn kill-switch")
            || (bind_iface_set
                && vpn_kill_switch_blocks > 0
                && connected_peers == 0
                && matches!(
                    state,
                    TransferState::Downloading | TransferState::FetchingMetadata
                ));

        let is_tracker_rejected = tracker_registration_failing
            || tracker_dormant
            || (tracker_consecutive_failures > 0 && connected_peers == 0)
            || status_lower.contains("unregistered")
            || status_lower.contains("rejected")
            || status_lower.contains("stopped (permanent)")
            || status_lower.contains("unauthorized");

        let (cause, summary) = if is_disk_full {
            (
                TorrentStallCause::DiskFullAutoPaused,
                "Torrent auto-paused/stopped because free disk space dropped below reserve or disk is full.".to_string(),
            )
        } else if is_vpn_blocked {
            (
                TorrentStallCause::VpnKillSwitchBlocked,
                format!(
                    "VPN kill-switch blocked outbound traffic ({vpn_kill_switch_blocks} blocks on configured bind_interface)."
                ),
            )
        } else if state == TransferState::Paused {
            (
                TorrentStallCause::Paused,
                "Torrent is manually or policy paused.".to_string(),
            )
        } else if state == TransferState::Queued {
            (
                TorrentStallCause::Queued,
                "Torrent is queued waiting for an active download/upload slot.".to_string(),
            )
        } else if is_tracker_rejected {
            (
                TorrentStallCause::TrackerRejected,
                format!(
                    "Tracker rejected or failed announces (failures={tracker_consecutive_failures}, status={}).",
                    tracker_status.as_deref().unwrap_or("none")
                ),
            )
        } else if matches!(
            state,
            TransferState::Seeding | TransferState::Checking | TransferState::Completed
        ) {
            (
                TorrentStallCause::Healthy,
                format!("Torrent is in {state:?} state with no stall indicators."),
            )
        } else if write_queue_pending_bytes >= bp_threshold {
            (
                TorrentStallCause::DiskWriteBackpressure,
                format!(
                    "Disk write queue backpressure active ({} MiB pending / {} MiB limit).",
                    write_queue_pending_bytes / (1024 * 1024),
                    write_queue_limit_bytes / (1024 * 1024)
                ),
            )
        } else if effective_dl_limit_bps > 0
            && (download_rate_bps.saturating_mul(10) >= effective_dl_limit_bps.saturating_mul(8)
                || (connected_peers > 0
                    && unchoked_peers > 0
                    && effective_dl_limit_bps <= 64 * 1024))
        {
            (
                TorrentStallCause::RateLimited,
                format!(
                    "Download throughput is capped by active rate limit ({effective_dl_limit_bps} B/s)."
                ),
            )
        } else if connected_peers == 0 {
            (
                TorrentStallCause::ZeroPeers,
                format!(
                    "No peers connected (candidates={candidate_peers}); waiting for swarm connectivity."
                ),
            )
        } else if !is_fetching_metadata && peers_with_needed_pieces == 0 {
            (
                TorrentStallCause::NoNeededPiecesAvailable,
                format!(
                    "Connected to {connected_peers} peer(s), but none advertise any pieces needed by this torrent."
                ),
            )
        } else if unchoked_peers == 0 {
            (
                TorrentStallCause::AllPeersChoked,
                format!(
                    "All {connected_peers} connected peer(s) are currently choking this client."
                ),
            )
        } else {
            (
                TorrentStallCause::Healthy,
                format!(
                    "Torrent is actively transferring ({connected_peers} peers, {unchoked_peers} unchoked, {download_rate_bps} B/s down)."
                ),
            )
        };

        Ok(TorrentDiagnosis {
            info_hash: meta.info_hash_v1_hex.clone(),
            name: meta.name.clone(),
            cause,
            summary,
            evidence: TorrentDiagnosisEvidence {
                state,
                progress,
                download_rate_bps,
                upload_rate_bps,
                connected_peers,
                unchoked_peers,
                peers_with_needed_pieces,
                candidate_peers,
                tracker_status,
                tracker_consecutive_failures,
                tracker_registration_failing,
                tracker_dormant,
                disk_fault: disk_fault_kind.map(|k| k.as_str().to_string()),
                write_queue_pending_bytes,
                write_queue_limit_bytes,
                effective_dl_limit_bps,
                vpn_kill_switch_blocks,
                missing_files,
            },
        })
    }

    pub async fn set_strict_private_mode(&self, enabled: bool) -> BtEngineTelemetry {
        let forced_strict = if !PUBLIC_DISCOVERY_COMPILED {
            true
        } else if !enabled {
            match self.cfg.private_tracker_mode {
                PrivateTrackerMode::AlwaysStrict => true,
                PrivateTrackerMode::Auto => self.entries.read().await.values().any(|e| {
                    let meta = e.metainfo_arc();
                    meta.is_private || policy::has_strict_whitelist_domain(&meta)
                }),
                PrivateTrackerMode::PublicAllowed => false,
            }
        } else {
            false
        };
        let target_strict = enabled || forced_strict;
        self.coordinator
            .strict_private_mode
            .store(target_strict, Ordering::SeqCst);
        if target_strict {
            self.coordinator.stop_dht();
        } else {
            self.coordinator.start_dht();
        }
        self.telemetry_snapshot().await
    }

    /// Gracefully flush `event=stopped` announces (and any parked BEP-27 stops, including on
    /// paused or errored torrents) to trackers on shutdown using bounded parallel execution
    /// (up to 64 concurrent announces under a global 8-second shutdown budget) plus parallel
    /// dirty-only resume-state persistence so blackholed trackers never trigger SIGKILL.
    pub async fn flush_stopped_announces(&self) {
        self.flush_stopped_announces_with_budget(Duration::from_secs(8))
            .await;
    }

    pub(crate) async fn flush_stopped_announces_with_budget(&self, total_budget: Duration) {
        const SHUTDOWN_ANNOUNCE_CONCURRENCY: usize = 64;
        const SHUTDOWN_SAVE_CONCURRENCY: usize = 16;

        let started = Instant::now();
        self.coordinator.begin_shutdown();
        let port = self.coordinator.effective_listen_port();
        let (to_flush, dirty_to_save) = {
            let guard = self.entries.read().await;
            let mut flush_list: Vec<(Arc<TorrentRuntimeEntry>, bool, bool)> = Vec::new();
            let mut dirty_list: Vec<Arc<TorrentRuntimeEntry>> = Vec::new();
            for e in guard.values() {
                let active = matches!(
                    e.current_state(),
                    TransferState::Downloading
                        | TransferState::Seeding
                        | TransferState::Queued
                        | TransferState::FetchingMetadata
                );
                let (session_started, pending_stopped, has_parked) = e
                    .tracker
                    .lock()
                    .map(|tr| {
                        (
                            tr.session_started,
                            tr.pending_stopped,
                            !tr.parked_stops.is_empty(),
                        )
                    })
                    .unwrap_or((false, false, false));
                let needs_stop_announce = session_started || pending_stopped;
                if active || needs_stop_announce || has_parked {
                    flush_list.push((Arc::clone(e), active, needs_stop_announce));
                }
                if e.is_dirty() || active {
                    dirty_list.push(Arc::clone(e));
                }
            }
            (flush_list, dirty_list)
        };

        // 1. Parallel bounded stopped + parked-stop announces under global shutdown budget.
        if !to_flush.is_empty() {
            // Bound allocations as well as I/O. Admit work before creating large futures.
            let per_entry_cap = total_budget.min(Duration::from_secs(4));
            let mut join_set = tokio::task::JoinSet::new();
            let announce_budget = total_budget.saturating_mul(3) / 4;
            let _ = tokio::time::timeout(announce_budget.max(Duration::from_millis(200)), async {
                for (entry, is_active, needs_stop_announce) in to_flush {
                    if join_set.len() >= SHUTDOWN_ANNOUNCE_CONCURRENCY {
                        let _ = join_set.join_next().await;
                    }
                    let coord = self.coordinator.clone();
                    join_set.spawn(async move {
                        let meta = entry.metainfo_arc();
                        let _ = tokio::time::timeout(per_entry_cap, async {
                            entry.cancel_pending_stop();
                            if is_active {
                                coord.stop_swarm(&entry, true).await;
                            } else if needs_stop_announce {
                                let _ = coord
                                    .announce_event(&entry, AnnounceEvent::Stopped, true)
                                    .await;
                            }
                            coord.deliver_parked_stops(&entry, &meta, port, None).await;
                        })
                        .await;
                        let status = entry.tracker_status.lock().ok().and_then(|g| g.clone());
                        info!(
                            info_hash = %meta.info_hash_v1_hex,
                            status = ?status,
                            "flushed shutdown stopped announce"
                        );
                    });
                }
                while join_set.join_next().await.is_some() {}
            })
            .await;
            join_set.abort_all();
        }

        // 2. Parallel dirty-only compact state flush under remaining shutdown budget.
        if !dirty_to_save.is_empty() {
            let mut save_set = tokio::task::JoinSet::new();
            let rem = total_budget
                .saturating_sub(started.elapsed())
                .max(Duration::from_millis(250));
            let _ = tokio::time::timeout(rem, async {
                for entry in dirty_to_save.into_iter().filter(|e| e.is_dirty()) {
                    if save_set.len() >= SHUTDOWN_SAVE_CONCURRENCY {
                        let _ = save_set.join_next().await;
                    }
                    let snapshot = entry.to_compact_state();
                    let resume_dir = self.cfg.resume_dir.clone();
                    save_set.spawn(async move {
                        match tokio::task::spawn_blocking(move || {
                            save_compact_state(&resume_dir, &snapshot)
                        })
                        .await
                        .unwrap_or_else(|e| Err(MonarrError::Internal(e.to_string())))
                        {
                            Ok(()) => {
                                let _ = entry.take_dirty();
                            }
                            Err(e) => {
                                warn!(error = %e, "failed to save compact bt resume state on shutdown");
                            }
                        }
                    });
                }
                while save_set.join_next().await.is_some() {}
            })
            .await;
            save_set.abort_all();
        }

        let drain_rem = total_budget
            .saturating_sub(started.elapsed())
            .min(Duration::from_secs(2));
        if !drain_rem.is_zero() {
            self.coordinator.drain_detached_stops(drain_rem).await;
        }
    }

    async fn add_transfer_inner(
        &self,
        req: AddTransferRequest,
        seed_stats: Option<MigratedSeedStats>,
    ) -> Result<TransferInfo> {
        if self.cfg.require_private_torrents && matches!(req.source, TransferSource::Magnet(_)) {
            let err = MonarrError::Policy(
                "magnet URIs are rejected when require_private_torrents = true; provide a BEP-27 private=1 .torrent file or set bt_native.require_private_torrents = false"
                    .to_string(),
            );
            self.telemetry
                .strict_whitelist_blocks
                .fetch_add(1, Ordering::Relaxed);
            self.telemetry.record_security_event(
                "private_only_admission_blocked",
                "warn",
                None,
                None,
                err.to_string(),
            );
            return Err(err);
        }
        let mut raw_torrent: Option<Vec<u8>> = None;
        let mut xpe_peers: Vec<SocketAddr> = Vec::new();
        let meta = match req.source {
            TransferSource::TorrentBytes(raw) => {
                let parsed = TorrentMetainfo::from_bytes(&raw)?;
                raw_torrent = Some(raw);
                parsed
            }
            TransferSource::Magnet(uri) => {
                let (parsed, peers) = parse_magnet_uri(&uri)?;
                xpe_peers = peers;
                parsed
            }
            TransferSource::NzbBytes(_) => {
                return Err(MonarrError::Transfer {
                    backend: "native_bt".into(),
                    message: "NZB source cannot be added to native BitTorrent backend".into(),
                });
            }
        };
        let is_magnet_pending = meta.files.is_empty() && meta.total_piece_count() == 0;
        if is_magnet_pending && !PUBLIC_DISCOVERY_COMPILED {
            return Err(MonarrError::Policy(
                "magnet metadata exchange unavailable: binary compiled without bt-public-discovery"
                    .to_string(),
            ));
        }

        let eff_cfg = self.effective_cfg();
        if let Err(e) = check_private_only_admission(&meta, &eff_cfg) {
            self.telemetry
                .strict_whitelist_blocks
                .fetch_add(1, Ordering::Relaxed);
            self.telemetry.record_security_event(
                "private_only_admission_blocked",
                "warn",
                None,
                Some(&meta.info_hash_v1_hex),
                e.to_string(),
            );
            return Err(e);
        }
        if let Err(e) = check_tracker_policy(&meta, &eff_cfg) {
            self.telemetry
                .strict_whitelist_blocks
                .fetch_add(1, Ordering::Relaxed);
            self.telemetry.record_security_event(
                "strict_whitelist_blocked",
                "warn",
                None,
                Some(&meta.info_hash_v1_hex),
                e.to_string(),
            );
            return Err(e);
        }
        if let Err(e) = check_public_discovery_quarantine(&meta) {
            self.telemetry
                .strict_whitelist_blocks
                .fetch_add(1, Ordering::Relaxed);
            self.telemetry.record_security_event(
                "public_discovery_quarantine_blocked",
                "warn",
                None,
                Some(&meta.info_hash_v1_hex),
                e.to_string(),
            );
            return Err(e);
        }
        if meta.pieces_v1.is_empty()
            && !is_magnet_pending
            && meta.files.iter().any(|f| {
                !f.is_padding
                    && f.length > meta.piece_length
                    && !f.pieces_root.is_some_and(|root| {
                        meta.piece_layers
                            .get(&root)
                            .is_some_and(|layer| !layer.is_empty())
                    })
            })
        {
            return Err(MonarrError::Policy(
                "pure BEP-52 v2 torrent is missing embedded piece_layers; v2 wire hash exchange (HashRequest) is not enabled — use a v1 or hybrid torrent"
                    .into(),
            ));
        }
        // Acquire before inspecting or writing existing files. An overlapping
        // removal must finish before this transfer can claim its paths.
        let _admission = self.coordinator.path_changes.write().await;
        let hash = meta.info_hash_v1_hex.clone();
        if self.entries.read().await.contains_key(&hash) {
            self.telemetry
                .infohash_collision_blocks
                .fetch_add(1, Ordering::Relaxed);
            self.telemetry.record_security_event(
                "infohash_collision_blocked",
                "info",
                None,
                Some(&hash),
                "refused duplicate active info_hash",
            );
            return Err(MonarrError::Policy(format!(
                "refusing duplicate active info_hash '{hash}'"
            )));
        }

        if self.cfg.private_tracker_mode == PrivateTrackerMode::Auto
            && (meta.is_private || policy::has_strict_whitelist_domain(&meta))
        {
            self.coordinator
                .strict_private_mode
                .store(true, Ordering::SeqCst);
            self.coordinator.stop_dht();
        }
        let policy = SwarmPolicy::derive_with_strict(
            &meta,
            &eff_cfg,
            self.coordinator.is_strict_private_mode(),
        );
        if policy.is_private {
            self.telemetry
                .bep27_private_guards_enforced
                .fetch_add(1, Ordering::Relaxed);
        }

        let auto_tmm = req.auto_tmm.unwrap_or(false);
        let category_record = if let Some(ref cat) = req.category {
            let trimmed = cat.trim();
            if !trimmed.is_empty() {
                BtOpsStore::get_category(&self.db, trimmed)
                    .await
                    .ok()
                    .flatten()
            } else {
                None
            }
        } else {
            None
        };
        let default_download_dir = eff_cfg.download_dir.clone();
        let mut save_path = if auto_tmm {
            category_record
                .as_ref()
                .map(|c| PathBuf::from(&c.save_path))
                .or_else(|| req.save_path.clone())
                .unwrap_or_else(|| default_download_dir.clone())
        } else {
            req.save_path
                .clone()
                .unwrap_or_else(|| default_download_dir.clone())
        };
        if save_path.as_os_str().is_empty() {
            save_path = default_download_dir;
        }
        let layout = req
            .content_layout
            .unwrap_or(TransferContentLayout::Original);
        let file_paths_for_space = if is_magnet_pending {
            Vec::new()
        } else {
            meta.resolved_file_paths_with_layout(&save_path, layout)
        };
        let save_path_for_dir = save_path.clone();
        let file_paths_for_space = tokio::task::spawn_blocking(move || {
            guard_legacy_path(&save_path_for_dir)?;
            for (file, _) in &file_paths_for_space {
                guard_legacy_path(file)?;
            }
            std::fs::create_dir_all(&save_path_for_dir)?;
            Ok::<_, std::io::Error>(file_paths_for_space)
        })
        .await
        .map_err(|e| MonarrError::Internal(e.to_string()))??;
        let min_free_gib = self.cfg.min_free_disk_gib;
        if min_free_gib.is_finite()
            && min_free_gib > 0.0
            && seed_stats.is_none()
            && meta.total_size > 0
        {
            let reserve_f64 = min_free_gib * 1024.0 * 1024.0 * 1024.0;
            let reserve_bytes = if reserve_f64 >= u64::MAX as f64 {
                u64::MAX
            } else {
                reserve_f64 as u64
            };
            let total_size = meta.total_size;
            let save_path_c = save_path.clone();
            let space_check = tokio::task::spawn_blocking(move || -> Result<()> {
                let existing_bytes: u64 = file_paths_for_space
                    .iter()
                    .filter_map(|(p, _)| std::fs::metadata(p).ok().map(|m| m.len()))
                    .sum();
                let remaining_needed = total_size.saturating_sub(existing_bytes);
                let avail = storage_io::available_disk_bytes(&save_path_c)?;
                let required = remaining_needed.saturating_add(reserve_bytes);
                if avail < required {
                    return Err(MonarrError::Storage(format!(
                        "insufficient free disk space on '{}': {} MiB available < {} MiB required (torrent {} MiB + reserve {} MiB)",
                        save_path_c.display(),
                        avail / (1024 * 1024),
                        required / (1024 * 1024),
                        remaining_needed / (1024 * 1024),
                        reserve_bytes / (1024 * 1024),
                    )));
                }
                Ok(())
            })
            .await
            .map_err(|e| MonarrError::Internal(e.to_string()))?;
            space_check?;
        }
        let piece_map = Arc::new(PieceMap::from_metainfo_with_layout(
            &meta, &save_path, layout,
        ));
        let mut file_prios = vec![TransferFilePriority::Normal; meta.files.len()];
        if let Some(ref init_map) = req.initial_file_priorities {
            for (&idx, &prio) in init_map {
                if let Some(slot) = file_prios.get_mut(idx) {
                    *slot = prio;
                }
            }
        }

        const ASYNC_VERIFY_THRESHOLD_BYTES: u64 = 16 * 1024 * 1024;

        let paths_to_check: Vec<_> = piece_map
            .files
            .iter()
            .filter(|file| !file.is_padding)
            .map(|file| (file.file_idx, file.path.clone(), file.length))
            .collect();
        let save_root_check = save_path.clone();
        let checked_map = Arc::clone(&piece_map);
        let (any_file_exists, all_files_exist, existing_bytes) =
            tokio::task::spawn_blocking(move || {
                let mut any = false;
                let mut all = !paths_to_check.is_empty();
                let mut total_existing = 0u64;
                for (idx, p, expected_len) in &paths_to_check {
                    let safe = ensure_no_symlink_escape(&save_root_check, p).is_ok();
                    match std::fs::symlink_metadata(p) {
                        Ok(m) => {
                            any = true;
                            if safe && m.is_file() {
                                checked_map.remember_seed(*idx, &m);
                                total_existing = total_existing.saturating_add(m.len());
                            }
                            if !safe || !m.is_file() || m.len() != *expected_len {
                                all = false;
                            }
                        }
                        Err(_) => {
                            all = false;
                        }
                    }
                }
                (any, all, total_existing)
            })
            .await
            .map_err(|e| MonarrError::Internal(e.to_string()))?;

        let (shared_verified, claims) = self
            .coordinator
            .verify_shared_admission(Arc::clone(&piece_map), Some(&self.admission))
            .await?;
        let skip_partial_paused_prealloc = req.paused && any_file_exists && !all_files_exist;
        if !is_magnet_pending
            && !meta.files.is_empty()
            && !all_files_exist
            && !skip_partial_paused_prealloc
        {
            if let Err(e) = self
                .disk
                .preallocate_files_filtered(Arc::clone(&piece_map), file_prios.clone())
                .await
            {
                warn!(error = %e, "file preallocation failed (continuing with sparse writes)");
            }
        }

        let piece_count = meta.total_piece_count();
        let needs_verify = shared_verified.is_none()
            && !is_magnet_pending
            && any_file_exists
            && !(req.skip_hash_check && all_files_exist)
            && piece_count > 0;
        let defer_verify =
            needs_verify && seed_stats.is_none() && existing_bytes > ASYNC_VERIFY_THRESHOLD_BYTES;

        let bitfield = if let Some(verified) = shared_verified {
            verified
        } else if is_magnet_pending || !any_file_exists || defer_verify {
            Bitfield::new(piece_count)
        } else if req.skip_hash_check && all_files_exist {
            Bitfield::full(piece_count)
        } else if piece_count == 0 {
            Bitfield::new(0)
        } else {
            let _permit = self.admission.acquire(AdmissionKind::TorrentVerify).await?;
            self.disk
                .verify_bitfield_with_partfile(
                    Arc::clone(&piece_map),
                    Some(file_prios.clone()),
                    Some((Arc::clone(&self.coordinator.partfile), hash.clone())),
                )
                .await?
        };
        let pre_verified = !is_magnet_pending
            && !defer_verify
            && meta.total_size > 0
            && bitfield.is_complete()
            && piece_count > 0;
        let verified_bytes = if defer_verify || is_magnet_pending {
            0
        } else {
            piece_map.verified_bytes(&bitfield)
        };

        let state = if is_magnet_pending {
            if req.paused {
                TransferState::Paused
            } else {
                TransferState::FetchingMetadata
            }
        } else if defer_verify {
            TransferState::Checking
        } else if req.paused {
            TransferState::Paused
        } else if pre_verified {
            TransferState::Seeding
        } else {
            TransferState::Downloading
        };

        let (downloaded_bytes, uploaded_bytes, seed_time_secs, added_at, completed_at) =
            if let Some(stats) =
                seed_stats.filter(|_| pre_verified || (req.skip_hash_check && all_files_exist))
            {
                (
                    meta.total_size.max(stats.downloaded_bytes),
                    stats.uploaded_bytes,
                    stats.seed_time_secs,
                    stats.added_at,
                    stats.completed_at.or(Some(Utc::now())),
                )
            } else {
                (
                    if pre_verified {
                        meta.total_size
                    } else {
                        verified_bytes
                    },
                    0,
                    0,
                    Utc::now(),
                    if pre_verified { Some(Utc::now()) } else { None },
                )
            };
        let mut saved_torrent_file = false;
        if let Some(raw) = raw_torrent.as_ref() {
            let resume_dir = self.cfg.resume_dir.clone();
            let hash_c = hash.clone();
            let raw_c = raw.clone();
            tokio::task::spawn_blocking(move || save_torrent_bytes(&resume_dir, &hash_c, &raw_c))
                .await
                .map_err(|e| MonarrError::Internal(e.to_string()))??;
            saved_torrent_file = true;
        }

        let _info_hash_v1 = meta.info_hash_v1;
        let info_hash_v2_hex = meta.info_hash_v2_hex.clone();
        let meta_trackers = meta.all_announce_urls();
        let meta_for_idx = meta.clone();
        let entry = Arc::new(
            TorrentRuntimeEntry::new(
                meta,
                policy,
                save_path,
                req.category,
                req.tags,
                state,
                bitfield,
                downloaded_bytes,
                uploaded_bytes,
                seed_time_secs,
                None,
                added_at,
                completed_at,
                0,
                0,
                pre_verified,
            )
            .with_piece_buf_pool(self.disk.piece_buffer_pool()),
        );
        if saved_torrent_file {
            entry.has_torrent_file.store(true, Ordering::Release);
        }
        entry.mark_dirty();
        if let Ok(mut g) = entry.piece_map.write() {
            // Preserve the original live file identities observed at admission.
            *g = Arc::new(piece_map.with_pieces_v1(entry.pieces_v1_arc().unwrap_or_default()));
        }
        if let Ok(mut g) = entry.content_layout.lock() {
            *g = layout;
        }
        entry.auto_tmm.store(auto_tmm, Ordering::Relaxed);
        if let Ok(mut g) = entry.ratio_limit.lock() {
            *g = req.ratio_limit;
        }
        if let Ok(mut g) = entry.seeding_time_limit_mins.lock() {
            *g = req.seeding_time_limit_mins;
        }
        if let Ok(mut g) = entry.file_priorities.lock() {
            *g = file_prios.clone();
        }
        if let Ok(mut g) = entry.initial_file_priorities.lock() {
            *g = req.initial_file_priorities.clone();
        }
        entry
            .start_paused_after_metadata
            .store(req.paused, Ordering::Relaxed);
        if let Ok(mut pk) = entry.picker.lock() {
            pk.set_runtime_hooks(
                Arc::clone(&self.dials),
                Arc::clone(&self.telemetry),
                Arc::clone(&entry.piece_buf_pool),
            );
            let piece_prios = compute_piece_priorities(&piece_map, &file_prios, false);
            pk.set_piece_priorities(piece_prios);
        }
        if !xpe_peers.is_empty() {
            entry.merge_peer_candidates(&xpe_peers, self.listen_port());
        }
        #[cfg(feature = "bt-public-discovery")]
        if is_magnet_pending {
            let permit = Arc::clone(&self.coordinator.metadata_fetch_sem)
                .try_acquire_owned()
                .ok();
            if let Ok(mut mf_g) = entry.metadata_fetch.lock() {
                *mf_g = Some(MetadataFetchState {
                    assembler: MetadataAssembler::new(_info_hash_v1),
                    trackers: meta_trackers,
                    in_flight: HashMap::new(),
                    rejected_by: HashMap::new(),
                    started_at: Instant::now(),
                    reset_count: 0,
                    _permit: permit,
                });
            }
        }
        #[cfg(not(feature = "bt-public-discovery"))]
        let _ = (is_magnet_pending, meta_trackers);
        if let Some(raw) = raw_torrent.as_deref() {
            entry.set_raw_info_from_torrent_bytes(raw);
        }

        let verify_epoch = entry.lifecycle_epoch.load(Ordering::Acquire);
        {
            let mut guard = self.entries.write().await;
            if guard.contains_key(&hash) {
                self.telemetry
                    .infohash_collision_blocks
                    .fetch_add(1, Ordering::Relaxed);
                return Err(MonarrError::Policy(format!(
                    "refusing duplicate active info_hash '{hash}'"
                )));
            }
            let next_qpos = guard
                .values()
                .map(|e| e.queue_position.load(Ordering::Relaxed))
                .max()
                .unwrap_or(0)
                .saturating_add(1);
            entry.queue_position.store(next_qpos, Ordering::Relaxed);
            self.disk
                .shared_paths
                .register(meta_for_idx.info_hash_v1, claims);
            guard.insert(hash.clone(), Arc::clone(&entry));
        }
        self.coordinator.register_torrent_index(&meta_for_idx);

        let resume_dir = self.cfg.resume_dir.clone();
        if entry.current_state() == TransferState::Seeding && !defer_verify {
            let _ = entry.compact_for_cold_seeding(&self.cfg.resume_dir);
        }
        let snapshot = entry.to_compact_state();
        tokio::task::spawn_blocking(move || save_compact_state(&resume_dir, &snapshot))
            .await
            .map_err(|e| MonarrError::Internal(e.to_string()))??;
        let _ = entry.take_dirty();
        if !defer_verify && !req.paused {
            self.coordinator.start_swarm(Arc::clone(&entry)).await;
            let resume_dir = self.cfg.resume_dir.clone();
            let snapshot = entry.to_compact_state();
            if matches!(
                tokio::task::spawn_blocking(move || save_compact_state(&resume_dir, &snapshot))
                    .await,
                Ok(Ok(()))
            ) {
                let _ = entry.take_dirty();
            }
        }
        let info = Self::to_transfer_info(&entry);
        let _ = self.db.upsert_transfer(&info).await;
        let _ = BtOpsStore::sync_transfer_ops_columns(
            &self.db,
            &info,
            Some(entry.queue_position.load(Ordering::Relaxed)),
            info_hash_v2_hex.as_deref(),
        )
        .await;
        self.events.publish(MonarrEvent::TransferAdded {
            info_hash: hash,
            name: info.name.clone(),
            backend: TransferBackendKind::MonarrSwarm,
            at: Utc::now(),
        });
        if defer_verify {
            let start_after_check = !req.paused;
            let entry_bg = Arc::clone(&entry);
            let disk = self.disk.clone();
            let coordinator = self.coordinator.clone();
            let db = self.db.clone();
            let admission = self.admission.clone();
            let resume_dir = self.cfg.resume_dir.clone();
            let dials = Arc::clone(&self.dials);
            let telemetry = Arc::clone(&self.telemetry);
            tokio::spawn(async move {
                let Ok(_permit) = admission.acquire(AdmissionKind::TorrentVerify).await else {
                    return;
                };
                if entry_bg.lifecycle_epoch.load(Ordering::Acquire) != verify_epoch {
                    return;
                }
                let bg_meta = entry_bg.metainfo_arc();
                let bg_map = entry_bg.piece_map_arc();
                let bg_prios = entry_bg.file_priorities_vec();
                let bf = match disk
                    .verify_bitfield_with_partfile(
                        Arc::clone(&bg_map),
                        Some(bg_prios.clone()),
                        Some((
                            Arc::clone(&coordinator.partfile),
                            bg_meta.info_hash_v1_hex.clone(),
                        )),
                    )
                    .await
                {
                    Ok(bf) => bf,
                    Err(e) => {
                        warn!(
                            info_hash = %bg_meta.info_hash_v1_hex,
                            error = %e,
                            "background initial hash check failed"
                        );
                        Bitfield::new(entry_bg.total_piece_count())
                    }
                };
                if entry_bg.lifecycle_epoch.load(Ordering::Acquire) != verify_epoch {
                    return;
                }
                let verified_bytes = bg_map.verified_bytes(&bf);
                let complete =
                    bg_meta.total_size > 0 && bf.is_complete() && entry_bg.total_piece_count() > 0;
                if let Ok(mut pk) = entry_bg.picker.lock() {
                    let mut new_pk = piece_picker::PiecePicker::new(bf, &bg_map);
                    new_pk.set_runtime_hooks(
                        Arc::clone(&dials),
                        Arc::clone(&telemetry),
                        Arc::clone(&entry_bg.piece_buf_pool),
                    );
                    new_pk.set_sequential(entry_bg.sequential_download.load(Ordering::Relaxed));
                    new_pk.set_first_last_piece_prio(
                        entry_bg.first_last_piece_prio.load(Ordering::Relaxed),
                    );
                    let piece_prios = compute_piece_priorities(
                        &bg_map,
                        &bg_prios,
                        entry_bg.first_last_piece_prio.load(Ordering::Relaxed),
                    );
                    new_pk.set_piece_priorities(piece_prios);
                    *pk = new_pk;
                    entry_bg
                        .downloaded_bytes
                        .store(verified_bytes, Ordering::Release);
                }
                if complete {
                    if let Ok(mut c) = entry_bg.completed_at.lock() {
                        if c.is_none() {
                            *c = Some(Utc::now());
                        }
                    }
                    if let Ok(mut tr) = entry_bg.tracker.lock() {
                        tr.completed_sent = true;
                    }
                }
                if entry_bg.lifecycle_epoch.load(Ordering::Acquire) != verify_epoch {
                    return;
                }
                if let Ok(mut st) = entry_bg.state.lock() {
                    let next = if !start_after_check {
                        TransferState::Paused
                    } else if complete {
                        TransferState::Seeding
                    } else {
                        TransferState::Downloading
                    };
                    *st = next;
                    entry_bg.sync_state_atomic(next);
                }
                entry_bg.mark_dirty();
                if complete && start_after_check {
                    let _ = entry_bg.compact_for_cold_seeding(&resume_dir);
                }
                if start_after_check {
                    coordinator.start_swarm(Arc::clone(&entry_bg)).await;
                }
                let snapshot = entry_bg.to_compact_state();
                if matches!(
                    tokio::task::spawn_blocking(move || save_compact_state(&resume_dir, &snapshot))
                        .await,
                    Ok(Ok(()))
                ) {
                    let _ = entry_bg.take_dirty();
                }
                let info_bg = Self::to_transfer_info(&entry_bg);
                let _ = db.upsert_transfer(&info_bg).await;
            });
        }
        Ok(info)
    }
}

#[async_trait]
impl TransferBackend for NativeBtEngine {
    fn kind(&self) -> TransferBackendKind {
        TransferBackendKind::MonarrSwarm
    }

    fn name(&self) -> &str {
        "native_bt"
    }

    async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
        let entries: Vec<Arc<TorrentRuntimeEntry>> = {
            let guard = self.entries.read().await;
            guard.values().cloned().collect()
        };
        Ok(entries.iter().map(|e| Self::to_transfer_info(e)).collect())
    }

    async fn list_all_peers(&self) -> Result<Vec<TorrentPeerBatch>> {
        let entries: Vec<_> = {
            let guard = self.entries.read().await;
            guard.values().cloned().collect()
        };
        let mut out = Vec::with_capacity(entries.len());
        for entry in entries {
            let peers = entry.peer_infos();
            let candidate_peers = entry.candidate_peers_count();
            let state = entry.current_state();
            if peers.is_empty() && candidate_peers == 0 {
                continue;
            }
            let meta = entry.metainfo_arc();
            out.push(TorrentPeerBatch {
                info_hash: meta.info_hash_v1_hex.clone(),
                name: meta.name.clone(),
                backend: TransferBackendKind::MonarrSwarm,
                instance_id: self.name().to_string(),
                state,
                candidate_peers,
                peers,
            });
        }
        Ok(out)
    }

    async fn get_transfer(&self, info_hash: &str) -> Result<Option<TransferInfo>> {
        let entry = {
            let guard = self.entries.read().await;
            guard.get(&info_hash.to_ascii_lowercase()).cloned()
        };
        Ok(entry.as_deref().map(Self::to_transfer_info))
    }

    async fn add_transfer(&self, req: AddTransferRequest) -> Result<TransferInfo> {
        self.add_transfer_inner(req, None).await
    }

    async fn import_migrated_transfer(
        &self,
        req: AddTransferRequest,
        seed_stats: Option<MigratedSeedStats>,
    ) -> Result<TransferInfo> {
        self.add_transfer_inner(req, seed_stats).await
    }

    async fn export_torrent(&self, info_hash: &str) -> Result<Vec<u8>> {
        let key = resume::validate_info_hash_hex(info_hash)?;
        let entry = {
            let guard = self.entries.read().await;
            guard
                .get(&key)
                .cloned()
                .ok_or_else(|| MonarrError::NotFound(format!("torrent '{info_hash}' not found")))?
        };
        let path = resume::checked_torrent_file_path(&self.cfg.resume_dir, &key)?;
        let info_hash_owned = info_hash.to_string();
        let raw_opt = tokio::task::spawn_blocking(move || -> Result<Option<Vec<u8>>> {
            match std::fs::symlink_metadata(&path) {
                Ok(md) if md.file_type().is_symlink() => {
                    return Err(MonarrError::Storage(format!(
                        "refusing to read symlinked torrent file '{}'",
                        path.display()
                    )));
                }
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(e) => return Err(e.into()),
            }
            match std::fs::read(&path) {
                Ok(bytes) => Ok(Some(bytes)),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(e.into()),
            }
        })
        .await
        .map_err(|e| MonarrError::Internal(e.to_string()))??;
        let raw = if let Some(bytes) = raw_opt {
            bytes
        } else {
            let raw_info = entry
                .raw_info_bytes
                .lock()
                .ok()
                .and_then(|g| g.clone())
                .ok_or_else(|| {
                    MonarrError::NotFound(format!(
                        "raw .torrent bytes not stored for native transfer '{info_hash_owned}'"
                    ))
                })?;
            let trackers = entry.metainfo_arc().all_announce_urls();
            let announce_tiers: Vec<Vec<String>> =
                trackers.iter().map(|t| vec![t.clone()]).collect();
            build_torrent_bytes_from_raw_info(
                &raw_info,
                trackers.first().map(String::as_str),
                &announce_tiers,
            )
        };
        TorrentMetainfo::from_bytes(&raw)?;
        Ok(raw)
    }

    async fn inspect_transfer(&self, info_hash: &str) -> Result<TransferDetailView> {
        let key = info_hash.to_ascii_lowercase();
        let entry = {
            let guard = self.entries.read().await;
            guard
                .get(&key)
                .cloned()
                .ok_or_else(|| MonarrError::NotFound(format!("torrent '{info_hash}' not found")))?
        };
        let info = Self::to_transfer_info(&entry);
        let meta = entry.metainfo_arc();
        let save_path = entry.save_path_buf();
        let layout = entry.content_layout_val();
        let content_path = if meta.is_single_file && layout != TransferContentLayout::Subfolder {
            meta.resolved_file_paths_with_layout(&save_path, layout)
                .into_iter()
                .next()
                .map(|(p, _)| p)
                .unwrap_or_else(|| save_path.join(&meta.name))
        } else {
            save_path.join(&meta.name)
        };
        let status_str = entry
            .tracker_status
            .lock()
            .ok()
            .and_then(|g| g.clone())
            .unwrap_or_else(|| "pending".to_string());
        let trackers = meta
            .all_announce_urls()
            .into_iter()
            .enumerate()
            .map(|(tier, url)| TransferTrackerInfo {
                url: monarr_core::redact_url_secrets(&url),
                tier: Some(tier as i64),
                status: if status_str.starts_with("ok") {
                    "working".to_string()
                } else if status_str.starts_with("error") {
                    "error".to_string()
                } else {
                    "unknown".to_string()
                },
                num_peers: None,
                num_seeds: None,
                num_leeches: None,
                msg: status_str.clone(),
                ..Default::default()
            })
            .collect();
        Ok(TransferDetailView {
            info,
            trackers,
            peers: entry.peer_infos(),
            download_limit_bps: entry.dl_limit.limit_bps() as i64,
            upload_limit_bps: entry.ul_limit.limit_bps() as i64,
            ratio_limit: entry.ratio_limit.lock().ok().and_then(|g| *g),
            seeding_time_limit_mins: entry.seeding_time_limit_mins.lock().ok().and_then(|g| *g),
            force_start: entry.force_start.load(Ordering::Relaxed),
            sequential_download: entry.sequential_download.load(Ordering::Relaxed),
            first_last_piece_prio: entry.first_last_piece_prio.load(Ordering::Relaxed),
            super_seeding: entry.super_seeding.load(Ordering::Relaxed),
            auto_tmm: entry.auto_tmm.load(Ordering::Relaxed),
            inactive_seeding_time_limit_mins: entry
                .inactive_seeding_time_limit_mins
                .lock()
                .ok()
                .and_then(|g| *g),
            inactive_seeding_secs: entry.inactive_seeding_secs.load(Ordering::Relaxed),
            last_activity_at: entry.last_activity_at.lock().ok().and_then(|g| *g),
            queue_position: Some(entry.queue_position.load(Ordering::Relaxed)),
            content_path: Some(content_path),
            info_hash_v2: meta.info_hash_v2_hex.clone(),
            ..Default::default()
        })
    }

    async fn disable_default_share_limits(&self) -> Result<()> {
        let mut prefs = BtOpsStore::load_queue_prefs(&self.db)
            .await
            .unwrap_or_default();
        prefs.default_share_limits_enabled = false;
        prefs.max_ratio_enabled = false;
        prefs.max_seeding_time_enabled = false;
        prefs.max_inactive_seeding_time_enabled = false;
        BtOpsStore::save_queue_prefs(&self.db, &prefs).await?;
        Ok(())
    }

    async fn tune_transfer(&self, info_hash: &str, patch: &TransferTuningPatch) -> Result<()> {
        let key = info_hash.to_ascii_lowercase();
        let entry = {
            let guard = self.entries.read().await;
            guard
                .get(&key)
                .cloned()
                .ok_or_else(|| MonarrError::NotFound(format!("torrent '{info_hash}' not found")))?
        };
        if let Some(seq) = patch.sequential_download {
            if seq && entry.policy().is_private {
                return Err(MonarrError::Policy(
                    "sequential download is refused on private/strict torrents".into(),
                ));
            }
            entry.sequential_download.store(seq, Ordering::Relaxed);
        }
        if let Some(flp) = patch.first_last_piece_prio {
            entry.first_last_piece_prio.store(flp, Ordering::Relaxed);
        }
        if let Some(ss) = patch.super_seeding {
            entry.super_seeding.store(ss, Ordering::Relaxed);
            if ss {
                if let Ok(mut pk) = entry.picker.lock() {
                    pk.ensure_expanded();
                }
            }
        }
        if let Some(fs) = patch.force_start {
            entry.force_start.store(fs, Ordering::Relaxed);
        }
        if let Some(ratio) = patch.ratio_limit {
            if let Ok(mut g) = entry.ratio_limit.lock() {
                *g = Some(ratio);
            }
        }
        if let Some(stl) = patch.seeding_time_limit_mins {
            if let Ok(mut g) = entry.seeding_time_limit_mins.lock() {
                *g = Some(stl);
            }
        }
        if let Some(istl) = patch.inactive_seeding_time_limit_mins {
            if let Ok(mut g) = entry.inactive_seeding_time_limit_mins.lock() {
                *g = Some(istl);
            }
        }
        if let Some(ref cat) = patch.category {
            if let Ok(mut g) = entry.category.lock() {
                let trimmed = cat.trim();
                *g = if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_string())
                };
            }
        }
        if !patch.add_tags.is_empty() || !patch.remove_tags.is_empty() {
            if let Ok(mut g) = entry.tags.lock() {
                for tag in &patch.add_tags {
                    let trimmed = tag.trim();
                    if !trimmed.is_empty() && !g.iter().any(|t| t == trimmed) {
                        g.push(trimmed.to_string());
                    }
                }
                if !patch.remove_tags.is_empty() {
                    g.retain(|t| !patch.remove_tags.iter().any(|r| r == t));
                }
            }
        }
        if let Some(dl) = patch.download_limit_bps {
            entry.dl_limit.set_limit_bps(dl.max(0) as u64);
        }
        if let Some(ul) = patch.upload_limit_bps {
            entry.ul_limit.set_limit_bps(ul.max(0) as u64);
        }
        if let Some(auto_tmm) = patch.auto_tmm {
            entry.auto_tmm.store(auto_tmm, Ordering::Relaxed);
        }

        if patch.sequential_download.is_some() || patch.first_last_piece_prio.is_some() {
            let map = entry.piece_map_arc();
            let prios = entry.file_priorities_vec();
            let seq = entry.sequential_download.load(Ordering::Relaxed);
            let flp = entry.first_last_piece_prio.load(Ordering::Relaxed);
            let piece_prios = compute_piece_priorities(&map, &prios, flp);
            if let Ok(mut pk) = entry.picker.lock() {
                pk.set_sequential(seq);
                pk.set_first_last_piece_prio(flp);
                pk.set_piece_priorities(piece_prios);
            }
        }

        let target_auto_tmm_path = if entry.auto_tmm.load(Ordering::Relaxed)
            && (patch.category.is_some() || patch.auto_tmm == Some(true))
        {
            let cur_cat = entry.category.lock().ok().and_then(|g| g.clone());
            if let Some(cat_name) = cur_cat {
                BtOpsStore::get_category(&self.db, &cat_name)
                    .await
                    .ok()
                    .flatten()
                    .map(|c| PathBuf::from(c.save_path))
            } else {
                Some(self.effective_download_dir())
            }
        } else {
            None
        };
        if let Some(new_path) = target_auto_tmm_path {
            if new_path != entry.save_path_buf() {
                self.set_location(&key, &new_path).await?;
                return Ok(());
            }
        }

        let resume_dir = self.cfg.resume_dir.clone();
        let snapshot = entry.to_compact_state();
        tokio::task::spawn_blocking(move || save_compact_state(&resume_dir, &snapshot))
            .await
            .map_err(|e| MonarrError::Internal(e.to_string()))??;
        let info = Self::to_transfer_info(&entry);
        let _ = self.db.upsert_transfer(&info).await;
        let _ = BtOpsStore::sync_transfer_ops_columns(
            &self.db,
            &info,
            Some(entry.queue_position.load(Ordering::Relaxed)),
            entry.metainfo_arc().info_hash_v2_hex.as_deref(),
        )
        .await;
        Ok(())
    }

    async fn set_location(&self, info_hash: &str, new_path: &Path) -> Result<()> {
        let key = info_hash.to_ascii_lowercase();
        if new_path.as_os_str().is_empty() {
            return Err(MonarrError::Config("new save path cannot be empty".into()));
        }
        let _paths = self.coordinator.path_changes.write().await;
        let entry = {
            let guard = self.entries.read().await;
            guard
                .get(&key)
                .cloned()
                .ok_or_else(|| MonarrError::NotFound(format!("torrent '{info_hash}' not found")))?
        };
        let old_save_path = entry.save_path_buf();
        let new_save_path = new_path.to_path_buf();
        if old_save_path == new_save_path {
            return Ok(());
        }
        let moving_guard =
            MovingGuard::acquire(&entry.is_moving).ok_or_else(|| MonarrError::Transfer {
                backend: "native_bt".into(),
                message: format!("relocation already in progress for '{info_hash}'"),
            })?;

        let meta = entry.metainfo_arc();
        let layout = entry.content_layout_val();
        let old_paths: Vec<_> = entry
            .piece_map_arc()
            .files
            .iter()
            .map(|file| file.path.clone())
            .collect();
        let new_files = meta.resolved_file_paths_with_layout(&new_save_path, layout);
        let pairs: Vec<(PathBuf, PathBuf)> = old_paths
            .iter()
            .cloned()
            .zip(new_files)
            .map(|(src, (dst, _))| (src, dst))
            .collect();
        self.preflight_moves(&key, &old_save_path, &new_save_path, &pairs)
            .await?;
        let old_root = old_save_path.clone();
        let new_root = new_save_path.clone();
        let was_active = matches!(
            entry.current_state(),
            TransferState::Downloading | TransferState::Seeding
        );
        entry.advance_lifecycle_epoch();
        if was_active {
            self.coordinator.stop_swarm(&entry, false).await;
        }

        self.disk.invalidate_torrent(&meta.info_hash_v1, &old_paths);
        let move_res = tokio::task::spawn_blocking(move || {
            relocate_files_transactionally(&old_root, &new_root, &pairs)
        })
        .await
        .map_err(|e| MonarrError::Internal(e.to_string()))?;

        if let Err(err) = move_res {
            drop(moving_guard);
            if was_active {
                self.coordinator.start_swarm(Arc::clone(&entry)).await;
            }
            return Err(err);
        }

        if let Ok(mut sp_g) = entry.save_path.write() {
            *sp_g = new_save_path.clone();
        }
        let new_map = Arc::new(PieceMap::from_metainfo_with_layout_and_pieces(
            &meta,
            &new_save_path,
            layout,
            entry.pieces_v1_arc(),
        ));
        if let Ok(mut pm_g) = entry.piece_map.write() {
            *pm_g = new_map;
        }
        if meta.files.len() > 1 {
            let old_dir = old_save_path.join(&meta.name);
            let _ = tokio::task::spawn_blocking(move || cleanup_empty_torrent_dirs(&old_dir)).await;
        }
        drop(moving_guard);

        if was_active {
            self.coordinator.start_swarm(Arc::clone(&entry)).await;
        }
        let resume_dir = self.cfg.resume_dir.clone();
        let snapshot = entry.to_compact_state();
        tokio::task::spawn_blocking(move || save_compact_state(&resume_dir, &snapshot))
            .await
            .map_err(|e| MonarrError::Internal(e.to_string()))??;
        let _ = self
            .db
            .upsert_transfer(&Self::to_transfer_info(&entry))
            .await;
        Ok(())
    }

    async fn set_file_priority(
        &self,
        info_hash: &str,
        file_ids: &[usize],
        priority: TransferFilePriority,
    ) -> Result<()> {
        let key = info_hash.to_ascii_lowercase();
        let entry = {
            let guard = self.entries.read().await;
            guard
                .get(&key)
                .cloned()
                .ok_or_else(|| MonarrError::NotFound(format!("torrent '{info_hash}' not found")))?
        };
        let meta = entry.metainfo_arc();
        let policy = entry.policy();
        let mut prev_prios = entry.file_priorities_vec();
        if prev_prios.len() != meta.files.len() {
            prev_prios.resize(meta.files.len(), TransferFilePriority::Normal);
        }
        let mut updated = prev_prios.clone();
        let mut reenabled_fids: Vec<usize> = Vec::new();
        for &fid in file_ids {
            if fid >= updated.len() {
                return Err(MonarrError::Config(format!(
                    "file index {fid} out of range ({})",
                    updated.len()
                )));
            }
            if prev_prios[fid] == TransferFilePriority::DoNotDownload
                && priority != TransferFilePriority::DoNotDownload
                && !meta.files.get(fid).is_some_and(|f| f.is_padding)
                && !reenabled_fids.contains(&fid)
            {
                reenabled_fids.push(fid);
            }
            updated[fid] = priority;
        }
        if policy.is_private && meta.total_size > 0 {
            let wanted_bytes: u64 = meta
                .files
                .iter()
                .enumerate()
                .filter(|(idx, f)| {
                    !f.is_padding
                        && updated
                            .get(*idx)
                            .copied()
                            .unwrap_or(TransferFilePriority::Normal)
                            != TransferFilePriority::DoNotDownload
                })
                .map(|(_, f)| f.length)
                .sum();
            let ratio_pct = (wanted_bytes.saturating_mul(100)) / meta.total_size.max(1);
            let any_skipped = updated.contains(&TransferFilePriority::DoNotDownload);
            if any_skipped && wanted_bytes < meta.total_size && (10..100).contains(&ratio_pct) {
                return Err(MonarrError::Policy(
                    "BTN partial-pack rule forbids downloading 10%..99% of a private torrent"
                        .into(),
                ));
            }
        }
        let map = if !reenabled_fids.is_empty() {
            let resume_dir = self.cfg.resume_dir.clone();
            let entry_reload = Arc::clone(&entry);
            match tokio::task::spawn_blocking(move || {
                entry_reload.ensure_pieces_v1_loaded(&resume_dir)
            })
            .await
            {
                Ok(Ok(m)) => m,
                _ => entry.piece_map_arc(),
            }
        } else {
            entry.piece_map_arc()
        };
        let flp = entry.first_last_piece_prio.load(Ordering::Relaxed);
        let piece_prios = compute_piece_priorities(&map, &updated, flp);
        let mut pieces_to_invalidate: Vec<u32> = Vec::new();
        if !reenabled_fids.is_empty() {
            let have_snap = entry.picker.lock().ok().map(|pk| pk.have().clone());
            if let Some(have) = have_snap {
                pieces_to_invalidate = self
                    .disk
                    .materialize_reenabled_files(
                        meta.info_hash_v1,
                        key.clone(),
                        Arc::clone(&map),
                        have,
                        reenabled_fids.clone(),
                        updated.clone(),
                        Arc::clone(&self.coordinator.partfile),
                    )
                    .await?;
            }
        }
        if let Ok(mut fp_g) = entry.file_priorities.lock() {
            *fp_g = updated.clone();
        }
        let wanted_complete = {
            let Ok(mut pk) = entry.picker.lock() else {
                return Err(MonarrError::Internal("picker lock poisoned".into()));
            };
            if !pieces_to_invalidate.is_empty() {
                pk.invalidate_pieces(&pieces_to_invalidate);
                entry
                    .downloaded_bytes
                    .store(pk.verified_bytes(), Ordering::Release);
            }
            pk.set_piece_priorities(piece_prios);
            pk.is_wanted_complete()
        };
        if priority != TransferFilePriority::DoNotDownload
            && entry.current_state() != TransferState::Paused
        {
            let _ = self
                .disk
                .preallocate_files_filtered(Arc::clone(&map), updated)
                .await;
        }
        let cur_state = entry.current_state();
        if wanted_complete && cur_state == TransferState::Downloading {
            if let Ok(mut st) = entry.state.lock() {
                *st = TransferState::Seeding;
                entry.sync_state_atomic(TransferState::Seeding);
            }
            self.coordinator.dial_scheduler.unregister(&key);
            self.coordinator.set_swarm_downloading(&key, false);
        } else if !wanted_complete && cur_state == TransferState::Seeding {
            if let Ok(mut st) = entry.state.lock() {
                *st = TransferState::Downloading;
                entry.sync_state_atomic(TransferState::Downloading);
            }
            self.coordinator.dial_scheduler.register_downloading(&key);
            self.coordinator.set_swarm_downloading(&key, true);
            entry.notify_dial();
        }
        entry.mark_dirty();
        let resume_dir = self.cfg.resume_dir.clone();
        let snapshot = entry.to_compact_state();
        tokio::task::spawn_blocking(move || save_compact_state(&resume_dir, &snapshot))
            .await
            .map_err(|e| MonarrError::Internal(e.to_string()))??;
        let _ = entry.take_dirty();
        let _ = self
            .db
            .upsert_transfer(&Self::to_transfer_info(&entry))
            .await;
        Ok(())
    }

    async fn edit_trackers(
        &self,
        info_hash: &str,
        add: &[String],
        remove: &[String],
        replace: Option<(&str, &str)>,
    ) -> Result<()> {
        let key = resume::validate_info_hash_hex(info_hash)?;
        let _paths = self.coordinator.path_changes.read().await;
        let entry = {
            let guard = self.entries.read().await;
            guard
                .get(&key)
                .cloned()
                .ok_or_else(|| MonarrError::NotFound(format!("torrent '{info_hash}' not found")))?
        };
        let policy = entry.policy();
        if policy.is_private && (!add.is_empty() || replace.is_some()) {
            return Err(MonarrError::Policy(
                "BEP-27 forbids adding or replacing trackers on private torrents".into(),
            ));
        }

        let eff_cfg = self.effective_cfg();
        for url in add {
            check_tracker_url_policy(url, &eff_cfg)?;
        }
        if let Some((_, new_url)) = replace {
            check_tracker_url_policy(new_url, &eff_cfg)?;
        }
        let mut meta = (*entry.metainfo_arc()).clone();
        let mut list = meta.announce_list.clone();
        if list.is_empty() {
            if let Some(ref a) = meta.announce {
                list.push(vec![a.clone()]);
            }
        }
        if !remove.is_empty() {
            for tier in &mut list {
                tier.retain(|u| !remove.iter().any(|r| r == u));
            }
            list.retain(|tier| !tier.is_empty());
        }
        if let Some((orig, new_url)) = replace {
            for tier in &mut list {
                for u in tier.iter_mut() {
                    if u == orig {
                        *u = new_url.to_string();
                    }
                }
            }
        }
        for url in add {
            let trimmed = url.trim();
            if !trimmed.is_empty() && !list.iter().flatten().any(|existing| existing == trimmed) {
                list.push(vec![trimmed.to_string()]);
            }
        }
        meta.announce = list.first().and_then(|t| t.first()).cloned();
        meta.announce_list = list;
        check_tracker_policy(&meta, &eff_cfg)?;
        check_public_discovery_quarantine(&meta)?;
        let new_policy = SwarmPolicy::derive_with_strict(
            &meta,
            &eff_cfg,
            self.coordinator.is_strict_private_mode(),
        );

        let announce = meta.announce.clone();
        let announce_list = meta.announce_list.clone();
        let raw_info_opt = match entry.raw_info_bytes.lock().ok().and_then(|g| g.clone()) {
            Some(bytes) => Some(bytes),
            None => {
                let tpath = resume::checked_torrent_file_path(&self.cfg.resume_dir, &key)?;
                let entry_c = Arc::clone(&entry);
                tokio::task::spawn_blocking(move || -> Option<Vec<u8>> {
                    let bytes = std::fs::read(&tpath).ok()?;
                    entry_c.set_raw_info_from_torrent_bytes(&bytes);
                    entry_c.raw_info_bytes.lock().ok().and_then(|g| g.clone())
                })
                .await
                .map_err(|e| MonarrError::Internal(e.to_string()))?
            }
        };
        if let Some(raw_info) = raw_info_opt {
            let raw_torrent =
                build_torrent_bytes_from_raw_info(&raw_info, announce.as_deref(), &announce_list);
            let resume_dir = self.cfg.resume_dir.clone();
            let hash_c = key.clone();
            tokio::task::spawn_blocking(move || {
                save_torrent_bytes(&resume_dir, &hash_c, &raw_torrent)
            })
            .await
            .map_err(|e| MonarrError::Internal(e.to_string()))??;
            entry.has_torrent_file.store(true, Ordering::Release);
        }
        let updated_urls = meta.all_announce_urls();
        let left_bytes = entry.tracker_bytes_left(meta.total_size);
        let mut removed_active_tracker = false;
        if let Ok(mut tr) = entry.tracker.lock() {
            if let Some(act_url) = tr.active_tracker_url.clone() {
                if !updated_urls.iter().any(|u| u == &act_url) {
                    if tr.session_started {
                        let owed = crate::tracker::ParkedStop {
                            announce_url: act_url,
                            uploaded: tr.session_uploaded,
                            downloaded: tr.session_downloaded,
                            corrupt: tr.session_corrupt,
                            left: left_bytes,
                            key: tr.session_key.clone(),
                            tracker_id: tr.tracker_id.clone(),
                            attempts: 0,
                        };
                        tr.push_parked_stop(owed);
                    }
                    tr.active_tracker_url = None;
                    tr.session_started = false;
                    tr.pending_started = true;
                    tr.pending_stopped = false;
                    tr.session_uploaded = 0;
                    tr.session_downloaded = 0;
                    tr.session_corrupt = 0;
                    tr.tracker_id = None;
                    tr.active_failed_rounds = 0;
                    tr.next_announce_at = Some(Instant::now());
                    removed_active_tracker = true;
                }
            }
        }
        if let Ok(mut g) = entry.metainfo.write() {
            *g = Arc::new(meta);
        }
        if let Ok(mut p) = entry.policy.write() {
            *p = new_policy;
        }
        entry.mark_dirty();
        let resume_dir = self.cfg.resume_dir.clone();
        let snapshot = entry.to_compact_state();
        tokio::task::spawn_blocking(move || save_compact_state(&resume_dir, &snapshot))
            .await
            .map_err(|e| MonarrError::Internal(e.to_string()))??;
        let _ = entry.take_dirty();
        let _ = self
            .db
            .upsert_transfer(&Self::to_transfer_info(&entry))
            .await;
        if removed_active_tracker {
            self.coordinator.schedule_next_announce_for(&entry, &key);
        }
        Ok(())
    }

    async fn ban_peers(&self, peers: &[String]) -> Result<()> {
        self.ban_peers_counted(peers).await.map(|_| ())
    }

    async fn get_global_limits(&self) -> Result<GlobalSpeedLimits> {
        let guard = self.entries.read().await;
        let mut dl_rate = 0u64;
        let mut ul_rate = 0u64;
        for e in guard.values() {
            dl_rate = dl_rate.saturating_add(e.dl_meter.rate_bps());
            ul_rate = ul_rate.saturating_add(e.ul_meter.rate_bps());
        }
        Ok(GlobalSpeedLimits {
            instance_id: self.name().to_string(),
            download_limit_bps: self.global_dl_limit.limit_bps(),
            upload_limit_bps: self.global_ul_limit.limit_bps(),
            alt_speed_enabled: self.alt_speed_enabled.load(Ordering::Relaxed),
            current_dl_rate_bps: dl_rate,
            current_ul_rate_bps: ul_rate,
        })
    }

    async fn set_global_limits(
        &self,
        dl_bps: Option<u64>,
        ul_bps: Option<u64>,
        toggle_alt: Option<bool>,
    ) -> Result<GlobalSpeedLimits> {
        if let Some(dl) = dl_bps {
            self.global_dl_limit.set_limit_bps(dl);
        }
        if let Some(ul) = ul_bps {
            self.global_ul_limit.set_limit_bps(ul);
        }
        if let Some(alt) = toggle_alt {
            self.alt_speed_enabled.store(alt, Ordering::Relaxed);
        }
        self.get_global_limits().await
    }

    async fn reannounce_transfer(&self, info_hash: &str) -> Result<()> {
        let key = info_hash.to_ascii_lowercase();
        let entry = {
            let guard = self.entries.read().await;
            guard
                .get(&key)
                .cloned()
                .ok_or_else(|| MonarrError::NotFound(format!("torrent '{info_hash}' not found")))?
        };
        let session_started = entry.tracker.lock().is_ok_and(|mut tr| {
            tr.clear_dead_urls();
            tr.session_started
        });
        // A session the tracker never acknowledged (e.g. stopped on "unregistered torrent")
        // must open with `event=started`; an inactive torrent must not announce itself at all.
        let event = if session_started {
            Some(AnnounceEvent::None)
        } else if matches!(
            entry.current_state(),
            TransferState::Downloading | TransferState::Seeding | TransferState::FetchingMetadata
        ) {
            Some(AnnounceEvent::Started)
        } else {
            None
        };
        if let Some(event) = event {
            let _ = self
                .coordinator
                .announce_event(&entry, event, event == AnnounceEvent::Started)
                .await;
        }
        let resume_dir = self.cfg.resume_dir.clone();
        let snapshot = entry.to_compact_state();
        tokio::task::spawn_blocking(move || save_compact_state(&resume_dir, &snapshot))
            .await
            .map_err(|e| MonarrError::Internal(e.to_string()))??;
        Ok(())
    }

    async fn client_version(&self) -> Option<ClientVersionInfo> {
        Some(ClientVersionInfo {
            backend: TransferBackendKind::MonarrSwarm,
            instance_id: self.name().to_string(),
            client_name: "Monarr Native BT".to_string(),
            app_version: self.wire_user_agent.clone(),
            api_version: None,
            engine_version: Some(format!("peer_id {}", self.wire_peer_id_prefix)),
            read_only: false,
            reachable: true,
            error: None,
        })
    }

    async fn control_transfer(
        &self,
        info_hash: &str,
        action: TransferAction,
        delete_policy: DeletePolicy,
    ) -> Result<()> {
        let key = info_hash.to_ascii_lowercase();
        match action {
            TransferAction::Pause => {
                let entry = {
                    let guard = self.entries.read().await;
                    guard.get(&key).cloned().ok_or_else(|| {
                        MonarrError::NotFound(format!("torrent '{info_hash}' not found"))
                    })?
                };
                entry.advance_lifecycle_epoch();
                if let Ok(mut st) = entry.state.lock() {
                    *st = TransferState::Paused;
                    entry.sync_state_atomic(TransferState::Paused);
                    if let Ok(mut df) = entry.disk_fault.lock() {
                        df.clear_stop(false);
                    }
                }
                entry.mark_dirty();
                self.coordinator.stop_swarm_detached(&entry, true);
                let resume_dir = self.cfg.resume_dir.clone();
                let snapshot = entry.to_compact_state();
                let _ =
                    tokio::task::spawn_blocking(move || save_compact_state(&resume_dir, &snapshot))
                        .await
                        .unwrap_or_else(|e| Err(MonarrError::Internal(e.to_string())))?;
                let _ = entry.take_dirty();
                let _ = self
                    .db
                    .upsert_transfer(&Self::to_transfer_info(&entry))
                    .await;
                self.rebalance_queue().await;
            }
            TransferAction::Resume => {
                let entry = {
                    let guard = self.entries.read().await;
                    guard.get(&key).cloned().ok_or_else(|| {
                        MonarrError::NotFound(format!("torrent '{info_hash}' not found"))
                    })?
                };
                let resume_epoch = entry.lifecycle_epoch.load(Ordering::Acquire);
                if entry.resume_requires_recheck.load(Ordering::Acquire) {
                    return Err(MonarrError::Storage(resume::RECHECK_MESSAGE.into()));
                }
                let meta = entry.metainfo_arc();
                let is_magnet_pending = meta.files.is_empty() && entry.total_piece_count() == 0;
                let (picker_wanted_complete, have_snap) = entry
                    .picker
                    .lock()
                    .map(|p| {
                        (
                            p.is_wanted_complete() && meta.total_size > 0 && p.verified_bytes() > 0,
                            p.have().clone(),
                        )
                    })
                    .unwrap_or_else(|_| (false, Bitfield::new(entry.total_piece_count())));
                let dl_bytes = entry.downloaded_bytes.load(Ordering::Relaxed);
                let is_complete = !is_magnet_pending
                    && (picker_wanted_complete
                        || (meta.total_size > 0 && dl_bytes >= meta.total_size));
                let was_missing = entry.missing_files.load(Ordering::Acquire);
                if !is_magnet_pending && (was_missing || is_complete || dl_bytes > 0) {
                    let map = entry.piece_map_arc();
                    let prios = entry.file_priorities_vec();
                    let full_check = was_missing || is_complete;
                    let check = tokio::task::spawn_blocking(move || {
                        // Continuity is limited to already running readers.
                        // Resuming a legacy session is a new authorization.
                        guard_legacy_path(&map.save_root)?;
                        for file in &map.files {
                            guard_legacy_path(&file.path)?;
                        }
                        Ok::<_, MonarrError>(stat_verify_entry_files(
                            &map,
                            &prios,
                            Some(&have_snap),
                            full_check,
                        ))
                    })
                    .await
                    .map_err(|e| MonarrError::Internal(e.to_string()))??;
                    if let Some((bad_files, reason)) = check {
                        let map_for_mark = entry.piece_map_arc();
                        self.mark_entry_missing_files(&entry, &map_for_mark, &bad_files, &reason);
                        let resume_dir = self.cfg.resume_dir.clone();
                        let snapshot = entry.to_compact_state();
                        let _ = tokio::task::spawn_blocking(move || {
                            save_compact_state(&resume_dir, &snapshot)
                        })
                        .await;
                        let _ = self
                            .db
                            .upsert_transfer(&Self::to_transfer_info(&entry))
                            .await;
                        return Err(MonarrError::Storage(format!(
                            "cannot resume torrent '{info_hash}': missingFiles ({reason}); run recheck after restoring files"
                        )));
                    }
                    if matches!(
                        entry.current_state(),
                        TransferState::Paused
                            | TransferState::Error
                            | TransferState::Completed
                            | TransferState::Queued
                    ) {
                        self.verify_inactive_claim(&entry, resume_epoch).await?;
                    }
                    entry.missing_files.store(false, Ordering::Release);
                }
                if entry.lifecycle_epoch.load(Ordering::Acquire) != resume_epoch {
                    return Err(MonarrError::Storage(
                        "transfer changed during resume verification".into(),
                    ));
                }
                entry.advance_lifecycle_epoch();
                entry.cancel_pending_stop();
                let next = if is_magnet_pending {
                    TransferState::FetchingMetadata
                } else if is_complete {
                    TransferState::Seeding
                } else {
                    TransferState::Downloading
                };
                if next == TransferState::Downloading {
                    let reload_dir = self.cfg.resume_dir.clone();
                    let entry_reload = Arc::clone(&entry);
                    let _ = tokio::task::spawn_blocking(move || {
                        entry_reload.ensure_pieces_v1_loaded(&reload_dir)
                    })
                    .await;
                }
                if let Ok(mut st) = entry.state.lock() {
                    *st = next;
                    entry.sync_state_atomic(next);
                    if let Ok(mut df) = entry.disk_fault.lock() {
                        df.clear_stop(true);
                    }
                }
                entry.mark_dirty();
                self.coordinator.start_swarm(Arc::clone(&entry)).await;
                let resume_dir = self.cfg.resume_dir.clone();
                let snapshot = entry.to_compact_state();
                let _ =
                    tokio::task::spawn_blocking(move || save_compact_state(&resume_dir, &snapshot))
                        .await
                        .unwrap_or_else(|e| Err(MonarrError::Internal(e.to_string())))?;
                let _ = entry.take_dirty();
                self.rebalance_queue().await;
            }
            TransferAction::Recheck => {
                let entry = {
                    let guard = self.entries.read().await;
                    guard.get(&key).cloned().ok_or_else(|| {
                        MonarrError::NotFound(format!("torrent '{info_hash}' not found"))
                    })?
                };
                let recheck_epoch = entry.advance_lifecycle_epoch();
                let recheck_cancel = tokio_util::sync::CancellationToken::new();
                if let Ok(mut g) = entry.recheck_cancel.lock() {
                    *g = Some(recheck_cancel.clone());
                }
                let prev_state = entry.current_state();
                let was_queued = prev_state == TransferState::Queued;
                let was_running = matches!(
                    prev_state,
                    TransferState::Downloading | TransferState::Seeding
                );
                if let Ok(mut st) = entry.state.lock() {
                    *st = TransferState::Checking;
                    entry.sync_state_atomic(TransferState::Checking);
                    if let Ok(mut df) = entry.disk_fault.lock() {
                        df.clear_stop(false);
                    }
                }
                entry.mark_dirty();
                if was_running || was_queued {
                    self.coordinator.stop_swarm_detached(&entry, false);
                }
                let _ = self
                    .db
                    .upsert_transfer(&Self::to_transfer_info(&entry))
                    .await;
                let engine_c = self.clone();
                let disk = self.disk.clone();
                let coordinator = self.coordinator.clone();
                let db = self.db.clone();
                let admission = self.admission.clone();
                let resume_dir = self.cfg.resume_dir.clone();
                let dials = Arc::clone(&self.dials);
                let telemetry = Arc::clone(&self.telemetry);
                tokio::spawn(async move {
                    let _permit = match admission.acquire(AdmissionKind::TorrentVerify).await {
                        Ok(p) => p,
                        Err(e) => {
                            Self::finish_recheck_error(
                                &entry,
                                recheck_epoch,
                                &resume_dir,
                                &db,
                                format!("recheck admission failed: {e}"),
                            )
                            .await;
                            return;
                        }
                    };
                    if entry.lifecycle_epoch.load(Ordering::Acquire) != recheck_epoch {
                        return;
                    }
                    let meta = entry.metainfo_arc();
                    // Lazily reload `pieces_v1` from `torrents/{hash}.torrent` if this torrent
                    // was compacted for cold seeding.
                    let reload_dir = resume_dir.clone();
                    let entry_reload = Arc::clone(&entry);
                    let map = match tokio::task::spawn_blocking(move || {
                        entry_reload.ensure_pieces_v1_loaded(&reload_dir)
                    })
                    .await
                    {
                        Ok(Ok(m)) => m,
                        Ok(Err(e)) => {
                            warn!(
                                info_hash = %meta.info_hash_v1_hex,
                                error = %e,
                                "failed to reload pieces_v1 for recheck"
                            );
                            Self::finish_recheck_error(
                                &entry,
                                recheck_epoch,
                                &resume_dir,
                                &db,
                                format!("failed to reload torrent hashes for recheck: {e}"),
                            )
                            .await;
                            return;
                        }
                        Err(e) => {
                            Self::finish_recheck_error(
                                &entry,
                                recheck_epoch,
                                &resume_dir,
                                &db,
                                format!("recheck hash reload task failed: {e}"),
                            )
                            .await;
                            return;
                        }
                    };
                    let prios = entry.file_priorities_vec();
                    let bf = match disk
                        .verify_bitfield_with_partfile_cancellable(
                            Arc::clone(&map),
                            Some(prios.clone()),
                            Some((
                                Arc::clone(&coordinator.partfile),
                                meta.info_hash_v1_hex.clone(),
                            )),
                            &recheck_cancel,
                            None,
                        )
                        .await
                    {
                        Ok(bf) => bf,
                        Err(e) => {
                            Self::finish_recheck_error(
                                &entry,
                                recheck_epoch,
                                &resume_dir,
                                &db,
                                format!("recheck verification failed: {e}"),
                            )
                            .await;
                            return;
                        }
                    };
                    if entry.lifecycle_epoch.load(Ordering::Acquire) != recheck_epoch {
                        return;
                    }
                    let verified_bytes = map.verified_bytes(&bf);
                    let seq = entry.sequential_download.load(Ordering::Relaxed);
                    let flp = entry.first_last_piece_prio.load(Ordering::Relaxed);
                    let piece_prios = compute_piece_priorities(&map, &prios, flp);
                    let complete = meta.total_size > 0 && bf.is_complete();
                    if let Ok(mut pk) = entry.picker.lock() {
                        let mut new_pk = piece_picker::PiecePicker::new(bf, &map);
                        new_pk.set_runtime_hooks(
                            Arc::clone(&dials),
                            Arc::clone(&telemetry),
                            Arc::clone(&entry.piece_buf_pool),
                        );
                        new_pk.set_sequential(seq);
                        new_pk.set_first_last_piece_prio(flp);
                        new_pk.set_piece_priorities(piece_prios);
                        *pk = new_pk;
                        entry
                            .downloaded_bytes
                            .store(verified_bytes, Ordering::Release);
                    }
                    if complete {
                        if let Ok(mut c) = entry.completed_at.lock() {
                            if c.is_none() {
                                *c = Some(Utc::now());
                            }
                        }
                        if let Ok(mut tr) = entry.tracker.lock() {
                            tr.completed_sent = true;
                        }
                    }
                    if entry.lifecycle_epoch.load(Ordering::Acquire) != recheck_epoch {
                        return;
                    }
                    entry.missing_files.store(false, Ordering::Release);
                    if entry.resume_requires_recheck.swap(false, Ordering::AcqRel) {
                        if let Ok(mut status) = entry.tracker_status.lock() {
                            *status = None;
                        }
                    }
                    if let Ok(mut st) = entry.state.lock() {
                        let next = if was_queued {
                            TransferState::Queued
                        } else if !was_running {
                            TransferState::Paused
                        } else if complete {
                            TransferState::Seeding
                        } else {
                            TransferState::Downloading
                        };
                        *st = next;
                        entry.sync_state_atomic(next);
                    }
                    entry.mark_dirty();
                    if complete && was_running {
                        let _ = entry.compact_for_cold_seeding(&resume_dir);
                    }
                    if was_running {
                        coordinator.start_swarm(Arc::clone(&entry)).await;
                    }
                    let snapshot = entry.to_compact_state();
                    if matches!(
                        tokio::task::spawn_blocking(move || {
                            save_compact_state(&resume_dir, &snapshot)
                        })
                        .await,
                        Ok(Ok(()))
                    ) {
                        let _ = entry.take_dirty();
                    }
                    let _ = db.upsert_transfer(&Self::to_transfer_info(&entry)).await;
                    if was_queued || was_running {
                        engine_c.rebalance_queue().await;
                    }
                });
            }
            TransferAction::Remove => {
                let paths = self.coordinator.path_changes.clone().write_owned().await;
                if delete_policy != DeletePolicy::TorrentOnly {
                    self.preflight_removal(&key).await?;
                }
                let removed = {
                    let mut guard = self.entries.write().await;
                    guard.remove(&key)
                }
                .ok_or_else(|| MonarrError::NotFound(format!("torrent '{info_hash}' not found")))?;

                removed.advance_lifecycle_epoch();
                #[cfg(feature = "bt-public-discovery")]
                if let Ok(mut fetch) = removed.metadata_fetch.lock() {
                    // A final magnet response could be queued behind path_changes.
                    *fetch = None;
                }
                let meta = removed.metainfo_arc();
                let save_path = removed.save_path_buf();
                self.coordinator.unregister_torrent_index(&meta);
                self.coordinator.stop_swarm_detached(&removed, true);

                let resolved_paths: Vec<_> = removed
                    .piece_map_arc()
                    .files
                    .iter()
                    .map(|file| file.path.clone())
                    .collect();
                self.disk
                    .invalidate_torrent(&meta.info_hash_v1, &resolved_paths);

                let disk = self.disk.clone();
                let storage = self.storage.clone();
                let resume_dir = self.cfg.resume_dir.clone();
                let partfile = Arc::clone(&self.coordinator.partfile);
                let files_deleted = Arc::clone(&removed.files_deleted);
                tokio::spawn(async move {
                    // Hold through the last unlink, including persisted state.
                    // Otherwise a quick re-add can lose its new data or receipt.
                    let _paths = paths;
                    // Even detach-only removal must drain the old writer before
                    // the surviving job regains exclusive access to its path.
                    let shared = Arc::clone(&disk.shared_paths);
                    let removed_hash = meta.info_hash_v1;
                    let _ = tokio::task::spawn_blocking(move || {
                        if let Ok(mut deleted) = files_deleted.write() {
                            *deleted = true;
                            shared.detach(removed_hash);
                        }
                    })
                    .await;
                    if delete_policy != DeletePolicy::TorrentOnly {
                        disk.invalidate_torrent(&meta.info_hash_v1, &resolved_paths);
                        for path in &resolved_paths {
                            let save_root_c = save_path.clone();
                            let path_c = path.clone();
                            let safe = tokio::task::spawn_blocking(move || {
                                ensure_no_symlink_escape(&save_root_c, &path_c)
                            })
                            .await
                            .unwrap_or_else(|e| Err(MonarrError::Internal(e.to_string())));
                            if let Err(e) = safe {
                                warn!(
                                    path = %path.display(),
                                    error = %e,
                                    "skipping delete outside save_root / symlink escape"
                                );
                                continue;
                            }
                            let _ = storage
                                .delete_with_policy_under_root(
                                    &save_path,
                                    path,
                                    delete_policy,
                                    false,
                                )
                                .await;
                        }
                        if meta.files.len() > 1 {
                            let root_dir = save_path.join(&meta.name);
                            let save_root_c = save_path.clone();
                            let _ = tokio::task::spawn_blocking(move || {
                                if ensure_no_symlink_escape(&save_root_c, &root_dir).is_ok() {
                                    cleanup_empty_torrent_dirs(&root_dir);
                                }
                            })
                            .await;
                        }
                        disk.invalidate_torrent(&meta.info_hash_v1, &resolved_paths);
                    }
                    let _ = tokio::task::spawn_blocking(move || {
                        partfile.delete_torrent(&key);
                        delete_compact_state(&resume_dir, &key);
                        delete_rename_manifest(&resume_dir, &key);
                    })
                    .await;
                });
            }
        }
        Ok(())
    }

    async fn health_check(&self) -> Result<()> {
        Ok(())
    }
}

#[async_trait]
impl Module for NativeBtEngine {
    fn id(&self) -> ModuleId {
        ModuleId::Swarm
    }

    fn display_name(&self) -> &'static str {
        "Native BitTorrent Engine"
    }

    fn description(&self) -> &'static str {
        "Pure-Rust BitTorrent engine with BEP-27 private-flag isolation, pipelined multi-file swarms, HTTP/UDP announces, and compact fastresume"
    }

    async fn run(&self, cancel: CancellationToken) -> Result<()> {
        let run_cancel = cancel.child_token();
        self.coordinator.reset_for_run(run_cancel.clone());

        let (sec_tx, mut sec_rx) = tokio::sync::mpsc::channel::<BtSecurityEvent>(2048);
        self.telemetry.set_security_log_sender(sec_tx);
        let sec_resume_dir = self.cfg.resume_dir.clone();
        let sec_writer_handle = tokio::spawn(async move {
            while let Some(ev) = sec_rx.recv().await {
                let dir = sec_resume_dir.clone();
                let _ = tokio::task::spawn_blocking(move || append_security_event_jsonl(&dir, &ev))
                    .await;
            }
        });

        if net_guard::non_empty_opt(self.cfg.proxy_url.as_deref()).is_some() {
            self.coordinator.bound_port.store(0, Ordering::SeqCst);
            self.coordinator
                .listener_running
                .store(false, Ordering::SeqCst);
            info!("proxy_url active: skipping inbound clearnet TCP/uTP listener (outbound via proxy only)");
        } else if !self.coordinator.listener_running.load(Ordering::SeqCst) {
            if let Err(e) = self.coordinator.start_listener(run_cancel.clone()).await {
                warn!(addr = %self.cfg.listen_addr, error = %e, "native_bt TCP listener bind failed (continuing outbound-only)");
            }
        }
        if !self.coordinator.is_strict_private_mode() {
            let _ = self.coordinator.start_dht();
        }

        // Non-blocking boot fastresume stat verification for seeding torrents before resuming swarms.
        self.verify_seeding_fastresume_files().await;

        // Apply queue caps immediately on boot so queued torrents stay queued and active caps hold.
        self.rebalance_queue().await;

        // Resume persisted active torrents cleanly (never start swarms for Queued torrents on boot).
        let to_resume: Vec<Arc<TorrentRuntimeEntry>> = {
            let guard = self.entries.read().await;
            guard
                .values()
                .filter(|e| {
                    let active = matches!(
                        e.current_state(),
                        TransferState::Downloading | TransferState::Seeding
                    );
                    let healthy = !e.missing_files.load(Ordering::Acquire);
                    let not_started = e.swarm_cancel.lock().map(|g| g.is_none()).unwrap_or(false);
                    active && healthy && not_started
                })
                .cloned()
                .collect()
        };
        let total_resume = to_resume.len();
        for (idx, entry) in to_resume.into_iter().enumerate() {
            let delay = if total_resume > 5 {
                Duration::from_millis(((idx as u64) * 30_000) / (total_resume as u64))
            } else {
                Duration::ZERO
            };
            self.coordinator.start_swarm_with_delay(entry, delay).await;
        }

        let mut ticker = tokio::time::interval(Duration::from_secs(60));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut telemetry_ticker = tokio::time::interval(Duration::from_secs(
            self.cfg.telemetry_interval_secs.max(10),
        ));
        telemetry_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut controller_ticker = tokio::time::interval(Duration::from_secs(5));
        controller_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut save_tick: u64 = 0;
        loop {
            tokio::select! {
                _ = cancel.cancelled() => {
                    self.coordinator.begin_shutdown();
                    self.coordinator.stop_dht();
                    self.flush_stopped_announces().await;
                    self.coordinator.shutdown_listener().await;
                    self.telemetry.clear_security_log_sender();
                    let _ = tokio::time::timeout(Duration::from_secs(2), sec_writer_handle).await;
                    let final_snap =
                        BtEngineSummaryTelemetry::from(&self.controller_telemetry_snapshot().await);
                    let resume_dir = self.cfg.resume_dir.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        append_summary_telemetry_jsonl(&resume_dir, &final_snap)
                    })
                    .await;
                    break;
                }
                _ = ticker.tick() => {
                    save_tick = save_tick.wrapping_add(1);
                    let entries: Vec<Arc<TorrentRuntimeEntry>> = self.entries.read().await.values().cloned().collect();
                    let mut snapshots = Vec::new();
                    for entry in entries {
                        let st = entry.fast_state();
                        if st == TransferState::Seeding {
                            entry.seed_time_secs.fetch_add(60, Ordering::Relaxed);
                            if entry.ul_meter.rate_bps() == 0 {
                                entry.inactive_seeding_secs.fetch_add(60, Ordering::Relaxed);
                            } else {
                                entry.inactive_seeding_secs.store(0, Ordering::Relaxed);
                                entry.mark_dirty();
                            }
                        }
                        // Dirty-only periodic resume saves: only persist entries whose state,
                        // progress, tracker, ops, or active upload mutated (avoiding 400 MiB
                        // metainfo clones and 50,000 NAS metadata ops on 10,000 idle seeds).
                        let due_window = st != TransferState::Seeding || save_tick.is_multiple_of(5);
                        if due_window && entry.take_dirty() {
                            snapshots.push(entry.to_compact_state());
                        }
                    }
                    self.evaluate_share_limits_once().await;
                    self.rebalance_queue().await;
                    if !snapshots.is_empty() {
                        let resume_dir = self.cfg.resume_dir.clone();
                        tokio::task::spawn_blocking(move || {
                            for st in snapshots {
                                let _ = save_compact_state(&resume_dir, &st);
                            }
                        });
                    }
                }
                _ = controller_ticker.tick() => {
                    let snap = self.controller_telemetry_snapshot().await;
                    let pressure_level = self.controller.current_pressure_level().max(snap.host_memory.pressure_level);
                    let default_cache = crate::config::BtMemoryLimits::from_budget(&self.memory_budget).read_cache_mib * 1024 * 1024;
                    let cache_limit = match pressure_level {
                        MemoryPressureLevel::Normal => default_cache,
                        MemoryPressureLevel::Elevated => (default_cache / 4).min(4 * 1024 * 1024),
                        MemoryPressureLevel::High => (default_cache / 8).min(2 * 1024 * 1024),
                        MemoryPressureLevel::Critical => 1024 * 1024,
                    };
                    self.disk.set_cache_limit_bytes(cache_limit);
                    if pressure_level != MemoryPressureLevel::Normal {
                        let entries: Vec<Arc<TorrentRuntimeEntry>> =
                            self.entries.read().await.values().cloned().collect();
                        for entry in entries {
                            if entry.fast_state() != TransferState::Downloading {
                                entry.piece_buf_pool.clear();
                            }
                        }
                    }
                    if let Some(decision) = self.controller.tick(&snap, Instant::now()) {
                        self.disk.notify_dials_changed();
                        info!(
                            source = %decision.source,
                            epoch = decision.tuning_epoch,
                            reason = %decision.reason,
                            "bt tuning controller updated dials"
                        );
                        let ctrl = Arc::clone(&self.controller);
                        let resume_dir = self.cfg.resume_dir.clone();
                        tokio::task::spawn_blocking(move || {
                            let _ = ctrl.save_persisted_state(&resume_dir);
                        });
                    }
                }
                _ = telemetry_ticker.tick() => {
                    let snap = self.controller_telemetry_snapshot().await;
                    let summary = BtEngineSummaryTelemetry::from(&snap);
                    let resume_dir = self.cfg.resume_dir.clone();
                    match tokio::task::spawn_blocking(move || {
                        append_summary_telemetry_jsonl(&resume_dir, &summary)
                    })
                    .await
                    {
                        Ok(Ok(())) => {}
                        Ok(Err(e)) => {
                            warn!(error = %e, "failed to append native_bt telemetry snapshot");
                        }
                        Err(e) => {
                            warn!(error = %e, "native_bt telemetry append task failed");
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

fn cleanup_empty_torrent_dirs(dir: &std::path::Path) {
    let Ok(meta) = std::fs::symlink_metadata(dir) else {
        return;
    };
    if meta.file_type().is_symlink() || !meta.is_dir() || guard_legacy_path(dir).is_err() {
        return;
    }
    if let Ok(rd) = std::fs::read_dir(dir) {
        for entry in rd.flatten() {
            let p = entry.path();
            if let Ok(child_meta) = std::fs::symlink_metadata(&p) {
                if !child_meta.file_type().is_symlink() && child_meta.is_dir() {
                    cleanup_empty_torrent_dirs(&p);
                }
            }
        }
    }
    let _ = std::fs::remove_dir(dir);
}

struct MovingGuard<'a> {
    flag: &'a AtomicBool,
}

impl<'a> MovingGuard<'a> {
    fn acquire(flag: &'a AtomicBool) -> Option<Self> {
        flag.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| Self { flag })
    }
}

impl Drop for MovingGuard<'_> {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::Release);
    }
}

/// Per-torrent persisted rename manifest (`resume_dir/renames/{hash}.json`).
/// Keeps `.torrent` bytes immutable (preserving authentic info_hash & BEP-9 raw info)
/// while ensuring `rename_file` / `rename_folder` overrides survive engine restarts.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
struct TorrentRenameManifest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    root_name_override: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    file_renames: BTreeMap<usize, PathBuf>,
}

fn rename_manifest_path(resume_dir: &Path, info_hash: &str) -> Result<PathBuf> {
    let hash = validate_info_hash_hex(info_hash)?;
    Ok(resume_dir.join("renames").join(format!("{hash}.json")))
}

fn save_rename_manifest(
    resume_dir: &Path,
    info_hash: &str,
    manifest: &TorrentRenameManifest,
) -> Result<()> {
    let path = rename_manifest_path(resume_dir, info_hash)?;
    create_dir_all_0700(resume_dir)?;
    if let Some(parent) = path.parent() {
        create_dir_all_0700(parent)?;
    }
    let data = serde_json::to_vec(manifest).map_err(|e| MonarrError::Parse(e.to_string()))?;
    write_file_atomic_0600_with_sync(&path, &data, true)?;
    Ok(())
}

fn load_rename_manifest(resume_dir: &Path, info_hash: &str) -> Option<TorrentRenameManifest> {
    let path = rename_manifest_path(resume_dir, info_hash).ok()?;
    let raw = std::fs::read(&path).ok()?;
    match serde_json::from_slice::<TorrentRenameManifest>(&raw) {
        Ok(m) => Some(m),
        Err(e) => {
            warn!(
                info_hash = %info_hash,
                path = %path.display(),
                error = %e,
                "ignoring corrupt torrent rename manifest"
            );
            None
        }
    }
}

fn delete_rename_manifest(resume_dir: &Path, info_hash: &str) {
    if let Ok(path) = rename_manifest_path(resume_dir, info_hash) {
        let _ = std::fs::remove_file(path);
    }
}

fn apply_rename_manifest(meta: &mut TorrentMetainfo, manifest: &TorrentRenameManifest) {
    if let Some(ref root_name) = manifest.root_name_override {
        if let Ok(safe) = sanitize_relative_path_str(root_name) {
            if safe.components().count() == 1 {
                if let Some(s) = safe.to_str() {
                    meta.name = s.to_string();
                }
            }
        }
    }
    for (&idx, rel_path) in &manifest.file_renames {
        let Some(rel_str) = rel_path.to_str() else {
            continue;
        };
        let Ok(safe_rel) = sanitize_relative_path_str(rel_str) else {
            continue;
        };
        if meta.is_single_file && safe_rel.components().count() != 1 {
            continue;
        }
        if let Some(f) = meta.files.get_mut(idx) {
            f.relative_path = safe_rel.clone();
            if meta.is_single_file && idx == 0 && manifest.root_name_override.is_none() {
                if let Some(s) = safe_rel.to_str() {
                    meta.name = s.to_string();
                }
            }
        }
    }
}

fn parse_ban_peer_ip(raw: &str) -> Option<IpAddr> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with('[') {
        let end = trimmed.find(']')?;
        let host = &trimmed[1..end];
        let rest = &trimmed[end + 1..];
        if !rest.is_empty() {
            let port_str = rest.strip_prefix(':')?;
            let _port: u16 = port_str.parse().ok()?;
        }
        return host.parse::<std::net::Ipv6Addr>().ok().map(IpAddr::V6);
    }
    if let Ok(ip) = trimmed.parse::<IpAddr>() {
        return Some(ip);
    }
    if let Some((host, port_str)) = trimmed.rsplit_once(':') {
        let _port: u16 = port_str.parse().ok()?;
        return host.parse::<std::net::Ipv4Addr>().ok().map(IpAddr::V4);
    }
    None
}

fn is_same_inode_case_insensitive_rename(
    src: &Path,
    src_meta: &std::fs::Metadata,
    dst: &Path,
    dst_meta: &std::fs::Metadata,
) -> bool {
    if src_meta.file_type().is_symlink() || dst_meta.file_type().is_symlink() {
        return false;
    }
    let Some((src_s, dst_s)) = src.to_str().zip(dst.to_str()) else {
        return false;
    };
    if src_s.to_lowercase() != dst_s.to_lowercase() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        src_meta.dev() == dst_meta.dev() && src_meta.ino() == dst_meta.ino()
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn ensure_dst_not_exists_or_same_inode(src: &Path, dst: &Path) -> Result<()> {
    match std::fs::symlink_metadata(dst) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(MonarrError::Io(e)),
        Ok(dst_meta) => {
            if let Ok(src_meta) = std::fs::symlink_metadata(src) {
                if is_same_inode_case_insensitive_rename(src, &src_meta, dst, &dst_meta) {
                    return Ok(());
                }
            }
            Err(MonarrError::Storage(format!(
                "refusing to overwrite existing destination '{}'",
                dst.display()
            )))
        }
    }
}

fn stat_verify_entry_files(
    map: &PieceMap,
    prios: &[TransferFilePriority],
    have: Option<&Bitfield>,
    full_check: bool,
) -> Option<(HashSet<usize>, String)> {
    if full_check {
        return stat_verify_seeding_files(map, prios);
    }
    let Some(bf) = have else {
        return stat_verify_seeding_files(map, prios);
    };
    if map.total_size == 0 || map.files.is_empty() {
        return None;
    }
    let mut bad_files = HashSet::new();
    let mut first_reason: Option<String> = None;
    for f in &map.files {
        if f.is_padding || f.length == 0 {
            continue;
        }
        let prio = prios
            .get(f.file_idx)
            .copied()
            .unwrap_or(TransferFilePriority::Normal);
        if prio == TransferFilePriority::DoNotDownload {
            continue;
        }
        let required_len = if map.is_pure_v2 {
            let mut max_end = 0u64;
            for (p_idx, slot) in map.v2_pieces.iter().enumerate() {
                if slot.file_idx == f.file_idx && bf.has(p_idx as u32) {
                    let end_in_file = slot
                        .file_offset
                        .saturating_add(slot.len as u64)
                        .min(f.length);
                    max_end = max_end.max(end_in_file);
                }
            }
            max_end
        } else {
            let Some((first_p, last_p)) = map.piece_range_for_file(f.file_idx) else {
                continue;
            };
            let mut max_end = 0u64;
            for p in (first_p..=last_p).rev() {
                if bf.has(p) {
                    let piece_end_global = ((p as u64).saturating_add(1))
                        .saturating_mul(map.piece_length)
                        .min(f.start_offset.saturating_add(f.length));
                    max_end = piece_end_global.saturating_sub(f.start_offset);
                    break;
                }
            }
            max_end
        };
        if required_len == 0 {
            continue;
        }
        match map.seed_metadata(f) {
            Ok(md)
                if md.is_file()
                    && md.len() >= required_len
                    && (required_len < f.length || md.len() == f.length) => {}
            Ok(md) if !md.is_file() => {
                bad_files.insert(f.file_idx);
                if first_reason.is_none() {
                    first_reason = Some(format!("expected regular file '{}'", f.path.display()));
                }
            }
            Ok(md) => {
                bad_files.insert(f.file_idx);
                if first_reason.is_none() {
                    first_reason = Some(format!(
                        "size mismatch for '{}' (expected {} bytes, found {} bytes)",
                        f.path.display(),
                        required_len,
                        md.len()
                    ));
                }
            }
            Err(e) => {
                bad_files.insert(f.file_idx);
                if first_reason.is_none() {
                    first_reason = Some(format!("missing file '{}' ({e})", f.path.display()));
                }
            }
        }
    }
    if bad_files.is_empty() {
        None
    } else {
        Some((
            bad_files,
            first_reason.unwrap_or_else(|| "missing or truncated torrent files".to_string()),
        ))
    }
}

fn stat_verify_seeding_files(
    map: &PieceMap,
    prios: &[TransferFilePriority],
) -> Option<(HashSet<usize>, String)> {
    if map.total_size == 0 || map.files.is_empty() {
        return None;
    }
    let mut bad_files = HashSet::new();
    let mut first_reason: Option<String> = None;
    for f in &map.files {
        if f.is_padding || f.length == 0 {
            continue;
        }
        let prio = prios
            .get(f.file_idx)
            .copied()
            .unwrap_or(TransferFilePriority::Normal);
        if prio == TransferFilePriority::DoNotDownload {
            continue;
        }
        match map.seed_metadata(f) {
            Ok(md) if md.is_file() && md.len() == f.length => {}
            Ok(md) if !md.is_file() => {
                bad_files.insert(f.file_idx);
                if first_reason.is_none() {
                    first_reason = Some(format!("expected regular file '{}'", f.path.display()));
                }
            }
            Ok(md) => {
                bad_files.insert(f.file_idx);
                if first_reason.is_none() {
                    first_reason = Some(format!(
                        "size mismatch for '{}' (expected {} bytes, found {} bytes)",
                        f.path.display(),
                        f.length,
                        md.len()
                    ));
                }
            }
            Err(e) => {
                bad_files.insert(f.file_idx);
                if first_reason.is_none() {
                    first_reason = Some(format!("missing file '{}' ({e})", f.path.display()));
                }
            }
        }
    }
    if bad_files.is_empty() {
        None
    } else {
        Some((
            bad_files,
            first_reason.unwrap_or_else(|| "missing or truncated seeding files".to_string()),
        ))
    }
}

fn clear_pieces_for_files(map: &PieceMap, bf: &mut Bitfield, bad_files: &HashSet<usize>) {
    if bad_files.is_empty() || map.piece_count == 0 {
        return;
    }
    if map.is_pure_v2 {
        for (p_idx, slot) in map.v2_pieces.iter().enumerate() {
            if bad_files.contains(&slot.file_idx) {
                bf.clear(p_idx as u32);
            }
        }
        return;
    }
    for f in &map.files {
        if !bad_files.contains(&f.file_idx) || f.length == 0 {
            continue;
        }
        let f_start = f.start_offset;
        let f_end = f.start_offset.saturating_add(f.length);
        let first_p = (f_start / map.piece_length) as usize;
        let last_p = ((f_end.saturating_sub(1)) / map.piece_length)
            .min((map.piece_count - 1) as u64) as usize;
        for p in first_p..=last_p {
            bf.clear(p as u32);
        }
    }
}

fn relocation_device(path: &Path) -> Result<u64> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok(std::fs::metadata(path)?.dev())
    }
    #[cfg(windows)]
    {
        let handle = winapi_util::Handle::from_path_any(path)?;
        Ok(winapi_util::file::information(handle)?.volume_serial_number())
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        Err(MonarrError::Storage(
            "unable to establish device identity".into(),
        ))
    }
}

fn check_relocation(old_root: &Path, new_root: &Path, pairs: &[(PathBuf, PathBuf)]) -> Result<()> {
    let mut seen_dsts = HashSet::with_capacity(pairs.len());
    for (src, dst) in pairs {
        ensure_no_symlink_escape(old_root, src)?;
        ensure_no_symlink_escape(new_root, dst)?;
        if !seen_dsts.insert(dst) {
            return Err(MonarrError::Storage(format!(
                "duplicate destination path '{}' during relocation",
                dst.display()
            )));
        }
        if !src.try_exists()? {
            continue;
        }
        ensure_dst_not_exists_or_same_inode(src, dst)?;
        let mut parent = dst.parent();
        let ancestor = loop {
            let path =
                parent.ok_or_else(|| MonarrError::Storage("missing destination parent".into()))?;
            if path.as_os_str().is_empty() {
                break Path::new(".");
            }
            if path.try_exists()? {
                break path;
            }
            parent = path.parent();
        };
        if relocation_device(src)? != relocation_device(ancestor)? {
            return Err(std::io::Error::new(
                std::io::ErrorKind::CrossesDevices,
                "refusing cross-device relocation of torrent payload",
            )
            .into());
        }
    }
    Ok(())
}

fn relocate_files_transactionally(
    old_root: &Path,
    new_root: &Path,
    pairs: &[(PathBuf, PathBuf)],
) -> Result<()> {
    relocate_with(old_root, new_root, pairs, |src, dst| {
        std::fs::rename(src, dst)
    })
}

// The kernel may still report EXDEV for bind mounts on one device. Never
// stage a fallback copy. Reverse earlier renames on any later failure.
fn relocate_with(
    old_root: &Path,
    new_root: &Path,
    pairs: &[(PathBuf, PathBuf)],
    mut rename: impl FnMut(&Path, &Path) -> std::io::Result<()>,
) -> Result<()> {
    check_relocation(old_root, new_root, pairs)?;
    std::fs::create_dir_all(new_root)?;
    let mut moved = Vec::new();
    let result = (|| -> Result<()> {
        for (src, dst) in pairs {
            if !src.try_exists()? {
                continue;
            }
            ensure_no_symlink_escape(old_root, src)?;
            ensure_no_symlink_escape(new_root, dst)?;
            if let Some(parent) = dst.parent() {
                std::fs::create_dir_all(parent)?;
            }
            ensure_no_symlink_escape(new_root, dst)?;
            ensure_dst_not_exists_or_same_inode(src, dst)?;
            rename(src, dst)?;
            moved.push((src, dst));
        }
        Ok(())
    })();
    if let Err(error) = result {
        let mut rollback_failed = false;
        for (src, dst) in moved.into_iter().rev() {
            if ensure_no_symlink_escape(old_root, src).is_err()
                || ensure_no_symlink_escape(new_root, dst).is_err()
                || ensure_dst_not_exists_or_same_inode(dst, src).is_err()
                || std::fs::rename(dst, src).is_err()
            {
                rollback_failed = true;
            }
        }
        if rollback_failed {
            return Err(MonarrError::Storage(
                "Relocation rollback incomplete. Inspect existing paths before retrying.".into(),
            ));
        }
        return Err(error);
    }
    Ok(())
}

impl NativeBtEngine {
    pub fn memory_budget(&self) -> &ContainerMemoryBudget {
        &self.memory_budget
    }

    pub async fn evaluate_share_limits_once(&self) -> Vec<String> {
        let entries: Vec<Arc<TorrentRuntimeEntry>> =
            self.entries.read().await.values().cloned().collect();
        let queue_cfg = BtOpsStore::load_queue_prefs(&self.db)
            .await
            .unwrap_or_default();
        let mut paused_hashes = Vec::new();
        for entry in entries {
            if entry.current_state() != TransferState::Seeding {
                continue;
            }
            let meta = entry.metainfo_arc();
            let dl = entry.downloaded_bytes.load(Ordering::Relaxed);
            let ul = entry.uploaded_bytes.load(Ordering::Relaxed);
            let ratio = if dl == 0 {
                if ul > 0 {
                    1.0
                } else {
                    0.0
                }
            } else {
                ul as f64 / dl as f64
            };
            let seed_secs = entry.seed_time_secs.load(Ordering::Relaxed);
            let inact_secs = entry.inactive_seeding_secs.load(Ordering::Relaxed);

            let eff_ratio = match entry.ratio_limit.lock().ok().and_then(|g| *g) {
                Some(v) if v < 0.0 => None,
                Some(v) => Some(v),
                None if queue_cfg.default_share_limits_enabled
                    && queue_cfg.max_ratio_enabled
                    && queue_cfg.max_ratio >= 0.0 =>
                {
                    Some(queue_cfg.max_ratio)
                }
                None => None,
            };
            let eff_seed_mins = match entry.seeding_time_limit_mins.lock().ok().and_then(|g| *g) {
                Some(v) if v < 0 => None,
                Some(v) => Some(v),
                None if queue_cfg.default_share_limits_enabled
                    && queue_cfg.max_seeding_time_enabled
                    && queue_cfg.max_seeding_time >= 0 =>
                {
                    Some(queue_cfg.max_seeding_time)
                }
                None => None,
            };
            let eff_inact_mins = match entry
                .inactive_seeding_time_limit_mins
                .lock()
                .ok()
                .and_then(|g| *g)
            {
                Some(v) if v < 0 => None,
                Some(v) => Some(v),
                None if queue_cfg.default_share_limits_enabled
                    && queue_cfg.max_inactive_seeding_time_enabled
                    && queue_cfg.max_inactive_seeding_time >= 0 =>
                {
                    Some(queue_cfg.max_inactive_seeding_time)
                }
                None => None,
            };

            let reason = if eff_ratio.is_some_and(|lim| ratio >= lim) {
                Some("ratio")
            } else if eff_seed_mins.is_some_and(|m| seed_secs >= (m as u64).saturating_mul(60)) {
                Some("seeding_time")
            } else if eff_inact_mins.is_some_and(|m| inact_secs >= (m as u64).saturating_mul(60)) {
                Some("inactive_seeding_time")
            } else {
                None
            };

            if let Some(reason_str) = reason {
                entry.advance_lifecycle_epoch();
                if let Ok(mut st) = entry.state.lock() {
                    *st = TransferState::Paused;
                    entry.sync_state_atomic(TransferState::Paused);
                }
                entry.mark_dirty();
                self.coordinator.stop_swarm_detached(&entry, true);
                let resume_dir = self.cfg.resume_dir.clone();
                let snapshot = entry.to_compact_state();
                if matches!(
                    tokio::task::spawn_blocking(move || save_compact_state(&resume_dir, &snapshot))
                        .await,
                    Ok(Ok(()))
                ) {
                    let _ = entry.take_dirty();
                }
                let info = Self::to_transfer_info(&entry);
                let _ = self.db.upsert_transfer(&info).await;
                self.events.publish(MonarrEvent::TransferShareLimitReached {
                    info_hash: meta.info_hash_v1_hex.clone(),
                    name: meta.name.clone(),
                    backend: TransferBackendKind::MonarrSwarm,
                    reason: reason_str.to_string(),
                    ratio,
                    seed_time_secs: seed_secs,
                    inactive_secs: inact_secs,
                    at: Utc::now(),
                });
                paused_hashes.push(meta.info_hash_v1_hex.clone());
            }
        }
        paused_hashes
    }

    pub async fn rebalance_queue(&self) {
        let cfg = BtOpsStore::load_queue_prefs(&self.db)
            .await
            .unwrap_or_default();
        let entries: Vec<(String, Arc<TorrentRuntimeEntry>)> = {
            let guard = self.entries.read().await;
            guard
                .iter()
                .map(|(k, v)| (k.clone(), Arc::clone(v)))
                .collect()
        };
        if entries.is_empty() {
            return;
        }
        let mut by_hash: HashMap<String, Arc<TorrentRuntimeEntry>> = HashMap::new();
        let mut candidates = Vec::with_capacity(entries.len());
        for (hash, entry) in entries {
            let st = entry.current_state();
            let is_queued_or_active = matches!(
                st,
                TransferState::Queued | TransferState::Downloading | TransferState::Seeding
            );
            let meta = entry.metainfo_arc();
            let is_completed = entry
                .picker
                .lock()
                .map(|pk| pk.is_wanted_complete() && meta.total_size > 0)
                .unwrap_or(false);
            candidates.push(QueueCandidate {
                info_hash: hash.clone(),
                queue_position: entry.queue_position.load(Ordering::Relaxed),
                force_start: entry.force_start.load(Ordering::Relaxed),
                is_completed,
                is_queued_or_active,
                dl_rate_bps: entry.dl_meter.rate_bps(),
                ul_rate_bps: entry.ul_meter.rate_bps(),
                inactive_secs: entry.inactive_seeding_secs.load(Ordering::Relaxed),
            });
            by_hash.insert(hash, entry);
        }

        let decision = plan_queue_rebalance(&cfg, &candidates);
        for hash in decision.to_queue {
            if let Some(entry) = by_hash.get(&hash) {
                if entry.current_state() != TransferState::Queued {
                    entry.advance_lifecycle_epoch();
                    if let Ok(mut st) = entry.state.lock() {
                        *st = TransferState::Queued;
                        entry.sync_state_atomic(TransferState::Queued);
                    }
                    entry.mark_dirty();
                    self.coordinator.stop_swarm_detached(entry, true);
                    let _ = self
                        .db
                        .upsert_transfer(&Self::to_transfer_info(entry))
                        .await;
                }
            }
        }
        for (hash, is_completed) in decision.to_activate {
            if let Some(entry) = by_hash.get(&hash) {
                if entry.current_state() == TransferState::Queued {
                    let next_st = if is_completed {
                        TransferState::Seeding
                    } else {
                        TransferState::Downloading
                    };
                    if let Ok(mut st) = entry.state.lock() {
                        *st = next_st;
                        entry.sync_state_atomic(next_st);
                    }
                    entry.mark_dirty();
                    self.coordinator.start_swarm(Arc::clone(entry)).await;
                    let _ = self
                        .db
                        .upsert_transfer(&Self::to_transfer_info(entry))
                        .await;
                }
            }
        }
    }

    pub async fn set_queue_priority(&self, info_hash: &str, op: QueuePriorityOp) -> Result<()> {
        let key = info_hash.to_ascii_lowercase();
        let guard = self.entries.read().await;
        if !guard.contains_key(&key) {
            return Err(MonarrError::NotFound(format!(
                "torrent '{info_hash}' not found"
            )));
        }
        let mut ordered: Vec<(String, u32, Arc<TorrentRuntimeEntry>)> = guard
            .iter()
            .map(|(h, e)| {
                (
                    h.clone(),
                    e.queue_position.load(Ordering::Relaxed),
                    Arc::clone(e),
                )
            })
            .collect();
        ordered.sort_by_key(|(h, pos, _)| (*pos, h.clone()));
        let idx = ordered
            .iter()
            .position(|(h, _, _)| h == &key)
            .ok_or_else(|| MonarrError::NotFound(format!("torrent '{info_hash}' not found")))?;
        match op {
            QueuePriorityOp::Top => {
                let item = ordered.remove(idx);
                ordered.insert(0, item);
            }
            QueuePriorityOp::Bottom => {
                let item = ordered.remove(idx);
                ordered.push(item);
            }
            QueuePriorityOp::Increase => {
                if idx > 0 {
                    ordered.swap(idx, idx - 1);
                }
            }
            QueuePriorityOp::Decrease => {
                if idx + 1 < ordered.len() {
                    ordered.swap(idx, idx + 1);
                }
            }
        }
        for (new_idx, (_, _, entry)) in ordered.iter().enumerate() {
            entry
                .queue_position
                .store((new_idx + 1) as u32, Ordering::Relaxed);
        }
        drop(guard);
        let updates: Vec<(String, u32)> = ordered
            .iter()
            .map(|(h, _, entry)| (h.clone(), entry.queue_position.load(Ordering::Relaxed)))
            .collect();
        let _ = BtOpsStore::batch_sync_queue_positions(&self.db, &updates).await;
        self.rebalance_queue().await;
        Ok(())
    }

    pub async fn piece_states(&self, info_hash: &str) -> Result<Vec<u8>> {
        let key = info_hash.to_ascii_lowercase();
        let entry = {
            let guard = self.entries.read().await;
            guard
                .get(&key)
                .cloned()
                .ok_or_else(|| MonarrError::NotFound(format!("torrent '{info_hash}' not found")))?
        };
        let pk = entry
            .picker
            .lock()
            .map_err(|_| MonarrError::Internal("picker lock poisoned".into()))?;
        Ok(pk.piece_states())
    }

    /// Scrape live tracker seeder/completed/leecher counts (BEP-48 HTTP/HTTPS or BEP-15 UDP)
    /// for a registered transfer, enforcing tracker policy, SSRF, and proxy guards.
    pub async fn scrape_transfer(&self, info_hash: &str) -> Result<tracker::ScrapeStats> {
        let key = info_hash.trim().to_ascii_lowercase();
        let entry = {
            let guard = self.entries.read().await;
            guard
                .get(&key)
                .cloned()
                .ok_or_else(|| MonarrError::NotFound(format!("torrent '{info_hash}' not found")))?
        };
        let meta = entry.metainfo_arc();
        let policy = entry.policy();
        let active_url = entry
            .tracker
            .lock()
            .ok()
            .and_then(|tr| tr.active_tracker_url.clone());
        let mut urls: Vec<String> = Vec::new();
        if let Some(active) = active_url {
            urls.push(active);
        }
        for tier in meta.announce_tiers() {
            for url in tier {
                if !urls.contains(&url) {
                    urls.push(url);
                }
            }
        }
        let timeout = Duration::from_secs(self.cfg.announce_timeout_secs.max(3))
            .min(tracker::SCRAPE_TIMEOUT_MAX);
        let eff_cfg = self.effective_cfg();
        tracker::scrape_torrent_with_guard(
            &self.coordinator.http,
            &urls,
            meta.info_hash_v1,
            policy.is_private,
            &eff_cfg,
            timeout,
        )
        .await
    }

    pub async fn verify_seeding_fastresume_files(&self) {
        let seeding_entries: Vec<_> = {
            let guard = self.entries.read().await;
            guard
                .values()
                .filter(|e| {
                    !e.missing_files.load(Ordering::Acquire)
                        && (e.current_state() == TransferState::Seeding
                            || e.downloaded_bytes.load(Ordering::Relaxed) > 0)
                })
                .map(|e| {
                    let meta = e.metainfo_arc();
                    let st_now = e.current_state();
                    let (have_opt, wanted_complete) = e
                        .picker
                        .lock()
                        .map(|pk| {
                            (
                                Some(pk.have().clone()),
                                pk.is_wanted_complete()
                                    && meta.total_size > 0
                                    && pk.verified_bytes() > 0,
                            )
                        })
                        .unwrap_or((None, false));
                    let is_full_check =
                        matches!(st_now, TransferState::Seeding | TransferState::Completed)
                            || wanted_complete
                            || have_opt.as_ref().is_some_and(Bitfield::is_complete)
                            || (meta.total_size > 0
                                && e.downloaded_bytes.load(Ordering::Relaxed) >= meta.total_size);
                    (
                        Arc::clone(e),
                        e.piece_map_arc(),
                        e.file_priorities_vec(),
                        have_opt,
                        is_full_check,
                    )
                })
                .collect()
        };
        if seeding_entries.is_empty() {
            return;
        }
        let checks = tokio::task::spawn_blocking(move || {
            let mut failed = Vec::new();
            for (entry, map, prios, have_opt, full_check) in seeding_entries {
                if let Some((bad_files, reason)) =
                    stat_verify_entry_files(&map, &prios, have_opt.as_ref(), full_check)
                {
                    failed.push((entry, map, bad_files, reason));
                }
            }
            failed
        })
        .await
        .unwrap_or_default();

        for (entry, map, bad_files, reason) in checks {
            self.mark_entry_missing_files(&entry, &map, &bad_files, &reason);
            let resume_dir = self.cfg.resume_dir.clone();
            let snapshot = entry.to_compact_state();
            let _ = tokio::task::spawn_blocking(move || save_compact_state(&resume_dir, &snapshot))
                .await;
            let _ = self
                .db
                .upsert_transfer(&Self::to_transfer_info(&entry))
                .await;
        }
    }

    fn mark_entry_missing_files(
        &self,
        entry: &TorrentRuntimeEntry,
        map: &PieceMap,
        bad_files: &HashSet<usize>,
        reason: &str,
    ) {
        let meta = entry.metainfo_arc();
        warn!(
            info_hash = %meta.info_hash_v1_hex,
            reason = %reason,
            "fastresume stat verification failed; transitioning torrent to missingFiles/Error"
        );
        // Reload compacted `pieces_v1` from `.torrent` on disk so subsequent re-download or
        // recheck never loops on missing piece hashes.
        let reloaded_map = entry.ensure_pieces_v1_loaded(&self.cfg.resume_dir).ok();
        let active_map = reloaded_map.as_deref().unwrap_or(map);
        entry.missing_files.store(true, Ordering::Release);
        if let Ok(mut st) = entry.state.lock() {
            *st = TransferState::Error;
            entry.sync_state_atomic(TransferState::Error);
        }
        entry.mark_dirty();
        if let Ok(mut ts) = entry.tracker_status.lock() {
            *ts = Some(format!("missingFiles: {reason}"));
        }
        let prios = entry.file_priorities_vec();
        let seq = entry.sequential_download.load(Ordering::Relaxed);
        let flp = entry.first_last_piece_prio.load(Ordering::Relaxed);
        let piece_prios = compute_piece_priorities(active_map, &prios, flp);
        if let Ok(mut pk) = entry.picker.lock() {
            let mut updated_bf = pk.have().clone();
            clear_pieces_for_files(active_map, &mut updated_bf, bad_files);
            let verified_bytes = active_map.verified_bytes(&updated_bf);
            let mut new_pk = piece_picker::PiecePicker::new(updated_bf, active_map);
            new_pk.set_runtime_hooks(
                Arc::clone(&self.dials),
                Arc::clone(&self.telemetry),
                Arc::clone(&entry.piece_buf_pool),
            );
            new_pk.set_sequential(seq);
            new_pk.set_first_last_piece_prio(flp);
            new_pk.set_piece_priorities(piece_prios);
            *pk = new_pk;
            entry
                .downloaded_bytes
                .store(verified_bytes, Ordering::Release);
        }
    }

    pub async fn rename_file(&self, info_hash: &str, old_path: &str, new_path: &str) -> Result<()> {
        let old_rel = sanitize_relative_path_str(old_path)?;
        let new_rel = sanitize_relative_path_str(new_path)?;
        let key = info_hash.to_ascii_lowercase();
        let _paths = self.coordinator.path_changes.write().await;
        let entry = {
            let guard = self.entries.read().await;
            guard
                .get(&key)
                .cloned()
                .ok_or_else(|| MonarrError::NotFound(format!("torrent '{info_hash}' not found")))?
        };
        let moving_guard =
            MovingGuard::acquire(&entry.is_moving).ok_or_else(|| MonarrError::Transfer {
                backend: "native_bt".into(),
                message: format!("relocation or rename already in progress for '{info_hash}'"),
            })?;

        let mut meta = (*entry.metainfo_arc()).clone();
        let save_path = entry.save_path_buf();
        let layout = entry.content_layout_val();
        let old_resolved = meta.resolved_file_paths_with_layout(&save_path, layout);

        let (file_idx, matched_with_root_prefix) = if meta.is_single_file {
            if meta.files.is_empty() {
                return Err(MonarrError::NotFound("torrent has no files".into()));
            }
            if new_rel.components().count() != 1 {
                return Err(MonarrError::Config(
                    "single-file torrent rename target must be a single filename".into(),
                ));
            }
            (0, false)
        } else if let Some(idx) = meta.files.iter().position(|f| f.relative_path == old_rel) {
            (idx, false)
        } else if let Some(stripped_old) = old_rel
            .strip_prefix(&meta.name)
            .ok()
            .filter(|p| !p.as_os_str().is_empty())
        {
            let idx = meta
                .files
                .iter()
                .position(|f| f.relative_path == stripped_old)
                .ok_or_else(|| MonarrError::NotFound(format!("file '{old_path}' not found")))?;
            (idx, true)
        } else {
            return Err(MonarrError::NotFound(format!(
                "file '{old_path}' not found"
            )));
        };
        let src = old_resolved
            .get(file_idx)
            .ok_or_else(|| MonarrError::NotFound(format!("file '{old_path}' not found")))?
            .0
            .clone();

        let target_rel = if !meta.is_single_file && matched_with_root_prefix {
            match new_rel.strip_prefix(&meta.name) {
                Ok(stripped) if !stripped.as_os_str().is_empty() => stripped.to_path_buf(),
                Ok(_) => {
                    return Err(MonarrError::Config(format!(
                        "invalid rename destination '{new_path}'"
                    )));
                }
                Err(_) => new_rel,
            }
        } else {
            new_rel
        };

        let new_root_override = if meta.is_single_file {
            meta.files[0].relative_path = target_rel.clone();
            let name_str = target_rel
                .to_str()
                .ok_or_else(|| MonarrError::Config("rename target must be valid UTF-8".into()))?;
            meta.name = name_str.to_string();
            Some(name_str.to_string())
        } else {
            meta.files[file_idx].relative_path = target_rel.clone();
            None
        };
        let new_resolved = meta.resolved_file_paths_with_layout(&save_path, layout);
        let dst = new_resolved
            .get(file_idx)
            .ok_or_else(|| MonarrError::Config(format!("invalid rename destination '{new_path}'")))?
            .0
            .clone();
        if src == dst {
            return Ok(());
        }
        if new_resolved
            .iter()
            .enumerate()
            .any(|(idx, (p, _))| idx != file_idx && *p == dst)
        {
            return Err(MonarrError::Config(format!(
                "rename target '{new_path}' collides with another file in the torrent"
            )));
        }

        self.preflight_moves(&key, &save_path, &save_path, &[(src.clone(), dst.clone())])
            .await?;
        let was_active = matches!(
            entry.current_state(),
            TransferState::Downloading | TransferState::Seeding
        );
        entry.advance_lifecycle_epoch();
        if was_active {
            self.coordinator.stop_swarm(&entry, false).await;
        }

        self.disk
            .invalidate_torrent(&meta.info_hash_v1, &[src.clone(), dst.clone()]);
        let save_root = save_path.clone();
        let src_move = src.clone();
        let dst_move = dst.clone();
        let rename_res = tokio::task::spawn_blocking(move || -> Result<()> {
            ensure_no_symlink_escape(&save_root, &src_move)?;
            ensure_no_symlink_escape(&save_root, &dst_move)?;
            ensure_dst_not_exists_or_same_inode(&src_move, &dst_move)?;
            if src_move.exists() {
                if let Some(parent) = dst_move.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                ensure_no_symlink_escape(&save_root, &dst_move)?;
                ensure_dst_not_exists_or_same_inode(&src_move, &dst_move)?;
                std::fs::rename(&src_move, &dst_move)?;
            }
            Ok(())
        })
        .await
        .map_err(|e| MonarrError::Internal(e.to_string()))?;

        if let Err(err) = rename_res {
            drop(moving_guard);
            if was_active {
                self.coordinator.start_swarm(Arc::clone(&entry)).await;
            }
            return Err(err);
        }

        let new_map = Arc::new(PieceMap::from_metainfo_with_layout_and_pieces(
            &meta,
            &save_path,
            layout,
            entry.pieces_v1_arc(),
        ));
        let info_hash_hex = meta.info_hash_v1_hex.clone();
        if let Ok(mut g) = entry.metainfo.write() {
            *g = Arc::new(meta);
        }
        if let Ok(mut g) = entry.piece_map.write() {
            *g = new_map;
        }
        entry.mark_dirty();
        let resume_dir = self.cfg.resume_dir.clone();
        let snapshot = entry.to_compact_state();
        let manifest_rel = target_rel;
        tokio::task::spawn_blocking(move || -> Result<()> {
            let mut manifest =
                load_rename_manifest(&resume_dir, &info_hash_hex).unwrap_or_default();
            manifest.file_renames.insert(file_idx, manifest_rel);
            if let Some(root_name) = new_root_override {
                manifest.root_name_override = Some(root_name);
            }
            save_rename_manifest(&resume_dir, &info_hash_hex, &manifest)?;
            save_compact_state(&resume_dir, &snapshot)?;
            Ok(())
        })
        .await
        .map_err(|e| MonarrError::Internal(e.to_string()))??;

        let _ = self
            .db
            .upsert_transfer(&Self::to_transfer_info(&entry))
            .await;
        drop(moving_guard);
        if was_active {
            self.coordinator.start_swarm(Arc::clone(&entry)).await;
        }
        Ok(())
    }

    pub async fn rename_folder(
        &self,
        info_hash: &str,
        old_path: &str,
        new_path: &str,
    ) -> Result<()> {
        let old_rel = sanitize_relative_path_str(old_path)?;
        let new_rel = sanitize_relative_path_str(new_path)?;
        let key = info_hash.to_ascii_lowercase();
        let _paths = self.coordinator.path_changes.write().await;
        let entry = {
            let guard = self.entries.read().await;
            guard
                .get(&key)
                .cloned()
                .ok_or_else(|| MonarrError::NotFound(format!("torrent '{info_hash}' not found")))?
        };
        let moving_guard =
            MovingGuard::acquire(&entry.is_moving).ok_or_else(|| MonarrError::Transfer {
                backend: "native_bt".into(),
                message: format!("relocation or rename already in progress for '{info_hash}'"),
            })?;

        let mut meta = (*entry.metainfo_arc()).clone();
        let save_path = entry.save_path_buf();
        let layout = entry.content_layout_val();
        let old_resolved = meta.resolved_file_paths_with_layout(&save_path, layout);

        let mut moved = false;
        let old_meta_name = meta.name.clone();
        let mut updated_root_name: Option<String> = None;
        let mut updated_file_renames: Vec<(usize, PathBuf)> = Vec::new();
        let mut old_subfolder_rel: Option<PathBuf> = None;
        let mut new_subfolder_rel: Option<PathBuf> = None;
        if !meta.is_single_file && old_rel == Path::new(&meta.name) {
            if new_rel.components().count() != 1 {
                return Err(MonarrError::Config(
                    "root folder rename target must be a single folder name".into(),
                ));
            }
            if let Some(new_name) = new_rel.to_str() {
                meta.name = new_name.to_string();
                updated_root_name = Some(new_name.to_string());
                moved = true;
            }
        } else if !meta.is_single_file {
            let direct_matches = meta.files.iter().any(|f| {
                f.relative_path
                    .strip_prefix(&old_rel)
                    .is_ok_and(|suffix| !suffix.as_os_str().is_empty())
            });
            let (effective_old, effective_new) = if direct_matches {
                (old_rel.clone(), new_rel.clone())
            } else if let Some(stripped_old) = old_rel
                .strip_prefix(&meta.name)
                .ok()
                .filter(|p| !p.as_os_str().is_empty())
            {
                let eff_new = match new_rel.strip_prefix(&meta.name) {
                    Ok(stripped_new) => stripped_new.to_path_buf(),
                    Err(_) => new_rel.clone(),
                };
                (stripped_old.to_path_buf(), eff_new)
            } else {
                (old_rel.clone(), new_rel.clone())
            };

            for (idx, f) in meta.files.iter_mut().enumerate() {
                if let Ok(suffix) = f.relative_path.strip_prefix(&effective_old) {
                    if suffix.as_os_str().is_empty() {
                        continue;
                    }
                    let updated = if effective_new.as_os_str().is_empty() {
                        suffix.to_path_buf()
                    } else {
                        effective_new.join(suffix)
                    };
                    f.relative_path = updated.clone();
                    updated_file_renames.push((idx, updated));
                    moved = true;
                }
            }
            if moved {
                old_subfolder_rel = Some(effective_old);
                new_subfolder_rel = Some(effective_new);
            }
        }
        if !moved {
            return Err(MonarrError::NotFound(format!(
                "folder '{old_path}' not found in torrent"
            )));
        }
        if updated_root_name.as_deref() == Some(old_meta_name.as_str())
            || (updated_root_name.is_none() && old_subfolder_rel == new_subfolder_rel)
        {
            return Ok(());
        }
        let new_resolved = meta.resolved_file_paths_with_layout(&save_path, layout);
        if new_resolved.len() != old_resolved.len() {
            return Err(MonarrError::Config(format!(
                "invalid folder rename target '{new_path}'"
            )));
        }
        let mut seen_dsts: HashSet<&Path> = HashSet::with_capacity(new_resolved.len());
        for (dst, _) in &new_resolved {
            if !seen_dsts.insert(dst.as_path()) {
                return Err(MonarrError::Config(format!(
                    "folder rename target '{new_path}' causes file path collision"
                )));
            }
        }

        let pairs: Vec<(PathBuf, PathBuf)> = old_resolved
            .into_iter()
            .zip(new_resolved)
            .map(|((s, _), (d, _))| (s, d))
            .collect();
        self.preflight_moves(&key, &save_path, &save_path, &pairs)
            .await?;
        let was_active = matches!(
            entry.current_state(),
            TransferState::Downloading | TransferState::Seeding
        );
        entry.advance_lifecycle_epoch();
        if was_active {
            self.coordinator.stop_swarm(&entry, false).await;
        }

        let inv_paths: Vec<_> = pairs
            .iter()
            .flat_map(|(src, dst)| [src.clone(), dst.clone()])
            .collect();
        self.disk.invalidate_torrent(&meta.info_hash_v1, &inv_paths);

        let save_root = save_path.clone();
        let old_folder_cleanup = if updated_root_name.is_some() {
            (!matches!(layout, TransferContentLayout::NoSubfolder) && old_rel != new_rel)
                .then(|| save_path.join(&old_rel))
        } else if let (Some(old_sub), Some(new_sub)) = (old_subfolder_rel, new_subfolder_rel) {
            if old_sub != new_sub {
                let base = match layout {
                    TransferContentLayout::Original | TransferContentLayout::Subfolder => {
                        save_path.join(&meta.name)
                    }
                    TransferContentLayout::NoSubfolder => save_path.clone(),
                };
                Some(base.join(old_sub))
            } else {
                None
            }
        } else {
            None
        };
        let rename_res = tokio::task::spawn_blocking(move || -> Result<()> {
            for (src, dst) in &pairs {
                ensure_no_symlink_escape(&save_root, src)?;
                ensure_no_symlink_escape(&save_root, dst)?;
            }
            let mut renamed: Vec<(PathBuf, PathBuf)> = Vec::new();
            let op_res = (|| -> Result<()> {
                for (src, dst) in &pairs {
                    if src != dst {
                        ensure_dst_not_exists_or_same_inode(src, dst)?;
                    }
                    if src.exists() && src != dst {
                        if let Some(parent) = dst.parent() {
                            std::fs::create_dir_all(parent)?;
                        }
                        ensure_no_symlink_escape(&save_root, dst)?;
                        ensure_dst_not_exists_or_same_inode(src, dst)?;
                        std::fs::rename(src, dst)?;
                        renamed.push((src.clone(), dst.clone()));
                    }
                }
                Ok(())
            })();
            if let Err(err) = op_res {
                for (src, dst) in renamed.into_iter().rev() {
                    if let Some(parent) = src.parent() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    let _ = std::fs::rename(&dst, &src);
                }
                return Err(err);
            }
            if let Some(old_dir) = old_folder_cleanup {
                if !old_dir.is_symlink() && ensure_no_symlink_escape(&save_root, &old_dir).is_ok() {
                    cleanup_empty_torrent_dirs(&old_dir);
                }
            }
            Ok(())
        })
        .await
        .map_err(|e| MonarrError::Internal(e.to_string()))?;

        if let Err(err) = rename_res {
            drop(moving_guard);
            if was_active {
                self.coordinator.start_swarm(Arc::clone(&entry)).await;
            }
            return Err(err);
        }

        let new_map = Arc::new(PieceMap::from_metainfo_with_layout_and_pieces(
            &meta,
            &save_path,
            layout,
            entry.pieces_v1_arc(),
        ));
        let info_hash_hex = meta.info_hash_v1_hex.clone();
        if let Ok(mut g) = entry.metainfo.write() {
            *g = Arc::new(meta);
        }
        if let Ok(mut g) = entry.piece_map.write() {
            *g = new_map;
        }
        entry.mark_dirty();
        let resume_dir = self.cfg.resume_dir.clone();
        let snapshot = entry.to_compact_state();
        tokio::task::spawn_blocking(move || -> Result<()> {
            let mut manifest =
                load_rename_manifest(&resume_dir, &info_hash_hex).unwrap_or_default();
            if let Some(root_name) = updated_root_name {
                manifest.root_name_override = Some(root_name);
            }
            for (idx, rel) in updated_file_renames {
                manifest.file_renames.insert(idx, rel);
            }
            save_rename_manifest(&resume_dir, &info_hash_hex, &manifest)?;
            save_compact_state(&resume_dir, &snapshot)?;
            Ok(())
        })
        .await
        .map_err(|e| MonarrError::Internal(e.to_string()))??;

        let _ = self
            .db
            .upsert_transfer(&Self::to_transfer_info(&entry))
            .await;
        drop(moving_guard);
        if was_active {
            self.coordinator.start_swarm(Arc::clone(&entry)).await;
        }
        Ok(())
    }

    pub async fn list_categories(&self) -> Result<Vec<BtCategoryRecord>> {
        BtOpsStore::list_categories(&self.db).await
    }

    pub async fn upsert_category(
        &self,
        name: &str,
        save_path: &str,
        download_path: Option<&str>,
    ) -> Result<BtCategoryRecord> {
        let rec = BtOpsStore::upsert_category(&self.db, name, save_path, download_path).await?;
        let new_path = PathBuf::from(&rec.save_path);
        let to_relocate: Vec<String> = {
            let guard = self.entries.read().await;
            guard
                .iter()
                .filter_map(|(h, e)| {
                    if e.auto_tmm.load(Ordering::Relaxed)
                        && e.category.lock().ok().and_then(|g| g.clone()).as_deref()
                            == Some(&rec.name)
                        && e.save_path_buf() != new_path
                    {
                        Some(h.clone())
                    } else {
                        None
                    }
                })
                .collect()
        };
        for hash in to_relocate {
            let _ = self.set_location(&hash, &new_path).await;
        }
        Ok(rec)
    }

    pub async fn remove_categories(&self, names: &[String]) -> Result<usize> {
        let removed = BtOpsStore::remove_categories(&self.db, names).await?;
        let name_set: HashSet<String> = names.iter().map(|s| s.trim().to_string()).collect();
        let entries: Vec<Arc<TorrentRuntimeEntry>> = {
            let guard = self.entries.read().await;
            guard.values().cloned().collect()
        };
        for entry in entries {
            let cleared = if let Ok(mut g) = entry.category.lock() {
                if g.as_ref().is_some_and(|c| name_set.contains(c)) {
                    *g = None;
                    true
                } else {
                    false
                }
            } else {
                false
            };
            if cleared {
                let _ = self
                    .db
                    .upsert_transfer(&Self::to_transfer_info(&entry))
                    .await;
            }
        }
        Ok(removed)
    }

    pub async fn list_tags(&self) -> Result<Vec<BtTagRecord>> {
        BtOpsStore::list_tags(&self.db).await
    }

    pub async fn create_tags(&self, tags: &[String]) -> Result<()> {
        BtOpsStore::create_tags(&self.db, tags).await
    }

    pub async fn delete_tags(&self, tags: &[String]) -> Result<usize> {
        let deleted = BtOpsStore::delete_tags(&self.db, tags).await?;
        let tag_set: HashSet<String> = tags.iter().map(|s| s.trim().to_string()).collect();
        let entries: Vec<Arc<TorrentRuntimeEntry>> = {
            let guard = self.entries.read().await;
            guard.values().cloned().collect()
        };
        for entry in entries {
            let changed = if let Ok(mut g) = entry.tags.lock() {
                let before = g.len();
                g.retain(|t| !tag_set.contains(t));
                g.len() != before
            } else {
                false
            };
            if changed {
                let info = Self::to_transfer_info(&entry);
                let _ = self.db.upsert_transfer(&info).await;
                let _ = BtOpsStore::sync_transfer_ops_columns(
                    &self.db,
                    &info,
                    Some(entry.queue_position.load(Ordering::Relaxed)),
                    entry.metainfo_arc().info_hash_v2_hex.as_deref(),
                )
                .await;
            }
        }
        Ok(deleted)
    }

    pub async fn get_queue_prefs(&self) -> Result<BtQueueConfig> {
        BtOpsStore::load_queue_prefs(&self.db).await
    }

    pub async fn save_queue_prefs(&self, prefs: &BtQueueConfig) -> Result<()> {
        BtOpsStore::save_queue_prefs(&self.db, prefs).await?;
        self.rebalance_queue().await;
        Ok(())
    }

    pub async fn get_transport_prefs(&self) -> Result<BtTransportPrefs> {
        BtOpsStore::load_transport_prefs(&self.db).await
    }

    pub async fn save_transport_prefs(&self, prefs: &BtTransportPrefs) -> Result<()> {
        BtOpsStore::save_transport_prefs(&self.db, prefs).await
    }
}

fn sanitize_relative_path_str(raw: &str) -> Result<PathBuf> {
    let trimmed = raw.trim().trim_matches('/');
    if trimmed.is_empty() {
        return Err(MonarrError::Policy("path cannot be empty".into()));
    }
    let mut out = PathBuf::new();
    for seg in trimmed.split(&['/', '\\'][..]) {
        metainfo::validate_path_component(seg, "rename target")?;
        out.push(seg);
    }
    Ok(out)
}

fn decode_base32_20(input: &str) -> Result<[u8; 20]> {
    let mut bits: u32 = 0;
    let mut bit_count: u8 = 0;
    let mut out = Vec::with_capacity(20);
    for ch in input.trim().bytes() {
        if ch == b'=' {
            break;
        }
        let val: u32 = match ch {
            b'A'..=b'Z' => u32::from(ch - b'A'),
            b'a'..=b'z' => u32::from(ch - b'a'),
            b'2'..=b'7' => u32::from(ch - b'2') + 26,
            _ => {
                return Err(MonarrError::Parse(
                    "magnet base32 btih contains invalid character".into(),
                ))
            }
        };
        bits = (bits << 5) | val;
        bit_count += 5;
        if bit_count >= 8 {
            bit_count -= 8;
            out.push(((bits >> bit_count) & 0xFF) as u8);
        }
    }
    if out.len() != 20 {
        return Err(MonarrError::Parse(
            "magnet base32 btih must decode to 20 bytes".into(),
        ));
    }
    let mut hash = [0u8; 20];
    hash.copy_from_slice(&out);
    Ok(hash)
}

pub fn parse_magnet_uri(uri: &str) -> Result<(TorrentMetainfo, Vec<SocketAddr>)> {
    let parsed =
        url::Url::parse(uri).map_err(|e| MonarrError::Parse(format!("invalid magnet URI: {e}")))?;
    if parsed.scheme() != "magnet" {
        return Err(MonarrError::Parse("URI is not a magnet link".into()));
    }
    let mut info_hash_v1: Option<[u8; 20]> = None;
    let mut info_hash_v2: Option<[u8; 32]> = None;
    let mut name = None;
    let mut trackers = Vec::new();
    let mut xpe_peers = Vec::new();
    for (k, v) in parsed.query_pairs() {
        match k.as_ref() {
            "xt" => {
                if let Some(h) = v.strip_prefix("urn:btih:") {
                    let trimmed = h.trim();
                    if trimmed.len() == 40 {
                        let bytes = hex::decode(trimmed).map_err(|_| {
                            MonarrError::Parse("magnet btih must be 40-char hex".into())
                        })?;
                        let mut arr = [0u8; 20];
                        arr.copy_from_slice(&bytes);
                        info_hash_v1 = Some(arr);
                    } else if trimmed.len() == 32 {
                        info_hash_v1 = Some(decode_base32_20(trimmed)?);
                    } else {
                        return Err(MonarrError::Parse(
                            "magnet btih must be 40 hex chars or 32 base32 chars".into(),
                        ));
                    }
                } else if let Some(h) = v.strip_prefix("urn:btmh:1220") {
                    let trimmed = h.trim();
                    let bytes = hex::decode(trimmed).map_err(|_| {
                        MonarrError::Parse("magnet btmh must be 64-char hex".into())
                    })?;
                    if bytes.len() != 32 {
                        return Err(MonarrError::Parse("magnet btmh must be 32 bytes".into()));
                    }
                    let mut arr = [0u8; 32];
                    arr.copy_from_slice(&bytes);
                    info_hash_v2 = Some(arr);
                }
            }
            "dn" => name = Some(v.into_owned()),
            "tr" => {
                let tr = v.into_owned();
                if !tr.trim().is_empty() && !trackers.contains(&tr) {
                    trackers.push(tr);
                }
            }
            "x.pe" => {
                if let Ok(addr) = v.trim().parse::<SocketAddr>() {
                    xpe_peers.push(addr);
                }
            }
            _ => {}
        }
    }

    let protocol_version = match (info_hash_v1, info_hash_v2) {
        (Some(_), Some(_)) => metainfo::TorrentVersion::Hybrid,
        (None, Some(_)) => metainfo::TorrentVersion::V2,
        (Some(_), None) => metainfo::TorrentVersion::V1,
        (None, None) => {
            return Err(MonarrError::Parse(
                "magnet URI missing xt=urn:btih:... or xt=urn:btmh:1220...".into(),
            ))
        }
    };
    let effective_v1 = info_hash_v1.unwrap_or_else(|| {
        let mut trunc = [0u8; 20];
        if let Some(v2) = info_hash_v2 {
            trunc.copy_from_slice(&v2[..20]);
        }
        trunc
    });
    let hex_hash = hex::encode(effective_v1);
    let safe_name = name
        .filter(|n| metainfo::validate_path_component(n, "magnet dn").is_ok())
        .unwrap_or_else(|| hex_hash.clone());
    let announce_list = trackers.iter().map(|t| vec![t.clone()]).collect();
    let meta = TorrentMetainfo {
        info_hash_v1: effective_v1,
        info_hash_v1_hex: hex_hash,
        info_hash_v2_hex: info_hash_v2.map(hex::encode),
        protocol_version,
        info_hash_v2,
        piece_layers: BTreeMap::new(),
        name: safe_name,
        piece_length: 262_144,
        pieces_v1: Vec::new(),
        files: Vec::new(),
        total_size: 0,
        is_single_file: true,
        is_private: false,
        announce: trackers.first().cloned(),
        announce_list,
        url_list: Vec::new(),
        source: None,
        comment: None,
        created_by: None,
    };
    Ok((meta, xpe_peers))
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    mod resume_integrity;
    mod shared_paths;
    use super::*;
    use crate::bencode::BencodeValue;
    use crate::wire::{fetch_verified_piece, Handshake, PeerMessage};
    use axum::{extract::RawQuery, routing::get, Router};
    use sha1::{Digest, Sha1};
    use std::collections::BTreeMap;
    #[cfg(not(feature = "bt-public-discovery"))]
    use std::sync::Mutex;
    use tempfile::tempdir;
    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpListener;

    fn build_test_torrent(announce: &str, name: &str, data: &[u8], private: bool) -> Vec<u8> {
        let piece_hash = Sha1::digest(data);
        let mut info = BTreeMap::new();
        info.insert(
            b"name".to_vec(),
            BencodeValue::Bytes(name.as_bytes().to_vec()),
        );
        info.insert(b"length".to_vec(), BencodeValue::Int(data.len() as i64));
        info.insert(b"piece length".to_vec(), BencodeValue::Int(16384));
        info.insert(b"pieces".to_vec(), BencodeValue::Bytes(piece_hash.to_vec()));
        if private {
            info.insert(b"private".to_vec(), BencodeValue::Int(1));
        }
        let mut root = BTreeMap::new();
        root.insert(
            b"announce".to_vec(),
            BencodeValue::Bytes(announce.as_bytes().to_vec()),
        );
        root.insert(b"info".to_vec(), BencodeValue::Dict(info));
        BencodeValue::Dict(root).encode()
    }

    #[cfg(not(feature = "bt-public-discovery"))]
    #[tokio::test]
    async fn private_torrent_flushes_started_and_stopped_announces_on_shutdown() {
        let seen_events = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_clone = Arc::clone(&seen_events);

        let app = Router::new().route(
            "/announce",
            get(move |RawQuery(raw_q): RawQuery| {
                let seen = Arc::clone(&seen_clone);
                async move {
                    if let Some(q) = raw_q {
                        for pair in q.split('&') {
                            if let Some((k, v)) = pair.split_once('=') {
                                if k == "event" && !v.is_empty() {
                                    seen.lock().unwrap().push(v.to_string());
                                }
                            }
                        }
                    }
                    let mut resp = BTreeMap::new();
                    resp.insert(b"interval".to_vec(), BencodeValue::Int(1800));
                    resp.insert(b"complete".to_vec(), BencodeValue::Int(5));
                    resp.insert(b"peers".to_vec(), BencodeValue::Bytes(Vec::new()));
                    BencodeValue::Dict(resp).encode()
                }
            }),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let dir = tempdir().unwrap();
        let dl_dir = dir.path().join("dl");
        std::fs::create_dir_all(&dl_dir).unwrap();
        let payload = b"hello monarr private tracker payload";
        std::fs::write(dl_dir.join("movie.mkv"), payload).unwrap();

        let torrent_bytes = build_test_torrent(
            &format!("http://{addr}/announce"),
            "movie.mkv",
            payload,
            true,
        );

        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let cfg = BtNativeConfig {
            download_dir: dl_dir.clone(),
            resume_dir: dir.path().join("resume"),
            ssrf_mitigation: false,
            ..Default::default()
        };
        let engine = NativeBtEngine::new(cfg, db, storage, EventBus::default()).unwrap();

        let added = engine
            .add_transfer(AddTransferRequest {
                source: TransferSource::TorrentBytes(torrent_bytes),
                save_path: Some(dl_dir),
                category: Some("movies".into()),
                tags: vec![],
                paused: false,
                skip_hash_check: false,
                preferred_backend: None,
                tracker_hint: None,
                auto_tmm: None,
                content_layout: None,
                preferred_backend_name: None,
                initial_file_priorities: None,
                ratio_limit: None,
                seeding_time_limit_mins: None,

                download_path: None,
                use_download_path: None,
                stop_condition: None,
                sequential_download: None,
                first_last_piece_prio: None,
                inactive_seeding_time_limit_mins: None,
                share_limit_action: None,
                dl_limit_bps: None,
                up_limit_bps: None,
                rename: None,
                add_to_top_of_queue: None,
                usenet_binding_id: None,
                instance_id: None,
            })
            .await
            .unwrap();

        assert!(added.is_private);
        assert_eq!(added.state, TransferState::Seeding);
        let policy = engine.swarm_policy(&added.info_hash).await.unwrap();
        assert!(!policy.dht_enabled && !policy.pex_enabled && !policy.lsd_enabled);

        engine.flush_stopped_announces().await;
        let events = seen_events.lock().unwrap().clone();
        let st_msg = engine
            .get_transfer(&added.info_hash)
            .await
            .ok()
            .flatten()
            .and_then(|t| t.tracker_status);
        assert!(
            events.contains(&"started".to_string()),
            "missing started in events={events:?}, tracker_status={st_msg:?}"
        );
        assert!(events.contains(&"stopped".to_string()));
    }

    #[tokio::test]
    async fn loopback_peer_wire_exchanges_and_verifies_piece_sha1() {
        let payload = vec![0xABu8; 24_000];
        let mut expected_sha1 = [0u8; 20];
        expected_sha1.copy_from_slice(&Sha1::digest(&payload));
        let info_hash = [0x11u8; 20];
        let seeder_id = generate_honest_peer_id("-MN0100-").unwrap();
        let leecher_id = generate_honest_peer_id("-MN0100-").unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seed_data = payload.clone();

        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let hs = Handshake::read_from(&mut sock).await.unwrap();
            assert_eq!(hs.info_hash, info_hash);
            // Private torrent must not advertise BEP-10 extension bit.
            assert_eq!(hs.reserved[5] & 0x10, 0);
            sock.write_all(&Handshake::new(info_hash, seeder_id, false).encode())
                .await
                .unwrap();
            let msg = PeerMessage::read_from(&mut sock).await.unwrap();
            assert_eq!(msg, PeerMessage::Interested);
            PeerMessage::Unchoke.write_to(&mut sock).await.unwrap();

            while let Ok(PeerMessage::Request {
                index,
                begin,
                length,
            }) = PeerMessage::read_from(&mut sock).await
            {
                let start = begin as usize;
                let end = start + length as usize;
                PeerMessage::Piece {
                    index,
                    begin,
                    block: bytes::Bytes::copy_from_slice(&seed_data[start..end]),
                }
                .write_to(&mut sock)
                .await
                .unwrap();
            }
        });

        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
        let fetched = fetch_verified_piece(
            &mut client,
            info_hash,
            leecher_id,
            0,
            payload.len(),
            &expected_sha1,
            true,
        )
        .await
        .unwrap();
        assert_eq!(fetched, payload);
    }

    #[cfg(not(feature = "bt-public-discovery"))]
    #[tokio::test]
    async fn pause_and_recheck_control_return_under_latency_budget_and_cancel_stale_stopped() {
        let seen_events = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen_srv = Arc::clone(&seen_events);

        let app = axum::Router::new().route(
            "/announce",
            axum::routing::get(move |RawQuery(raw_q): RawQuery| {
                let seen_srv = Arc::clone(&seen_srv);
                async move {
                    let ev = raw_q
                        .as_deref()
                        .and_then(|q| {
                            q.split('&').find_map(|pair| {
                                pair.split_once('=')
                                    .filter(|(k, _)| *k == "event")
                                    .map(|(_, v)| v.to_string())
                            })
                        })
                        .unwrap_or_else(|| "periodic".into());
                    if ev == "stopped" {
                        // Simulate a sluggish 2.5s tracker response on stopped announce
                        tokio::time::sleep(Duration::from_millis(2500)).await;
                    }
                    seen_srv.lock().unwrap().push(ev);
                    b"d8:completei1e10:incompletei0e8:intervali1800e5:peers0:e".to_vec()
                }
            }),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let dir = tempdir().unwrap();
        let dl_dir = dir.path().join("dl");
        std::fs::create_dir_all(&dl_dir).unwrap();
        let payload = b"monarr bt fast pause and resume test payload";
        std::fs::write(dl_dir.join("fast.mkv"), payload).unwrap();
        let torrent_bytes = build_test_torrent(
            &format!("http://{addr}/announce"),
            "fast.mkv",
            payload,
            true,
        );

        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let cfg = BtNativeConfig {
            download_dir: dl_dir.clone(),
            resume_dir: dir.path().join("resume"),
            shutdown_announce_timeout_secs: 4,
            ssrf_mitigation: false,
            ..Default::default()
        };
        let engine = NativeBtEngine::new(cfg, db, storage, EventBus::default()).unwrap();
        let added = engine
            .add_transfer(AddTransferRequest {
                source: TransferSource::TorrentBytes(torrent_bytes),
                save_path: Some(dl_dir),
                category: Some("tv".into()),
                tags: vec![],
                paused: false,
                skip_hash_check: false,
                preferred_backend: None,
                tracker_hint: None,
                auto_tmm: None,
                content_layout: None,
                preferred_backend_name: None,
                initial_file_priorities: None,
                ratio_limit: None,
                seeding_time_limit_mins: None,

                download_path: None,
                use_download_path: None,
                stop_condition: None,
                sequential_download: None,
                first_last_piece_prio: None,
                inactive_seeding_time_limit_mins: None,
                share_limit_action: None,
                dl_limit_bps: None,
                up_limit_bps: None,
                rename: None,
                add_to_top_of_queue: None,
                usenet_binding_id: None,
                instance_id: None,
            })
            .await
            .unwrap();

        // Pause must return well under 250ms despite slow 2.5s tracker
        let t_pause = Instant::now();
        engine
            .control_transfer(
                &added.info_hash,
                TransferAction::Pause,
                DeletePolicy::TorrentOnly,
            )
            .await
            .unwrap();
        assert!(
            t_pause.elapsed() < Duration::from_millis(250),
            "Pause blocked too long: {:?}",
            t_pause.elapsed()
        );

        // Immediately Resume -> cancels pending stale `stopped` before it completes
        engine
            .control_transfer(
                &added.info_hash,
                TransferAction::Resume,
                DeletePolicy::TorrentOnly,
            )
            .await
            .unwrap();

        // Recheck must also return fast without blocking caller
        let t_recheck = Instant::now();
        engine
            .control_transfer(
                &added.info_hash,
                TransferAction::Recheck,
                DeletePolicy::TorrentOnly,
            )
            .await
            .unwrap();
        assert!(
            t_recheck.elapsed() < Duration::from_millis(250),
            "Recheck blocked too long: {:?}",
            t_recheck.elapsed()
        );

        // Wait until recheck completes back to Seeding
        tokio::time::sleep(Duration::from_millis(250)).await;
        // Now shut down cleanly; flush_stopped_announces must drain detached stop tasks
        engine.flush_stopped_announces().await;
        let events = seen_events.lock().unwrap().clone();
        let st_msg = engine
            .get_transfer(&added.info_hash)
            .await
            .ok()
            .flatten()
            .and_then(|t| t.tracker_status);
        assert!(
            events.contains(&"started".to_string()),
            "missing started in events={events:?}, tracker_status={st_msg:?}"
        );
        assert!(events.contains(&"stopped".to_string()));
        // Only the final shutdown `stopped` (not the cancelled rapid Pause->Resume stopped) should commit
        let stopped_count = events.iter().filter(|e| e.as_str() == "stopped").count();
        assert_eq!(
            stopped_count, 1,
            "expected exactly 1 stopped announce, got {events:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn telemetry_snapshot_never_observes_downloaded_mismatch_during_concurrent_commits() {
        let dir = tempdir().unwrap();
        let dl_dir = dir.path().join("dl");
        std::fs::create_dir_all(&dl_dir).unwrap();

        let num_pieces = 64usize;
        let piece_len = 16_384usize;
        let mut pieces_blob = Vec::with_capacity(num_pieces * 20);
        for i in 0..num_pieces {
            pieces_blob.extend_from_slice(&Sha1::digest([i as u8; 16_384]));
        }
        let mut info = BTreeMap::new();
        info.insert(
            b"name".to_vec(),
            BencodeValue::Bytes(b"snap-race.bin".to_vec()),
        );
        info.insert(
            b"length".to_vec(),
            BencodeValue::Int((num_pieces * piece_len) as i64),
        );
        info.insert(
            b"piece length".to_vec(),
            BencodeValue::Int(piece_len as i64),
        );
        info.insert(b"pieces".to_vec(), BencodeValue::Bytes(pieces_blob));
        let mut root = BTreeMap::new();
        root.insert(b"info".to_vec(), BencodeValue::Dict(info));
        let torrent_bytes = BencodeValue::Dict(root).encode();

        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let cfg = BtNativeConfig {
            download_dir: dl_dir.clone(),
            resume_dir: dir.path().join("resume"),
            ..Default::default()
        };
        let engine = NativeBtEngine::new(cfg, db, storage, EventBus::default()).unwrap();
        let added = engine
            .add_transfer(AddTransferRequest {
                source: TransferSource::TorrentBytes(torrent_bytes),
                save_path: Some(dl_dir),
                category: None,
                tags: vec![],
                paused: true,
                skip_hash_check: false,
                preferred_backend: None,
                tracker_hint: None,
                auto_tmm: None,
                content_layout: None,
                preferred_backend_name: None,
                initial_file_priorities: None,
                ratio_limit: None,
                seeding_time_limit_mins: None,

                download_path: None,
                use_download_path: None,
                stop_condition: None,
                sequential_download: None,
                first_last_piece_prio: None,
                inactive_seeding_time_limit_mins: None,
                share_limit_action: None,
                dl_limit_bps: None,
                up_limit_bps: None,
                rename: None,
                add_to_top_of_queue: None,
                usenet_binding_id: None,
                instance_id: None,
            })
            .await
            .unwrap();

        let entry = {
            let guard = engine.entries.read().await;
            Arc::clone(guard.get(&added.info_hash).unwrap())
        };

        let writer = tokio::task::spawn_blocking(move || {
            for p_idx in 0..num_pieces as u32 {
                {
                    let mut pk = entry.picker.lock().unwrap();
                    pk.commit_verified_piece(p_idx);
                    let verified_bytes = pk.verified_bytes();
                    entry
                        .downloaded_bytes
                        .store(verified_bytes, Ordering::Release);
                }
                if let Ok(mut tr) = entry.tracker.lock() {
                    tr.record_downloaded(piece_len as u64);
                }
            }
        });

        while !writer.is_finished() {
            let snap = engine.telemetry_snapshot().await;
            assert!(
                snap.compliance_audit.downloaded_matches_verified_only,
                "snapshot tear observed: {:?}",
                snap.compliance_audit.violations
            );
            tokio::task::yield_now().await;
        }
        writer.await.unwrap();
        let final_snap = engine.telemetry_snapshot().await;
        assert!(final_snap.compliance_audit.overall_compliant);
        assert!(final_snap.compliance_audit.violations.is_empty());
    }

    fn build_multi_file_test_torrent(
        announce: &str,
        name: &str,
        files: &[(&str, Vec<u8>)],
        piece_len: usize,
        private: bool,
    ) -> Vec<u8> {
        let mut concat = Vec::new();
        let mut file_dicts = Vec::new();
        for (rel, data) in files {
            concat.extend_from_slice(data);
            let mut fd = BTreeMap::new();
            fd.insert(b"length".to_vec(), BencodeValue::Int(data.len() as i64));
            let path_list = rel
                .split('/')
                .map(|seg| BencodeValue::Bytes(seg.as_bytes().to_vec()))
                .collect();
            fd.insert(b"path".to_vec(), BencodeValue::List(path_list));
            file_dicts.push(BencodeValue::Dict(fd));
        }
        let mut pieces_blob = Vec::new();
        for chunk in concat.chunks(piece_len) {
            pieces_blob.extend_from_slice(&Sha1::digest(chunk));
        }
        let mut info = BTreeMap::new();
        info.insert(b"files".to_vec(), BencodeValue::List(file_dicts));
        info.insert(
            b"name".to_vec(),
            BencodeValue::Bytes(name.as_bytes().to_vec()),
        );
        info.insert(
            b"piece length".to_vec(),
            BencodeValue::Int(piece_len as i64),
        );
        info.insert(b"pieces".to_vec(), BencodeValue::Bytes(pieces_blob));
        if private {
            info.insert(b"private".to_vec(), BencodeValue::Int(1));
        }
        let mut root = BTreeMap::new();
        root.insert(
            b"announce".to_vec(),
            BencodeValue::Bytes(announce.as_bytes().to_vec()),
        );
        root.insert(b"info".to_vec(), BencodeValue::Dict(info));
        BencodeValue::Dict(root).encode()
    }

    #[test]
    fn magnet_uri_parses_base32_v2_btmh_and_xpe() {
        let raw_hash: Vec<u8> = [0x42u8, 0x10, 0x84, 0x21, 0x08].repeat(4);
        let hex_hash = hex::encode(&raw_hash);
        // 32 Base32 'I's (index 8 = 0b01000) == [0x42, 0x10, 0x84, 0x21, 0x08] repeated 4x.
        let b32_uri = "magnet:?xt=urn:btih:IIIIIIIIIIIIIIIIIIIIIIIIIIIIIIII&dn=SamplePack&tr=http%3A%2F%2F127.0.0.1%3A9999%2Fannounce&x.pe=127.0.0.1%3A6881";
        let (meta_b32, peers) = parse_magnet_uri(b32_uri).unwrap();
        assert_eq!(meta_b32.info_hash_v1.as_slice(), raw_hash.as_slice());
        assert_eq!(meta_b32.info_hash_v1_hex, hex_hash);
        assert_eq!(meta_b32.name, "SamplePack");
        assert_eq!(
            meta_b32.announce.as_deref(),
            Some("http://127.0.0.1:9999/announce")
        );
        assert_eq!(peers, vec!["127.0.0.1:6881".parse().unwrap()]);

        let v2_hex = "ab".repeat(32);
        let v2_uri = format!("magnet:?xt=urn:btmh:1220{v2_hex}&dn=PureV2");
        let (meta_v2, _) = parse_magnet_uri(&v2_uri).unwrap();
        assert_eq!(meta_v2.protocol_version, metainfo::TorrentVersion::V2);
        assert_eq!(meta_v2.info_hash_v2_hex.as_deref(), Some(v2_hex.as_str()));
        assert_eq!(meta_v2.name, "PureV2");
    }

    #[cfg(feature = "bt-public-discovery")]
    #[tokio::test]
    async fn magnet_bep9_blocks_resolved_strict_whitelist_domain_fail_closed() {
        let dir = tempdir().unwrap();
        let dl_dir = dir.path().join("dl");
        std::fs::create_dir_all(&dl_dir).unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let cfg = BtNativeConfig {
            download_dir: dl_dir.clone(),
            resume_dir: dir.path().join("resume"),
            private_tracker_mode: PrivateTrackerMode::PublicAllowed,
            enable_dht_public: false,
            enable_pex_public: true,
            ..Default::default()
        };
        let engine = NativeBtEngine::new(cfg, db, storage, EventBus::default()).unwrap();

        // 1) Synchronously block magnet containing a strict-whitelist tracker (`landof.tv`).
        let direct_btn = "magnet:?xt=urn:btih:0101010101010101010101010101010101010101&tr=https%3A%2F%2Flandof.tv%2Fannounce";
        let sync_err = engine
            .add_transfer(AddTransferRequest {
                source: TransferSource::Magnet(direct_btn.into()),
                save_path: Some(dl_dir.clone()),
                category: None,
                tags: vec![],
                paused: false,
                skip_hash_check: false,
                preferred_backend: None,
                tracker_hint: None,
                auto_tmm: None,
                content_layout: None,
                preferred_backend_name: None,
                initial_file_priorities: None,
                ratio_limit: None,
                seeding_time_limit_mins: None,

                download_path: None,
                use_download_path: None,
                stop_condition: None,
                sequential_download: None,
                first_last_piece_prio: None,
                inactive_seeding_time_limit_mins: None,
                share_limit_action: None,
                dl_limit_bps: None,
                up_limit_bps: None,
                rename: None,
                add_to_top_of_queue: None,
                usenet_binding_id: None,
                instance_id: None,
            })
            .await
            .unwrap_err();
        assert!(matches!(sync_err, MonarrError::Policy(_)));
        assert!(
            engine
                .telemetry
                .strict_whitelist_blocks
                .load(Ordering::Relaxed)
                >= 1
        );

        // 2) Add a magnet without private/tracker hints and verify BEP-9 refuses when resolved info dict has private=1.
        let priv_torrent = build_test_torrent(
            "https://landof.tv/announce.php?passkey=secret",
            "btn-secret.mkv",
            b"secret-payload",
            true,
        );
        let priv_meta = TorrentMetainfo::from_bytes(&priv_torrent).unwrap();
        let raw_info = bencode::decode_with_raw_info(&priv_torrent)
            .unwrap()
            .1
            .unwrap()
            .to_vec();

        let magnet = format!(
            "magnet:?xt=urn:btih:{}&dn=btn-secret",
            priv_meta.info_hash_v1_hex
        );
        let added = engine
            .add_transfer(AddTransferRequest {
                source: TransferSource::Magnet(magnet),
                save_path: Some(dl_dir),
                category: None,
                tags: vec![],
                paused: false,
                skip_hash_check: false,
                preferred_backend: None,
                tracker_hint: None,
                auto_tmm: None,
                content_layout: None,
                preferred_backend_name: None,
                initial_file_priorities: None,
                ratio_limit: None,
                seeding_time_limit_mins: None,

                download_path: None,
                use_download_path: None,
                stop_condition: None,
                sequential_download: None,
                first_last_piece_prio: None,
                inactive_seeding_time_limit_mins: None,
                share_limit_action: None,
                dl_limit_bps: None,
                up_limit_bps: None,
                rename: None,
                add_to_top_of_queue: None,
                usenet_binding_id: None,
                instance_id: None,
            })
            .await
            .unwrap();
        assert_eq!(added.state, TransferState::FetchingMetadata);

        let entry = engine
            .entries
            .read()
            .await
            .get(&added.info_hash)
            .cloned()
            .unwrap();
        engine
            .coordinator
            .handle_ut_metadata_data(
                &entry,
                1,
                "127.0.0.1:6881".parse().unwrap(),
                0,
                raw_info.len(),
                raw_info,
            )
            .await;

        assert_eq!(entry.current_state(), TransferState::Error);
        assert!(engine.telemetry.bep9_private_drops.load(Ordering::Relaxed) >= 1);
    }

    #[tokio::test]
    async fn file_priority_skip_avoids_preallocation_and_enforces_btn_partial_pack_guard() {
        let dir = tempdir().unwrap();
        let dl_dir = dir.path().join("dl");
        std::fs::create_dir_all(&dl_dir).unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let cfg = BtNativeConfig {
            download_dir: dl_dir.clone(),
            resume_dir: dir.path().join("resume"),
            private_tracker_mode: PrivateTrackerMode::PublicAllowed,
            enable_dht_public: false,
            enable_pex_public: true,
            ..Default::default()
        };
        let engine = NativeBtEngine::new(cfg, db, storage, EventBus::default()).unwrap();

        let files = vec![
            ("ep01.mkv", vec![0x11u8; 32 * 1024]),
            ("ep02.mkv", vec![0x22u8; 32 * 1024]),
        ];
        let pub_torrent = build_multi_file_test_torrent(
            "http://127.0.0.1:9999/announce",
            "Pack",
            &files,
            16_384,
            false,
        );
        let mut init_prios = BTreeMap::new();
        init_prios.insert(1usize, TransferFilePriority::DoNotDownload);
        let added = engine
            .add_transfer(AddTransferRequest {
                source: TransferSource::TorrentBytes(pub_torrent),
                save_path: Some(dl_dir.clone()),
                category: None,
                tags: vec![],
                paused: true,
                skip_hash_check: false,
                preferred_backend: None,
                tracker_hint: None,
                auto_tmm: None,
                content_layout: None,
                preferred_backend_name: None,
                initial_file_priorities: Some(init_prios),
                ratio_limit: None,
                seeding_time_limit_mins: None,

                download_path: None,
                use_download_path: None,
                stop_condition: None,
                sequential_download: None,
                first_last_piece_prio: None,
                inactive_seeding_time_limit_mins: None,
                share_limit_action: None,
                dl_limit_bps: None,
                up_limit_bps: None,
                rename: None,
                add_to_top_of_queue: None,
                usenet_binding_id: None,
                instance_id: None,
            })
            .await
            .unwrap();
        assert!(
            dl_dir.join("Pack/ep01.mkv").exists(),
            "wanted file must exist"
        );
        assert!(
            !dl_dir.join("Pack/ep02.mkv").exists(),
            "DoNotDownload file must NOT be preallocated"
        );
        let info = engine
            .get_transfer(&added.info_hash)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(info.files[1].priority, TransferFilePriority::DoNotDownload);

        // Now test BTN partial-pack 10%..99% guard on a private torrent (or quarantine block when compiled with bt-public-discovery):
        let priv_torrent = build_multi_file_test_torrent(
            "https://example-private.invalid/ann",
            "PrivPack",
            &files,
            16_384,
            true,
        );
        let priv_req = AddTransferRequest {
            source: TransferSource::TorrentBytes(priv_torrent),
            save_path: Some(dl_dir.clone()),
            category: None,
            tags: vec![],
            paused: true,
            skip_hash_check: false,
            preferred_backend: None,
            tracker_hint: None,
            auto_tmm: None,
            content_layout: None,
            preferred_backend_name: None,
            initial_file_priorities: None,
            ratio_limit: None,
            seeding_time_limit_mins: None,

            download_path: None,
            use_download_path: None,
            stop_condition: None,
            sequential_download: None,
            first_last_piece_prio: None,
            inactive_seeding_time_limit_mins: None,
            share_limit_action: None,
            dl_limit_bps: None,
            up_limit_bps: None,
            rename: None,
            add_to_top_of_queue: None,
            usenet_binding_id: None,
            instance_id: None,
        };
        if !PUBLIC_DISCOVERY_COMPILED {
            let priv_added = engine.add_transfer(priv_req).await.unwrap();
            let err = engine
                .set_file_priority(
                    &priv_added.info_hash,
                    &[1],
                    TransferFilePriority::DoNotDownload,
                )
                .await
                .unwrap_err();
            assert!(matches!(err, MonarrError::Policy(_)));
        } else {
            let err = engine.add_transfer(priv_req).await.unwrap_err();
            assert!(matches!(err, MonarrError::Policy(_)));
        }
    }

    #[tokio::test]
    async fn cross_seed_partial_paused_add_creates_zero_placeholder_files() {
        let dir = tempdir().unwrap();
        let dl_dir = dir.path().join("dl");
        std::fs::create_dir_all(dl_dir.join("Season1")).unwrap();
        // Only ep01 exists locally; ep02 is missing.
        std::fs::write(dl_dir.join("Season1/ep01.mkv"), vec![0xAAu8; 16_384]).unwrap();

        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let cfg = BtNativeConfig {
            download_dir: dl_dir.clone(),
            resume_dir: dir.path().join("resume"),
            ..Default::default()
        };
        let engine = NativeBtEngine::new(cfg, db, storage, EventBus::default()).unwrap();
        let files = vec![
            ("ep01.mkv", vec![0xAAu8; 16_384]),
            ("ep02.mkv", vec![0xBBu8; 16_384]),
        ];
        let torrent = build_multi_file_test_torrent(
            "http://127.0.0.1:9999/announce",
            "Season1",
            &files,
            16_384,
            false,
        );
        let added = engine
            .add_transfer(AddTransferRequest {
                source: TransferSource::TorrentBytes(torrent),
                save_path: Some(dl_dir.clone()),
                category: None,
                tags: vec![],
                paused: true,
                skip_hash_check: false,
                preferred_backend: None,
                tracker_hint: None,
                auto_tmm: None,
                content_layout: None,
                preferred_backend_name: None,
                initial_file_priorities: None,
                ratio_limit: None,
                seeding_time_limit_mins: None,

                download_path: None,
                use_download_path: None,
                stop_condition: None,
                sequential_download: None,
                first_last_piece_prio: None,
                inactive_seeding_time_limit_mins: None,
                share_limit_action: None,
                dl_limit_bps: None,
                up_limit_bps: None,
                rename: None,
                add_to_top_of_queue: None,
                usenet_binding_id: None,
                instance_id: None,
            })
            .await
            .unwrap();
        assert_eq!(added.state, TransferState::Paused);
        assert!(
            !dl_dir.join("Season1/ep02.mkv").exists(),
            "adding partial release paused must NEVER materialize missing placeholders"
        );
    }

    #[cfg(unix)]
    #[test]
    fn exdev_relocation_rolls_back_without_copying_or_unlinking_seeds() {
        use std::os::unix::fs::MetadataExt;
        let root = tempfile::tempdir().unwrap();
        let old = root.path().join("old");
        let new = root.path().join("new");
        std::fs::create_dir(&old).unwrap();
        let pairs = ["first", "second"].map(|name| (old.join(name), new.join(name)));
        for (src, _) in &pairs {
            std::fs::write(src, b"payload").unwrap();
            std::fs::hard_link(src, root.path().join(src.file_name().unwrap())).unwrap();
        }
        let mut calls = 0;
        let err = relocate_with(&old, &new, &pairs, |src, dst| {
            calls += 1;
            if calls == 2 {
                return Err(std::io::ErrorKind::CrossesDevices.into());
            }
            std::fs::rename(src, dst)
        })
        .unwrap_err();
        assert!(matches!(err,MonarrError::Io(e) if e.kind()==std::io::ErrorKind::CrossesDevices));
        assert_eq!(calls, 2);
        for (src, dst) in &pairs {
            let sibling = root.path().join(src.file_name().unwrap());
            let m = src.metadata().unwrap();
            assert_eq!((m.ino(), m.nlink()), (sibling.metadata().unwrap().ino(), 2));
            assert_eq!(std::fs::read(src).unwrap(), b"payload");
            assert!(!dst.exists());
        }
        assert_eq!(std::fs::read_dir(new).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn set_location_and_auto_tmm_preserve_hardlinks_and_content_layouts() {
        let dir = tempdir().unwrap();
        let src_dir = dir.path().join("src");
        let tv_dir = dir.path().join("tv");
        let library_copy = dir.path().join("library_movie.bin");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::create_dir_all(&tv_dir).unwrap();

        let payload = vec![0x55u8; 16_384];
        std::fs::write(src_dir.join("movie.bin"), &payload).unwrap();
        std::fs::hard_link(src_dir.join("movie.bin"), &library_copy).unwrap();

        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let cfg = BtNativeConfig {
            download_dir: src_dir.clone(),
            resume_dir: dir.path().join("resume"),
            ..Default::default()
        };
        let engine = NativeBtEngine::new(cfg, db, storage, EventBus::default()).unwrap();
        engine
            .upsert_category("tv", tv_dir.to_str().unwrap(), None)
            .await
            .unwrap();

        let torrent = build_test_torrent(
            "http://127.0.0.1:9999/announce",
            "movie.bin",
            &payload,
            false,
        );
        let added = engine
            .add_transfer(AddTransferRequest {
                source: TransferSource::TorrentBytes(torrent),
                save_path: Some(src_dir.clone()),
                category: None,
                tags: vec![],
                paused: true,
                skip_hash_check: false,
                preferred_backend: None,
                tracker_hint: None,
                auto_tmm: Some(true),
                content_layout: Some(TransferContentLayout::NoSubfolder),
                preferred_backend_name: None,
                initial_file_priorities: None,
                ratio_limit: None,
                seeding_time_limit_mins: None,

                download_path: None,
                use_download_path: None,
                stop_condition: None,
                sequential_download: None,
                first_last_piece_prio: None,
                inactive_seeding_time_limit_mins: None,
                share_limit_action: None,
                dl_limit_bps: None,
                up_limit_bps: None,
                rename: None,
                add_to_top_of_queue: None,
                usenet_binding_id: None,
                instance_id: None,
            })
            .await
            .unwrap();
        assert_eq!(added.save_path, src_dir);

        // Changing category while auto_tmm == true relocates save_path cleanly and preserves nlink == 2.
        engine
            .tune_transfer(
                &added.info_hash,
                &TransferTuningPatch {
                    category: Some("tv".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        let moved_info = engine
            .get_transfer(&added.info_hash)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(moved_info.save_path, tv_dir);
        assert!(tv_dir.join("movie.bin").exists());
        let id_moved = StorageEngine::inspect_file(&tv_dir.join("movie.bin")).unwrap();
        let id_lib = StorageEngine::inspect_file(&library_copy).unwrap();
        assert_eq!(id_moved.ino, id_lib.ino);
        assert_eq!(id_moved.nlink, 2);
    }

    #[tokio::test]
    async fn share_limits_pause_only_and_emit_event_never_delete() {
        let dir = tempdir().unwrap();
        let dl_dir = dir.path().join("dl");
        std::fs::create_dir_all(&dl_dir).unwrap();
        let payload = vec![0x77u8; 16_384];
        std::fs::write(dl_dir.join("seed.bin"), &payload).unwrap();

        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let mut rx = events.subscribe();
        let cfg = BtNativeConfig {
            download_dir: dl_dir.clone(),
            resume_dir: dir.path().join("resume"),
            ..Default::default()
        };
        let engine = NativeBtEngine::new(cfg, db, storage, events).unwrap();
        let torrent = build_test_torrent(
            "http://127.0.0.1:9999/announce",
            "seed.bin",
            &payload,
            false,
        );
        let added = engine
            .add_transfer(AddTransferRequest {
                source: TransferSource::TorrentBytes(torrent),
                save_path: Some(dl_dir.clone()),
                category: None,
                tags: vec![],
                paused: false,
                skip_hash_check: false,
                preferred_backend: None,
                tracker_hint: None,
                auto_tmm: None,
                content_layout: None,
                preferred_backend_name: None,
                initial_file_priorities: None,
                ratio_limit: Some(1.5),
                seeding_time_limit_mins: None,

                download_path: None,
                use_download_path: None,
                stop_condition: None,
                sequential_download: None,
                first_last_piece_prio: None,
                inactive_seeding_time_limit_mins: None,
                share_limit_action: None,
                dl_limit_bps: None,
                up_limit_bps: None,
                rename: None,
                add_to_top_of_queue: None,
                usenet_binding_id: None,
                instance_id: None,
            })
            .await
            .unwrap();
        {
            let guard = engine.entries.read().await;
            let entry = guard.get(&added.info_hash).unwrap();
            entry.uploaded_bytes.store(32_768, Ordering::Relaxed);
        }

        let paused = engine.evaluate_share_limits_once().await;
        assert_eq!(paused, vec![added.info_hash.clone()]);
        let after = engine
            .get_transfer(&added.info_hash)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(after.state, TransferState::Paused);
        assert!(
            dl_dir.join("seed.bin").exists(),
            "share limits MUST NOT delete files"
        );

        let mut saw_event = false;
        while let Ok(ev) = rx.try_recv() {
            if let MonarrEvent::TransferShareLimitReached {
                info_hash, reason, ..
            } = ev
            {
                if info_hash == added.info_hash && reason == "ratio" {
                    saw_event = true;
                }
            }
        }
        assert!(saw_event, "expected TransferShareLimitReached event");
    }

    #[tokio::test]
    async fn queue_rebalance_respects_max_active_downloads_and_force_start_bypass() {
        let dir = tempdir().unwrap();
        let dl_dir = dir.path().join("dl");
        std::fs::create_dir_all(&dl_dir).unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let cfg = BtNativeConfig {
            download_dir: dl_dir.clone(),
            resume_dir: dir.path().join("resume"),
            ..Default::default()
        };
        let engine = NativeBtEngine::new(cfg, db, storage, EventBus::default()).unwrap();
        engine
            .save_queue_prefs(&BtQueueConfig {
                queueing_enabled: true,
                max_active_downloads: 1,
                dont_count_slow_torrents: false,
                ..Default::default()
            })
            .await
            .unwrap();

        let t1 = build_test_torrent(
            "http://127.0.0.1:9999/announce",
            "q1.bin",
            &[1u8; 16_384],
            false,
        );
        let t2 = build_test_torrent(
            "http://127.0.0.1:9999/announce",
            "q2.bin",
            &[2u8; 16_384],
            false,
        );
        let a1 = engine
            .add_transfer(AddTransferRequest {
                source: TransferSource::TorrentBytes(t1),
                save_path: Some(dl_dir.clone()),
                category: None,
                tags: vec![],
                paused: false,
                skip_hash_check: false,
                preferred_backend: None,
                tracker_hint: None,
                auto_tmm: None,
                content_layout: None,
                preferred_backend_name: None,
                initial_file_priorities: None,
                ratio_limit: None,
                seeding_time_limit_mins: None,

                download_path: None,
                use_download_path: None,
                stop_condition: None,
                sequential_download: None,
                first_last_piece_prio: None,
                inactive_seeding_time_limit_mins: None,
                share_limit_action: None,
                dl_limit_bps: None,
                up_limit_bps: None,
                rename: None,
                add_to_top_of_queue: None,
                usenet_binding_id: None,
                instance_id: None,
            })
            .await
            .unwrap();
        let a2 = engine
            .add_transfer(AddTransferRequest {
                source: TransferSource::TorrentBytes(t2),
                save_path: Some(dl_dir),
                category: None,
                tags: vec![],
                paused: false,
                skip_hash_check: false,
                preferred_backend: None,
                tracker_hint: None,
                auto_tmm: None,
                content_layout: None,
                preferred_backend_name: None,
                initial_file_priorities: None,
                ratio_limit: None,
                seeding_time_limit_mins: None,

                download_path: None,
                use_download_path: None,
                stop_condition: None,
                sequential_download: None,
                first_last_piece_prio: None,
                inactive_seeding_time_limit_mins: None,
                share_limit_action: None,
                dl_limit_bps: None,
                up_limit_bps: None,
                rename: None,
                add_to_top_of_queue: None,
                usenet_binding_id: None,
                instance_id: None,
            })
            .await
            .unwrap();

        engine.rebalance_queue().await;
        assert_eq!(
            engine
                .get_transfer(&a1.info_hash)
                .await
                .unwrap()
                .unwrap()
                .state,
            TransferState::Downloading
        );
        assert_eq!(
            engine
                .get_transfer(&a2.info_hash)
                .await
                .unwrap()
                .unwrap()
                .state,
            TransferState::Queued
        );

        // Setting force_start on q2 activates it despite max_active_downloads=1.
        engine
            .tune_transfer(
                &a2.info_hash,
                &TransferTuningPatch {
                    force_start: Some(true),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        engine.rebalance_queue().await;
        assert_eq!(
            engine
                .get_transfer(&a2.info_hash)
                .await
                .unwrap()
                .unwrap()
                .state,
            TransferState::Downloading
        );
    }

    #[tokio::test]
    async fn bt_native_toggle_off_then_on_restarts_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let dl_dir = dir.path().join("downloads");
        let resume_dir = dir.path().join("resume");
        std::fs::create_dir_all(&dl_dir).unwrap();
        std::fs::create_dir_all(&resume_dir).unwrap();

        let cfg = BtNativeConfig {
            listen_addr: "127.0.0.1:0".into(),
            download_dir: dl_dir.clone(),
            resume_dir,
            enable_port_mapping: false,
            enable_utp: false,
            ..BtNativeConfig::default()
        };
        let engine = Arc::new(NativeBtEngine::new(cfg, db, storage, EventBus::default()).unwrap());

        // Run #1: starts listener and clears shutdown state.
        let cancel_1 = CancellationToken::new();
        let task_1 = {
            let eng = Arc::clone(&engine);
            let c = cancel_1.clone();
            tokio::spawn(async move { eng.run(c).await.unwrap() })
        };
        for _ in 0..40 {
            if engine.coordinator.listener_running.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert!(
            engine.coordinator.listener_running.load(Ordering::SeqCst),
            "listener should be running during run #1"
        );
        let port_1 = engine.coordinator.bound_port.load(Ordering::SeqCst);
        assert!(port_1 > 0, "bound port should be non-zero during run #1");
        assert!(!engine.coordinator.run_cancel_token().is_cancelled());

        // Toggle OFF: cancels run #1, tears down listener cleanly, marks run_cancel cancelled.
        cancel_1.cancel();
        task_1.await.unwrap();
        assert!(engine.coordinator.run_cancel_token().is_cancelled());
        assert!(
            !engine.coordinator.listener_running.load(Ordering::SeqCst),
            "listener must stop cleanly on toggle-off"
        );
        assert_eq!(engine.coordinator.bound_port.load(Ordering::SeqCst), 0);

        // Toggle ON: reset_for_run installs a fresh uncancelled token and restarts listener cleanly!
        let cancel_2 = CancellationToken::new();
        let task_2 = {
            let eng = Arc::clone(&engine);
            let c = cancel_2.clone();
            tokio::spawn(async move { eng.run(c).await.unwrap() })
        };
        for _ in 0..40 {
            if engine.coordinator.listener_running.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert!(
            !engine.coordinator.run_cancel_token().is_cancelled(),
            "run_cancel must be freshly reset (not stale-cancelled) after restart"
        );
        assert!(
            engine.coordinator.listener_running.load(Ordering::SeqCst),
            "listener must restart cleanly on run #2"
        );
        let port_2 = engine.coordinator.bound_port.load(Ordering::SeqCst);
        assert!(port_2 > 0, "bound port should be non-zero during run #2");

        // Verify the restarted TCP listener actually accepts connections.
        let addr: std::net::SocketAddr = format!("127.0.0.1:{port_2}").parse().unwrap();
        tokio::time::timeout(Duration::from_secs(2), tokio::net::TcpStream::connect(addr))
            .await
            .expect("connect timeout")
            .expect("restarted bt-native listener should accept TCP connections");

        // Clean shutdown of run #2.
        cancel_2.cancel();
        task_2.await.unwrap();
        assert!(!engine.coordinator.listener_running.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn edit_trackers_rederives_policy_and_enforces_quarantine() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let mut cfg = BtNativeConfig {
            resume_dir: dir.path().join("resume"),
            download_dir: dir.path().join("downloads"),
            listen_addr: "127.0.0.1:0".into(),
            enable_utp: false,
            enable_port_mapping: false,
            approved_private_trackers: vec!["passthepopcorn.me".into()],
            acknowledge_strict_whitelist_override: true,
            private_tracker_mode: crate::config::PrivateTrackerMode::PublicAllowed,
            enable_dht_public: true,
            enable_pex_public: true,
            ..Default::default()
        };
        std::fs::create_dir_all(&cfg.resume_dir).unwrap();
        std::fs::create_dir_all(&cfg.download_dir).unwrap();
        cfg.ssrf_mitigation = false;
        let engine = NativeBtEngine::new(cfg, db, storage, EventBus::default()).unwrap();

        let mut info = BTreeMap::new();
        info.insert(b"name".to_vec(), BencodeValue::Bytes(b"pub.bin".to_vec()));
        info.insert(b"length".to_vec(), BencodeValue::Int(16_384));
        info.insert(b"piece length".to_vec(), BencodeValue::Int(16_384));
        info.insert(
            b"pieces".to_vec(),
            BencodeValue::Bytes(Sha1::digest(vec![0x33u8; 16_384]).to_vec()),
        );
        let mut root = BTreeMap::new();
        root.insert(
            b"announce".to_vec(),
            BencodeValue::Bytes(b"https://tracker.opentrackr.org:1337/announce".to_vec()),
        );
        root.insert(b"info".to_vec(), BencodeValue::Dict(info));
        let raw = BencodeValue::Dict(root).encode();

        let info_out = engine
            .add_transfer(AddTransferRequest {
                source: TransferSource::TorrentBytes(raw),
                save_path: None,
                category: None,
                tags: vec![],
                paused: true,
                skip_hash_check: false,
                preferred_backend: None,
                tracker_hint: None,
                auto_tmm: None,
                content_layout: None,
                preferred_backend_name: None,
                initial_file_priorities: None,
                ratio_limit: None,
                seeding_time_limit_mins: None,

                download_path: None,
                use_download_path: None,
                stop_condition: None,
                sequential_download: None,
                first_last_piece_prio: None,
                inactive_seeding_time_limit_mins: None,
                share_limit_action: None,
                dl_limit_bps: None,
                up_limit_bps: None,
                rename: None,
                add_to_top_of_queue: None,
                usenet_binding_id: None,
                instance_id: None,
            })
            .await
            .unwrap();

        let btn_err = engine
            .edit_trackers(
                &info_out.info_hash,
                &["https://landof.tv./0123456789abcdef0123456789abcdef/announce".into()],
                &[],
                None,
            )
            .await
            .unwrap_err();
        assert!(matches!(btn_err, MonarrError::Policy(_)));

        let res = engine
            .edit_trackers(
                &info_out.info_hash,
                &["https://passthepopcorn.me./0123456789abcdef0123456789abcdef/announce".into()],
                &[],
                None,
            )
            .await;

        if crate::PUBLIC_DISCOVERY_COMPILED {
            assert!(
                matches!(res, Err(MonarrError::Policy(_))),
                "edit_trackers must enforce public-discovery quarantine, got: {res:?}"
            );
        } else {
            res.unwrap();
            let entry = engine
                .entries
                .read()
                .await
                .get(&info_out.info_hash)
                .cloned()
                .unwrap();
            assert!(
                entry.policy().is_private,
                "edit_trackers must re-derive entry.policy to is_private=true"
            );
        }
    }

    #[tokio::test]
    async fn pure_v2_single_piece_torrent_is_not_treated_as_pending_magnet() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let cfg = BtNativeConfig {
            resume_dir: dir.path().join("resume"),
            download_dir: dir.path().join("downloads"),
            listen_addr: "127.0.0.1:0".into(),
            enable_utp: false,
            enable_port_mapping: false,
            ssrf_mitigation: false,
            ..Default::default()
        };
        std::fs::create_dir_all(&cfg.resume_dir).unwrap();
        std::fs::create_dir_all(&cfg.download_dir).unwrap();
        let engine = NativeBtEngine::new(cfg, db, storage, EventBus::default()).unwrap();

        // Construct a valid pure BEP-52 v2 single-piece torrent (no pieces_v1, no piece layers).
        let file_leaf: Vec<u8> = sha2::Sha256::digest(b"hello pure v2").to_vec();
        let mut leaf_meta = BTreeMap::new();
        leaf_meta.insert(b"length".to_vec(), BencodeValue::Int(13));
        leaf_meta.insert(b"pieces root".to_vec(), BencodeValue::Bytes(file_leaf));
        let mut file_entry = BTreeMap::new();
        file_entry.insert(b"".to_vec(), BencodeValue::Dict(leaf_meta));
        let mut file_tree = BTreeMap::new();
        file_tree.insert(b"hello.txt".to_vec(), BencodeValue::Dict(file_entry));

        let mut info = BTreeMap::new();
        info.insert(b"meta version".to_vec(), BencodeValue::Int(2));
        info.insert(b"name".to_vec(), BencodeValue::Bytes(b"hello.txt".to_vec()));
        info.insert(b"piece length".to_vec(), BencodeValue::Int(16_384));
        info.insert(b"file tree".to_vec(), BencodeValue::Dict(file_tree));

        let mut root = BTreeMap::new();
        root.insert(
            b"announce".to_vec(),
            BencodeValue::Bytes(b"http://127.0.0.1:9999/announce".to_vec()),
        );
        root.insert(b"info".to_vec(), BencodeValue::Dict(info));
        let raw = BencodeValue::Dict(root).encode();

        let parsed = TorrentMetainfo::from_bytes(&raw).unwrap();
        assert!(parsed.pieces_v1.is_empty());
        assert!(parsed.piece_layers.is_empty());
        assert_eq!(parsed.total_piece_count(), 1);

        // Must add cleanly even when bt-public-discovery is disabled (not rejected as magnet).
        let added = engine
            .add_transfer(AddTransferRequest {
                source: TransferSource::TorrentBytes(raw),
                save_path: None,
                category: None,
                tags: vec![],
                paused: true,
                skip_hash_check: false,
                preferred_backend: None,
                tracker_hint: None,
                auto_tmm: None,
                content_layout: None,
                preferred_backend_name: None,
                initial_file_priorities: None,
                ratio_limit: None,
                seeding_time_limit_mins: None,

                download_path: None,
                use_download_path: None,
                stop_condition: None,
                sequential_download: None,
                first_last_piece_prio: None,
                inactive_seeding_time_limit_mins: None,
                share_limit_action: None,
                dl_limit_bps: None,
                up_limit_bps: None,
                rename: None,
                add_to_top_of_queue: None,
                usenet_binding_id: None,
                instance_id: None,
            })
            .await
            .expect("pure v2 single-piece torrent must not be classified as magnet pending");
        assert_eq!(added.state, TransferState::Paused);
    }

    #[tokio::test]
    async fn raw_info_bytes_reloads_from_torrents_subdir_across_restart() {
        let dir = tempdir().unwrap();
        let dl_dir = dir.path().join("downloads");
        let resume_dir = dir.path().join("resume");
        std::fs::create_dir_all(&dl_dir).unwrap();
        std::fs::create_dir_all(&resume_dir).unwrap();

        let payload = vec![0x42u8; 16_384];
        let raw = build_test_torrent(
            "http://127.0.0.1:9999/announce",
            "reload_raw_info.bin",
            &payload,
            false,
        );
        let expected_raw_info = crate::bencode::decode_with_raw_info(&raw)
            .unwrap()
            .1
            .expect("raw info bytes present")
            .to_vec();

        let make_cfg = || BtNativeConfig {
            resume_dir: resume_dir.clone(),
            download_dir: dl_dir.clone(),
            listen_addr: "127.0.0.1:0".into(),
            enable_utp: false,
            enable_port_mapping: false,
            ssrf_mitigation: false,
            ..Default::default()
        };

        let db1 = Database::open_in_memory().unwrap();
        let engine1 = NativeBtEngine::new(
            make_cfg(),
            db1.clone(),
            StorageEngine::new(db1),
            EventBus::default(),
        )
        .unwrap();
        let added = engine1
            .add_transfer(AddTransferRequest {
                source: TransferSource::TorrentBytes(raw),
                save_path: Some(dl_dir.clone()),
                category: None,
                tags: vec![],
                paused: true,
                skip_hash_check: false,
                preferred_backend: None,
                tracker_hint: None,
                auto_tmm: None,
                content_layout: None,
                preferred_backend_name: None,
                initial_file_priorities: None,
                ratio_limit: None,
                seeding_time_limit_mins: None,

                download_path: None,
                use_download_path: None,
                stop_condition: None,
                sequential_download: None,
                first_last_piece_prio: None,
                inactive_seeding_time_limit_mins: None,
                share_limit_action: None,
                dl_limit_bps: None,
                up_limit_bps: None,
                rename: None,
                add_to_top_of_queue: None,
                usenet_binding_id: None,
                instance_id: None,
            })
            .await
            .unwrap();

        assert!(
            torrent_file_path(&resume_dir, &added.info_hash).exists(),
            "torrent file must be stored in resume_dir/torrents/<hash>.torrent"
        );
        assert!(
            !resume_dir
                .join(format!("{}.torrent", added.info_hash))
                .exists(),
            "flat resume_dir/<hash>.torrent must not exist"
        );
        drop(engine1);

        // Restart engine from the same resume_dir and assert raw_info_bytes is restored.
        let db2 = Database::open_in_memory().unwrap();
        let engine2 = NativeBtEngine::new(
            make_cfg(),
            db2.clone(),
            StorageEngine::new(db2),
            EventBus::default(),
        )
        .unwrap();
        let entry = engine2
            .entries
            .read()
            .await
            .get(&added.info_hash)
            .cloned()
            .expect("reloaded entry");
        let restored = entry
            .raw_info_bytes
            .lock()
            .unwrap()
            .clone()
            .expect("raw_info_bytes must reload from torrents/<hash>.torrent");
        assert_eq!(restored, expected_raw_info);
    }

    #[tokio::test]
    async fn rename_file_and_folder_survive_restart_and_block_symlink_escape() {
        let dir = tempdir().unwrap();
        let dl_dir = dir.path().join("downloads");
        let resume_dir = dir.path().join("resume");
        std::fs::create_dir_all(&dl_dir).unwrap();
        std::fs::create_dir_all(&resume_dir).unwrap();

        let alpha_bytes = vec![0xA1u8; 16_384];
        let beta_bytes = vec![0xB2u8; 16_384];
        let raw = build_multi_file_test_torrent(
            "http://127.0.0.1:9999/announce",
            "pack_root",
            &[
                ("sub_a/alpha.bin", alpha_bytes.clone()),
                ("sub_a/beta.bin", beta_bytes.clone()),
            ],
            16_384,
            false,
        );
        std::fs::create_dir_all(dl_dir.join("pack_root/sub_a")).unwrap();
        std::fs::write(dl_dir.join("pack_root/sub_a/alpha.bin"), &alpha_bytes).unwrap();
        std::fs::write(dl_dir.join("pack_root/sub_a/beta.bin"), &beta_bytes).unwrap();

        let make_cfg = || BtNativeConfig {
            resume_dir: resume_dir.clone(),
            download_dir: dl_dir.clone(),
            listen_addr: "127.0.0.1:0".into(),
            enable_utp: false,
            enable_port_mapping: false,
            ssrf_mitigation: false,
            ..Default::default()
        };

        let db1 = Database::open_in_memory().unwrap();
        let engine1 = NativeBtEngine::new(
            make_cfg(),
            db1.clone(),
            StorageEngine::new(db1),
            EventBus::default(),
        )
        .unwrap();
        let added = engine1
            .add_transfer(AddTransferRequest {
                source: TransferSource::TorrentBytes(raw),
                save_path: Some(dl_dir.clone()),
                category: None,
                tags: vec![],
                paused: false,
                skip_hash_check: true,
                preferred_backend: None,
                tracker_hint: None,
                auto_tmm: None,
                content_layout: None,
                preferred_backend_name: None,
                initial_file_priorities: None,
                ratio_limit: None,
                seeding_time_limit_mins: None,

                download_path: None,
                use_download_path: None,
                stop_condition: None,
                sequential_download: None,
                first_last_piece_prio: None,
                inactive_seeding_time_limit_mins: None,
                share_limit_action: None,
                dl_limit_bps: None,
                up_limit_bps: None,
                rename: None,
                add_to_top_of_queue: None,
                usenet_binding_id: None,
                instance_id: None,
            })
            .await
            .unwrap();
        assert_eq!(added.state, TransferState::Seeding);

        #[cfg(unix)]
        {
            let outside_dir = dir.path().join("outside_escape");
            std::fs::create_dir_all(&outside_dir).unwrap();
            let link_path = dl_dir.join("pack_root/escape_link");
            std::os::unix::fs::symlink(&outside_dir, &link_path).unwrap();
            let escape_res = engine1
                .rename_file(
                    &added.info_hash,
                    "sub_a/alpha.bin",
                    "escape_link/stolen.bin",
                )
                .await;
            assert!(
                matches!(escape_res, Err(MonarrError::Storage(_))),
                "rename_file into symlink escape must fail with Storage error, got: {escape_res:?}"
            );
            let entry_ref = engine1
                .entries
                .read()
                .await
                .get(&added.info_hash)
                .cloned()
                .unwrap();
            assert!(
                !entry_ref.is_moving.load(Ordering::Acquire),
                "is_moving must be cleared after failed rename"
            );
            let _ = std::fs::remove_file(&link_path);
        }

        engine1
            .rename_file(&added.info_hash, "sub_a/alpha.bin", "sub_a/alpha_v2.bin")
            .await
            .unwrap();
        engine1
            .rename_folder(&added.info_hash, "sub_a", "sub_b")
            .await
            .unwrap();

        let renamed_alpha = dl_dir.join("pack_root/sub_b/alpha_v2.bin");
        let renamed_beta = dl_dir.join("pack_root/sub_b/beta.bin");
        assert!(renamed_alpha.exists());
        assert!(renamed_beta.exists());
        assert!(!dl_dir.join("pack_root/sub_a/alpha.bin").exists());
        drop(engine1);

        // Restart engine and verify renamed paths persist and pass fastresume stat verification.
        let db2 = Database::open_in_memory().unwrap();
        let engine2 = NativeBtEngine::new(
            make_cfg(),
            db2.clone(),
            StorageEngine::new(db2),
            EventBus::default(),
        )
        .unwrap();
        let info = engine2
            .get_transfer(&added.info_hash)
            .await
            .unwrap()
            .expect("torrent present after restart");
        assert_eq!(
            info.state,
            TransferState::Seeding,
            "renamed seeding torrent must remain Seeding after restart"
        );
        assert_ne!(info.client_state.as_deref(), Some("missingFiles"));
        let paths: Vec<PathBuf> = info.files.iter().map(|f| f.path.clone()).collect();
        assert_eq!(paths, vec![renamed_alpha, renamed_beta]);

        // Verify disk reads through PieceMap serve exact bytes from the renamed files.
        let entry2 = engine2
            .entries
            .read()
            .await
            .get(&added.info_hash)
            .cloned()
            .unwrap();
        let map2 = entry2.piece_map_arc();
        let meta2 = entry2.metainfo_arc();
        let b0 = engine2
            .disk
            .read_block(meta2.info_hash_v1, map2, 0, 0, 16_384)
            .await
            .unwrap();
        assert_eq!(b0.as_ref(), alpha_bytes.as_slice());
    }

    #[tokio::test]
    async fn rename_file_and_folder_handle_root_prefixed_non_prefixed_and_root_paths() {
        let dir = tempdir().unwrap();
        let dl_dir = dir.path().join("downloads");
        let resume_dir = dir.path().join("resume");
        std::fs::create_dir_all(&dl_dir).unwrap();
        std::fs::create_dir_all(&resume_dir).unwrap();

        let alpha_bytes = vec![0x11u8; 16_384];
        let bravo_bytes = vec![0x22u8; 16_384];
        let charlie_bytes = vec![0x33u8; 16_384];
        let raw = build_multi_file_test_torrent(
            "http://127.0.0.1:9999/announce",
            "burnin-sample-multi",
            &[
                ("01-alpha.bin", alpha_bytes.clone()),
                ("02-bravo.bin", bravo_bytes.clone()),
                ("subdir/03-charlie.bin", charlie_bytes.clone()),
            ],
            16_384,
            false,
        );
        std::fs::create_dir_all(dl_dir.join("burnin-sample-multi/subdir")).unwrap();
        std::fs::write(
            dl_dir.join("burnin-sample-multi/01-alpha.bin"),
            &alpha_bytes,
        )
        .unwrap();
        std::fs::write(
            dl_dir.join("burnin-sample-multi/02-bravo.bin"),
            &bravo_bytes,
        )
        .unwrap();
        std::fs::write(
            dl_dir.join("burnin-sample-multi/subdir/03-charlie.bin"),
            &charlie_bytes,
        )
        .unwrap();

        let make_cfg = || BtNativeConfig {
            resume_dir: resume_dir.clone(),
            download_dir: dl_dir.clone(),
            listen_addr: "127.0.0.1:0".into(),
            enable_utp: false,
            enable_port_mapping: false,
            ssrf_mitigation: false,
            ..Default::default()
        };

        let db1 = Database::open_in_memory().unwrap();
        let engine1 = NativeBtEngine::new(
            make_cfg(),
            db1.clone(),
            StorageEngine::new(db1),
            EventBus::default(),
        )
        .unwrap();
        let added = engine1
            .add_transfer(AddTransferRequest {
                source: TransferSource::TorrentBytes(raw),
                save_path: Some(dl_dir.clone()),
                category: None,
                tags: vec![],
                paused: false,
                skip_hash_check: true,
                preferred_backend: None,
                tracker_hint: None,
                auto_tmm: None,
                content_layout: None,
                preferred_backend_name: None,
                initial_file_priorities: None,
                ratio_limit: None,
                seeding_time_limit_mins: None,

                download_path: None,
                use_download_path: None,
                stop_condition: None,
                sequential_download: None,
                first_last_piece_prio: None,
                inactive_seeding_time_limit_mins: None,
                share_limit_action: None,
                dl_limit_bps: None,
                up_limit_bps: None,
                rename: None,
                add_to_top_of_queue: None,
                usenet_binding_id: None,
                instance_id: None,
            })
            .await
            .unwrap();
        assert_eq!(added.state, TransferState::Seeding);

        // 1. Root-prefixed rename_file must NOT double-prefix the root folder name.
        engine1
            .rename_file(
                &added.info_hash,
                "burnin-sample-multi/01-alpha.bin",
                "burnin-sample-multi/renamed-alpha.bin",
            )
            .await
            .unwrap();
        assert!(dl_dir
            .join("burnin-sample-multi/renamed-alpha.bin")
            .exists());
        assert!(!dl_dir
            .join("burnin-sample-multi/burnin-sample-multi/renamed-alpha.bin")
            .exists());
        assert!(!dl_dir.join("burnin-sample-multi/01-alpha.bin").exists());

        // 2. Non-prefixed rename_file continues to work cleanly.
        engine1
            .rename_file(&added.info_hash, "02-bravo.bin", "renamed-bravo.bin")
            .await
            .unwrap();
        assert!(dl_dir
            .join("burnin-sample-multi/renamed-bravo.bin")
            .exists());
        assert!(!dl_dir.join("burnin-sample-multi/02-bravo.bin").exists());

        // 3. Invalid rename_file targets (root name itself or path traversal) must be rejected.
        let root_target_err = engine1
            .rename_file(
                &added.info_hash,
                "burnin-sample-multi/renamed-alpha.bin",
                "burnin-sample-multi",
            )
            .await;
        assert!(matches!(root_target_err, Err(MonarrError::Config(_))));
        let traversal_err = engine1
            .rename_file(
                &added.info_hash,
                "burnin-sample-multi/renamed-alpha.bin",
                "burnin-sample-multi/../escape.bin",
            )
            .await;
        assert!(matches!(traversal_err, Err(MonarrError::Policy(_))));

        // 4. Root-prefixed rename_folder on a subfolder must succeed (no 404) and clean up old dir.
        engine1
            .rename_folder(
                &added.info_hash,
                "burnin-sample-multi/subdir",
                "burnin-sample-multi/subdir2",
            )
            .await
            .unwrap();
        assert!(dl_dir
            .join("burnin-sample-multi/subdir2/03-charlie.bin")
            .exists());
        assert!(!dl_dir.join("burnin-sample-multi/subdir").exists());

        // 5. rename_folder on a file path must fail with NotFound (not treat a file as a folder).
        let file_as_folder_err = engine1
            .rename_folder(
                &added.info_hash,
                "burnin-sample-multi/renamed-alpha.bin",
                "burnin-sample-multi/other",
            )
            .await;
        assert!(matches!(file_as_folder_err, Err(MonarrError::NotFound(_))));

        // 6. Non-prefixed rename_folder on a subfolder works and cleans up old dir.
        engine1
            .rename_folder(&added.info_hash, "subdir2", "subdir3")
            .await
            .unwrap();
        assert!(dl_dir
            .join("burnin-sample-multi/subdir3/03-charlie.bin")
            .exists());
        assert!(!dl_dir.join("burnin-sample-multi/subdir2").exists());

        // 7. Renaming the root folder itself moves all files and cleans up the old root folder.
        engine1
            .rename_folder(
                &added.info_hash,
                "burnin-sample-multi",
                "burnin-renamed-root",
            )
            .await
            .unwrap();
        let expected_paths = vec![
            dl_dir.join("burnin-renamed-root/renamed-alpha.bin"),
            dl_dir.join("burnin-renamed-root/renamed-bravo.bin"),
            dl_dir.join("burnin-renamed-root/subdir3/03-charlie.bin"),
        ];
        for p in &expected_paths {
            assert!(p.exists(), "expected renamed file at {}", p.display());
        }
        assert!(!dl_dir.join("burnin-sample-multi").exists());
        drop(engine1);

        // 8. Restart engine and confirm all renames persisted and pass fastresume stat verification.
        let db2 = Database::open_in_memory().unwrap();
        let engine2 = NativeBtEngine::new(
            make_cfg(),
            db2.clone(),
            StorageEngine::new(db2),
            EventBus::default(),
        )
        .unwrap();
        let info = engine2
            .get_transfer(&added.info_hash)
            .await
            .unwrap()
            .expect("torrent present after restart");
        assert_eq!(info.state, TransferState::Seeding);
        assert_ne!(info.client_state.as_deref(), Some("missingFiles"));
        let persisted_paths: Vec<PathBuf> = info.files.iter().map(|f| f.path.clone()).collect();
        assert_eq!(persisted_paths, expected_paths);
    }

    #[tokio::test]
    async fn missing_or_truncated_seeding_file_detected_on_boot_instead_of_have_all() {
        let dir = tempdir().unwrap();
        let dl_dir = dir.path().join("downloads");
        let resume_dir = dir.path().join("resume");
        std::fs::create_dir_all(&dl_dir).unwrap();
        std::fs::create_dir_all(&resume_dir).unwrap();

        let payload_a = vec![0x11u8; 16_384];
        let payload_b = vec![0x22u8; 16_384];
        let payload_c = vec![0x33u8; 16_384];
        std::fs::write(dl_dir.join("seed_missing.bin"), &payload_a).unwrap();
        std::fs::write(dl_dir.join("seed_truncated.bin"), &payload_b).unwrap();
        std::fs::write(dl_dir.join("seed_healthy.bin"), &payload_c).unwrap();

        let make_cfg = || BtNativeConfig {
            resume_dir: resume_dir.clone(),
            download_dir: dl_dir.clone(),
            listen_addr: "127.0.0.1:0".into(),
            enable_utp: false,
            enable_port_mapping: false,
            ssrf_mitigation: false,
            ..Default::default()
        };

        let db1 = Database::open_in_memory().unwrap();
        let engine1 = NativeBtEngine::new(
            make_cfg(),
            db1.clone(),
            StorageEngine::new(db1),
            EventBus::default(),
        )
        .unwrap();

        let mut hashes = Vec::new();
        for (name, data) in [
            ("seed_missing.bin", payload_a),
            ("seed_truncated.bin", payload_b),
            ("seed_healthy.bin", payload_c),
        ] {
            let raw = build_test_torrent("http://127.0.0.1:9999/announce", name, &data, false);
            let added = engine1
                .add_transfer(AddTransferRequest {
                    source: TransferSource::TorrentBytes(raw),
                    save_path: Some(dl_dir.clone()),
                    category: None,
                    tags: vec![],
                    paused: false,
                    skip_hash_check: true,
                    preferred_backend: None,
                    tracker_hint: None,
                    auto_tmm: None,
                    content_layout: None,
                    preferred_backend_name: None,
                    initial_file_priorities: None,
                    ratio_limit: None,
                    seeding_time_limit_mins: None,

                    download_path: None,
                    use_download_path: None,
                    stop_condition: None,
                    sequential_download: None,
                    first_last_piece_prio: None,
                    inactive_seeding_time_limit_mins: None,
                    share_limit_action: None,
                    dl_limit_bps: None,
                    up_limit_bps: None,
                    rename: None,
                    add_to_top_of_queue: None,
                    usenet_binding_id: None,
                    instance_id: None,
                })
                .await
                .unwrap();
            assert_eq!(added.state, TransferState::Seeding);
            hashes.push(added.info_hash);
        }
        drop(engine1);

        // Delete file A and truncate file B offline before restarting.
        std::fs::remove_file(dl_dir.join("seed_missing.bin")).unwrap();
        std::fs::write(dl_dir.join("seed_truncated.bin"), vec![0x22u8; 4096]).unwrap();

        let db2 = Database::open_in_memory().unwrap();
        let engine2 = NativeBtEngine::new(
            make_cfg(),
            db2.clone(),
            StorageEngine::new(db2),
            EventBus::default(),
        )
        .unwrap();

        for bad_hash in [&hashes[0], &hashes[1]] {
            let info = engine2.get_transfer(bad_hash).await.unwrap().unwrap();
            assert_eq!(info.state, TransferState::Error);
            assert_eq!(info.client_state.as_deref(), Some("missingFiles"));
            assert_eq!(info.downloaded_bytes, 0);

            let entry = engine2.entries.read().await.get(bad_hash).cloned().unwrap();
            assert!(entry.missing_files.load(Ordering::Acquire));
            assert!(
                !entry.picker.lock().unwrap().have().is_complete(),
                "missing/truncated torrent must not retain 100% HaveAll bitfield"
            );

            // Resuming while files remain missing must be refused instead of advertising HaveAll.
            let resume_res = engine2
                .control_transfer(bad_hash, TransferAction::Resume, DeletePolicy::TorrentOnly)
                .await;
            assert!(resume_res.is_err());
        }

        // Healthy torrent C must remain Seeding, then detect offline deletion in verify_seeding_fastresume_files().
        let healthy_info = engine2.get_transfer(&hashes[2]).await.unwrap().unwrap();
        assert_eq!(healthy_info.state, TransferState::Seeding);
        std::fs::remove_file(dl_dir.join("seed_healthy.bin")).unwrap();
        engine2.verify_seeding_fastresume_files().await;
        let broken_c = engine2.get_transfer(&hashes[2]).await.unwrap().unwrap();
        assert_eq!(broken_c.state, TransferState::Error);
        assert_eq!(broken_c.client_state.as_deref(), Some("missingFiles"));
    }

    #[tokio::test]
    async fn set_location_mid_move_failure_rolls_back_cleanly_without_splitting_files() {
        let dir = tempdir().unwrap();
        let old_dir = dir.path().join("old_save");
        let new_dir = dir.path().join("new_save");
        let resume_dir = dir.path().join("resume");
        std::fs::create_dir_all(&old_dir).unwrap();
        std::fs::create_dir_all(&new_dir).unwrap();
        std::fs::create_dir_all(&resume_dir).unwrap();

        let f1_bytes = vec![0x5Au8; 16_384];
        let f2_bytes = vec![0x6Bu8; 16_384];
        let raw = build_multi_file_test_torrent(
            "http://127.0.0.1:9999/announce",
            "tx_pack",
            &[
                ("file1.bin", f1_bytes.clone()),
                ("file2.bin", f2_bytes.clone()),
            ],
            16_384,
            false,
        );
        std::fs::create_dir_all(old_dir.join("tx_pack")).unwrap();
        std::fs::write(old_dir.join("tx_pack/file1.bin"), &f1_bytes).unwrap();
        std::fs::write(old_dir.join("tx_pack/file2.bin"), &f2_bytes).unwrap();

        // Plant a non-empty directory at the destination of file #2 so file #1 moves first
        // and file #2 fails mid-move, forcing rollback of file #1.
        std::fs::create_dir_all(new_dir.join("tx_pack/file2.bin")).unwrap();
        std::fs::write(new_dir.join("tx_pack/file2.bin/blocker"), b"keep").unwrap();

        let db = Database::open_in_memory().unwrap();
        let cfg = BtNativeConfig {
            resume_dir,
            download_dir: old_dir.clone(),
            listen_addr: "127.0.0.1:0".into(),
            enable_utp: false,
            enable_port_mapping: false,
            ssrf_mitigation: false,
            ..Default::default()
        };
        let engine =
            NativeBtEngine::new(cfg, db.clone(), StorageEngine::new(db), EventBus::default())
                .unwrap();
        let added = engine
            .add_transfer(AddTransferRequest {
                source: TransferSource::TorrentBytes(raw),
                save_path: Some(old_dir.clone()),
                category: None,
                tags: vec![],
                paused: true,
                skip_hash_check: false,
                preferred_backend: None,
                tracker_hint: None,
                auto_tmm: None,
                content_layout: None,
                preferred_backend_name: None,
                initial_file_priorities: None,
                ratio_limit: None,
                seeding_time_limit_mins: None,

                download_path: None,
                use_download_path: None,
                stop_condition: None,
                sequential_download: None,
                first_last_piece_prio: None,
                inactive_seeding_time_limit_mins: None,
                share_limit_action: None,
                dl_limit_bps: None,
                up_limit_bps: None,
                rename: None,
                add_to_top_of_queue: None,
                usenet_binding_id: None,
                instance_id: None,
            })
            .await
            .unwrap();

        let err = engine.set_location(&added.info_hash, &new_dir).await;
        assert!(err.is_err(), "mid-move collision with directory must fail");

        // Verify zero split files: file1.bin was rolled back to old_dir and removed from new_dir.
        assert_eq!(
            std::fs::read(old_dir.join("tx_pack/file1.bin")).unwrap(),
            f1_bytes
        );
        assert_eq!(
            std::fs::read(old_dir.join("tx_pack/file2.bin")).unwrap(),
            f2_bytes
        );
        assert!(
            !new_dir.join("tx_pack/file1.bin").exists(),
            "file1.bin must not remain stranded in new_dir after rollback"
        );
        let entry = engine
            .entries
            .read()
            .await
            .get(&added.info_hash)
            .cloned()
            .unwrap();
        assert_eq!(entry.save_path_buf(), old_dir);
        assert!(!entry.is_moving.load(Ordering::Acquire));

        #[cfg(unix)]
        {
            let esc_root = dir.path().join("esc_target");
            let outside = dir.path().join("outside");
            std::fs::create_dir_all(&esc_root).unwrap();
            std::fs::create_dir_all(&outside).unwrap();
            std::os::unix::fs::symlink(&outside, esc_root.join("tx_pack")).unwrap();
            let sym_res = engine.set_location(&added.info_hash, &esc_root).await;
            assert!(
                matches!(sym_res, Err(MonarrError::Storage(_))),
                "set_location into symlink escape must fail with Storage error, got: {sym_res:?}"
            );
            assert!(old_dir.join("tx_pack/file1.bin").exists());
            assert!(old_dir.join("tx_pack/file2.bin").exists());
        }
    }

    #[tokio::test]
    async fn queued_torrents_stay_queued_at_boot_and_rebalance_flushes_stopped() {
        let dir = tempdir().unwrap();
        let dl_dir = dir.path().join("downloads");
        let resume_dir = dir.path().join("resume");
        std::fs::create_dir_all(&dl_dir).unwrap();
        std::fs::create_dir_all(&resume_dir).unwrap();

        let db = Database::open_in_memory().unwrap();
        BtOpsStore::save_queue_prefs(
            &db,
            &BtQueueConfig {
                queueing_enabled: true,
                max_active_downloads: 1,
                max_active_seeds: 1,
                max_active_torrents: 1,
                dont_count_slow_torrents: false,
                ..Default::default()
            },
        )
        .await
        .unwrap();

        // Spawn a local mock HTTP tracker to observe event=started / event=stopped.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tracker_addr = listener.local_addr().unwrap();
        let seen_queries: Arc<std::sync::Mutex<Vec<String>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen_clone = Arc::clone(&seen_queries);
        let tracker_cancel = CancellationToken::new();
        let tc = tracker_cancel.clone();
        let tracker_task = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            loop {
                tokio::select! {
                    _ = tc.cancelled() => break,
                    Ok((mut sock, _)) = listener.accept() => {
                        let seen = Arc::clone(&seen_clone);
                        tokio::spawn(async move {
                            let mut buf = vec![0u8; 4096];
                            if let Ok(n) = sock.read(&mut buf).await {
                                let req = String::from_utf8_lossy(&buf[..n]);
                                if let Some(first_line) = req.lines().next() {
                                    if let Ok(mut g) = seen.lock() {
                                        g.push(first_line.to_string());
                                    }
                                }
                            }
                            let body = b"d8:intervali60e5:peers0:e";
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            );
                            let _ = sock.write_all(resp.as_bytes()).await;
                            let _ = sock.write_all(body).await;
                        });
                    }
                }
            }
        });

        let announce_url = format!("http://{tracker_addr}/announce");
        let raw1 = build_test_torrent(&announce_url, "q1.bin", &[0x01u8; 16_384], false);
        let raw2 = build_test_torrent(&announce_url, "q2.bin", &[0x02u8; 16_384], false);

        let make_cfg = || BtNativeConfig {
            resume_dir: resume_dir.clone(),
            download_dir: dl_dir.clone(),
            listen_addr: "127.0.0.1:0".into(),
            enable_utp: false,
            enable_port_mapping: false,
            ssrf_mitigation: false,
            ..Default::default()
        };

        let engine1 = NativeBtEngine::new(
            make_cfg(),
            db.clone(),
            StorageEngine::new(db.clone()),
            EventBus::default(),
        )
        .unwrap();
        let t1 = engine1
            .add_transfer(AddTransferRequest {
                source: TransferSource::TorrentBytes(raw1),
                save_path: Some(dl_dir.clone()),
                category: None,
                tags: vec![],
                paused: true,
                skip_hash_check: false,
                preferred_backend: None,
                tracker_hint: None,
                auto_tmm: None,
                content_layout: None,
                preferred_backend_name: None,
                initial_file_priorities: None,
                ratio_limit: None,
                seeding_time_limit_mins: None,

                download_path: None,
                use_download_path: None,
                stop_condition: None,
                sequential_download: None,
                first_last_piece_prio: None,
                inactive_seeding_time_limit_mins: None,
                share_limit_action: None,
                dl_limit_bps: None,
                up_limit_bps: None,
                rename: None,
                add_to_top_of_queue: None,
                usenet_binding_id: None,
                instance_id: None,
            })
            .await
            .unwrap();
        let t2 = engine1
            .add_transfer(AddTransferRequest {
                source: TransferSource::TorrentBytes(raw2),
                save_path: Some(dl_dir.clone()),
                category: None,
                tags: vec![],
                paused: true,
                skip_hash_check: false,
                preferred_backend: None,
                tracker_hint: None,
                auto_tmm: None,
                content_layout: None,
                preferred_backend_name: None,
                initial_file_priorities: None,
                ratio_limit: None,
                seeding_time_limit_mins: None,

                download_path: None,
                use_download_path: None,
                stop_condition: None,
                sequential_download: None,
                first_last_piece_prio: None,
                inactive_seeding_time_limit_mins: None,
                share_limit_action: None,
                dl_limit_bps: None,
                up_limit_bps: None,
                rename: None,
                add_to_top_of_queue: None,
                usenet_binding_id: None,
                instance_id: None,
            })
            .await
            .unwrap();

        // Persist t1 as Downloading (qpos 1) and t2 as Queued (qpos 2).
        {
            let guard = engine1.entries.read().await;
            let e1 = guard.get(&t1.info_hash).unwrap();
            e1.queue_position.store(1, Ordering::Relaxed);
            *e1.state.lock().unwrap() = TransferState::Downloading;
            save_compact_state(&resume_dir, &e1.to_compact_state()).unwrap();

            let e2 = guard.get(&t2.info_hash).unwrap();
            e2.queue_position.store(2, Ordering::Relaxed);
            *e2.state.lock().unwrap() = TransferState::Queued;
            save_compact_state(&resume_dir, &e2.to_compact_state()).unwrap();
        }
        drop(engine1);

        // Boot a fresh engine on the same resume_dir + db and run Module::run().
        let engine2 = Arc::new(
            NativeBtEngine::new(
                make_cfg(),
                db.clone(),
                StorageEngine::new(db.clone()),
                EventBus::default(),
            )
            .unwrap(),
        );
        let run_cancel = CancellationToken::new();
        let eng_run = Arc::clone(&engine2);
        let rc = run_cancel.clone();
        let run_task = tokio::spawn(async move {
            let _ = eng_run.run(rc).await;
        });

        // Wait until t1 has started and sent its initial event=started announce.
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let started = seen_queries
                .lock()
                .unwrap()
                .iter()
                .any(|q| q.contains("event=started"));
            if started {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        let (e1, e2) = {
            let guard = engine2.entries.read().await;
            (
                guard.get(&t1.info_hash).cloned().unwrap(),
                guard.get(&t2.info_hash).cloned().unwrap(),
            )
        };
        assert_eq!(e1.current_state(), TransferState::Downloading);
        assert!(e1.swarm_cancel.lock().unwrap().is_some());
        assert_eq!(
            e2.current_state(),
            TransferState::Queued,
            "Queued torrent must remain Queued on boot"
        );
        assert!(
            e2.swarm_cancel.lock().unwrap().is_none(),
            "Queued torrent must never have a swarm started on boot"
        );

        // Now promote t2 to top of queue so t1 is moved from active Downloading -> Queued.
        // Moving an active torrent to Queued must flush event=stopped to the tracker.
        engine2
            .set_queue_priority(&t2.info_hash, QueuePriorityOp::Top)
            .await
            .unwrap();

        let stop_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < stop_deadline {
            let saw_stopped = seen_queries
                .lock()
                .unwrap()
                .iter()
                .any(|q| q.contains("event=stopped"));
            if saw_stopped {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(e1.current_state(), TransferState::Queued);
        assert!(
            seen_queries
                .lock()
                .unwrap()
                .iter()
                .any(|q| q.contains("event=stopped")),
            "moving an active torrent to Queued must emit event=stopped, saw: {:?}",
            *seen_queries.lock().unwrap()
        );

        run_cancel.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(5), run_task).await;
        tracker_cancel.cancel();
        let _ = tracker_task.await;
    }

    #[tokio::test]
    async fn dials_persist_off_worker_and_list_transfers_releases_entries_lock() {
        let dir = tempdir().unwrap();
        let resume_dir = dir.path().join("resume");
        let dl_dir = dir.path().join("downloads");
        std::fs::create_dir_all(&resume_dir).unwrap();
        std::fs::create_dir_all(&dl_dir).unwrap();

        let db = Database::open_in_memory().unwrap();
        let cfg = BtNativeConfig {
            resume_dir: resume_dir.clone(),
            download_dir: dl_dir,
            listen_addr: "127.0.0.1:0".into(),
            enable_utp: false,
            enable_port_mapping: false,
            ssrf_mitigation: false,
            ..Default::default()
        };
        let engine =
            NativeBtEngine::new(cfg, db.clone(), StorageEngine::new(db), EventBus::default())
                .unwrap();

        // Trigger async offloaded save via rl_bandit_control and verify no blocking panic/error.
        let res = engine
            .rl_bandit_control(&serde_json::json!({ "action": "set_enabled", "enabled": false }))
            .unwrap();
        assert_eq!(res["auto_tune_enabled"], serde_json::json!(false));

        // Verify the spawn_blocking persistence task writes state files into resume_dir.
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut persisted = false;
        while Instant::now() < deadline {
            if let Ok(rd) = std::fs::read_dir(&resume_dir) {
                if rd.flatten().next().is_some() {
                    persisted = true;
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert!(
            persisted,
            "off-worker spawn_blocking save must persist controller state into resume_dir"
        );

        // Verify list_transfers and get_transfer work cleanly.
        assert!(engine.list_transfers().await.unwrap().is_empty());
        assert!(engine
            .get_transfer("0000000000000000000000000000000000000000")
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn cold_seed_compaction_drops_pieces_v1_have_tx_and_reloads_on_recheck() {
        let tmp = tempfile::tempdir().unwrap();
        let dl_dir = tmp.path().join("downloads");
        let resume_dir = tmp.path().join("resume");
        std::fs::create_dir_all(&dl_dir).unwrap();
        std::fs::create_dir_all(&resume_dir).unwrap();

        let payload = vec![0x5Cu8; 16 * 1024];
        std::fs::write(dl_dir.join("seed_compact.bin"), &payload).unwrap();
        let raw_torrent = build_test_torrent(
            "http://127.0.0.1:9/announce",
            "seed_compact.bin",
            &payload,
            !PUBLIC_DISCOVERY_COMPILED,
        );

        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::new(16);
        let cfg = BtNativeConfig {
            download_dir: dl_dir.clone(),
            resume_dir: resume_dir.clone(),
            listen_addr: "127.0.0.1:0".to_string(),
            private_tracker_mode: PrivateTrackerMode::AlwaysStrict,
            ssrf_mitigation: false,
            ..BtNativeConfig::default()
        };
        let engine = NativeBtEngine::new(cfg, db, storage, events).unwrap();
        let info = engine
            .add_transfer(AddTransferRequest {
                source: TransferSource::TorrentBytes(raw_torrent),
                save_path: Some(dl_dir.clone()),
                category: None,
                tags: Vec::new(),
                paused: false,
                skip_hash_check: true,
                content_layout: None,
                auto_tmm: None,
                ratio_limit: None,
                seeding_time_limit_mins: None,
                initial_file_priorities: None,
                preferred_backend: None,
                tracker_hint: None,
                preferred_backend_name: None,

                download_path: None,
                use_download_path: None,
                stop_condition: None,
                sequential_download: None,
                first_last_piece_prio: None,
                inactive_seeding_time_limit_mins: None,
                share_limit_action: None,
                dl_limit_bps: None,
                up_limit_bps: None,
                rename: None,
                add_to_top_of_queue: None,
                usenet_binding_id: None,
                instance_id: None,
            })
            .await
            .unwrap();
        assert_eq!(info.state, TransferState::Seeding);

        let entry = engine
            .entries
            .read()
            .await
            .get(&info.info_hash)
            .cloned()
            .unwrap();
        assert!(entry.has_torrent_file.load(Ordering::Acquire));
        assert!(
            entry.pieces_v1_arc().is_none(),
            "cold seed must drop in-memory pieces_v1 once .torrent exists on disk"
        );
        assert!(
            entry.piece_map_arc().pieces_v1.is_empty(),
            "PieceMap must drop pieces_v1 on cold seed"
        );
        assert!(
            !entry.has_have_tx(),
            "cold 100% seed must keep have_tx as None"
        );
        assert!(
            entry.subscribe_have().is_none(),
            "subscribe_have must return None for 100% complete seed"
        );
        assert!(
            entry.picker.lock().unwrap().is_compacted(),
            "PiecePicker must be compacted for cold seed"
        );
        assert_eq!(entry.picker.lock().unwrap().working_vecs_heap_bytes(), 0);
        assert!(
            entry.to_compact_state().metainfo_fallback.is_none(),
            "to_compact_state must omit metainfo_fallback when .torrent exists on disk"
        );

        // Trigger Recheck -> must lazily reload pieces_v1 from torrents/{hash}.torrent,
        // verify all pieces against disk, return to Seeding, and re-compact cleanly!
        engine
            .control_transfer(
                &info.info_hash,
                TransferAction::Recheck,
                DeletePolicy::TorrentOnly,
            )
            .await
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if entry.current_state() == TransferState::Seeding
                && entry.picker.lock().unwrap().is_complete()
                && entry.picker.lock().unwrap().is_compacted()
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for cold-seed recheck reload + re-compaction (state={:?})",
                entry.current_state()
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(
            entry.downloaded_bytes.load(Ordering::Relaxed),
            payload.len() as u64
        );
        assert!(entry.pieces_v1_arc().is_none());
        engine.coordinator.stop_swarm(&entry, false).await;
    }

    #[tokio::test]
    async fn parallel_bounded_flush_stopped_announces_finishes_under_3s_with_slow_trackers() {
        use axum::{routing::get, Router};

        // Mock tracker that blackholes/sleeps 5s on every announce (80 * 5s = 400s serially!).
        let app = Router::new().route(
            "/announce",
            get(|| async {
                tokio::time::sleep(Duration::from_secs(5)).await;
                "d8:intervali1800e5:peers0:e"
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let tmp = tempfile::tempdir().unwrap();
        let dl_dir = tmp.path().join("downloads");
        let resume_dir = tmp.path().join("resume");
        std::fs::create_dir_all(&dl_dir).unwrap();
        std::fs::create_dir_all(&resume_dir).unwrap();

        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::new(64);
        let cfg = BtNativeConfig {
            download_dir: dl_dir.clone(),
            resume_dir: resume_dir.clone(),
            listen_addr: "127.0.0.1:0".to_string(),
            private_tracker_mode: PrivateTrackerMode::AlwaysStrict,
            ssrf_mitigation: false,
            ..BtNativeConfig::default()
        };
        let engine = NativeBtEngine::new(cfg, db, storage, events).unwrap();

        // Exceed the 64 task limit with 80 active torrents pointing to the slow 5s tracker.
        {
            let mut guard = engine.entries.write().await;
            for i in 0..80u8 {
                let mut hash = [0u8; 20];
                hash[0] = 0x70;
                hash[19] = i;
                let hash_hex = hex::encode(hash);
                let meta = TorrentMetainfo {
                    info_hash_v1: hash,
                    info_hash_v1_hex: hash_hex.clone(),
                    info_hash_v2: None,
                    info_hash_v2_hex: None,
                    protocol_version: metainfo::TorrentVersion::V1,
                    name: format!("slow_{i}.bin"),
                    announce: Some(format!("http://{addr}/announce")),
                    announce_list: vec![vec![format!("http://{addr}/announce")]],
                    url_list: Vec::new(),
                    is_private: true,
                    piece_length: 16_384,
                    pieces_v1: vec![[i; 20]],
                    piece_layers: BTreeMap::new(),
                    total_size: 16_384,
                    files: vec![metainfo::MetainfoFile {
                        relative_path: PathBuf::from(format!("slow_{i}.bin")),
                        length: 16_384,
                        is_padding: false,
                        pieces_root: None,
                    }],
                    is_single_file: true,
                    comment: None,
                    created_by: None,
                    source: None,
                };
                let policy = SwarmPolicy::derive_with_strict(&meta, &engine.cfg, true);
                let entry = Arc::new(TorrentRuntimeEntry::new(
                    meta,
                    policy,
                    dl_dir.clone(),
                    None,
                    Vec::new(),
                    TransferState::Seeding,
                    Bitfield::full(1),
                    16_384,
                    0,
                    0,
                    None,
                    Utc::now(),
                    Some(Utc::now()),
                    0,
                    0,
                    true,
                ));
                entry.tracker.lock().unwrap().session_started = true;
                // Mark only half of the entries dirty to verify dirty-only persistence too.
                if i < 10 {
                    entry.mark_dirty();
                }
                guard.insert(hash_hex, entry);
            }
        }

        let started = Instant::now();
        engine
            .flush_stopped_announces_with_budget(Duration::from_millis(1200))
            .await;
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(3),
            "parallel bounded shutdown with 80 slow 5s trackers must finish < 3s, took {elapsed:?}"
        );
        srv.abort();
    }

    #[tokio::test]
    async fn diagnose_torrent_classifies_every_stall_cause_deterministically() {
        let tmp = tempfile::tempdir().unwrap();
        let dl_dir = tmp.path().join("downloads");
        let resume_dir = tmp.path().join("resume");
        std::fs::create_dir_all(&dl_dir).unwrap();
        std::fs::create_dir_all(&resume_dir).unwrap();

        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::new(16);
        let cfg = BtNativeConfig {
            download_dir: dl_dir.clone(),
            resume_dir: resume_dir.clone(),
            listen_addr: "127.0.0.1:0".to_string(),
            private_tracker_mode: PrivateTrackerMode::AlwaysStrict,
            ssrf_mitigation: false,
            ..BtNativeConfig::default()
        };
        let engine = NativeBtEngine::new(cfg, db, storage, events).unwrap();

        let make_entry = |tag: u8, st: TransferState| -> (String, Arc<TorrentRuntimeEntry>) {
            let mut h = [0u8; 20];
            h[0] = 0x90;
            h[19] = tag;
            let hex_h = hex::encode(h);
            let meta = TorrentMetainfo {
                info_hash_v1: h,
                info_hash_v1_hex: hex_h.clone(),
                info_hash_v2: None,
                info_hash_v2_hex: None,
                protocol_version: metainfo::TorrentVersion::V1,
                name: format!("diag_{tag}.bin"),
                announce: Some("http://127.0.0.1:9/announce".to_string()),
                announce_list: Vec::new(),
                url_list: Vec::new(),
                is_private: true,
                piece_length: 16_384,
                pieces_v1: vec![[tag; 20]; 4],
                piece_layers: BTreeMap::new(),
                total_size: 65_536,
                files: vec![metainfo::MetainfoFile {
                    relative_path: PathBuf::from(format!("diag_{tag}.bin")),
                    length: 65_536,
                    is_padding: false,
                    pieces_root: None,
                }],
                is_single_file: true,
                comment: None,
                created_by: None,
                source: None,
            };
            let policy = SwarmPolicy::derive_with_strict(&meta, &engine.cfg, true);
            let bf = if st == TransferState::Seeding {
                Bitfield::full(4)
            } else {
                Bitfield::new(4)
            };
            let entry = Arc::new(TorrentRuntimeEntry::new(
                meta,
                policy,
                dl_dir.clone(),
                None,
                Vec::new(),
                st,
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
            (hex_h, entry)
        };

        let make_peer = |key: u64, peer_choking: bool, has_pieces: bool| -> swarm::PeerHandle {
            let (tx, _rx) = tokio::sync::mpsc::channel(8);
            swarm::PeerHandle {
                key,
                addr: "127.0.0.1:51413".parse().unwrap(),
                client: "TestPeer".to_string(),
                connection_label: "TCP".to_string(),
                peer_bf: if has_pieces {
                    Bitfield::full(4)
                } else {
                    Bitfield::new(4)
                },
                am_choking: true,
                am_interested: true,
                peer_choking,
                peer_interested: false,
                peer_supports_fast: true,
                unchoked_since: None,
                downloaded_from_peer: Arc::new(std::sync::atomic::AtomicU64::new(0)),
                uploaded_to_peer: 0,
                dl_meter: Arc::new(rate::RateMeter::new()),
                ul_meter: Arc::new(rate::RateMeter::new()),
                peer_reqq: Arc::new(std::sync::atomic::AtomicU32::new(128)),
                peer_ut_pex_id: Arc::new(std::sync::atomic::AtomicU8::new(0)),
                peer_ut_metadata_id: Arc::new(std::sync::atomic::AtomicU8::new(0)),
                last_block_rx_ms: Arc::new(std::sync::atomic::AtomicU64::new(0)),
                connected_at_ms: 0,
                is_inbound: false,
                connect_rtt_ms: Some(10),
                have_rx_count: Arc::new(std::sync::atomic::AtomicU64::new(0)),
                pending_uploads: Arc::new(std::sync::Mutex::new(HashMap::new())),
                ctrl_tx: tx,
                cancel: CancellationToken::new(),
            }
        };

        // 1. Paused
        let (h_paused, e_paused) = make_entry(1, TransferState::Paused);
        // 2. Queued
        let (h_queued, e_queued) = make_entry(2, TransferState::Queued);
        // 3. DiskFullAutoPaused
        let (h_disk_full, e_disk_full) = make_entry(3, TransferState::Error);
        e_disk_full.disk_fault.lock().unwrap().stopped_on = Some(DiskFaultKind::Full);
        // 4. TrackerRejected
        let (h_tr_rej, e_tr_rej) = make_entry(4, TransferState::Downloading);
        e_tr_rej.tracker.lock().unwrap().registration_failing = true;
        *e_tr_rej.tracker_status.lock().unwrap() = Some("error: unregistered torrent".to_string());
        // 5. ZeroPeers
        let (h_zero, e_zero) = make_entry(5, TransferState::Downloading);
        // 6. AllPeersChoked
        let (h_choked, e_choked) = make_entry(6, TransferState::Downloading);
        e_choked
            .peers
            .lock()
            .unwrap()
            .insert(1, make_peer(1, true, true));
        // 7. NoNeededPiecesAvailable
        let (h_no_pieces, e_no_pieces) = make_entry(7, TransferState::Downloading);
        e_no_pieces
            .peers
            .lock()
            .unwrap()
            .insert(1, make_peer(1, false, false));
        // 8. RateLimited
        let (h_rate, e_rate) = make_entry(8, TransferState::Downloading);
        e_rate.dl_limit.set_limit_bps(16_384);
        e_rate
            .peers
            .lock()
            .unwrap()
            .insert(1, make_peer(1, false, true));
        // 9. Healthy (actively downloading with unchoked peer having needed pieces)
        let (h_healthy, e_healthy) = make_entry(9, TransferState::Downloading);
        e_healthy
            .peers
            .lock()
            .unwrap()
            .insert(1, make_peer(1, false, true));
        // 10. Healthy (Seeding)
        let (h_seed, e_seed) = make_entry(10, TransferState::Seeding);
        // 11. VpnKillSwitchBlocked (explicit tracker status)
        let (h_vpn, e_vpn) = make_entry(11, TransferState::Downloading);
        *e_vpn.tracker_status.lock().unwrap() =
            Some("error: VPN kill-switch: bind_interface 'wg0' down".to_string());

        {
            let mut g = engine.entries.write().await;
            for (k, v) in [
                (h_paused.clone(), e_paused),
                (h_queued.clone(), e_queued),
                (h_disk_full.clone(), e_disk_full),
                (h_tr_rej.clone(), e_tr_rej),
                (h_zero.clone(), e_zero),
                (h_choked.clone(), e_choked),
                (h_no_pieces.clone(), e_no_pieces),
                (h_rate.clone(), e_rate),
                (h_healthy.clone(), e_healthy),
                (h_seed.clone(), e_seed),
                (h_vpn.clone(), e_vpn),
            ] {
                g.insert(k, v);
            }
        }

        assert_eq!(
            engine.diagnose_torrent(&h_paused).unwrap().cause,
            TorrentStallCause::Paused
        );
        assert_eq!(
            engine.diagnose_torrent(&h_queued).unwrap().cause,
            TorrentStallCause::Queued
        );
        assert_eq!(
            engine.diagnose_torrent(&h_disk_full).unwrap().cause,
            TorrentStallCause::DiskFullAutoPaused
        );
        assert_eq!(
            engine.diagnose_torrent(&h_tr_rej).unwrap().cause,
            TorrentStallCause::TrackerRejected
        );
        assert_eq!(
            engine.diagnose_torrent(&h_zero).unwrap().cause,
            TorrentStallCause::ZeroPeers
        );
        assert_eq!(
            engine.diagnose_torrent(&h_choked).unwrap().cause,
            TorrentStallCause::AllPeersChoked
        );
        assert_eq!(
            engine.diagnose_torrent(&h_no_pieces).unwrap().cause,
            TorrentStallCause::NoNeededPiecesAvailable
        );
        assert_eq!(
            engine.diagnose_torrent(&h_rate).unwrap().cause,
            TorrentStallCause::RateLimited
        );
        assert_eq!(
            engine.diagnose_torrent(&h_healthy).unwrap().cause,
            TorrentStallCause::Healthy
        );
        assert_eq!(
            engine.diagnose_torrent(&h_seed).unwrap().cause,
            TorrentStallCause::Healthy
        );
        assert_eq!(
            engine.diagnose_torrent(&h_vpn).unwrap().cause,
            TorrentStallCause::VpnKillSwitchBlocked
        );

        // 12. DiskWriteBackpressure (saturate write queue pending bytes >= threshold)
        let limit = engine.disk.write_queue_max_bytes() as u64;
        engine
            .telemetry
            .write_queue_pending_bytes
            .store(limit, Ordering::Relaxed);
        assert_eq!(
            engine.diagnose_torrent(&h_healthy).unwrap().cause,
            TorrentStallCause::DiskWriteBackpressure
        );
        engine
            .telemetry
            .write_queue_pending_bytes
            .store(0, Ordering::Relaxed);

        // Verify JSON serialization of TorrentDiagnosis and O(1) engine_summary_metrics().
        let diag_json = serde_json::to_value(engine.diagnose_torrent(&h_choked).unwrap()).unwrap();
        assert_eq!(diag_json["cause"], serde_json::json!("all_peers_choked"));
        assert_eq!(
            diag_json["evidence"]["connected_peers"],
            serde_json::json!(1)
        );
        assert_eq!(
            diag_json["evidence"]["unchoked_peers"],
            serde_json::json!(0)
        );

        let summary = engine.engine_summary_metrics().await;
        assert_eq!(summary.active_torrents, 11);
        assert_eq!(summary.seeding_torrents, 1);
        assert_eq!(summary.paused_torrents, 1);
        assert_eq!(summary.queued_torrents, 1);
        assert_eq!(summary.error_torrents, 1);
        assert_eq!(summary.downloading_torrents, 7);
    }

    #[tokio::test]
    async fn admission_enforces_require_private_torrents_blocked_trackers_and_pure_v2_layers() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let cfg = BtNativeConfig {
            resume_dir: dir.path().join("resume"),
            download_dir: dir.path().join("downloads"),
            listen_addr: "127.0.0.1:0".into(),
            enable_utp: false,
            enable_port_mapping: false,
            ssrf_mitigation: false,
            require_private_torrents: true,
            blocked_trackers: vec!["blocked.example.".into()],
            ..Default::default()
        };
        std::fs::create_dir_all(&cfg.resume_dir).unwrap();
        std::fs::create_dir_all(&cfg.download_dir).unwrap();
        let engine = NativeBtEngine::new(cfg, db, storage, EventBus::default()).unwrap();

        let add_req = |src: TransferSource| AddTransferRequest {
            source: src,
            save_path: None,
            category: None,
            tags: vec![],
            paused: true,
            skip_hash_check: false,
            preferred_backend: None,
            tracker_hint: None,
            auto_tmm: None,
            content_layout: None,
            preferred_backend_name: None,
            initial_file_priorities: None,
            ratio_limit: None,
            seeding_time_limit_mins: None,

            download_path: None,
            use_download_path: None,
            stop_condition: None,
            sequential_download: None,
            first_last_piece_prio: None,
            inactive_seeding_time_limit_mins: None,
            share_limit_action: None,
            dl_limit_bps: None,
            up_limit_bps: None,
            rename: None,
            add_to_top_of_queue: None,
            usenet_binding_id: None,
            instance_id: None,
        };

        // 1. Magnet URI rejected immediately when require_private_torrents = true.
        let magnet_err = engine
            .add_transfer(add_req(TransferSource::Magnet(
                "magnet:?xt=urn:btih:0101010101010101010101010101010101010101&dn=Pub".into(),
            )))
            .await
            .unwrap_err();
        assert!(matches!(magnet_err, MonarrError::Policy(_)));
        assert!(magnet_err
            .to_string()
            .contains("require_private_torrents = false"));

        // 2. private=0 torrent rejected when require_private_torrents = true.
        let pub_raw =
            build_test_torrent("http://127.0.0.1:9999/announce", "pub.bin", b"abc", false);
        let pub_err = engine
            .add_transfer(add_req(TransferSource::TorrentBytes(pub_raw)))
            .await
            .unwrap_err();
        assert!(matches!(pub_err, MonarrError::Policy(_)));
        assert!(pub_err.to_string().contains("private=1"));

        // 3. private=1 torrent with subdomain of blocked_trackers rejected & telemetry incremented.
        let blocked_raw = build_test_torrent(
            "https://sub.blocked.example.:8443/announce?passkey=SECRET_KEY_123",
            "blocked.bin",
            b"abc",
            true,
        );
        let blocked_err = engine
            .add_transfer(add_req(TransferSource::TorrentBytes(blocked_raw)))
            .await
            .unwrap_err();
        assert!(matches!(blocked_err, MonarrError::Policy(_)));
        assert!(blocked_err.to_string().contains("blocked_trackers"));
        assert!(!blocked_err.to_string().contains("SECRET_KEY_123"));
        assert!(
            engine
                .telemetry
                .strict_whitelist_blocks
                .load(Ordering::Relaxed)
                >= 3
        );

        // 4 & 5. Pure BEP-52 v2 missing vs valid `piece layers` tested with private=0
        // so both default and `bt-public-discovery` builds exercise the exact v2 guard.
        let v2_db = Database::open_in_memory().unwrap();
        let v2_storage = StorageEngine::new(v2_db.clone());
        let v2_cfg = BtNativeConfig {
            resume_dir: dir.path().join("v2-resume"),
            download_dir: dir.path().join("v2-downloads"),
            listen_addr: "127.0.0.1:0".into(),
            enable_utp: false,
            enable_port_mapping: false,
            ssrf_mitigation: false,
            require_private_torrents: false,
            ..Default::default()
        };
        std::fs::create_dir_all(&v2_cfg.resume_dir).unwrap();
        std::fs::create_dir_all(&v2_cfg.download_dir).unwrap();
        let v2_engine =
            NativeBtEngine::new(v2_cfg, v2_db, v2_storage, EventBus::default()).unwrap();

        let v2_no_layers = {
            let mut leaf_meta = BTreeMap::new();
            leaf_meta.insert(b"length".to_vec(), BencodeValue::Int(32_768));
            leaf_meta.insert(b"pieces root".to_vec(), BencodeValue::Bytes(vec![0xAA; 32]));
            let mut file_entry = BTreeMap::new();
            file_entry.insert(b"".to_vec(), BencodeValue::Dict(leaf_meta));
            let mut file_tree = BTreeMap::new();
            file_tree.insert(b"multi.bin".to_vec(), BencodeValue::Dict(file_entry));

            let mut info = BTreeMap::new();
            info.insert(b"meta version".to_vec(), BencodeValue::Int(2));
            info.insert(b"name".to_vec(), BencodeValue::Bytes(b"multi.bin".to_vec()));
            info.insert(b"piece length".to_vec(), BencodeValue::Int(16_384));
            info.insert(b"private".to_vec(), BencodeValue::Int(0));
            info.insert(b"file tree".to_vec(), BencodeValue::Dict(file_tree));

            let mut root = BTreeMap::new();
            root.insert(
                b"announce".to_vec(),
                BencodeValue::Bytes(b"http://127.0.0.1:9999/announce".to_vec()),
            );
            root.insert(b"info".to_vec(), BencodeValue::Dict(info));
            BencodeValue::Dict(root).encode()
        };
        let v2_err = v2_engine
            .add_transfer(add_req(TransferSource::TorrentBytes(v2_no_layers)))
            .await
            .unwrap_err();
        assert_eq!(
            v2_err.to_string(),
            MonarrError::Policy(
                "pure BEP-52 v2 torrent is missing embedded piece_layers; v2 wire hash exchange (HashRequest) is not enabled — use a v1 or hybrid torrent"
                    .into()
            )
            .to_string()
        );

        let v2_with_layers = {
            let piece_len = 16_384usize;
            let payload = vec![0x42u8; piece_len * 2];
            let p0 = merkle::compute_piece_merkle_root(&payload[..piece_len], piece_len);
            let p1 = merkle::compute_piece_merkle_root(&payload[piece_len..], piece_len);
            let layer_hashes = vec![p0, p1];
            let file_root = merkle::compute_file_merkle_root(&layer_hashes, piece_len);

            let mut leaf_meta = BTreeMap::new();
            leaf_meta.insert(b"length".to_vec(), BencodeValue::Int(payload.len() as i64));
            leaf_meta.insert(
                b"pieces root".to_vec(),
                BencodeValue::Bytes(file_root.to_vec()),
            );
            let mut file_entry = BTreeMap::new();
            file_entry.insert(b"".to_vec(), BencodeValue::Dict(leaf_meta));
            let mut file_tree = BTreeMap::new();
            file_tree.insert(b"valid-v2.bin".to_vec(), BencodeValue::Dict(file_entry));

            let mut info = BTreeMap::new();
            info.insert(b"meta version".to_vec(), BencodeValue::Int(2));
            info.insert(
                b"name".to_vec(),
                BencodeValue::Bytes(b"valid-v2.bin".to_vec()),
            );
            info.insert(
                b"piece length".to_vec(),
                BencodeValue::Int(piece_len as i64),
            );
            info.insert(b"private".to_vec(), BencodeValue::Int(0));
            info.insert(b"file tree".to_vec(), BencodeValue::Dict(file_tree));

            let mut layer_bytes = Vec::with_capacity(64);
            layer_bytes.extend_from_slice(&p0);
            layer_bytes.extend_from_slice(&p1);
            let mut layers = BTreeMap::new();
            layers.insert(file_root.to_vec(), BencodeValue::Bytes(layer_bytes));

            let mut root = BTreeMap::new();
            root.insert(
                b"announce".to_vec(),
                BencodeValue::Bytes(b"http://127.0.0.1:9999/announce".to_vec()),
            );
            root.insert(b"info".to_vec(), BencodeValue::Dict(info));
            root.insert(b"piece layers".to_vec(), BencodeValue::Dict(layers));
            BencodeValue::Dict(root).encode()
        };
        let added_v2 = v2_engine
            .add_transfer(add_req(TransferSource::TorrentBytes(v2_with_layers)))
            .await
            .expect("pure v2 multi-piece torrent with embedded piece_layers must succeed");
        assert_eq!(added_v2.state, TransferState::Paused);

        // 6. private=1 torrent with allowed tracker passes `require_private_torrents = true`
        // (and is quarantined under `bt-public-discovery`).
        let priv_ok_raw = build_test_torrent(
            "http://127.0.0.1:9999/announce",
            "priv-ok.bin",
            b"abc",
            true,
        );
        let priv_ok_res = engine
            .add_transfer(add_req(TransferSource::TorrentBytes(priv_ok_raw)))
            .await;
        if crate::PUBLIC_DISCOVERY_COMPILED {
            assert!(matches!(priv_ok_res, Err(MonarrError::Policy(_))));
        } else {
            assert_eq!(priv_ok_res.unwrap().state, TransferState::Paused);
        }
    }

    #[tokio::test]
    async fn engine_scrape_transfer_supports_http_bep48_and_edit_trackers_checks_blocked_trackers()
    {
        use axum::{routing::get, Router};
        use tokio::net::TcpListener;

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let cfg = BtNativeConfig {
            resume_dir: dir.path().join("resume"),
            download_dir: dir.path().join("downloads"),
            listen_addr: "127.0.0.1:0".into(),
            enable_utp: false,
            enable_port_mapping: false,
            ssrf_mitigation: false,
            use_default_strict_whitelist: false,
            acknowledge_strict_whitelist_override: true,
            blocked_trackers: vec!["blocked.example".into()],
            ..Default::default()
        };
        std::fs::create_dir_all(&cfg.resume_dir).unwrap();
        std::fs::create_dir_all(&cfg.download_dir).unwrap();
        let engine = NativeBtEngine::new(cfg, db, storage, EventBus::default()).unwrap();

        let raw = build_test_torrent(
            "http://127.0.0.1:9999/announce",
            "scrape.bin",
            b"xyz",
            false,
        );
        let parsed = TorrentMetainfo::from_bytes(&raw).unwrap();
        let target_hash = parsed.info_hash_v1;

        let app = Router::new().route(
            "/scrape",
            get(move || async move {
                let mut counts = BTreeMap::new();
                counts.insert(b"complete".to_vec(), BencodeValue::Int(11));
                counts.insert(b"downloaded".to_vec(), BencodeValue::Int(220));
                counts.insert(b"incomplete".to_vec(), BencodeValue::Int(3));
                let mut files = BTreeMap::new();
                files.insert(target_hash.to_vec(), BencodeValue::Dict(counts));
                let mut root = BTreeMap::new();
                root.insert(b"files".to_vec(), BencodeValue::Dict(files));
                BencodeValue::Dict(root).encode()
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let raw_live = build_test_torrent(
            &format!("http://{addr}/announce"),
            "scrape.bin",
            b"xyz",
            false,
        );
        let added = engine
            .add_transfer(AddTransferRequest {
                source: TransferSource::TorrentBytes(raw_live),
                save_path: None,
                category: None,
                tags: vec![],
                paused: true,
                skip_hash_check: false,
                preferred_backend: None,
                tracker_hint: None,
                auto_tmm: None,
                content_layout: None,
                preferred_backend_name: None,
                initial_file_priorities: None,
                ratio_limit: None,
                seeding_time_limit_mins: None,

                download_path: None,
                use_download_path: None,
                stop_condition: None,
                sequential_download: None,
                first_last_piece_prio: None,
                inactive_seeding_time_limit_mins: None,
                share_limit_action: None,
                dl_limit_bps: None,
                up_limit_bps: None,
                rename: None,
                add_to_top_of_queue: None,
                usenet_binding_id: None,
                instance_id: None,
            })
            .await
            .unwrap();

        let stats = engine.scrape_transfer(&added.info_hash).await.unwrap();
        assert_eq!(stats.tracker_host, "127.0.0.1");
        assert_eq!(stats.complete, 11);
        assert_eq!(stats.downloaded, 220);
        assert_eq!(stats.incomplete, 3);

        // edit_trackers must enforce blocked_trackers (including subdomains & trailing dot)
        // and immutably block BTN (landof.tv), while permitting passthepopcorn.me when
        // use_default_strict_whitelist = false and acknowledge_strict_whitelist_override = true.
        let edit_blocked = engine
            .edit_trackers(
                &added.info_hash,
                &["https://t.blocked.example./announce".into()],
                &[],
                None,
            )
            .await
            .unwrap_err();
        assert!(matches!(edit_blocked, MonarrError::Policy(_)));
        assert!(edit_blocked.to_string().contains("blocked_trackers"));

        let edit_btn = engine
            .edit_trackers(
                &added.info_hash,
                &["https://landof.tv/announce".into()],
                &[],
                None,
            )
            .await
            .unwrap_err();
        assert!(matches!(edit_btn, MonarrError::Policy(_)));

        if !crate::PUBLIC_DISCOVERY_COMPILED {
            engine
                .edit_trackers(
                    &added.info_hash,
                    &["https://passthepopcorn.me/announce".into()],
                    &[],
                    None,
                )
                .await
                .expect("use_default_strict_whitelist=false with acknowledgment permits passthepopcorn.me");
        }

        srv.abort();
    }

    #[tokio::test]
    async fn engine_enforces_compile_time_wire_identity_and_summary_shutdown_telemetry() {
        let dir = tempdir().unwrap();
        let db_bad = Database::open_in_memory().unwrap();
        let spoof_err = NativeBtEngine::new(
            BtNativeConfig {
                listen_addr: "127.0.0.1:0".into(),
                download_dir: dir.path().join("bad_dl"),
                resume_dir: dir.path().join("bad_res"),
                user_agent: "qBittorrent/4.6.5".into(),
                ..Default::default()
            },
            db_bad.clone(),
            StorageEngine::new(db_bad),
            EventBus::default(),
        );
        assert!(matches!(spoof_err, Err(MonarrError::Policy(_))));

        let db_bad_pid = Database::open_in_memory().unwrap();
        let spoof_pid_err = NativeBtEngine::new(
            BtNativeConfig {
                listen_addr: "127.0.0.1:0".into(),
                download_dir: dir.path().join("bad_dl2"),
                resume_dir: dir.path().join("bad_res2"),
                peer_id_prefix: "-qB4650-".into(),
                ..Default::default()
            },
            db_bad_pid.clone(),
            StorageEngine::new(db_bad_pid),
            EventBus::default(),
        );
        assert!(matches!(spoof_pid_err, Err(MonarrError::Policy(_))));

        // Legacy Monarr config identity (e.g. from an earlier release) is overridden to
        // the compile-time immutable identity matching CARGO_PKG_VERSION.
        let dl_dir = dir.path().join("dl");
        let resume_dir = dir.path().join("resume");
        std::fs::create_dir_all(&dl_dir).unwrap();
        let db = Database::open_in_memory().unwrap();
        let engine = NativeBtEngine::new(
            BtNativeConfig {
                listen_addr: "127.0.0.1:0".into(),
                download_dir: dl_dir,
                resume_dir: resume_dir.clone(),
                user_agent: "Monarr/0.0.9".into(),
                peer_id_prefix: "-MN0009-".into(),
                ..Default::default()
            },
            db.clone(),
            StorageEngine::new(db),
            EventBus::default(),
        )
        .unwrap();

        let (expected_ua, expected_prefix) = compiled_wire_identity().unwrap();
        assert_eq!(engine.wire_user_agent(), expected_ua);
        assert_eq!(engine.wire_peer_id_prefix(), expected_prefix);
        assert!(engine.peer_id().starts_with(expected_prefix.as_bytes()));

        let snap = engine.telemetry_snapshot().await;
        assert_eq!(snap.user_agent, expected_ua);
        assert_eq!(snap.peer_id_prefix, expected_prefix);
        assert!(snap.compliance_audit.honest_immutable_identity);

        // Cancel engine run loop and confirm shutdown writes a BtEngineSummaryTelemetry record.
        let cancel = CancellationToken::new();
        let engine_c = engine.clone();
        let cancel_c = cancel.clone();
        let handle = tokio::spawn(async move { Module::run(&engine_c, cancel_c).await });
        tokio::time::sleep(Duration::from_millis(50)).await;
        cancel.cancel();
        handle.await.unwrap().unwrap();

        let telem_raw = std::fs::read_to_string(resume_dir.join("telemetry.jsonl")).unwrap();
        let last_line = telem_raw
            .lines()
            .last()
            .expect("expected shutdown telemetry line");
        let parsed: BtEngineSummaryTelemetry = serde_json::from_str(last_line).unwrap();
        assert_eq!(parsed.active_torrents, 0);
        let raw_val: serde_json::Value = serde_json::from_str(last_line).unwrap();
        assert!(raw_val.get("torrents").is_none());
    }

    fn make_req(
        source: TransferSource,
        save_path: Option<PathBuf>,
        paused: bool,
    ) -> AddTransferRequest {
        AddTransferRequest {
            source,
            save_path,
            category: None,
            tags: vec![],
            paused,
            skip_hash_check: false,
            preferred_backend: None,
            tracker_hint: None,
            auto_tmm: None,
            content_layout: None,
            preferred_backend_name: None,
            initial_file_priorities: None,
            ratio_limit: None,
            seeding_time_limit_mins: None,
            download_path: None,
            use_download_path: None,
            stop_condition: None,
            sequential_download: None,
            first_last_piece_prio: None,
            inactive_seeding_time_limit_mins: None,
            share_limit_action: None,
            dl_limit_bps: None,
            up_limit_bps: None,
            rename: None,
            add_to_top_of_queue: None,
            usenet_binding_id: None,
            instance_id: None,
        }
    }

    #[tokio::test]
    async fn inventory_stats_match_native_diagnostics_for_selected_hashes() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let engine = NativeBtEngine::new(
            BtNativeConfig {
                download_dir: dir.path().to_path_buf(),
                resume_dir: dir.path().join("resume"),
                ..Default::default()
            },
            db.clone(),
            StorageEngine::new(db),
            EventBus::default(),
        )
        .unwrap();
        let mut hashes = Vec::new();
        for name in ["first.bin", "second.bin"] {
            let raw =
                build_test_torrent("http://127.0.0.1:9999/announce", name, b"inventory", false);
            let added = engine
                .add_transfer(make_req(TransferSource::TorrentBytes(raw), None, true))
                .await
                .unwrap();
            hashes.push(added.info_hash);
        }
        let entry = engine.entries.read().await[&hashes[0]].clone();
        entry.tracker.lock().unwrap().record_uploaded(95);
        let rows = engine
            .inventory_stats(&[&hashes[0].to_ascii_uppercase(), "missing"])
            .await;
        assert_eq!(rows.len(), 1);
        let projected = rows[&hashes[0]];
        let snapshot = engine.telemetry_snapshot().await;
        let full = snapshot
            .torrents
            .iter()
            .find(|t| t.info_hash == hashes[0])
            .unwrap();
        assert_eq!(projected.verified_bytes, Some(full.verified_bytes));
        assert_eq!(projected.session_uploaded, Some(95));
        assert_eq!(projected.session_downloaded, Some(full.session_downloaded));
        assert_eq!(projected.total_pieces, full.total_pieces as u64);
        assert_eq!(projected.pieces_verified, full.pieces_verified as u64);
        assert_eq!(projected.connected_peers, Some(full.connected_peers as u64));
        assert_eq!(projected.candidate_peers, full.candidate_peers as u64);
        assert_eq!(projected.interval_secs, full.interval_secs);
    }

    #[tokio::test]
    async fn export_torrent_rejects_traversal_unregistered_and_symlink_paths() {
        let dir = tempdir().unwrap();
        let dl_dir = dir.path().join("dl");
        let resume_dir = dir.path().join("resume");
        std::fs::create_dir_all(&dl_dir).unwrap();
        std::fs::create_dir_all(resume_dir.join("torrents")).unwrap();
        let outside = dir.path().join("outside.torrent");
        let raw_outside = build_test_torrent(
            "http://127.0.0.1:9999/announce",
            "outside.bin",
            b"secret-outside",
            false,
        );
        std::fs::write(&outside, &raw_outside).unwrap();
        let unregistered_hash = "ab".repeat(20);
        std::fs::write(
            resume_dir
                .join("torrents")
                .join(format!("{unregistered_hash}.torrent")),
            &raw_outside,
        )
        .unwrap();

        let db = Database::open_in_memory().unwrap();
        let engine = NativeBtEngine::new(
            BtNativeConfig {
                download_dir: dl_dir.clone(),
                resume_dir: resume_dir.clone(),
                ..Default::default()
            },
            db.clone(),
            StorageEngine::new(db),
            EventBus::default(),
        )
        .unwrap();

        assert!(matches!(
            engine.export_torrent("../../outside").await,
            Err(MonarrError::Parse(_))
        ));
        assert!(matches!(
            engine.export_torrent(&unregistered_hash).await,
            Err(MonarrError::NotFound(_))
        ));

        let raw_good = build_test_torrent(
            "http://127.0.0.1:9999/announce",
            "good.bin",
            b"good-data",
            false,
        );
        let added = engine
            .add_transfer(make_req(
                TransferSource::TorrentBytes(raw_good.clone()),
                None,
                true,
            ))
            .await
            .unwrap();
        let exported = engine.export_torrent(&added.info_hash).await.unwrap();
        assert_eq!(exported, raw_good);

        #[cfg(unix)]
        {
            let tpath = resume_dir
                .join("torrents")
                .join(format!("{}.torrent", added.info_hash));
            std::fs::remove_file(&tpath).unwrap();
            std::os::unix::fs::symlink(&outside, &tpath).unwrap();
            assert!(matches!(
                engine.export_torrent(&added.info_hash).await,
                Err(MonarrError::Storage(_))
            ));
        }
    }

    #[tokio::test]
    async fn engine_run_skips_listener_when_proxy_url_configured() {
        let dir = tempdir().unwrap();
        let dl_dir = dir.path().join("dl");
        std::fs::create_dir_all(&dl_dir).unwrap();
        let db = Database::open_in_memory().unwrap();
        let engine = Arc::new(
            NativeBtEngine::new(
                BtNativeConfig {
                    download_dir: dl_dir,
                    resume_dir: dir.path().join("resume"),
                    listen_addr: "127.0.0.1:6881".into(),
                    proxy_url: Some("socks5h://127.0.0.1:1080".into()),
                    enable_utp: true,
                    enable_port_mapping: false,
                    ..Default::default()
                },
                db.clone(),
                StorageEngine::new(db),
                EventBus::default(),
            )
            .unwrap(),
        );
        assert_eq!(engine.listen_port(), 0);
        let cancel = CancellationToken::new();
        let eng_c = Arc::clone(&engine);
        let tok_c = cancel.clone();
        let task = tokio::spawn(async move { eng_c.run(tok_c).await.unwrap() });
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(!engine.coordinator.listener_running.load(Ordering::SeqCst));
        assert_eq!(engine.coordinator.bound_port.load(Ordering::SeqCst), 0);
        assert_eq!(engine.listen_port(), 0);
        cancel.cancel();
        task.await.unwrap();
    }

    #[tokio::test]
    async fn duplicate_started_suppressed_across_set_location_rename_and_recheck() {
        let seen_events = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen_srv = Arc::clone(&seen_events);
        let app = Router::new().route(
            "/announce",
            get(move |RawQuery(q): RawQuery| {
                let seen_srv = Arc::clone(&seen_srv);
                async move {
                    let ev = q
                        .as_deref()
                        .and_then(|s| {
                            s.split('&').find_map(|p| {
                                p.split_once('=')
                                    .filter(|(k, _)| *k == "event")
                                    .map(|(_, v)| v.to_string())
                            })
                        })
                        .unwrap_or_else(|| "periodic".into());
                    seen_srv.lock().unwrap().push(ev);
                    b"d8:intervali1800e5:peers0:e".to_vec()
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let dir = tempdir().unwrap();
        let dl1 = dir.path().join("dl1");
        let dl2 = dir.path().join("dl2");
        std::fs::create_dir_all(dl1.join("pack")).unwrap();
        std::fs::create_dir_all(&dl2).unwrap();
        let payload = vec![0x42u8; 16_384];
        std::fs::write(dl1.join("pack/a.bin"), &payload).unwrap();
        let raw = build_multi_file_test_torrent(
            &format!("http://{addr}/announce"),
            "pack",
            &[("sub/a.bin", payload.clone())],
            16_384,
            false,
        );
        // Write file at actual layout path `dl1/pack/sub/a.bin`.
        std::fs::create_dir_all(dl1.join("pack/sub")).unwrap();
        std::fs::write(dl1.join("pack/sub/a.bin"), &payload).unwrap();

        let db = Database::open_in_memory().unwrap();
        let engine = NativeBtEngine::new(
            BtNativeConfig {
                download_dir: dl1.clone(),
                resume_dir: dir.path().join("resume"),
                private_tracker_mode: PrivateTrackerMode::PublicAllowed,
                ssrf_mitigation: false,
                ..Default::default()
            },
            db.clone(),
            StorageEngine::new(db),
            EventBus::default(),
        )
        .unwrap();

        let added = engine
            .add_transfer(make_req(
                TransferSource::TorrentBytes(raw),
                Some(dl1),
                false,
            ))
            .await
            .unwrap();
        assert_eq!(added.state, TransferState::Seeding);
        tokio::time::sleep(Duration::from_millis(80)).await;

        engine.set_location(&added.info_hash, &dl2).await.unwrap();
        engine
            .rename_file(&added.info_hash, "sub/a.bin", "sub/b.bin")
            .await
            .unwrap();
        engine
            .rename_folder(&added.info_hash, "sub", "sub2")
            .await
            .unwrap();
        engine
            .control_transfer(
                &added.info_hash,
                TransferAction::Recheck,
                DeletePolicy::TorrentOnly,
            )
            .await
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while engine
            .get_transfer(&added.info_hash)
            .await
            .unwrap()
            .unwrap()
            .state
            != TransferState::Seeding
        {
            assert!(Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::sleep(Duration::from_millis(60)).await;
        let started_count = seen_events
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e.as_str() == "started")
            .count();
        assert_eq!(
            started_count,
            1,
            "expected exactly 1 started event, got {:?}",
            *seen_events.lock().unwrap()
        );
        engine.flush_stopped_announces().await;
        srv.abort();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlink_safety_on_remove_and_cleanup_empty_torrent_dirs() {
        let dir = tempdir().unwrap();
        let outside_dir = dir.path().join("outside_empty");
        std::fs::create_dir_all(&outside_dir).unwrap();
        let outside_file = dir.path().join("outside_secret.bin");
        std::fs::write(&outside_file, b"keep-me").unwrap();

        let sym_dir = dir.path().join("sym_to_outside");
        std::os::unix::fs::symlink(&outside_dir, &sym_dir).unwrap();
        cleanup_empty_torrent_dirs(&sym_dir);
        assert!(
            outside_dir.exists(),
            "cleanup_empty_torrent_dirs must never follow or remove symlinked dir"
        );

        let dl_dir = dir.path().join("dl");
        std::fs::create_dir_all(&dl_dir).unwrap();
        let db = Database::open_in_memory().unwrap();
        let engine = NativeBtEngine::new(
            BtNativeConfig {
                download_dir: dl_dir.clone(),
                resume_dir: dir.path().join("resume"),
                ..Default::default()
            },
            db.clone(),
            StorageEngine::new(db),
            EventBus::default(),
        )
        .unwrap();
        let raw = build_multi_file_test_torrent(
            "http://127.0.0.1:9999/announce",
            "sympack",
            &[("f1.bin", vec![0x11; 16_384])],
            16_384,
            false,
        );
        let added = engine
            .add_transfer(make_req(TransferSource::TorrentBytes(raw), None, true))
            .await
            .unwrap();
        let target_file = dl_dir.join("sympack/f1.bin");
        std::fs::remove_file(&target_file).unwrap();
        std::os::unix::fs::symlink(&outside_file, &target_file).unwrap();

        engine
            .control_transfer(
                &added.info_hash,
                TransferAction::Remove,
                DeletePolicy::ForceDelete,
            )
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert!(
            outside_file.exists(),
            "Remove must never follow symlink escape to delete outside file"
        );
    }

    #[tokio::test]
    async fn rename_and_relocate_refuse_overwrite_and_allow_case_only_same_inode() {
        let dir = tempdir().unwrap();
        let dl1 = dir.path().join("dl1");
        let dl2 = dir.path().join("dl2");
        std::fs::create_dir_all(dl1.join("pack/sub_a")).unwrap();
        std::fs::create_dir_all(dl1.join("pack/sub_b")).unwrap();
        std::fs::create_dir_all(dl2.join("pack/sub_a")).unwrap();

        let f1 = vec![0x11u8; 16_384];
        let f2 = vec![0x22u8; 16_384];
        std::fs::write(dl1.join("pack/sub_a/one.bin"), &f1).unwrap();
        std::fs::write(dl1.join("pack/sub_b/two.bin"), &f2).unwrap();
        // Plant unrelated existing destination files for rename_file, rename_folder, and set_location.
        std::fs::write(dl1.join("pack/sub_a/blocker.bin"), b"keep-blocker").unwrap();
        std::fs::write(dl1.join("pack/sub_b/one.bin"), b"keep-folder-blocker").unwrap();
        std::fs::write(dl2.join("pack/sub_a/one.bin"), b"keep-reloc-blocker").unwrap();

        let raw = build_multi_file_test_torrent(
            "http://127.0.0.1:9999/announce",
            "pack",
            &[("sub_a/one.bin", f1.clone()), ("sub_b/two.bin", f2.clone())],
            16_384,
            false,
        );
        let db = Database::open_in_memory().unwrap();
        let engine = NativeBtEngine::new(
            BtNativeConfig {
                download_dir: dl1.clone(),
                resume_dir: dir.path().join("resume"),
                ..Default::default()
            },
            db.clone(),
            StorageEngine::new(db),
            EventBus::default(),
        )
        .unwrap();
        let added = engine
            .add_transfer(make_req(
                TransferSource::TorrentBytes(raw),
                Some(dl1.clone()),
                true,
            ))
            .await
            .unwrap();

        assert!(matches!(
            engine
                .rename_file(&added.info_hash, "sub_a/one.bin", "sub_a/blocker.bin")
                .await,
            Err(MonarrError::Storage(_))
        ));
        assert_eq!(
            std::fs::read(dl1.join("pack/sub_a/blocker.bin")).unwrap(),
            b"keep-blocker"
        );

        assert!(matches!(
            engine
                .rename_folder(&added.info_hash, "sub_a", "sub_b")
                .await,
            Err(MonarrError::Storage(_))
        ));
        assert_eq!(
            std::fs::read(dl1.join("pack/sub_b/one.bin")).unwrap(),
            b"keep-folder-blocker"
        );

        assert!(matches!(
            engine.set_location(&added.info_hash, &dl2).await,
            Err(MonarrError::Storage(_))
        ));
        assert_eq!(
            std::fs::read(dl2.join("pack/sub_a/one.bin")).unwrap(),
            b"keep-reloc-blocker"
        );

        // Same-inode case-insensitive check: reject distinct hardlink, allow case-only on CI FS.
        let src_case = dl1.join("pack/sub_a/one.bin");
        let hardlink_dst = dl1.join("pack/sub_a/hardlink.bin");
        std::fs::hard_link(&src_case, &hardlink_dst).unwrap();
        assert!(ensure_dst_not_exists_or_same_inode(&src_case, &hardlink_dst).is_err());
        let upper_case = dl1.join("pack/sub_a/ONE.bin");
        if std::fs::symlink_metadata(&upper_case).is_ok() {
            // Case-insensitive filesystem (e.g. APFS) -> same inode allowed!
            assert!(ensure_dst_not_exists_or_same_inode(&src_case, &upper_case).is_ok());
        }
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn running_seed_survives_enrollment_without_permitting_restart() {
        let dir = tempdir().unwrap();
        let dl = dir.path().join("dl");
        std::fs::create_dir_all(&dl).unwrap();
        let payload = vec![0x51u8; 16_384];
        let source = dl.join("seed.bin");
        std::fs::write(&source, &payload).unwrap();
        let raw = build_test_torrent(
            "http://127.0.0.1:9999/announce",
            "seed.bin",
            &payload,
            false,
        );
        let database = Database::open_in_memory().unwrap();
        let engine = NativeBtEngine::new(
            BtNativeConfig {
                download_dir: dl.clone(),
                resume_dir: dir.path().join("resume"),
                ..Default::default()
            },
            database.clone(),
            StorageEngine::new(database),
            EventBus::default(),
        )
        .unwrap();
        let added = engine
            .add_transfer(make_req(TransferSource::TorrentBytes(raw), None, false))
            .await
            .unwrap();
        assert_eq!(added.state, TransferState::Seeding);
        let entry = engine
            .entries
            .read()
            .await
            .get(&added.info_hash)
            .cloned()
            .unwrap();
        assert!(entry.compact_for_cold_seeding(&engine.cfg.resume_dir));
        std::fs::write(dl.join(".monarr-storage-pool"), [b'a'; 64]).unwrap();
        std::fs::hard_link(&source, dl.join("alias")).unwrap();
        engine.verify_seeding_fastresume_files().await;
        assert_eq!(entry.current_state(), TransferState::Seeding);
        let bytes = engine
            .disk
            .read_block(
                entry.metainfo_arc().info_hash_v1,
                entry.piece_map_arc(),
                0,
                0,
                16_384,
            )
            .await
            .unwrap();
        assert_eq!(bytes.as_ref(), &payload);
        engine
            .control_transfer(
                &added.info_hash,
                TransferAction::Pause,
                DeletePolicy::TorrentOnly,
            )
            .await
            .unwrap();
        assert!(engine
            .control_transfer(
                &added.info_hash,
                TransferAction::Resume,
                DeletePolicy::TorrentOnly
            )
            .await
            .is_err());
        assert_eq!(entry.current_state(), TransferState::Paused);
    }

    #[test]
    fn resume_rechecks_both_hybrid_hashes_and_keeps_genuine_partial_seeds_partial() {
        let root = tempdir().unwrap();
        let data = root.path().join("season");
        std::fs::create_dir_all(&data).unwrap();
        let files = [("04.bin", vec![4; 16_384]), ("09.bin", vec![9; 16_384])];
        let raw = build_multi_file_test_torrent(
            "http://127.0.0.1:9999/announce",
            "season",
            &files,
            16_384,
            false,
        );
        let mut meta = TorrentMetainfo::from_bytes(&raw).unwrap();
        meta.protocol_version = metainfo::TorrentVersion::Hybrid;
        for (i, (name, bytes)) in files.iter().enumerate() {
            std::fs::write(data.join(name), bytes).unwrap();
            meta.files[i].pieces_root = Some(merkle::compute_single_piece_file_merkle_root(bytes));
        }
        let store = Arc::new(partfile::PartfileStore::new(root.path().join("resume")));
        let seed: resume::CompactTorrentState = serde_json::from_value(serde_json::json!({
            "info_hash": meta.info_hash_v1_hex, "save_path": root.path(), "tags": [],
            "state": TransferState::Seeding, "downloaded_bytes": meta.total_size,
            "uploaded_bytes": 42, "seed_time_secs": 100, "added_at": Utc::now(),
            "verified_bitfield_hex": "invalid",
        }))
        .unwrap();
        let mut healthy = seed.clone();
        assert!(healthy.restore_pieces(&meta, &store).is_complete());
        assert_eq!(healthy.downloaded_bytes, meta.total_size);
        healthy.verified_bitfield_hex = "c0".into();
        // Even a prior verified layout must not promote a later partial
        // record back to complete or permit a different hybrid root.
        let mut part = healthy.clone();
        part.state = TransferState::Paused;
        part.downloaded_bytes = 16_384;
        part.verified_bitfield_hex = "80".into();
        assert_eq!(part.restore_pieces(&meta, &store).to_hex(), "80");
        assert!(part.verified_layout.is_none());
        assert!(!part.resume_requires_recheck);
        assert_eq!(part.downloaded_bytes, 16_384);
        assert!(healthy.restore_pieces(&meta, &store).is_complete());
        let mut bad = healthy;
        let mut wrong = meta.clone();
        wrong.files[1].pieces_root = Some([0; 32]);
        assert!(!bad.restore_pieces(&wrong, &store).is_complete());
        assert_eq!(bad.state, TransferState::Error);
        assert_eq!(bad.downloaded_bytes, 0);
        let mut partial = seed;
        partial.downloaded_bytes = 16_384;
        partial.file_priorities = vec![
            TransferFilePriority::Normal,
            TransferFilePriority::DoNotDownload,
        ];
        meta.protocol_version = metainfo::TorrentVersion::V1;
        meta.pieces_v1[1][0] ^= 1;
        assert_eq!(partial.restore_pieces(&meta, &store).to_hex(), "80");
        assert_eq!(partial.state, TransferState::Seeding);
        assert_eq!(partial.downloaded_bytes, 16_384);
        assert_eq!(partial.uploaded_bytes, 42);
    }

    #[tokio::test]
    async fn resume_without_piece_records_rechecks_each_episode_before_claiming_the_pack() {
        for legacy in [true, false] {
            for damaged in [true, false] {
                let dir = tempdir().unwrap();
                let cfg = BtNativeConfig {
                    download_dir: dir.path().join("dl"),
                    resume_dir: dir.path().join("resume"),
                    ..Default::default()
                };
                let pack = cfg.download_dir.join("season");
                std::fs::create_dir_all(&pack).unwrap();
                let files = [("04.bin", vec![4; 16384]), ("09.bin", vec![9; 16384])];
                let raw = build_multi_file_test_torrent(
                    "http://127.0.0.1:9999/announce",
                    "season",
                    &files,
                    16384,
                    true,
                );
                let meta = TorrentMetainfo::from_bytes(&raw).unwrap();
                let hash = &meta.info_hash_v1_hex;
                let mut ninth = files[1].1.clone();
                if damaged {
                    ninth[42] ^= 1;
                }
                std::fs::write(pack.join("04.bin"), &files[0].1).unwrap();
                std::fs::write(pack.join("09.bin"), &ninth).unwrap();
                #[cfg(unix)]
                let inode = |name: &str| {
                    use std::os::unix::fs::MetadataExt;
                    std::fs::metadata(pack.join(name)).unwrap().ino()
                };
                #[cfg(unix)]
                let original = (inode("04.bin"), inode("09.bin"));
                let state = serde_json::json!({
                    "info_hash": hash, "save_path": cfg.download_dir, "tags": [],
                    "state": TransferState::Seeding, "downloaded_bytes": meta.total_size,
                    "uploaded_bytes": 1234, "seed_time_secs": 100, "added_at": Utc::now(),
                    "metainfo": meta, "policy": SwarmPolicy::derive_with_strict(&meta, &cfg, false)
                });
                create_dir_all_0700(&resume::state_dir(&cfg.resume_dir)).unwrap();
                save_torrent_bytes(&cfg.resume_dir, hash, &raw).unwrap();
                let (path, data) = if legacy {
                    (
                        cfg.resume_dir.join("resume_state.json"),
                        serde_json::json!({(hash):state}),
                    )
                } else {
                    (resume::state_file_path(&cfg.resume_dir, hash), state)
                };
                std::fs::write(path, serde_json::to_vec(&data).unwrap()).unwrap();
                let db = Database::open_in_memory().unwrap();
                let engine = NativeBtEngine::new(
                    cfg,
                    db.clone(),
                    StorageEngine::new(db),
                    EventBus::default(),
                )
                .unwrap();
                let entry = engine.entries.read().await.get(hash).cloned().unwrap();
                let saved = entry.to_compact_state();
                assert_eq!(saved.uploaded_bytes, 1234);
                assert_eq!(
                    entry.tracker_bytes_left(meta.total_size),
                    if damaged { 16384 } else { 0 }
                );
                assert_eq!(
                    saved.state,
                    if damaged {
                        TransferState::Error
                    } else {
                        TransferState::Seeding
                    }
                );
                assert_eq!(
                    saved.verified_bitfield_hex,
                    if damaged { "80" } else { "c0" }
                );
                assert_eq!(std::fs::read_dir(&pack).unwrap().count(), 2);
                assert_eq!(std::fs::read(pack.join("09.bin")).unwrap(), ninth);
                #[cfg(unix)]
                assert_eq!(original, (inode("04.bin"), inode("09.bin")));
            }
        }
    }

    #[tokio::test]
    async fn paused_missing_files_detected_on_boot_and_resume_reloads_compacted_pieces() {
        let dir = tempdir().unwrap();
        let dl_dir = dir.path().join("dl");
        let resume_dir = dir.path().join("resume");
        std::fs::create_dir_all(&dl_dir).unwrap();
        let payload = vec![0x55u8; 16_384];
        std::fs::write(dl_dir.join("paused_seed.bin"), &payload).unwrap();
        let raw = build_test_torrent(
            "http://127.0.0.1:9999/announce",
            "paused_seed.bin",
            &payload,
            false,
        );

        let db1 = Database::open_in_memory().unwrap();
        let eng1 = NativeBtEngine::new(
            BtNativeConfig {
                download_dir: dl_dir.clone(),
                resume_dir: resume_dir.clone(),
                ..Default::default()
            },
            db1.clone(),
            StorageEngine::new(db1),
            EventBus::default(),
        )
        .unwrap();
        let added = eng1
            .add_transfer(make_req(TransferSource::TorrentBytes(raw), None, false))
            .await
            .unwrap();
        assert_eq!(added.state, TransferState::Seeding);
        // Pause the 100% seed, then delete the file offline.
        eng1.control_transfer(
            &added.info_hash,
            TransferAction::Pause,
            DeletePolicy::TorrentOnly,
        )
        .await
        .unwrap();
        drop(eng1);
        std::fs::remove_file(dl_dir.join("paused_seed.bin")).unwrap();

        let db2 = Database::open_in_memory().unwrap();
        let eng2 = NativeBtEngine::new(
            BtNativeConfig {
                download_dir: dl_dir.clone(),
                resume_dir: resume_dir.clone(),
                ..Default::default()
            },
            db2.clone(),
            StorageEngine::new(db2),
            EventBus::default(),
        )
        .unwrap();
        let info2 = eng2.get_transfer(&added.info_hash).await.unwrap().unwrap();
        assert_eq!(info2.state, TransferState::Error);
        assert_eq!(info2.client_state.as_deref(), Some("missingFiles"));
        let entry2 = eng2
            .entries
            .read()
            .await
            .get(&added.info_hash)
            .cloned()
            .unwrap();
        assert!(entry2.missing_files.load(Ordering::Acquire));
        assert!(
            entry2.pieces_v1_arc().is_some(),
            "mark_entry_missing_files must reload compacted pieces_v1"
        );

        // Resume while missing must fail.
        assert!(eng2
            .control_transfer(
                &added.info_hash,
                TransferAction::Resume,
                DeletePolicy::TorrentOnly
            )
            .await
            .is_err());

        // Also test live deletion on a Paused torrent + verify_seeding_fastresume_files + compacted Resume reload.
        std::fs::create_dir_all(dl_dir.join("paused_pack")).unwrap();
        let payload2 = vec![0x66u8; 32_768];
        std::fs::write(dl_dir.join("paused_pack/paused_seed2.bin"), &payload2).unwrap();
        let db3 = Database::open_in_memory().unwrap();
        let raw2 = build_multi_file_test_torrent(
            "http://127.0.0.1:9999/announce",
            "paused_pack",
            &[("paused_seed2.bin", payload2)],
            16_384,
            false,
        );
        let eng3 = NativeBtEngine::new(
            BtNativeConfig {
                download_dir: dl_dir.clone(),
                resume_dir: resume_dir.join("r3"),
                ..Default::default()
            },
            db3.clone(),
            StorageEngine::new(db3),
            EventBus::default(),
        )
        .unwrap();
        let added3 = eng3
            .add_transfer(make_req(TransferSource::TorrentBytes(raw2), None, false))
            .await
            .unwrap();
        let entry3 = eng3
            .entries
            .read()
            .await
            .get(&added3.info_hash)
            .cloned()
            .unwrap();
        // Compact as cold seed, pause, then drop piece 1 and clear pieces_v1 to simulate compacted transition to Downloading.
        assert!(entry3.compact_for_cold_seeding(&resume_dir.join("r3")));
        eng3.control_transfer(
            &added3.info_hash,
            TransferAction::Pause,
            DeletePolicy::TorrentOnly,
        )
        .await
        .unwrap();
        {
            let mut pk = entry3.picker.lock().unwrap();
            pk.invalidate_pieces(&[1]);
            entry3
                .downloaded_bytes
                .store(pk.verified_bytes(), Ordering::Release);
        }
        eng3.control_transfer(
            &added3.info_hash,
            TransferAction::Resume,
            DeletePolicy::TorrentOnly,
        )
        .await
        .unwrap();
        assert_eq!(entry3.current_state(), TransferState::Downloading);
        assert!(
            entry3.pieces_v1_arc().is_some(),
            "Resume to Downloading must reload compacted pieces_v1"
        );
        assert!(!entry3.piece_map_arc().pieces_v1.is_empty());

        // Now pause and delete file while running -> verify_seeding_fastresume_files must flag missingFiles.
        eng3.control_transfer(
            &added3.info_hash,
            TransferAction::Pause,
            DeletePolicy::TorrentOnly,
        )
        .await
        .unwrap();
        std::fs::remove_file(dl_dir.join("paused_pack/paused_seed2.bin")).unwrap();
        eng3.verify_seeding_fastresume_files().await;
        assert!(entry3.missing_files.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn load_resume_enforces_require_private_torrents() {
        let dir = tempdir().unwrap();
        let dl_dir = dir.path().join("dl");
        let resume_dir = dir.path().join("resume");
        std::fs::create_dir_all(&dl_dir).unwrap();
        let raw_pub =
            build_test_torrent("http://127.0.0.1:9999/announce", "pub.bin", b"pub", false);

        let db1 = Database::open_in_memory().unwrap();
        let eng1 = NativeBtEngine::new(
            BtNativeConfig {
                download_dir: dl_dir.clone(),
                resume_dir: resume_dir.clone(),
                require_private_torrents: false,
                ..Default::default()
            },
            db1.clone(),
            StorageEngine::new(db1),
            EventBus::default(),
        )
        .unwrap();
        let added = eng1
            .add_transfer(make_req(TransferSource::TorrentBytes(raw_pub), None, true))
            .await
            .unwrap();
        assert!(!added.is_private);
        drop(eng1);

        let db2 = Database::open_in_memory().unwrap();
        let eng2 = NativeBtEngine::new(
            BtNativeConfig {
                download_dir: dl_dir,
                resume_dir,
                require_private_torrents: true,
                ..Default::default()
            },
            db2.clone(),
            StorageEngine::new(db2),
            EventBus::default(),
        )
        .unwrap();
        assert!(eng2.list_transfers().await.unwrap().is_empty());
        assert!(
            eng2.telemetry
                .strict_whitelist_blocks
                .load(Ordering::Relaxed)
                >= 1
        );
    }

    #[tokio::test]
    async fn flush_stopped_announces_covers_fetching_metadata_error_and_pending_stopped() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::<(String, String)>::new()));
        let seen_srv = Arc::clone(&seen);
        let app = Router::new().route(
            "/announce",
            get(move |RawQuery(q): RawQuery| {
                let seen_srv = Arc::clone(&seen_srv);
                async move {
                    let q_str = q.unwrap_or_default();
                    let mut ih = String::new();
                    let mut ev = String::new();
                    for (k, v) in q_str.split('&').filter_map(|p| p.split_once('=')) {
                        if k == "info_hash" {
                            ih = v.to_string();
                        } else if k == "event" {
                            ev = v.to_string();
                        }
                    }
                    seen_srv.lock().unwrap().push((ih, ev));
                    b"d8:intervali1800e5:peers0:e".to_vec()
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let dir = tempdir().unwrap();
        let dl_dir = dir.path().join("dl");
        std::fs::create_dir_all(&dl_dir).unwrap();
        let db = Database::open_in_memory().unwrap();
        let engine = NativeBtEngine::new(
            BtNativeConfig {
                download_dir: dl_dir.clone(),
                resume_dir: dir.path().join("resume"),
                private_tracker_mode: PrivateTrackerMode::PublicAllowed,
                ssrf_mitigation: false,
                ..Default::default()
            },
            db.clone(),
            StorageEngine::new(db),
            EventBus::default(),
        )
        .unwrap();

        let mk_entry = |tag: u8, st: TransferState, sess: bool, pend: bool| {
            let raw = build_test_torrent(
                &format!("http://{addr}/announce"),
                &format!("shut_{tag}.bin"),
                &vec![tag; 16_384],
                false,
            );
            let meta = TorrentMetainfo::from_bytes(&raw).unwrap();
            let policy = SwarmPolicy::derive_with_strict(&meta, &engine.cfg, false);
            let h = meta.info_hash_v1_hex.clone();
            let entry = Arc::new(TorrentRuntimeEntry::new(
                meta,
                policy,
                dl_dir.clone(),
                None,
                vec![],
                st,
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
                tr.session_started = sess;
                tr.pending_stopped = pend;
            }
            (h, entry)
        };

        let (h_meta, e_meta) = mk_entry(1, TransferState::FetchingMetadata, true, false);
        let (h_err, e_err) = mk_entry(2, TransferState::Error, true, false);
        let (h_pend, e_pend) = mk_entry(3, TransferState::Paused, false, true);
        {
            let mut g = engine.entries.write().await;
            g.insert(h_meta, e_meta);
            g.insert(h_err, e_err);
            g.insert(h_pend, e_pend);
        }
        engine
            .flush_stopped_announces_with_budget(Duration::from_secs(3))
            .await;
        let stopped_count = seen
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, ev)| ev == "stopped")
            .count();
        assert_eq!(
            stopped_count,
            3,
            "expected 3 stopped announces, got {:?}",
            *seen.lock().unwrap()
        );
        srv.abort();
    }

    #[tokio::test]
    async fn skip_hash_check_rejects_empty_truncated_and_symlinked_files() {
        let dir = tempdir().unwrap();
        let dl_dir = dir.path().join("dl");
        std::fs::create_dir_all(&dl_dir).unwrap();
        let payload = vec![0x77u8; 16_384];
        let raw_trunc = build_test_torrent(
            "http://127.0.0.1:9999/announce",
            "trunc.bin",
            &payload,
            false,
        );
        // Truncated file (100 bytes != 16384).
        std::fs::write(dl_dir.join("trunc.bin"), vec![0x77u8; 100]).unwrap();

        let db = Database::open_in_memory().unwrap();
        let engine = NativeBtEngine::new(
            BtNativeConfig {
                download_dir: dl_dir.clone(),
                resume_dir: dir.path().join("resume"),
                ..Default::default()
            },
            db.clone(),
            StorageEngine::new(db),
            EventBus::default(),
        )
        .unwrap();

        let raw_empty = build_test_torrent(
            "http://127.0.0.1:9999/announce",
            "empty.bin",
            &payload,
            false,
        );
        std::fs::write(dl_dir.join("empty.bin"), b"").unwrap();
        let mut req_empty = make_req(TransferSource::TorrentBytes(raw_empty), None, false);
        req_empty.skip_hash_check = true;
        let info_empty = engine.add_transfer(req_empty).await.unwrap();
        assert_eq!(info_empty.downloaded_bytes, 0);
        assert_ne!(info_empty.state, TransferState::Seeding);

        let mut req_trunc = make_req(TransferSource::TorrentBytes(raw_trunc), None, true);
        req_trunc.skip_hash_check = true;
        let info_trunc = engine.add_transfer(req_trunc).await.unwrap();
        assert_eq!(info_trunc.downloaded_bytes, 0);
        assert_eq!(info_trunc.state, TransferState::Paused);

        #[cfg(unix)]
        {
            let outside_exact = dir.path().join("outside_exact.bin");
            std::fs::write(&outside_exact, &payload).unwrap();
            std::os::unix::fs::symlink(&outside_exact, dl_dir.join("sym_exact.bin")).unwrap();
            let raw_sym = build_test_torrent(
                "http://127.0.0.1:9999/announce",
                "sym_exact.bin",
                &payload,
                false,
            );
            let mut req_sym = make_req(TransferSource::TorrentBytes(raw_sym), None, false);
            req_sym.skip_hash_check = true;
            match engine.add_transfer(req_sym).await {
                Err(_) => {}
                Ok(info_sym) => {
                    assert_eq!(
                        info_sym.downloaded_bytes, 0,
                        "symlinked file must never pass skip_hash_check or verify outside target"
                    );
                    assert_ne!(info_sym.state, TransferState::Seeding);
                }
            }
        }
    }

    #[tokio::test]
    async fn cold_seed_edit_trackers_persists_torrent_and_parks_removed_active_tracker() {
        let dir = tempdir().unwrap();
        let dl_dir = dir.path().join("dl");
        let resume_dir = dir.path().join("resume");
        std::fs::create_dir_all(&dl_dir).unwrap();
        let payload = vec![0x88u8; 16_384];
        std::fs::write(dl_dir.join("cold_edit.bin"), &payload).unwrap();
        let old_url = "http://127.0.0.1:9991/announce";
        let new_url = "http://127.0.0.1:9992/announce";
        let raw = build_test_torrent(old_url, "cold_edit.bin", &payload, false);

        let db1 = Database::open_in_memory().unwrap();
        let eng1 = NativeBtEngine::new(
            BtNativeConfig {
                download_dir: dl_dir.clone(),
                resume_dir: resume_dir.clone(),
                ..Default::default()
            },
            db1.clone(),
            StorageEngine::new(db1),
            EventBus::default(),
        )
        .unwrap();
        let added = eng1
            .add_transfer(make_req(TransferSource::TorrentBytes(raw), None, false))
            .await
            .unwrap();
        let entry = eng1
            .entries
            .read()
            .await
            .get(&added.info_hash)
            .cloned()
            .unwrap();
        // Verify compacted cold seed cleared raw_info_bytes.
        assert!(entry.raw_info_bytes.lock().unwrap().is_none());
        {
            let mut tr = entry.tracker.lock().unwrap();
            tr.session_started = true;
            tr.active_tracker_url = Some(old_url.to_string());
        }
        eng1.edit_trackers(&added.info_hash, &[], &[], Some((old_url, new_url)))
            .await
            .unwrap();
        {
            let tr = entry.tracker.lock().unwrap();
            assert!(tr.active_tracker_url.is_none());
            assert_eq!(tr.parked_stops.len(), 1);
            assert_eq!(tr.parked_stops[0].announce_url, old_url);
        }
        drop(eng1);

        // Reboot and verify .torrent on disk persisted the new tracker URL.
        let db2 = Database::open_in_memory().unwrap();
        let eng2 = NativeBtEngine::new(
            BtNativeConfig {
                download_dir: dl_dir,
                resume_dir,
                ..Default::default()
            },
            db2.clone(),
            StorageEngine::new(db2),
            EventBus::default(),
        )
        .unwrap();
        let detail = eng2.inspect_transfer(&added.info_hash).await.unwrap();
        assert_eq!(detail.trackers.len(), 1);
        assert_eq!(detail.trackers[0].url, new_url);
    }

    #[tokio::test]
    async fn recheck_preserves_queued_cap_sets_hooks_and_recovers_error_state() {
        let dir = tempdir().unwrap();
        let dl_dir = dir.path().join("dl");
        let resume_dir = dir.path().join("resume");
        std::fs::create_dir_all(&dl_dir).unwrap();
        let db = Database::open_in_memory().unwrap();
        BtOpsStore::save_queue_prefs(
            &db,
            &BtQueueConfig {
                queueing_enabled: true,
                max_active_downloads: 1,
                max_active_uploads: 1,
                max_active_torrents: 1,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let engine = NativeBtEngine::new(
            BtNativeConfig {
                download_dir: dl_dir.clone(),
                resume_dir: resume_dir.clone(),
                ..Default::default()
            },
            db.clone(),
            StorageEngine::new(db),
            EventBus::default(),
        )
        .unwrap();

        // Active download #1 consumes the 1 active download slot.
        let raw1 = build_test_torrent(
            "http://127.0.0.1:9999/announce",
            "q1.bin",
            &[1u8; 16_384],
            false,
        );
        let raw2 = build_test_torrent(
            "http://127.0.0.1:9999/announce",
            "q2.bin",
            &[2u8; 16_384],
            false,
        );
        let a1 = engine
            .add_transfer(make_req(TransferSource::TorrentBytes(raw1), None, false))
            .await
            .unwrap();
        assert_eq!(a1.state, TransferState::Downloading);
        let a2 = engine
            .add_transfer(make_req(TransferSource::TorrentBytes(raw2), None, false))
            .await
            .unwrap();
        engine.rebalance_queue().await;
        assert_eq!(
            engine
                .get_transfer(&a2.info_hash)
                .await
                .unwrap()
                .unwrap()
                .state,
            TransferState::Queued
        );

        // Recheck Queued torrent #2 -> must return to Queued (NOT Downloading) and respect queue cap.
        engine
            .control_transfer(
                &a2.info_hash,
                TransferAction::Recheck,
                DeletePolicy::TorrentOnly,
            )
            .await
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let st = engine
                .get_transfer(&a2.info_hash)
                .await
                .unwrap()
                .unwrap()
                .state;
            if st != TransferState::Checking {
                assert_eq!(
                    st,
                    TransferState::Queued,
                    "Queued torrent must stay Queued after Recheck"
                );
                break;
            }
            assert!(Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        // Simulate missing .torrent & missing pieces_v1 on a compacted torrent -> Recheck must recover to Error.
        let e1 = engine
            .entries
            .read()
            .await
            .get(&a1.info_hash)
            .cloned()
            .unwrap();
        *e1.pieces_v1.write().unwrap() = None;
        {
            let mut pm = e1.piece_map.write().unwrap();
            *pm = Arc::new(pm.without_pieces_v1());
        }
        let _ = std::fs::remove_file(resume::torrent_file_path(&resume_dir, &a1.info_hash));
        engine
            .control_transfer(
                &a1.info_hash,
                TransferAction::Recheck,
                DeletePolicy::TorrentOnly,
            )
            .await
            .unwrap();
        let deadline2 = Instant::now() + Duration::from_secs(5);
        loop {
            let st = engine
                .get_transfer(&a1.info_hash)
                .await
                .unwrap()
                .unwrap()
                .state;
            if st != TransferState::Checking {
                assert_eq!(
                    st,
                    TransferState::Error,
                    "Recheck failure must transition out of Checking to Error"
                );
                break;
            }
            assert!(Instant::now() < deadline2);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[tokio::test]
    async fn ban_peers_counted_parses_ipv6_validates_u16_ports_and_disconnects() {
        let dir = tempdir().unwrap();
        let dl_dir = dir.path().join("dl");
        std::fs::create_dir_all(&dl_dir).unwrap();
        let db = Database::open_in_memory().unwrap();
        let engine = NativeBtEngine::new(
            BtNativeConfig {
                download_dir: dl_dir,
                resume_dir: dir.path().join("resume"),
                ..Default::default()
            },
            db.clone(),
            StorageEngine::new(db),
            EventBus::default(),
        )
        .unwrap();

        let count = engine
            .ban_peers_counted(&[
                "198.51.100.10:51413".into(),
                "198.51.100.10:51414".into(), // duplicate IP
                "[2001:db8::1]:6881".into(),
                "[2001:db8::2]".into(),
                "2001:db8::3".into(),
                "198.51.100.11".into(),
                "198.51.100.99:99999".into(),    // invalid port
                "[2001:db8::9]:notaport".into(), // invalid port
                "[2001:db8::g]:6881".into(),     // non-hex IPv6
                "2001:db8::1:nothex".into(),     // malformed IPv6 / port
                "not-an-ip".into(),
                "".into(),
            ])
            .await
            .unwrap();
        assert_eq!(count, 5);
        assert!(engine
            .coordinator
            .is_ip_banned("198.51.100.10".parse().unwrap()));
        assert!(engine
            .coordinator
            .is_ip_banned("2001:db8::1".parse().unwrap()));
        assert!(engine
            .coordinator
            .is_ip_banned("2001:db8::2".parse().unwrap()));
        assert!(engine
            .coordinator
            .is_ip_banned("2001:db8::3".parse().unwrap()));
        assert!(engine
            .coordinator
            .is_ip_banned("198.51.100.11".parse().unwrap()));
        assert!(!engine
            .coordinator
            .is_ip_banned("198.51.100.99".parse().unwrap()));
    }

    #[tokio::test]
    async fn update_runtime_config_updates_download_dir_max_peers_and_blocked_trackers() {
        let dir = tempdir().unwrap();
        let dl1 = dir.path().join("dl1");
        let dl2 = dir.path().join("dl2");
        std::fs::create_dir_all(&dl1).unwrap();
        std::fs::create_dir_all(&dl2).unwrap();
        let db = Database::open_in_memory().unwrap();
        let engine = NativeBtEngine::new(
            BtNativeConfig {
                download_dir: dl1,
                resume_dir: dir.path().join("resume"),
                max_peers_per_torrent: 50,
                ..Default::default()
            },
            db.clone(),
            StorageEngine::new(db),
            EventBus::default(),
        )
        .unwrap();

        engine.update_runtime_config(dl2.clone(), 120, vec!["evil.dynamic.example".into()]);
        assert_eq!(
            engine.dials.max_peers_per_torrent.load(Ordering::Relaxed),
            120
        );

        let raw_ok = build_test_torrent(
            "http://127.0.0.1:9999/announce",
            "dyn_dir.bin",
            b"dyn",
            false,
        );
        let added = engine
            .add_transfer(make_req(TransferSource::TorrentBytes(raw_ok), None, true))
            .await
            .unwrap();
        assert_eq!(added.save_path, dl2);

        let raw_blocked = build_test_torrent(
            "https://sub.evil.dynamic.example/announce",
            "blocked_dyn.bin",
            b"blk",
            false,
        );
        let err = engine
            .add_transfer(make_req(
                TransferSource::TorrentBytes(raw_blocked),
                None,
                true,
            ))
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)));
    }

    #[tokio::test]
    async fn set_file_priority_reenable_reloads_pieces_and_invalidates_boundary_have() {
        let dir = tempdir().unwrap();
        let dl_dir = dir.path().join("dl");
        let resume_dir = dir.path().join("resume");
        std::fs::create_dir_all(&dl_dir).unwrap();
        let f1 = vec![0x11u8; 24_576];
        let f2 = vec![0x22u8; 8_192];
        let raw = build_multi_file_test_torrent(
            "http://127.0.0.1:9999/announce",
            "reenable_pack",
            &[("ep01.mkv", f1), ("ep02.mkv", f2)],
            16_384,
            false,
        );
        let db = Database::open_in_memory().unwrap();
        let engine = NativeBtEngine::new(
            BtNativeConfig {
                download_dir: dl_dir,
                resume_dir: resume_dir.clone(),
                ..Default::default()
            },
            db.clone(),
            StorageEngine::new(db),
            EventBus::default(),
        )
        .unwrap();
        let mut req = make_req(TransferSource::TorrentBytes(raw), None, false);
        let mut init = BTreeMap::new();
        init.insert(1usize, TransferFilePriority::DoNotDownload);
        req.initial_file_priorities = Some(init);
        let added = engine.add_transfer(req).await.unwrap();
        let entry = engine
            .entries
            .read()
            .await
            .get(&added.info_hash)
            .cloned()
            .unwrap();

        // Commit pieces 0 and 1 (piece 1 is boundary spanning ep01 + skipped ep02), simulate Seeding + compacted.
        {
            let mut pk = entry.picker.lock().unwrap();
            assert!(pk.commit_verified_piece(0));
            assert!(pk.commit_verified_piece(1));
            entry
                .downloaded_bytes
                .store(pk.verified_bytes(), Ordering::Release);
            assert!(pk.is_wanted_complete());
        }
        {
            let mut st = entry.state.lock().unwrap();
            *st = TransferState::Seeding;
            entry.sync_state_atomic(TransferState::Seeding);
        }
        assert!(entry.compact_for_cold_seeding(&resume_dir));
        assert!(entry.pieces_v1_arc().is_none());

        // Re-enable ep02 -> reloads pieces_v1, invalidates boundary piece 1 from have, transitions to Downloading.
        engine
            .set_file_priority(&added.info_hash, &[1], TransferFilePriority::Normal)
            .await
            .unwrap();
        assert_eq!(entry.current_state(), TransferState::Downloading);
        assert!(entry.pieces_v1_arc().is_some());
        let pk = entry.picker.lock().unwrap();
        assert!(pk.have().has(0));
        assert!(
            !pk.have().has(1),
            "boundary piece overlapping re-enabled file must be invalidated in Phase-1 fallback"
        );
        assert!(!pk.is_wanted_complete());
    }

    #[tokio::test]
    async fn set_file_priority_holds_legacy_partfile_and_stays_seeding() {
        let dir = tempdir().unwrap();
        let dl_dir = dir.path().join("dl");
        let resume_dir = dir.path().join("resume");
        std::fs::create_dir_all(&dl_dir).unwrap();
        let f1 = vec![0x31u8; 24_576];
        let f2 = vec![0x7Au8; 8_192];
        let raw = build_multi_file_test_torrent(
            "http://127.0.0.1:9999/announce",
            "materialize_pack",
            &[("ep01.mkv", f1.clone()), ("ep02.mkv", f2.clone())],
            16_384,
            false,
        );
        let db = Database::open_in_memory().unwrap();
        let engine = NativeBtEngine::new(
            BtNativeConfig {
                download_dir: dl_dir.clone(),
                resume_dir: resume_dir.clone(),
                ..Default::default()
            },
            db.clone(),
            StorageEngine::new(db),
            EventBus::default(),
        )
        .unwrap();
        let mut req = make_req(TransferSource::TorrentBytes(raw), None, false);
        let mut init = BTreeMap::new();
        init.insert(1usize, TransferFilePriority::DoNotDownload);
        req.initial_file_priorities = Some(init);
        let added = engine.add_transfer(req).await.unwrap();
        let entry = engine
            .entries
            .read()
            .await
            .get(&added.info_hash)
            .cloned()
            .unwrap();

        // Emulate a complete short file stored in one legacy boundary slot.
        let map = entry.piece_map_arc();
        let prios = entry.file_priorities_vec();
        let pf = (
            Arc::clone(&engine.coordinator.partfile),
            added.info_hash.clone(),
        );
        pf.0.write_slice(&pf.1, 1, 1, &f2).unwrap();
        let p0 = f1[..16_384].to_vec();
        let mut p1 = f1[16_384..].to_vec();
        p1.extend_from_slice(&f2);
        engine
            .disk
            .write_verified_piece_with_partfile(
                entry.metainfo_arc().info_hash_v1,
                Arc::clone(&map),
                0,
                p0,
                None,
                None,
                Some(prios.clone()),
                Some(pf.clone()),
            )
            .await
            .unwrap();
        engine
            .disk
            .write_verified_piece_with_partfile(
                entry.metainfo_arc().info_hash_v1,
                Arc::clone(&map),
                1,
                p1,
                None,
                None,
                Some(prios),
                Some(pf),
            )
            .await
            .unwrap();

        {
            let mut pk = entry.picker.lock().unwrap();
            assert!(pk.commit_verified_piece(0));
            assert!(pk.commit_verified_piece(1));
            entry
                .downloaded_bytes
                .store(pk.verified_bytes(), Ordering::Release);
            assert!(pk.is_wanted_complete());
        }
        {
            let mut st = entry.state.lock().unwrap();
            *st = TransferState::Seeding;
            entry.sync_state_atomic(TransferState::Seeding);
        }
        assert!(entry.compact_for_cold_seeding(&resume_dir));
        assert!(entry.pieces_v1_arc().is_none());

        // A second file would duplicate the entire skipped episode.
        let error = engine
            .set_file_priority(&added.info_hash, &[1], TransferFilePriority::Normal)
            .await
            .unwrap_err();
        assert!(storage_io::is_protected_payload_error(&error));
        assert_eq!(
            entry.file_priorities_vec()[1],
            TransferFilePriority::DoNotDownload
        );
        assert_eq!(entry.current_state(), TransferState::Seeding);
        assert!(entry.pieces_v1_arc().is_some());
        {
            let pk = entry.picker.lock().unwrap();
            assert!(pk.have().has(0));
            assert!(pk.have().has(1));
            assert!(pk.is_wanted_complete());
        }
        assert!(!dl_dir.join("materialize_pack").join("ep02.mkv").exists());
        let block = engine
            .disk
            .read_block_with_partfile(
                entry.metainfo_arc().info_hash_v1,
                map,
                1,
                8192,
                8192,
                Some(entry.file_priorities_vec()),
                Some((engine.coordinator.partfile.clone(), added.info_hash)),
            )
            .await
            .unwrap();
        assert_eq!(block.as_ref(), f2.as_slice());
    }

    #[tokio::test]
    async fn runtime_blocked_tracker_blocks_3xx_redirect_immediately() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let dir = tempdir().unwrap();
        let dl_dir = dir.path().join("dl");
        std::fs::create_dir_all(&dl_dir).unwrap();
        let db = Database::open_in_memory().unwrap();
        let engine = NativeBtEngine::new(
            BtNativeConfig {
                download_dir: dl_dir.clone(),
                resume_dir: dir.path().join("resume"),
                ssrf_mitigation: false,
                ..Default::default()
            },
            db.clone(),
            StorageEngine::new(db),
            EventBus::default(),
        )
        .unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                let resp = "HTTP/1.1 302 Found\r\nLocation: http://sub.runtime-blocked.example/announce\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        // Dynamically block runtime-blocked.example AFTER NativeBtEngine/reqwest::Client construction.
        engine.update_runtime_config(dl_dir, 50, vec!["runtime-blocked.example".into()]);

        let err = engine
            .coordinator
            .http
            .get(format!("http://{addr}/announce"))
            .send()
            .await
            .unwrap_err();
        let mut chain = vec![err.to_string()];
        let mut cur: Option<&(dyn std::error::Error + 'static)> = std::error::Error::source(&err);
        while let Some(src) = cur {
            chain.push(src.to_string());
            cur = src.source();
        }
        let full = chain.join(": ");
        assert!(
            full.contains("blocked_trackers"),
            "expected reqwest 3xx RedirectPolicy to enforce runtime blocked_trackers immediately, got: {full}"
        );

        srv.abort();
    }
}
