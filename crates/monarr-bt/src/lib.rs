pub mod bandit;
pub mod bencode;
pub mod controller;
#[cfg(feature = "bt-public-discovery")]
pub mod dht;
pub mod dials;
pub mod lsd;
pub mod merkle;
pub mod metadata_exchange;
pub mod metainfo;
pub mod mse;
pub mod net_guard;
pub mod pex;
pub mod piece_picker;
pub mod policy;
pub mod portmap;
pub mod resume;
pub mod storage_io;
pub mod swarm;
pub mod telemetry;
pub mod tracker;
pub mod utp;
pub mod webseed;
pub mod wire;

use async_trait::async_trait;
use chrono::Utc;
use metainfo::TorrentMetainfo;
use monarr_core::config::{BtNativeConfig, PrivateTrackerMode};
use monarr_core::{
    AddTransferRequest, ClientVersionInfo, DeletePolicy, EventBus, GlobalSpeedLimits,
    MigratedSeedStats, Module, ModuleId, MonarrError, MonarrEvent, Result, TorrentPeerBatch,
    TransferAction, TransferBackend, TransferBackendKind, TransferDetailView, TransferFile,
    TransferFilePriority, TransferInfo, TransferSource, TransferState, TransferTrackerInfo,
    TransferTuningPatch,
};
use monarr_db::Database;
use monarr_storage::StorageEngine;
use policy::{
    check_strict_whitelist_interlock, generate_honest_peer_id, validate_honest_user_agent,
    SwarmPolicy,
};
use resume::{delete_compact_state, load_all_states, save_compact_state, save_torrent_bytes};
use std::collections::{BTreeMap, HashMap};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use storage_io::{Bitfield, DiskIoEngine, PieceMap};
use swarm::{BandwidthLimiter, SwarmCoordinator, TorrentRuntimeEntry};
use telemetry::{
    append_security_event_jsonl, append_telemetry_jsonl, read_host_memory_snapshot_async,
    BtComplianceAuditReport, BtEngineTelemetry, BtSecurityEvent, BtTelemetryCounters,
    BtTorrentTelemetry, MemoryPressureLevel, ResumePermissionsCache,
};
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use tracker::AnnounceEvent;

#[derive(Clone)]
pub struct NativeBtEngine {
    cfg: BtNativeConfig,
    peer_id: [u8; 20],
    started_at: Instant,
    db: Database,
    storage: StorageEngine,
    events: EventBus,
    disk: DiskIoEngine,
    entries: Arc<RwLock<HashMap<String, Arc<TorrentRuntimeEntry>>>>,
    telemetry: Arc<BtTelemetryCounters>,
    resume_perms_cache: ResumePermissionsCache,
    dials: Arc<dials::BtTuningDials>,
    controller: Arc<controller::BtTuningController>,
    coordinator: SwarmCoordinator,
    global_dl_limit: Arc<BandwidthLimiter>,
    global_ul_limit: Arc<BandwidthLimiter>,
    alt_speed_enabled: Arc<AtomicBool>,
}

impl NativeBtEngine {
    pub fn new(
        cfg: BtNativeConfig,
        db: Database,
        storage: StorageEngine,
        events: EventBus,
    ) -> Result<Self> {
        validate_honest_user_agent(&cfg.user_agent)?;
        let peer_id = generate_honest_peer_id(&cfg.peer_id_prefix)?;
        let http = net_guard::build_tracker_http_client(&cfg)?;

        let entries = Arc::new(RwLock::new(HashMap::new()));
        let telemetry = Arc::new(BtTelemetryCounters::default());
        let dials = Arc::new(dials::BtTuningDials::from_config(&cfg));
        let controller = Arc::new(controller::BtTuningController::new(Arc::clone(&dials)));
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
        let disk = DiskIoEngine::with_counters(16 * 1024 * 1024, Arc::clone(&telemetry));
        let global_dl_limit = Arc::new(BandwidthLimiter::new(0));
        let global_ul_limit = Arc::new(BandwidthLimiter::new(0));
        let alt_speed_enabled = Arc::new(AtomicBool::new(false));
        let coordinator = SwarmCoordinator::new(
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
        );

        let engine = Self {
            cfg,
            peer_id,
            started_at: Instant::now(),
            db,
            storage,
            events,
            disk,
            entries,
            telemetry,
            resume_perms_cache: ResumePermissionsCache::new(),
            dials,
            controller,
            coordinator,
            global_dl_limit,
            global_ul_limit,
            alt_speed_enabled,
        };
        engine.load_resume_state_sync()?;
        Ok(engine)
    }

    pub fn peer_id(&self) -> [u8; 20] {
        self.peer_id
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
        self.controller
            .start_canary_patch(patch, canary_ttl_secs, reason)
    }

    pub fn commit_dials_canary(&self) -> Result<serde_json::Value> {
        let res = self.controller.commit_canary()?;
        let _ = self.controller.save_persisted_state(&self.cfg.resume_dir);
        Ok(res)
    }

    pub fn rollback_dials_canary(&self) -> Result<serde_json::Value> {
        self.controller
            .rollback_canary("manual canary rollback requested")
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
            let _ = self.controller.save_persisted_state(&self.cfg.resume_dir);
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
            for (meta, st) in loaded {
                if let Err(e) =
                    check_strict_whitelist_interlock(&meta, &self.cfg.approved_private_trackers)
                {
                    self.telemetry
                        .strict_whitelist_blocks
                        .fetch_add(1, Ordering::Relaxed);
                    warn!(
                        info_hash = %meta.info_hash_v1_hex,
                        error = %e,
                        "skipping persisted torrent blocked by strict-whitelist interlock"
                    );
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
                let bf = if st.verified_bitfield_hex.is_empty() {
                    if st.state == TransferState::Seeding
                        || (meta.total_size > 0 && st.downloaded_bytes >= meta.total_size)
                    {
                        Bitfield::full(meta.piece_count())
                    } else {
                        Bitfield::new(meta.piece_count())
                    }
                } else {
                    Bitfield::from_hex(&st.verified_bitfield_hex, meta.piece_count())
                        .unwrap_or_else(|_| Bitfield::new(meta.piece_count()))
                };
                let hash = meta.info_hash_v1_hex.clone();
                let entry = Arc::new(TorrentRuntimeEntry::new(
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
                ));
                entry.restore_file_priorities_from_u8(&st.file_priorities);
                guard.insert(hash, entry);
            }
        }
        Ok(())
    }

    fn to_transfer_info(entry: &TorrentRuntimeEntry) -> TransferInfo {
        let total = entry.metainfo.total_size;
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
        let per_file_verified = entry
            .picker
            .lock()
            .map(|pk| entry.piece_map.file_verified_bytes(pk.have()))
            .unwrap_or_default();
        let file_prios = entry
            .file_priorities
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();
        let files = entry
            .metainfo
            .resolved_file_paths(&entry.save_path)
            .into_iter()
            .enumerate()
            .map(|(index, (path, size_bytes))| {
                let verified_bytes = per_file_verified
                    .get(index)
                    .copied()
                    .unwrap_or_else(|| {
                        if progress >= 1.0 {
                            size_bytes
                        } else {
                            ((size_bytes as f64) * progress).round() as u64
                        }
                    })
                    .min(size_bytes);
                let file_progress = if size_bytes == 0 {
                    1.0
                } else {
                    (verified_bytes as f64 / size_bytes as f64).clamp(0.0, 1.0)
                };
                let priority = file_prios
                    .get(index)
                    .copied()
                    .unwrap_or(TransferFilePriority::Normal);
                TransferFile {
                    index,
                    path,
                    size_bytes,
                    verified_bytes,
                    progress: file_progress,
                    priority,
                }
            })
            .collect();

        TransferInfo {
            id: entry.metainfo.info_hash_v1_hex.clone(),
            info_hash: entry.metainfo.info_hash_v1_hex.clone(),
            name: entry.metainfo.name.clone(),
            backend: TransferBackendKind::NativeBt,
            state: entry.current_state(),
            is_private: entry.metainfo.is_private,
            tracker_domain: entry.metainfo.tracker_domain(),
            tracker_status: entry.tracker_status.lock().ok().and_then(|g| g.clone()),
            category: entry.category.lock().ok().and_then(|g| g.clone()),
            tags: entry.tags.lock().map(|g| g.clone()).unwrap_or_default(),
            save_path: entry.save_path.clone(),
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
        }
    }

    pub async fn swarm_policy(&self, info_hash: &str) -> Option<SwarmPolicy> {
        self.entries
            .read()
            .await
            .get(&info_hash.to_ascii_lowercase())
            .map(|e| e.policy)
    }

    /// Capture a live telemetry snapshot and run runtime BTN/BEP-27 compliance checks.
    pub async fn telemetry_snapshot(&self) -> BtEngineTelemetry {
        let entries: Vec<Arc<TorrentRuntimeEntry>> =
            self.entries.read().await.values().cloned().collect();

        let honest_immutable_identity = validate_honest_user_agent(&self.cfg.user_agent).is_ok()
            && self.peer_id.len() == 20
            && self.peer_id.starts_with(b"-MN")
            && self.peer_id[3..7].iter().all(u8::is_ascii_digit)
            && self.peer_id[7] == b'-';

        let mut strict_whitelist_interlock_active = true;
        let strict_active = self.coordinator.is_strict_private_mode();
        let dht_running = self.coordinator.is_dht_running();
        let dht_socket_closed_when_strict = !strict_active || !dht_running;
        let mut zero_bep27_leaks = true;
        let mut zero_pex_or_dht_on_private = true;
        let mut downloaded_matches_verified_only = true;
        let mut completed_fired_at_most_once = true;
        let mut min_interval_respected = true;
        let mut persistent_session_key_verified = true;
        let file_permissions_0600 = self
            .resume_perms_cache
            .check(self.cfg.resume_dir.clone())
            .await;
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

        let mut connected_peers_total = 0usize;
        let mut downloading_torrents = 0usize;
        let mut seeding_torrents = 0usize;
        let mut torrents = Vec::with_capacity(entries.len());

        for entry in entries {
            let entry_state = entry.current_state();
            match entry_state {
                TransferState::Downloading => downloading_torrents += 1,
                TransferState::Seeding => seeding_torrents += 1,
                _ => {}
            }
            let total_bytes = entry.metainfo.total_size;
            let total_pieces = entry.metainfo.piece_count();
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

            if check_strict_whitelist_interlock(
                &entry.metainfo,
                &self.cfg.approved_private_trackers,
            )
            .is_err()
            {
                strict_whitelist_interlock_active = false;
                violations.push(format!(
                    "torrent {} violates strict-whitelist interlock",
                    entry.metainfo.info_hash_v1_hex
                ));
            }
            if (entry.metainfo.is_private || policy::has_strict_whitelist_domain(&entry.metainfo))
                && (!entry.policy.is_private
                    || entry.policy.dht_enabled
                    || entry.policy.pex_enabled
                    || entry.policy.lsd_enabled
                    || entry.policy.bep10_enabled
                    || entry.policy.webseed_enabled
                    || entry.policy.allow_fallback_trackers)
            {
                zero_bep27_leaks = false;
                zero_pex_or_dht_on_private = false;
                violations.push(format!(
                    "torrent {} leaked BEP-27 private/strict capability",
                    entry.metainfo.info_hash_v1_hex
                ));
            }
            if entry.policy.is_private && (entry.policy.dht_enabled || entry.policy.pex_enabled) {
                zero_pex_or_dht_on_private = false;
            }
            if (total_bytes > 0
                && verified_bytes < total_bytes
                && downloaded_bytes != verified_bytes)
                || session_downloaded > verified_bytes
            {
                downloaded_matches_verified_only = false;
                violations.push(format!(
                    "torrent {} downloaded mismatch: downloaded={} verified={} session_downloaded={}",
                    entry.metainfo.info_hash_v1_hex,
                    downloaded_bytes,
                    verified_bytes,
                    session_downloaded
                ));
            }
            if completed_fire_count > 1 {
                completed_fired_at_most_once = false;
                violations.push(format!(
                    "torrent {} fired completed {} times",
                    entry.metainfo.info_hash_v1_hex, completed_fire_count
                ));
            }
            if session_key.len() != 8 || recent_announces.iter().any(|a| a.key != session_key) {
                persistent_session_key_verified = false;
                violations.push(format!(
                    "torrent {} changed or missing persistent session key",
                    entry.metainfo.info_hash_v1_hex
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
                            entry.metainfo.info_hash_v1_hex, delta, min_iv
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
                info_hash: entry.metainfo.info_hash_v1_hex.clone(),
                name: entry.metainfo.name.clone(),
                state: entry_state,
                is_private: entry.metainfo.is_private,
                dht_enabled: entry.policy.dht_enabled,
                pex_enabled: entry.policy.pex_enabled,
                lsd_enabled: entry.policy.lsd_enabled,
                tracker_domain: entry.metainfo.tracker_domain(),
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

        BtEngineTelemetry {
            captured_at: Utc::now(),
            uptime_secs: self.started_at.elapsed().as_secs(),
            tuning_epoch: self.dials.epoch(),
            peer_id_prefix: String::from_utf8_lossy(&self.peer_id[..8]).into_owned(),
            user_agent: self.cfg.user_agent.clone(),
            listen_port: self.listen_port(),
            listener_running: self.coordinator.listener_running.load(Ordering::Relaxed),
            private_tracker_mode,
            strict_private_mode_active: strict_active,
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
            counters: self.telemetry.snapshot(),
            compliance_audit: BtComplianceAuditReport {
                honest_immutable_identity,
                strict_whitelist_interlock_active,
                zero_bep27_leaks,
                dht_socket_closed_when_strict,
                zero_pex_or_dht_on_private,
                downloaded_matches_verified_only,
                completed_fired_at_most_once,
                min_interval_respected,
                persistent_session_key_verified,
                file_permissions_0600,
                overall_compliant: violations.is_empty(),
                violations,
            },
            recent_security_events: self.telemetry.recent_security_events_snapshot(),
            torrents,
        }
    }

    pub async fn set_strict_private_mode(&self, enabled: bool) -> BtEngineTelemetry {
        let forced_strict = if !enabled {
            match self.cfg.private_tracker_mode {
                PrivateTrackerMode::AlwaysStrict => true,
                PrivateTrackerMode::Auto => self.entries.read().await.values().any(|e| {
                    e.metainfo.is_private || policy::has_strict_whitelist_domain(&e.metainfo)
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

    /// Gracefully flush `event=stopped` announces to trackers for all active torrents on shutdown.
    pub async fn flush_stopped_announces(&self) {
        let active: Vec<Arc<TorrentRuntimeEntry>> = {
            let guard = self.entries.read().await;
            guard
                .values()
                .filter(|e| {
                    matches!(
                        e.current_state(),
                        TransferState::Downloading | TransferState::Seeding | TransferState::Queued
                    )
                })
                .cloned()
                .collect()
        };
        for entry in active {
            self.coordinator.stop_swarm(&entry, true).await;
            let status = entry.tracker_status.lock().ok().and_then(|g| g.clone());
            info!(
                info_hash = %entry.metainfo.info_hash_v1_hex,
                status = ?status,
                "flushed shutdown stopped announce"
            );
            let resume_dir = self.cfg.resume_dir.clone();
            let snapshot = entry.to_compact_state();
            if let Err(e) =
                tokio::task::spawn_blocking(move || save_compact_state(&resume_dir, &snapshot))
                    .await
                    .unwrap_or_else(|e| Err(MonarrError::Internal(e.to_string())))
            {
                warn!(error = %e, "failed to save compact bt resume state on shutdown");
            }
        }
        self.coordinator
            .drain_detached_stops(Duration::from_secs(5))
            .await;
    }

    async fn add_transfer_inner(
        &self,
        req: AddTransferRequest,
        seed_stats: Option<MigratedSeedStats>,
    ) -> Result<TransferInfo> {
        let mut raw_torrent: Option<Vec<u8>> = None;
        let meta = match req.source {
            TransferSource::TorrentBytes(raw) => {
                let parsed = TorrentMetainfo::from_bytes(&raw)?;
                raw_torrent = Some(raw);
                parsed
            }
            TransferSource::Magnet(uri) => parse_magnet_stub(&uri)?,
            TransferSource::NzbBytes(_) => {
                return Err(MonarrError::Transfer {
                    backend: "native_bt".into(),
                    message: "NZB source cannot be added to native BitTorrent backend".into(),
                });
            }
        };

        if let Err(e) = check_strict_whitelist_interlock(&meta, &self.cfg.approved_private_trackers)
        {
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
            &self.cfg,
            self.coordinator.is_strict_private_mode(),
        );
        if policy.is_private {
            self.telemetry
                .bep27_private_guards_enforced
                .fetch_add(1, Ordering::Relaxed);
        }
        let save_path = req
            .save_path
            .unwrap_or_else(|| self.cfg.download_dir.clone());
        let save_path_for_dir = save_path.clone();
        tokio::task::spawn_blocking(move || std::fs::create_dir_all(&save_path_for_dir))
            .await
            .map_err(|e| MonarrError::Internal(e.to_string()))??;

        let file_paths_for_space = meta.resolved_file_paths(&save_path);
        let min_free_gib = self.cfg.min_free_disk_gib;
        if min_free_gib.is_finite()
            && min_free_gib > 0.0
            && seed_stats.is_none()
            && meta.total_size > 0
        {
            let reserve_bytes = (min_free_gib * 1024.0 * 1024.0 * 1024.0) as u64;
            let total_size = meta.total_size;
            let save_path_c = save_path.clone();
            let space_check = tokio::task::spawn_blocking(move || -> Result<()> {
                let existing_bytes: u64 = file_paths_for_space
                    .iter()
                    .filter_map(|(p, _)| std::fs::metadata(p).ok().map(|m| m.len()))
                    .sum();
                let remaining_needed = total_size.saturating_sub(existing_bytes);
                let required = remaining_needed.saturating_add(reserve_bytes);
                let avail = storage_io::available_disk_bytes(&save_path_c)?;
                if avail < required {
                    return Err(MonarrError::Storage(format!(
                        "insufficient free disk space on '{}': available {} MiB < required {} MiB (torrent remaining {} MiB + reserve {:.2} GiB)",
                        save_path_c.display(),
                        avail / (1024 * 1024),
                        required / (1024 * 1024),
                        remaining_needed / (1024 * 1024),
                        min_free_gib
                    )));
                }
                Ok(())
            })
            .await
            .map_err(|e| MonarrError::Internal(e.to_string()))?;
            space_check?;
        }

        let piece_map = Arc::new(PieceMap::from_metainfo(&meta, &save_path));
        let file_paths = meta.resolved_file_paths(&save_path);
        let paths_to_check: Vec<std::path::PathBuf> =
            file_paths.iter().map(|(p, _)| p.clone()).collect();
        let (any_file_exists, all_files_exist) = tokio::task::spawn_blocking(move || {
            let any = paths_to_check.iter().any(|p| p.exists());
            let all = paths_to_check.iter().all(|p| p.exists());
            (any, all)
        })
        .await
        .map_err(|e| MonarrError::Internal(e.to_string()))?;
        if !meta.files.is_empty() && !all_files_exist {
            if let Err(e) = self.disk.preallocate_files(Arc::clone(&piece_map)).await {
                warn!(error = %e, "file preallocation failed (continuing with sparse writes)");
            }
        }

        let bitfield = if !any_file_exists {
            Bitfield::new(meta.piece_count())
        } else if req.skip_hash_check && all_files_exist {
            Bitfield::full(meta.piece_count())
        } else if meta.piece_count() == 0 {
            Bitfield::new(0)
        } else {
            self.disk.verify_bitfield(Arc::clone(&piece_map)).await?
        };
        let pre_verified =
            meta.total_size > 0 && bitfield.is_complete() && meta.piece_count() > 0;
        let verified_bytes = piece_map.verified_bytes(&bitfield);

        let state = if req.paused {
            TransferState::Paused
        } else if pre_verified {
            TransferState::Seeding
        } else {
            TransferState::Downloading
        };

        let (downloaded_bytes, uploaded_bytes, seed_time_secs, added_at, completed_at) =
            if let Some(stats) = seed_stats.filter(|_| pre_verified || req.skip_hash_check) {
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
        if let Some(raw) = raw_torrent.as_ref() {
            let resume_dir = self.cfg.resume_dir.clone();
            let hash_c = hash.clone();
            let raw_c = raw.clone();
            tokio::task::spawn_blocking(move || save_torrent_bytes(&resume_dir, &hash_c, &raw_c))
                .await
                .map_err(|e| MonarrError::Internal(e.to_string()))??;
        }

        let entry = Arc::new(TorrentRuntimeEntry::new(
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
        ));
        if let Some(raw) = raw_torrent.as_deref() {
            entry.set_raw_info_from_torrent_bytes(raw);
        }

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
            guard.insert(hash.clone(), Arc::clone(&entry));
        }

        let resume_dir = self.cfg.resume_dir.clone();
        let snapshot = entry.to_compact_state();
        tokio::task::spawn_blocking(move || save_compact_state(&resume_dir, &snapshot))
            .await
            .map_err(|e| MonarrError::Internal(e.to_string()))??;
        if !req.paused {
            self.coordinator.start_swarm(Arc::clone(&entry)).await;
            let resume_dir = self.cfg.resume_dir.clone();
            let snapshot = entry.to_compact_state();
            let _ = tokio::task::spawn_blocking(move || save_compact_state(&resume_dir, &snapshot))
                .await;
        }
        let info = Self::to_transfer_info(&entry);
        let _ = self.db.upsert_transfer(&info).await;
        self.events.publish(MonarrEvent::TransferAdded {
            info_hash: hash,
            name: info.name.clone(),
            backend: TransferBackendKind::NativeBt,
            at: Utc::now(),
        });
        Ok(info)
    }
}

#[async_trait]
impl TransferBackend for NativeBtEngine {
    fn kind(&self) -> TransferBackendKind {
        TransferBackendKind::NativeBt
    }

    fn name(&self) -> &str {
        "native_bt"
    }

    async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
        let guard = self.entries.read().await;
        Ok(guard.values().map(|e| Self::to_transfer_info(e)).collect())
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
            out.push(TorrentPeerBatch {
                info_hash: entry.metainfo.info_hash_v1_hex.clone(),
                name: entry.metainfo.name.clone(),
                backend: TransferBackendKind::NativeBt,
                state,
                candidate_peers,
                peers,
            });
        }
        Ok(out)
    }

    async fn get_transfer(&self, info_hash: &str) -> Result<Option<TransferInfo>> {
        let guard = self.entries.read().await;
        Ok(guard
            .get(&info_hash.to_ascii_lowercase())
            .map(|e| Self::to_transfer_info(e)))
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
        let key = info_hash.to_ascii_lowercase();
        let path = resume::torrent_file_path(&self.cfg.resume_dir, &key);
        let info_hash_owned = info_hash.to_string();
        let raw = tokio::task::spawn_blocking(move || -> Result<Vec<u8>> {
            match std::fs::read(&path) {
                Ok(bytes) => Ok(bytes),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(MonarrError::NotFound(
                    format!("raw .torrent bytes not stored for native transfer '{info_hash_owned}'"),
                )),
                Err(e) => Err(e.into()),
            }
        })
        .await
        .map_err(|e| MonarrError::Internal(e.to_string()))??;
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
        let status_str = entry
            .tracker_status
            .lock()
            .ok()
            .and_then(|g| g.clone())
            .unwrap_or_else(|| "pending".to_string());
        let trackers = entry
            .metainfo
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
            })
            .collect();
        Ok(TransferDetailView {
            info,
            trackers,
            peers: entry.peer_infos(),
            download_limit_bps: entry.dl_limit.limit_bps() as i64,
            upload_limit_bps: entry.ul_limit.limit_bps() as i64,
            ratio_limit: None,
            seeding_time_limit_mins: None,
            force_start: false,
            sequential_download: false,
            first_last_piece_prio: false,
            super_seeding: false,
            auto_tmm: false,
        })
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
        let file_count = entry.metainfo.files.len().max(1);
        for &fid in file_ids {
            if fid >= file_count {
                return Err(MonarrError::Config(format!(
                    "file index {fid} out of range (torrent has {file_count} files)"
                )));
            }
        }
        let updated_prios = {
            let mut fp = entry
                .file_priorities
                .lock()
                .map_err(|_| MonarrError::Internal("file_priorities lock poisoned".into()))?;
            if fp.len() != file_count {
                fp.resize(file_count, TransferFilePriority::Normal);
            }
            for &fid in file_ids {
                fp[fid] = priority;
            }
            fp.clone()
        };
        let piece_prios = entry.piece_map.piece_priorities_from_files(&updated_prios);
        if let Ok(mut pk) = entry.picker.lock() {
            pk.set_piece_priorities(piece_prios);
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

    async fn ban_peers(&self, peers: &[String]) -> Result<()> {
        let mut parsed = Vec::new();
        for p in peers {
            let trimmed = p.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(sa) = trimmed.parse::<SocketAddr>() {
                parsed.push(sa.ip());
            } else if let Ok(ip) = trimmed.parse::<IpAddr>() {
                parsed.push(ip);
            } else if let Some((host, _)) = trimmed.rsplit_once(':') {
                if let Ok(ip) = host.trim_matches(&['[', ']'][..]).parse::<IpAddr>() {
                    parsed.push(ip);
                }
            }
        }
        for ip in &parsed {
            self.coordinator.ban_ip(*ip);
        }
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
        Ok(())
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
        let _ = self
            .coordinator
            .announce_event(&entry, AnnounceEvent::None, false)
            .await;
        let resume_dir = self.cfg.resume_dir.clone();
        let snapshot = entry.to_compact_state();
        tokio::task::spawn_blocking(move || save_compact_state(&resume_dir, &snapshot))
            .await
            .map_err(|e| MonarrError::Internal(e.to_string()))??;
        Ok(())
    }

    async fn client_version(&self) -> Option<ClientVersionInfo> {
        Some(ClientVersionInfo {
            backend: TransferBackendKind::NativeBt,
            client_name: "Monarr Native BT".to_string(),
            app_version: self.cfg.user_agent.clone(),
            api_version: None,
            engine_version: Some(format!("peer_id {}", self.cfg.peer_id_prefix)),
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
                }
                self.coordinator.stop_swarm_detached(&entry, true);
                let resume_dir = self.cfg.resume_dir.clone();
                let snapshot = entry.to_compact_state();
                let _ =
                    tokio::task::spawn_blocking(move || save_compact_state(&resume_dir, &snapshot))
                        .await
                        .unwrap_or_else(|e| Err(MonarrError::Internal(e.to_string())))?;
                let _ = self
                    .db
                    .upsert_transfer(&Self::to_transfer_info(&entry))
                    .await;
            }
            TransferAction::Resume => {
                let entry = {
                    let guard = self.entries.read().await;
                    guard.get(&key).cloned().ok_or_else(|| {
                        MonarrError::NotFound(format!("torrent '{info_hash}' not found"))
                    })?
                };
                entry.advance_lifecycle_epoch();
                entry.cancel_pending_stop();
                let is_complete = entry
                    .picker
                    .lock()
                    .map(|p| p.is_wanted_complete())
                    .unwrap_or(false)
                    || (entry.metainfo.total_size > 0
                        && entry.downloaded_bytes.load(Ordering::Relaxed)
                            >= entry.metainfo.total_size);
                if let Ok(mut st) = entry.state.lock() {
                    *st = if is_complete {
                        TransferState::Seeding
                    } else {
                        TransferState::Downloading
                    };
                }
                self.coordinator.start_swarm(Arc::clone(&entry)).await;
                let resume_dir = self.cfg.resume_dir.clone();
                let snapshot = entry.to_compact_state();
                let _ =
                    tokio::task::spawn_blocking(move || save_compact_state(&resume_dir, &snapshot))
                        .await
                        .unwrap_or_else(|e| Err(MonarrError::Internal(e.to_string())))?;
            }
            TransferAction::Recheck => {
                let entry = {
                    let guard = self.entries.read().await;
                    guard.get(&key).cloned().ok_or_else(|| {
                        MonarrError::NotFound(format!("torrent '{info_hash}' not found"))
                    })?
                };
                let recheck_epoch = entry.advance_lifecycle_epoch();
                let was_active = matches!(
                    entry.current_state(),
                    TransferState::Downloading | TransferState::Seeding | TransferState::Queued
                );
                if let Ok(mut st) = entry.state.lock() {
                    *st = TransferState::Checking;
                }
                if was_active {
                    self.coordinator.stop_swarm_detached(&entry, false);
                }
                let _ = self
                    .db
                    .upsert_transfer(&Self::to_transfer_info(&entry))
                    .await;
                let disk = self.disk.clone();
                let coordinator = self.coordinator.clone();
                let db = self.db.clone();
                let resume_dir = self.cfg.resume_dir.clone();
                tokio::spawn(async move {
                    let Ok(bf) = disk.verify_bitfield(Arc::clone(&entry.piece_map)).await else {
                        return;
                    };
                    if entry.lifecycle_epoch.load(Ordering::Acquire) != recheck_epoch {
                        return;
                    }
                    let verified_bytes = entry.piece_map.verified_bytes(&bf);
                    let cur_prios = entry
                        .file_priorities
                        .lock()
                        .map(|g| g.clone())
                        .unwrap_or_default();
                    let piece_prios = entry.piece_map.piece_priorities_from_files(&cur_prios);
                    let mut pk_new = piece_picker::PiecePicker::new(bf, &entry.piece_map);
                    pk_new.set_piece_priorities(piece_prios);
                    let complete = entry.metainfo.total_size > 0 && pk_new.is_wanted_complete();
                    if let Ok(mut pk) = entry.picker.lock() {
                        *pk = pk_new;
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
                    if let Ok(mut st) = entry.state.lock() {
                        *st = if !was_active {
                            TransferState::Paused
                        } else if complete {
                            TransferState::Seeding
                        } else {
                            TransferState::Downloading
                        };
                    }
                    if was_active {
                        coordinator.start_swarm(Arc::clone(&entry)).await;
                    }
                    let snapshot = entry.to_compact_state();
                    let _ = tokio::task::spawn_blocking(move || {
                        save_compact_state(&resume_dir, &snapshot)
                    })
                    .await;
                    let _ = db.upsert_transfer(&Self::to_transfer_info(&entry)).await;
                });
            }
            TransferAction::Remove => {
                let removed = {
                    let mut guard = self.entries.write().await;
                    guard.remove(&key)
                }
                .ok_or_else(|| MonarrError::NotFound(format!("torrent '{info_hash}' not found")))?;

                removed.advance_lifecycle_epoch();
                self.coordinator.stop_swarm_detached(&removed, true);

                let resolved_paths: Vec<std::path::PathBuf> = removed
                    .metainfo
                    .resolved_file_paths(&removed.save_path)
                    .into_iter()
                    .map(|(p, _)| p)
                    .collect();
                self.disk
                    .invalidate_torrent(&removed.metainfo.info_hash_v1, &resolved_paths);

                let disk = self.disk.clone();
                let storage = self.storage.clone();
                let resume_dir = self.cfg.resume_dir.clone();
                let files_deleted = Arc::clone(&removed.files_deleted);
                tokio::spawn(async move {
                    if delete_policy != DeletePolicy::TorrentOnly {
                        // Seal delete gate inside spawn_blocking so any active disk write for this
                        // torrent finishes first and queued/future writes skip file creation.
                        let gate_ref = Arc::clone(&files_deleted);
                        let _ = tokio::task::spawn_blocking(move || {
                            if let Ok(mut g) = gate_ref.write() {
                                *g = true;
                            }
                        })
                        .await;
                        disk.invalidate_torrent(&removed.metainfo.info_hash_v1, &resolved_paths);
                        for path in &resolved_paths {
                            let _ = storage.delete_with_policy(path, delete_policy, false).await;
                        }
                        if removed.metainfo.files.len() > 1 {
                            let root_dir = removed.save_path.join(&removed.metainfo.name);
                            let _ = tokio::task::spawn_blocking(move || {
                                cleanup_empty_torrent_dirs(&root_dir);
                            })
                            .await;
                        }
                        disk.invalidate_torrent(&removed.metainfo.info_hash_v1, &resolved_paths);
                    }
                    let _ = tokio::task::spawn_blocking(move || {
                        delete_compact_state(&resume_dir, &key)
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
        ModuleId::BtNative
    }

    fn display_name(&self) -> &'static str {
        "Native BitTorrent Engine"
    }

    fn description(&self) -> &'static str {
        "Pure-Rust BitTorrent engine with BEP-27 private-flag isolation, pipelined multi-file swarms, HTTP/UDP announces, and compact fastresume"
    }

    async fn run(&self, cancel: CancellationToken) -> Result<()> {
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
        let _ = &sec_writer_handle;

        if !self.coordinator.listener_running.load(Ordering::Relaxed) {
            if let Err(e) = self.coordinator.start_listener(cancel.clone()).await {
                warn!(addr = %self.cfg.listen_addr, error = %e, "native_bt TCP listener bind failed (continuing outbound-only)");
            }
        }
        if !self.coordinator.is_strict_private_mode() {
            let _ = self.coordinator.start_dht();
        }

        // Resume persisted active torrents cleanly.
        let to_resume: Vec<Arc<TorrentRuntimeEntry>> = {
            let guard = self.entries.read().await;
            guard
                .values()
                .filter(|e| {
                    let active = matches!(
                        e.current_state(),
                        TransferState::Downloading | TransferState::Seeding | TransferState::Queued
                    );
                    let not_started = e.swarm_cancel.lock().map(|g| g.is_none()).unwrap_or(false);
                    active && not_started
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
        let mut telemetry_ticker = tokio::time::interval(Duration::from_secs(
            self.cfg.telemetry_interval_secs.max(10),
        ));
        let mut controller_ticker = tokio::time::interval(Duration::from_secs(5));
        let mut save_tick: u64 = 0;
        loop {
            tokio::select! {
                _ = cancel.cancelled() => {
                    self.coordinator.stop_dht();
                    self.flush_stopped_announces().await;
                    let final_snap = self.telemetry_snapshot().await;
                    let resume_dir = self.cfg.resume_dir.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        append_telemetry_jsonl(&resume_dir, &final_snap)
                    })
                    .await;
                    break;
                }
                _ = ticker.tick() => {
                    save_tick = save_tick.wrapping_add(1);
                    let entries: Vec<Arc<TorrentRuntimeEntry>> = self.entries.read().await.values().cloned().collect();
                    let mut snapshots = Vec::new();
                    for entry in entries {
                        let st = entry.current_state();
                        if st == TransferState::Seeding {
                            entry.seed_time_secs.fetch_add(60, Ordering::Relaxed);
                        }
                        if st != TransferState::Seeding || save_tick % 5 == 0 {
                            snapshots.push(entry.to_compact_state());
                        }
                    }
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
                    let snap = self.telemetry_snapshot().await;
                    if let Some(decision) = self.controller.tick(&snap, Instant::now()) {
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
                    let pressure_level = self.controller.current_pressure_level();
                    let cache_limit = match pressure_level {
                        MemoryPressureLevel::Normal => 16 * 1024 * 1024,
                        MemoryPressureLevel::Elevated => 4 * 1024 * 1024,
                        MemoryPressureLevel::High => 2 * 1024 * 1024,
                        MemoryPressureLevel::Critical => 1024 * 1024,
                    };
                    self.disk.set_cache_limit_bytes(cache_limit);
                    let entries: Vec<Arc<TorrentRuntimeEntry>> =
                        self.entries.read().await.values().cloned().collect();
                    for entry in entries {
                        if pressure_level != MemoryPressureLevel::Normal
                            || entry.current_state() != TransferState::Downloading
                        {
                            entry.piece_buf_pool.clear();
                        }
                    }
                }
                _ = telemetry_ticker.tick() => {
                    let snap = self.telemetry_snapshot().await;
                    let resume_dir = self.cfg.resume_dir.clone();
                    match tokio::task::spawn_blocking(move || {
                        append_telemetry_jsonl(&resume_dir, &snap)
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
    if !dir.is_dir() {
        return;
    }
    if let Ok(rd) = std::fs::read_dir(dir) {
        for entry in rd.flatten() {
            let p = entry.path();
            if p.is_dir() {
                cleanup_empty_torrent_dirs(&p);
            }
        }
    }
    let _ = std::fs::remove_dir(dir);
}

fn parse_magnet_stub(uri: &str) -> Result<TorrentMetainfo> {
    let parsed =
        url::Url::parse(uri).map_err(|e| MonarrError::Parse(format!("invalid magnet URI: {e}")))?;
    if parsed.scheme() != "magnet" {
        return Err(MonarrError::Parse("URI is not a magnet link".into()));
    }
    let mut info_hash_hex = None;
    let mut name = None;
    let mut trackers = Vec::new();
    for (k, v) in parsed.query_pairs() {
        match k.as_ref() {
            "xt" => {
                if let Some(h) = v.strip_prefix("urn:btih:") {
                    info_hash_hex = Some(h.to_ascii_lowercase());
                }
            }
            "dn" => name = Some(v.into_owned()),
            "tr" => trackers.push(v.into_owned()),
            _ => {}
        }
    }
    let hex_hash = info_hash_hex
        .ok_or_else(|| MonarrError::Parse("magnet URI missing xt=urn:btih:...".into()))?;
    let bytes = hex::decode(&hex_hash)
        .map_err(|_| MonarrError::Parse("magnet btih must be 40-char hex".into()))?;
    if bytes.len() != 20 {
        return Err(MonarrError::Parse("magnet btih must be 20 bytes".into()));
    }
    let mut info_hash_v1 = [0u8; 20];
    info_hash_v1.copy_from_slice(&bytes);
    let safe_name = name
        .filter(|n| metainfo::validate_path_component(n, "magnet dn").is_ok())
        .unwrap_or_else(|| hex_hash.clone());
    Ok(TorrentMetainfo {
        info_hash_v1,
        info_hash_v1_hex: hex_hash,
        info_hash_v2_hex: None,
        name: safe_name,
        piece_length: 262_144,
        pieces_v1: Vec::new(),
        pieces_v2: Vec::new(),
        meta_version: 1,
        is_v2_only: false,
        piece_layers: BTreeMap::new(),
        url_list: Vec::new(),
        files: Vec::new(),
        total_size: 0,
        is_single_file: true,
        is_private: false,
        announce: trackers.first().cloned(),
        announce_list: if trackers.is_empty() {
            Vec::new()
        } else {
            vec![trackers]
        },
        source: None,
        comment: None,
        created_by: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bencode::BencodeValue;
    use crate::wire::{fetch_verified_piece, Handshake, PeerMessage};
    use axum::{extract::Query, routing::get, Router};
    use sha1::{Digest, Sha1};
    use std::collections::{BTreeMap, HashMap};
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

    #[tokio::test]
    async fn private_torrent_flushes_started_and_stopped_announces_on_shutdown() {
        let seen_events = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_clone = Arc::clone(&seen_events);

        let app = Router::new().route(
            "/announce",
            get(move |Query(q): Query<HashMap<String, String>>| {
                let seen = Arc::clone(&seen_clone);
                async move {
                    if let Some(ev) = q.get("event") {
                        seen.lock().unwrap().push(ev.clone());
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
            })
            .await
            .unwrap();

        assert!(added.is_private);
        assert_eq!(added.state, TransferState::Seeding);
        let policy = engine.swarm_policy(&added.info_hash).await.unwrap();
        assert!(!policy.dht_enabled && !policy.pex_enabled && !policy.lsd_enabled);

        engine.flush_stopped_announces().await;
        let events = seen_events.lock().unwrap().clone();
        assert!(events.contains(&"started".to_string()));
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

    #[tokio::test]
    async fn pause_and_recheck_control_return_under_latency_budget_and_cancel_stale_stopped() {
        let seen_events = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen_srv = Arc::clone(&seen_events);

        let app = axum::Router::new().route(
            "/announce",
            axum::routing::get(
                move |axum::extract::Query(q): axum::extract::Query<HashMap<String, String>>| {
                    let seen_srv = Arc::clone(&seen_srv);
                    async move {
                        let ev = q.get("event").cloned().unwrap_or_else(|| "periodic".into());
                        if ev == "stopped" {
                            // Simulate a sluggish 2.5s tracker response on stopped announce
                            tokio::time::sleep(Duration::from_millis(2500)).await;
                        }
                        seen_srv.lock().unwrap().push(ev);
                        b"d8:completei1e10:incompletei0e8:intervali1800e5:peers0:e".to_vec()
                    }
                },
            ),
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
        assert!(events.contains(&"started".to_string()));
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
        info.insert(b"piece length".to_vec(), BencodeValue::Int(piece_len as i64));
        info.insert(b"pieces".to_vec(), BencodeValue::Bytes(pieces_blob));
        let mut root = BTreeMap::new();
        root.insert(b"info".to_vec(), BencodeValue::Dict(info));
        let torrent_bytes = BencodeValue::Dict(root).encode();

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
                category: None,
                tags: vec![],
                paused: true,
                skip_hash_check: false,
                preferred_backend: None,
                tracker_hint: None,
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

    #[tokio::test]
    async fn native_bt_set_file_priority_updates_wanted_completion_and_file_metadata() {
        let dir = tempdir().unwrap();
        let dl_dir = dir.path().join("dl");
        std::fs::create_dir_all(&dl_dir).unwrap();

        let piece_len = 16_384usize;
        let pieces_blob = [
            Sha1::digest([1u8; 16_384]).to_vec(),
            Sha1::digest([2u8; 16_384]).to_vec(),
        ]
        .concat();

        let mut f0 = BTreeMap::new();
        f0.insert(b"length".to_vec(), BencodeValue::Int(piece_len as i64));
        f0.insert(
            b"path".to_vec(),
            BencodeValue::List(vec![BencodeValue::Bytes(b"ep01.mkv".to_vec())]),
        );
        let mut f1 = BTreeMap::new();
        f1.insert(b"length".to_vec(), BencodeValue::Int(piece_len as i64));
        f1.insert(
            b"path".to_vec(),
            BencodeValue::List(vec![BencodeValue::Bytes(b"ep02.mkv".to_vec())]),
        );

        let mut info = BTreeMap::new();
        info.insert(
            b"name".to_vec(),
            BencodeValue::Bytes(b"Show.S01.1080p".to_vec()),
        );
        info.insert(b"piece length".to_vec(), BencodeValue::Int(piece_len as i64));
        info.insert(b"pieces".to_vec(), BencodeValue::Bytes(pieces_blob));
        info.insert(
            b"files".to_vec(),
            BencodeValue::List(vec![BencodeValue::Dict(f0), BencodeValue::Dict(f1)]),
        );
        let mut root = BTreeMap::new();
        root.insert(b"info".to_vec(), BencodeValue::Dict(info));
        let torrent_bytes = BencodeValue::Dict(root).encode();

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
                category: None,
                tags: vec![],
                paused: true,
                skip_hash_check: false,
                preferred_backend: None,
                tracker_hint: None,
            })
            .await
            .unwrap();

        engine
            .set_file_priority(&added.info_hash, &[0], TransferFilePriority::High)
            .await
            .unwrap();
        engine
            .set_file_priority(&added.info_hash, &[1], TransferFilePriority::DoNotDownload)
            .await
            .unwrap();
        assert!(engine
            .set_file_priority(&added.info_hash, &[9], TransferFilePriority::Normal)
            .await
            .is_err());

        let entry = {
            let guard = engine.entries.read().await;
            Arc::clone(guard.get(&added.info_hash).unwrap())
        };
        {
            let mut pk = entry.picker.lock().unwrap();
            assert!(!pk.is_wanted_complete());
            pk.commit_verified_piece(0);
            assert!(pk.is_wanted_complete());
        }

        let info = engine
            .get_transfer(&added.info_hash)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(info.files.len(), 2);
        assert_eq!(info.files[0].index, 0);
        assert_eq!(info.files[0].priority, TransferFilePriority::High);
        assert_eq!(info.files[0].verified_bytes, piece_len as u64);
        assert_eq!(info.files[1].index, 1);
        assert_eq!(info.files[1].priority, TransferFilePriority::DoNotDownload);
        assert_eq!(info.files[1].verified_bytes, 0);
    }
}
