pub mod artwork;
pub mod auth;
pub mod client;
mod combined_history;
pub mod drift;
pub mod history;
pub mod reconcile;
pub mod scanner;
pub mod sessions;
mod settings;
#[cfg(test)]
#[path = "settings_tests.rs"]
mod settings_tests;
pub mod sync;

pub use artwork::{ArtworkCache, PlexArtworkExt};
pub use auth::{PlexAuthClient, PlexDiscoveredServer, PlexPin, PlexPinCheckResult};
pub use client::{
    PlexClient, PlexCollectionInfo, PlexIdentity, PlexMatchCandidate, PlexMetadataDetail,
    PlexMetadataUpdate, PlexPlaylistInfo, PlexPosterInfo, PlexSection, PlexSessionSummary,
};
pub use drift::{audit_drift, PlexDriftIgnoreEntry, PlexDriftReport, PlexManualLinkEntry};
pub use history::{sync_watch_history, PlexHistorySyncReport};
pub use scanner::{
    resolve_sections_for_import, PathMapper, PathMappingPreview, PlexScanLogEntry, ScanCoalescer,
};
pub use sessions::{PlexHealth, PlexLiveState};
pub use sync::{sync_library, sync_single_item, PlexSyncReport};

use async_trait::async_trait;
use chrono::Utc;
use monarr_core::{
    EventBus, MediaKind, Module, ModuleId, MonarrConfig, MonarrError, MonarrEvent, Result,
    SecretString,
};
use monarr_db::Database;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlexStatusSnapshot {
    pub configured: bool,
    pub enabled: bool,
    pub url: Option<String>,
    pub artwork_mode: String,
    pub defer_maintenance_during_streams: bool,
    pub health: PlexHealth,
    pub active_sessions: Vec<PlexSessionSummary>,
    pub sections: Vec<monarr_db::plex::PlexSectionRow>,
    pub recent_scans: Vec<PlexScanLogEntry>,
    pub last_sync: Option<PlexSyncReport>,
    #[serde(default)]
    pub last_sessions_at: Option<chrono::DateTime<Utc>>,
    #[serde(default)]
    pub history_complete: bool,
    #[serde(default)]
    pub retention_stream_hold: bool,
    #[serde(default)]
    pub pending_scans: usize,
    #[serde(default)]
    pub machine_id: Option<String>,
}

const PLEX_DRIFT_CACHE_TTL: Duration = Duration::from_secs(15);
const PLEX_DRIFT_STALE_MAX_AGE: Duration = Duration::from_secs(300);

struct ResetAtomicFlagOnDrop(Arc<AtomicBool>);

impl Drop for ResetAtomicFlagOnDrop {
    fn drop(&mut self) {
        self.0.store(false, AtomicOrdering::SeqCst);
    }
}

#[derive(Debug, Default)]
struct HistorySyncState {
    epoch: u64,
    complete: bool,
}

struct SessionObservation {
    since: i64,
    current: Arc<AtomicI64>,
}

impl Drop for SessionObservation {
    fn drop(&mut self) {
        let _ = self.current.compare_exchange(
            self.since,
            0,
            AtomicOrdering::AcqRel,
            AtomicOrdering::Acquire,
        );
    }
}

fn same_reader(a: &monarr_core::PlexConfig, b: &monarr_core::PlexConfig) -> bool {
    a.enabled == b.enabled && a.url == b.url && a.token == b.token && a.machine_id == b.machine_id
}

fn reader_server_scope(cfg: &monarr_core::PlexConfig) -> Option<String> {
    cfg.machine_id
        .as_deref()
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .map(|m| format!("machine:{m}"))
}

#[derive(Clone)]
pub struct PlexEngine {
    cfg: Arc<RwLock<monarr_core::PlexConfig>>,
    db: Database,
    events: EventBus,
    live: Arc<RwLock<PlexLiveState>>,
    session_observer_since: Arc<AtomicI64>,
    reader_generation: Arc<AtomicU64>,
    reload_cancel: Arc<RwLock<CancellationToken>>,
    sync_lock: Arc<tokio::sync::Mutex<()>>,
    settings_writer: Arc<tokio::sync::Mutex<()>>,
    coalescer: Arc<RwLock<ScanCoalescer>>,
    artwork: Arc<ArtworkCache>,
    client_id: String,
    drift_cache: Arc<tokio::sync::RwLock<Option<(u64, Instant, PlexDriftReport)>>>,
    drift_refresh_inflight: Arc<AtomicBool>,
    drift_refresh_lock: Arc<tokio::sync::Mutex<()>>,
    history_state: Arc<RwLock<HistorySyncState>>,
}

impl PlexEngine {
    pub async fn new(
        full_cfg: &MonarrConfig,
        db: Database,
        events: EventBus,
        artwork_hmac_secret: Vec<u8>,
    ) -> Result<Self> {
        let eff = full_cfg.effective_plex_config();
        let cache_dir = full_cfg.general.data_dir.join("cache").join("artwork");
        let artwork = Arc::new(ArtworkCache::new(
            cache_dir,
            eff.artwork_cache_max_mb,
            &artwork_hmac_secret,
        )?);
        Self::new_with_artwork(full_cfg, db, events, artwork).await
    }

    pub async fn new_with_artwork(
        full_cfg: &MonarrConfig,
        db: Database,
        events: EventBus,
        artwork: Arc<ArtworkCache>,
    ) -> Result<Self> {
        let eff = full_cfg.effective_plex_config();
        let client_id = if let Some(ref cid) = eff.client_identifier {
            if !cid.trim().is_empty() {
                cid.clone()
            } else {
                db.get_or_init_kv_string("plex.client_identifier", || Uuid::new_v4().to_string())
                    .await?
            }
        } else {
            db.get_or_init_kv_string("plex.client_identifier", || Uuid::new_v4().to_string())
                .await?
        };
        let coalescer = ScanCoalescer::new(eff.scan_debounce_secs);
        coalescer.bind_server_scope(reader_server_scope(&eff));

        Ok(Self {
            cfg: Arc::new(RwLock::new(eff)),
            db,
            events,
            live: Arc::new(RwLock::new(PlexLiveState::default())),
            session_observer_since: Arc::new(AtomicI64::new(0)),
            reader_generation: Arc::new(AtomicU64::new(1)),
            reload_cancel: Arc::new(RwLock::new(CancellationToken::new())),
            sync_lock: Arc::new(tokio::sync::Mutex::new(())),
            settings_writer: Arc::new(tokio::sync::Mutex::new(())),
            coalescer: Arc::new(RwLock::new(coalescer)),
            artwork,
            client_id,
            drift_cache: Arc::new(tokio::sync::RwLock::new(None)),
            drift_refresh_inflight: Arc::new(AtomicBool::new(false)),
            drift_refresh_lock: Arc::new(tokio::sync::Mutex::new(())),
            history_state: Arc::new(RwLock::new(HistorySyncState::default())),
        })
    }

    pub fn update_config(&self, full_cfg: &MonarrConfig) {
        let eff = full_cfg.effective_plex_config();
        let mut g = self.cfg.write().unwrap_or_else(|e| e.into_inner());
        let reader_changed = !same_reader(&g, &eff);
        if reader_changed {
            self.session_observer_since
                .store(0, AtomicOrdering::Release);
            self.reader_generation.fetch_add(1, AtomicOrdering::AcqRel);
            let next_coalescer = ScanCoalescer::new(eff.scan_debounce_secs);
            next_coalescer.bind_server_scope(reader_server_scope(&eff));
            *self.coalescer.write().unwrap_or_else(|e| e.into_inner()) = next_coalescer;
            {
                let mut live = self.live.write().unwrap_or_else(|e| e.into_inner());
                live.health = PlexHealth::Unconfigured;
                live.active_sessions.clear();
                live.last_sessions_at = None;
                live.completed_polls = None;
                live.last_sync = None;
            }
            if let Ok(mut dc) = self.drift_cache.try_write() {
                *dc = None;
            }
        } else {
            self.coalescer
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .set_debounce_secs(eff.scan_debounce_secs);
        }
        *g = eff;
        drop(g);
        self.invalidate_history_sync();
        if reader_changed {
            let prev = self
                .reload_cancel
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            prev.cancel();
        }
    }

    fn current_coalescer(&self) -> ScanCoalescer {
        self.coalescer
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn scan_snapshot(&self) -> (monarr_core::PlexConfig, u64, ScanCoalescer) {
        let cfg = self.cfg.read().unwrap_or_else(|e| e.into_inner());
        let coalescer = self.current_coalescer();
        let generation = self.reader_generation.load(AtomicOrdering::Acquire);
        (cfg.clone(), generation, coalescer)
    }

    fn invalidate_history_sync(&self) {
        let mut g = self
            .history_state
            .write()
            .unwrap_or_else(|e| e.into_inner());
        g.epoch = g.epoch.wrapping_add(1);
        g.complete = false;
    }

    fn begin_history_sync(&self) -> u64 {
        let mut g = self
            .history_state
            .write()
            .unwrap_or_else(|e| e.into_inner());
        g.epoch = g.epoch.wrapping_add(1);
        g.complete = false;
        g.epoch
    }

    fn finish_history_sync(
        &self,
        epoch: u64,
        cfg: &monarr_core::PlexConfig,
        report: &PlexHistorySyncReport,
    ) {
        let is_complete = cfg.enabled
            && cfg.url.as_deref().is_some_and(|u| !u.trim().is_empty())
            && cfg.token.as_ref().is_some_and(|t| !t.is_empty())
            && report.complete
            && report.unlinked == 0
            && report.held_ambiguous_legacy == 0;
        let current_cfg = self.cfg.read().unwrap_or_else(|e| e.into_inner());
        if !same_reader(&current_cfg, cfg) {
            return;
        }
        let mut g = self
            .history_state
            .write()
            .unwrap_or_else(|e| e.into_inner());
        if g.epoch == epoch {
            g.complete = is_complete;
        }
    }

    /// Returns `true` only when the latest bounded watch-history sync for the
    /// currently configured and active Plex server completed with zero unlinked
    /// or ambiguous legacy rows, and has not been invalidated by reload, stop,
    /// disable, disconnect, new scan, or failure.
    pub fn history_complete(&self) -> bool {
        let Ok(cfg) = self.cfg.try_read() else {
            return false;
        };
        if !cfg.enabled
            || cfg.url.as_deref().is_none_or(|u| u.trim().is_empty())
            || cfg.token.as_ref().is_none_or(|t| t.is_empty())
        {
            return false;
        }
        let Ok(live) = self.live.try_read() else {
            return false;
        };
        match &live.health {
            PlexHealth::Degraded { .. } | PlexHealth::AuthFailed { .. } => return false,
            PlexHealth::Connected { machine_id, .. } => {
                if cfg
                    .machine_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|m| !m.is_empty())
                    .is_some_and(|expected| expected != machine_id.trim())
                {
                    return false;
                }
            }
            PlexHealth::Unconfigured => {}
        }
        let Ok(state) = self.history_state.try_read() else {
            return false;
        };
        state.complete
    }

    pub fn current_config(&self) -> monarr_core::PlexConfig {
        self.cfg.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn client_id(&self) -> &str {
        &self.client_id
    }

    pub fn artwork_cache(&self) -> &Arc<ArtworkCache> {
        &self.artwork
    }

    pub fn build_client(&self) -> Result<PlexClient> {
        self.client_for(&self.current_config())
    }

    fn client_for(&self, cfg: &monarr_core::PlexConfig) -> Result<PlexClient> {
        let url = cfg
            .url
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| MonarrError::Config("Plex server URL is not configured".into()))?;
        let token = cfg
            .token
            .clone()
            .filter(|t| !t.is_empty())
            .ok_or_else(|| MonarrError::Config("Plex X-Plex-Token is not configured".into()))?;
        PlexClient::new(url, token, self.client_id.clone())
    }

    // Distinguish an observed idle server from an absent or cancelled reader.
    // A previous endpoint's last successful poll cannot clear this gate.
    fn observe_sessions(&self, cfg: &monarr_core::PlexConfig) -> SessionObservation {
        let current = self.cfg.read().unwrap_or_else(|e| e.into_inner());
        let since = Utc::now().timestamp_micros();
        if same_reader(&current, cfg) {
            let mut live = self.live.write().unwrap_or_else(|e| e.into_inner());
            live.completed_polls = None;
            self.session_observer_since
                .store(since, AtomicOrdering::Release);
        }
        SessionObservation {
            since,
            current: self.session_observer_since.clone(),
        }
    }

    /// Positive, observer-local evidence for a single player stuck at the end
    /// of Direct Play. The session remains active for all existing hold policies.
    pub fn completed_direct_play(&self) -> bool {
        self.completed_direct_play_since().is_some()
    }

    /// An opaque, process-local start time for this continuous observation.
    /// Playback resuming or an observer restart invalidates earlier approvals.
    pub fn completed_direct_play_since(&self) -> Option<Instant> {
        let cfg = self.cfg.try_read().ok()?;
        let live = self.live.try_read().ok()?;
        let PlexHealth::Connected { machine_id, .. } = &live.health else {
            return None;
        };
        (cfg.enabled
            && cfg.url.as_ref().is_some_and(|url| !url.trim().is_empty())
            && cfg
                .token
                .as_ref()
                .is_some_and(|t| !t.expose_secret().trim().is_empty())
            && !machine_id.trim().is_empty()
            && cfg
                .machine_id
                .as_ref()
                .is_none_or(|expected| expected == machine_id)
            && live
                .completed_direct_play(self.session_observer_since.load(AtomicOrdering::Acquire)))
        .then_some(live.completed_polls?.0)
    }

    /// Retention needs positive idle evidence for each configured Plex reader.
    /// Routine maintenance retains its independent best-effort policy below.
    pub fn retention_stream_hold(&self) -> bool {
        self.with_current_readers(|sessions| !sessions.is_empty())
            .unwrap_or(true)
    }

    /// Show only who is holding maintenance and whether they paused. Never
    /// copy titles, addresses or stream identifiers into a cleanup response.
    pub fn retention_viewers(&self) -> Option<(usize, Vec<(String, bool)>)> {
        self.with_current_readers(|sessions| {
            let viewers = sessions
                .iter()
                .take(3)
                .map(|s| {
                    (
                        s.user.chars().take(64).collect(),
                        s.state.eq_ignore_ascii_case("paused"),
                    )
                })
                .collect();
            (sessions.len(), viewers)
        })
    }

    fn with_current_readers<T>(&self, read: impl FnOnce(&[PlexSessionSummary]) -> T) -> Option<T> {
        let cfg = self.cfg.try_read().ok()?;
        if !cfg.enabled {
            return Some(read(&[]));
        }
        let since = self.session_observer_since.load(AtomicOrdering::Acquire);
        let live = self.live.try_read().ok()?;
        let PlexHealth::Connected { machine_id, .. } = &live.health else {
            return None;
        };
        let at = live.last_sessions_at?;
        let age = Utc::now().signed_duration_since(at);
        if since == 0
            || at.timestamp_micros() < since
            || age < chrono::Duration::zero()
            || age > chrono::Duration::seconds(sessions::PLEX_SESSIONS_STALE_SECS)
            || cfg
                .machine_id
                .as_ref()
                .is_some_and(|expected| expected != machine_id)
        {
            return None;
        }
        Some(read(&live.active_sessions))
    }

    /// Trigger a Live TV DVR guide reload on the configured Plex server.
    pub async fn reload_dvr_guide(&self) -> Result<usize> {
        let cfg = self.current_config();
        if !cfg.enabled {
            return Err(MonarrError::Policy("Plex integration is disabled".into()));
        }
        let client = self.client_for(&cfg)?;
        client.reload_dvr_guide().await
    }

    pub fn should_defer_maintenance(&self) -> Option<String> {
        let cfg = self.current_config();
        if !cfg.enabled || !cfg.defer_maintenance_during_streams {
            return None;
        }
        let g = self.live.read().unwrap_or_else(|e| e.into_inner());
        if matches!(
            g.health,
            PlexHealth::Degraded { .. } | PlexHealth::AuthFailed { .. }
        ) {
            return None;
        }
        if g.active_sessions.is_empty() {
            return None;
        }
        let is_stale = g.last_sessions_at.is_none_or(|ts| {
            Utc::now().signed_duration_since(ts).num_seconds() > sessions::PLEX_SESSIONS_STALE_SECS
        });
        if is_stale {
            return None;
        }
        let transcodes = g.active_sessions.iter().filter(|s| s.is_transcode).count();
        Some(format!(
            "deferred: {} active Plex stream(s) ({} transcoding)",
            g.active_sessions.len(),
            transcodes
        ))
    }

    pub async fn status_snapshot(&self) -> PlexStatusSnapshot {
        let cfg = self.current_config();
        let configured = cfg.url.as_ref().is_some_and(|u| !u.trim().is_empty())
            && cfg.token.as_ref().is_some_and(|t| !t.is_empty());
        let sections = self.db.list_plex_sections().await.unwrap_or_default();
        let (health, active_sessions, last_sync, last_sessions_at) = {
            let g = self.live.read().unwrap_or_else(|e| e.into_inner());
            (
                if configured && cfg.enabled {
                    g.health.clone()
                } else {
                    PlexHealth::Unconfigured
                },
                g.active_sessions.clone(),
                g.last_sync.clone(),
                g.last_sessions_at,
            )
        };
        PlexStatusSnapshot {
            configured,
            enabled: cfg.enabled,
            url: cfg.url,
            artwork_mode: cfg.artwork_mode,
            defer_maintenance_during_streams: cfg.defer_maintenance_during_streams,
            health,
            active_sessions,
            sections,
            recent_scans: self.current_coalescer().recent_logs(),
            last_sync,
            last_sessions_at,
            history_complete: self.history_complete(),
            retention_stream_hold: self.retention_stream_hold(),
            pending_scans: self.current_coalescer().pending_count(),
            machine_id: cfg.machine_id,
        }
    }

    pub async fn test_connection_and_mappings(
        &self,
        override_url: Option<&str>,
        override_token: Option<&str>,
        override_mappings: Option<Vec<monarr_core::PlexPathMapping>>,
    ) -> Result<Value> {
        let cfg = self.current_config();
        let explicit_override_url = override_url.map(str::trim).filter(|s| !s.is_empty());
        let explicit_override_token = override_token
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "[REDACTED]");
        if let Some(ov_url) = explicit_override_url {
            if explicit_override_token.is_none() {
                let same_origin = cfg
                    .url
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .is_some_and(|configured| same_url_origin(configured, ov_url));
                if !same_origin {
                    return Err(MonarrError::Policy(
                        "refusing to send stored Plex token to a different override_url origin without an explicit override_token"
                            .into(),
                    ));
                }
            }
        }

        let url = explicit_override_url
            .or(cfg.url.as_deref())
            .ok_or_else(|| MonarrError::Config("Plex URL is required".into()))?;
        let token = explicit_override_token
            .map(|s| SecretString::new(s.to_string()))
            .or(cfg.token.clone())
            .ok_or_else(|| MonarrError::Config("Plex token is required".into()))?;

        let client = PlexClient::new(url, token, self.client_id.clone())?;
        let identity = client.identity().await?;
        let sections = client.sections().await?;

        let mapper = PathMapper::new(override_mappings.unwrap_or(cfg.path_mappings));
        let mut samples: Vec<PathBuf> = self
            .db
            .with_conn(|conn| {
                let mut stmt = conn
                    .prepare_cached("SELECT path FROM media_files WHERE superseded = 0 LIMIT 3")
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map([], |r| r.get::<_, String>(0))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut out = Vec::new();
                for row in rows {
                    out.push(PathBuf::from(
                        row.map_err(|e| MonarrError::Database(e.to_string()))?,
                    ));
                }
                Ok(out)
            })
            .await
            .unwrap_or_default();
        if samples.is_empty() {
            samples = self
                .db
                .with_conn(|conn| {
                    let mut stmt = conn
                        .prepare_cached(
                            "SELECT root_path FROM catalog_items WHERE TRIM(root_path) != '' LIMIT 3",
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    let rows = stmt
                        .query_map([], |r| r.get::<_, String>(0))
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    let mut out = Vec::new();
                    for row in rows {
                        out.push(PathBuf::from(
                            row.map_err(|e| MonarrError::Database(e.to_string()))?,
                        ));
                    }
                    Ok(out)
                })
                .await
                .unwrap_or_default();
        }
        let path_previews = mapper.preview_samples(&samples, &sections);

        Ok(json!({
            "ok": true,
            "identity": identity,
            "sections": sections,
            "path_previews": path_previews,
        }))
    }

    pub async fn sync_now(&self) -> Result<PlexSyncReport> {
        let _sync_guard = self.sync_lock.lock().await;
        let cfg = self.current_config();
        if !cfg.enabled {
            self.invalidate_history_sync();
            return Err(MonarrError::Policy("Plex integration is disabled".into()));
        }
        let sync_epoch = self.begin_history_sync();
        let client = self.client_for(&cfg)?;
        let mapper = PathMapper::new(cfg.path_mappings.clone());
        let report = sync::sync_library_for_machine(
            &client,
            &self.db,
            &mapper,
            &cfg.sections,
            cfg.machine_id.as_deref(),
        )
        .await?;
        {
            let mut g = self.live.write().unwrap_or_else(|e| e.into_inner());
            g.last_sync = Some(report.clone());
        }
        match history::sync_watch_history(&client, &self.db, &self.events, cfg.mask_usernames_in_ui)
            .await
        {
            Ok(history_report) => {
                self.finish_history_sync(sync_epoch, &cfg, &history_report);
            }
            Err(e) => {
                self.invalidate_history_sync();
                debug!(
                    error = %monarr_core::redact_audit_detail(&e.to_string()),
                    "plex watch history sync failed"
                );
            }
        }
        self.events.publish(MonarrEvent::PlexLibrarySynced {
            sections_synced: report.sections_synced,
            items_synced: report.items_synced,
            matched_count: report.matched_exact_guid
                + report.matched_path
                + report.matched_fuzzy
                + report.matched_manual,
            at: chrono::Utc::now(),
        });
        *self.drift_cache.write().await = None;
        Ok(report)
    }

    pub async fn invalidate_drift_cache(&self) {
        *self.drift_cache.write().await = None;
    }

    pub async fn search_item_matches(
        &self,
        rating_key: &str,
        title: Option<&str>,
        year: Option<u16>,
        agent: Option<&str>,
    ) -> Result<Value> {
        let rk = client::validate_rating_key(rating_key)?;
        let cfg = self.current_config();
        if !cfg.enabled {
            return Err(MonarrError::Policy("Plex integration is disabled".into()));
        }
        let item = self
            .db
            .get_plex_item_by_rating_key(rk)
            .await?
            .ok_or_else(|| MonarrError::NotFound(format!("plex item '{rk}' not found")))?;
        let client = self.client_for(&cfg)?;
        let candidates = client.search_matches(rk, title, year, agent).await?;
        Ok(json!({
            "rating_key": rk,
            "section_key": item.section_key,
            "title": item.title,
            "year": item.year,
            "candidates": candidates,
        }))
    }

    pub async fn apply_item_match(
        &self,
        rating_key: &str,
        guid: &str,
        name: &str,
        year: Option<u16>,
    ) -> Result<Value> {
        let rk = client::validate_rating_key(rating_key)?;
        let cfg = self.current_config();
        if !cfg.enabled {
            return Err(MonarrError::Policy("Plex integration is disabled".into()));
        }
        let item = self
            .db
            .get_plex_item_by_rating_key(rk)
            .await?
            .ok_or_else(|| MonarrError::NotFound(format!("plex item '{rk}' not found")))?;
        let client = self.client_for(&cfg)?;
        client.apply_match(rk, guid, name, year).await?;
        self.invalidate_history_sync();
        tokio::time::sleep(Duration::from_millis(250)).await;
        let mapper = PathMapper::new(cfg.path_mappings);
        let synced_item = sync::sync_single_item(&client, &self.db, &mapper, &item.section_key, rk)
            .await
            .ok();
        self.invalidate_drift_cache().await;
        Ok(json!({
            "ok": true,
            "rating_key": rk,
            "synced": synced_item.is_some(),
            "item": synced_item,
        }))
    }

    pub async fn refresh_item_metadata(&self, rating_key: &str) -> Result<Value> {
        let rk = client::validate_rating_key(rating_key)?;
        let cfg = self.current_config();
        if !cfg.enabled {
            return Err(MonarrError::Policy("Plex integration is disabled".into()));
        }
        let _ = self
            .db
            .get_plex_item_by_rating_key(rk)
            .await?
            .ok_or_else(|| MonarrError::NotFound(format!("plex item '{rk}' not found")))?;
        let client = self.client_for(&cfg)?;
        client.refresh_item_metadata(rk).await?;
        self.invalidate_drift_cache().await;
        Ok(json!({
            "ok": true,
            "rating_key": rk,
        }))
    }

    pub async fn set_drift_link(
        &self,
        rating_key: &str,
        catalog_item_id: Option<&str>,
        accept_local_agent: bool,
    ) -> Result<Value> {
        let res = drift::set_manual_link(&self.db, rating_key, catalog_item_id, accept_local_agent)
            .await?;
        self.invalidate_drift_cache().await;
        Ok(res)
    }

    pub async fn set_drift_ignore(
        &self,
        key: &str,
        ignore: bool,
        note: Option<&str>,
    ) -> Result<Value> {
        let res = drift::set_drift_ignore(&self.db, key, ignore, note).await?;
        self.invalidate_drift_cache().await;
        Ok(res)
    }

    pub async fn empty_section_trash(&self, section_key: &str) -> Result<Value> {
        let cfg = self.current_config();
        if !cfg.enabled {
            return Err(MonarrError::Policy("Plex integration is disabled".into()));
        }
        let sk = section_key.trim();
        let parsed = sk
            .parse::<u32>()
            .ok()
            .filter(|&k| k > 0 && k.to_string() == sk)
            .ok_or_else(|| MonarrError::Parse("invalid plex section_key".into()))?;
        if !cfg.sections.is_empty() && !cfg.sections.contains(&parsed) {
            return Err(MonarrError::Policy(
                "Plex section is outside configured sections".into(),
            ));
        }
        let sections = self.db.list_plex_sections().await?;
        if !sections.iter().any(|s| s.section_key == sk) {
            return Err(MonarrError::NotFound(format!(
                "plex section '{sk}' not synced"
            )));
        }
        let client = self.client_for(&cfg)?;
        client.empty_section_trash(sk).await?;
        self.invalidate_history_sync();
        self.invalidate_drift_cache().await;
        Ok(json!({
            "ok": true,
            "section_key": sk,
        }))
    }

    pub async fn sync_item_labels(
        &self,
        section_key: &str,
        plex_type: u8,
        rating_key: &str,
        labels: &[String],
        append_only: bool,
    ) -> Result<()> {
        let _writer = self.settings_writer.lock().await;
        let client = self.build_client()?;
        if append_only {
            let detail = client.get_metadata_detail(rating_key).await?;
            client
                .add_item_labels(section_key, plex_type, rating_key, &detail.labels, labels)
                .await
        } else {
            client
                .sync_item_labels(section_key, plex_type, rating_key, labels)
                .await
        }
    }

    pub async fn apply_metadata_override(
        &self,
        section_key: &str,
        plex_type: u8,
        rating_key: &str,
        update: &PlexMetadataUpdate,
    ) -> Result<()> {
        let _writer = if update.labels.is_some() {
            Some(self.settings_writer.lock().await)
        } else {
            None
        };
        let client = self.build_client()?;
        client
            .update_item_metadata(section_key, plex_type, rating_key, update)
            .await
    }

    pub async fn fetch_overlay_source_poster(
        &self,
        thumb_path: &str,
        max_w: u32,
        max_h: u32,
    ) -> Result<(Vec<u8>, String)> {
        let client = self.build_client()?;
        client
            .fetch_overlay_source_poster(thumb_path, max_w, max_h)
            .await
    }

    pub async fn upload_item_poster(
        &self,
        rating_key: &str,
        bytes: Vec<u8>,
        content_type: &str,
    ) -> Result<Option<String>> {
        let client = self.build_client()?;
        client.upload_poster(rating_key, bytes, content_type).await
    }

    pub async fn scan_path_now(
        &self,
        section_key: Option<String>,
        monarr_or_plex_path: Option<String>,
        dry_run: bool,
    ) -> Result<PlexScanLogEntry> {
        let (cfg, generation, coalescer) = self.scan_snapshot();
        if !cfg.enabled {
            return Err(MonarrError::Policy("Plex integration is disabled".into()));
        }
        let client = self.client_for(&cfg)?;
        let mapper = PathMapper::new(cfg.path_mappings);
        let sections = self.db.list_plex_sections().await?;

        let mapped_path = monarr_or_plex_path
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(|p| normalize_plex_scan_dir(&mapper.map_to_plex(std::path::Path::new(p))));

        let allowed = |key: &str| {
            key.parse::<u32>().is_ok_and(|k| {
                k > 0
                    && key == k.to_string()
                    && (cfg.sections.is_empty() || cfg.sections.contains(&k))
            })
        };
        let outside = || {
            MonarrError::Policy(
                "Plex scan outside configured sections. Sync the library and check the target"
                    .into(),
            )
        };
        let sec_key = if let Some(ref mp) = mapped_path {
            if mp.split(['/', '\\']).any(|part| part == "..") || mp.chars().any(char::is_control) {
                return Err(outside());
            }
            let resolved = mapper
                .resolve_section(mp, &sections, &cfg.sections)
                .ok_or_else(outside)?;
            if section_key
                .as_ref()
                .is_some_and(|key| key != &resolved.section_key)
            {
                return Err(outside());
            }
            resolved.section_key.clone()
        } else if let Some(sk) = section_key {
            sk
        } else {
            sections
                .iter()
                .find(|s| allowed(&s.section_key))
                .map(|s| s.section_key.clone())
                .ok_or_else(|| {
                    MonarrError::Config(
                        "No Plex sections synced yet; run Plex sync or specify section_key".into(),
                    )
                })?
        };

        if !allowed(&sec_key) {
            return Err(outside());
        }
        if self.reader_generation.load(AtomicOrdering::Acquire) != generation {
            return Err(MonarrError::Policy(
                "Plex server configuration changed during scan".into(),
            ));
        }

        if !dry_run {
            self.invalidate_history_sync();
        }
        coalescer
            .scan_now(&client, &self.events, sec_key, mapped_path, dry_run)
            .await
    }

    pub async fn enqueue_import_scan(&self, kind: MediaKind, dest_path: &std::path::Path) {
        if !matches!(
            kind,
            MediaKind::Tv | MediaKind::Movie | MediaKind::ChannelFeed
        ) {
            return;
        }
        let (cfg, generation, coalescer) = self.scan_snapshot();
        if !cfg.enabled {
            return;
        }
        let mapper = PathMapper::new(cfg.path_mappings);
        let sections = self.db.list_plex_sections().await.unwrap_or_default();
        let targets = scanner::resolve_sections_for_import_kind(
            &mapper,
            dest_path,
            &sections,
            &cfg.sections,
            kind,
        );
        if self.reader_generation.load(AtomicOrdering::Acquire) != generation {
            return;
        }
        if !targets.is_empty() {
            self.invalidate_history_sync();
        }
        for (sec_key, dir_opt) in targets {
            coalescer.enqueue(sec_key, dir_opt);
        }
    }

    pub async fn flush_pending_scans(&self, dry_run: bool, force_all: bool) -> Result<usize> {
        let (cfg, generation, coalescer) = self.scan_snapshot();
        if !cfg.enabled {
            return Ok(0);
        }
        if coalescer.pending_count() > 0 {
            self.invalidate_history_sync();
        }
        let Ok(client) = self.client_for(&cfg) else {
            return Ok(0);
        };
        if self.reader_generation.load(AtomicOrdering::Acquire) != generation {
            return Ok(0);
        }
        coalescer
            .flush_ready(&client, &self.events, dry_run, force_all)
            .await
    }

    fn spawn_drift_refresh(&self) {
        if self
            .drift_refresh_inflight
            .compare_exchange(false, true, AtomicOrdering::SeqCst, AtomicOrdering::SeqCst)
            .is_err()
        {
            return;
        }
        let this = self.clone();
        tokio::spawn(async move {
            let _reset = ResetAtomicFlagOnDrop(Arc::clone(&this.drift_refresh_inflight));
            let _guard = this.drift_refresh_lock.lock().await;
            let gen = this.reader_generation.load(AtomicOrdering::Acquire);
            match audit_drift(&this.db).await {
                Ok(rep) => {
                    if this.reader_generation.load(AtomicOrdering::Acquire) == gen {
                        *this.drift_cache.write().await = Some((gen, Instant::now(), rep));
                    }
                }
                Err(e) => {
                    debug!(
                        error = %monarr_core::redact_audit_detail(&e.to_string()),
                        "background plex drift refresh failed"
                    );
                }
            }
        });
    }

    pub async fn drift_report(&self) -> Result<PlexDriftReport> {
        let cur_gen = self.reader_generation.load(AtomicOrdering::Acquire);
        let stale = {
            let guard = self.drift_cache.read().await;
            if let Some((gen, at, rep)) = guard.as_ref() {
                if *gen != cur_gen {
                    None
                } else if at.elapsed() < PLEX_DRIFT_CACHE_TTL {
                    return Ok(rep.clone());
                } else if at.elapsed() < PLEX_DRIFT_STALE_MAX_AGE {
                    Some(rep.clone())
                } else {
                    None
                }
            } else {
                None
            }
        };
        if let Some(cached) = stale {
            self.spawn_drift_refresh();
            return Ok(cached);
        }

        let _guard = self.drift_refresh_lock.lock().await;
        let cur_gen = self.reader_generation.load(AtomicOrdering::Acquire);
        if let Some((gen, at, rep)) = self.drift_cache.read().await.as_ref() {
            if *gen == cur_gen && at.elapsed() < PLEX_DRIFT_CACHE_TTL {
                return Ok(rep.clone());
            }
        }
        let rep = audit_drift(&self.db).await?;
        if self.reader_generation.load(AtomicOrdering::Acquire) == cur_gen {
            *self.drift_cache.write().await = Some((cur_gen, Instant::now(), rep.clone()));
        }
        Ok(rep)
    }

    pub async fn scoped_history_aggregate(
        &self,
        principal_id: &str,
        account_id: &str,
        section_key: &str,
    ) -> Result<Value> {
        let clean_principal = principal_id.trim();
        if clean_principal.is_empty() {
            return Err(MonarrError::Policy(
                "principal identity is required for scoped history aggregate".into(),
            ));
        }
        let clean_account = account_id.trim();
        if clean_account.is_empty() {
            return Err(MonarrError::Policy(
                "account scope is required for scoped history aggregate".into(),
            ));
        }
        let clean_section = section_key.trim();
        if clean_section.is_empty() {
            return Err(MonarrError::Policy(
                "library section_key is required for scoped history aggregate".into(),
            ));
        }

        let cfg = self.current_config();
        let configured = cfg.enabled
            && cfg.url.as_deref().is_some_and(|u| !u.trim().is_empty())
            && cfg.token.as_ref().is_some_and(|t| !t.is_empty());
        if !configured {
            return Err(MonarrError::Config("Plex server is not configured".into()));
        }

        let since = self.session_observer_since.load(AtomicOrdering::Acquire);
        let machine_id = {
            let g = self.live.read().unwrap_or_else(|e| e.into_inner());
            let PlexHealth::Connected { machine_id, .. } = &g.health else {
                return Err(MonarrError::Policy("Plex server is not connected".into()));
            };
            let clean_machine = machine_id.trim();
            if clean_machine.is_empty() {
                return Err(MonarrError::Policy(
                    "Plex server machine identity is unavailable".into(),
                ));
            }
            if cfg
                .machine_id
                .as_deref()
                .map(str::trim)
                .filter(|m| !m.is_empty())
                .is_some_and(|expected| expected != clean_machine)
            {
                return Err(MonarrError::Policy(
                    "Plex live connection does not match configured server".into(),
                ));
            }
            let Some(at) = g.last_sessions_at else {
                return Err(MonarrError::Policy(
                    "Plex live connection state is stale".into(),
                ));
            };
            let age = Utc::now().signed_duration_since(at);
            if age < chrono::Duration::zero()
                || age > chrono::Duration::seconds(sessions::PLEX_SESSIONS_STALE_SECS)
                || (since > 0 && at.timestamp_micros() < since)
            {
                return Err(MonarrError::Policy(
                    "Plex live connection state is stale".into(),
                ));
            }
            clean_machine.to_string()
        };

        let sections = self
            .db
            .list_plex_sections()
            .await
            .map_err(redact_scoped_history_error)?;
        let is_known_persisted = sections
            .iter()
            .any(|s| s.section_key.trim() == clean_section);
        let is_allowed_by_cfg = cfg.sections.is_empty()
            || clean_section
                .parse::<u32>()
                .is_ok_and(|k| cfg.sections.contains(&k));
        if !is_known_persisted || !is_allowed_by_cfg {
            return Err(MonarrError::Policy(
                "unknown or unauthorized library section for scoped history aggregate".into(),
            ));
        }

        let server_scope = format!("machine:{machine_id}");
        let principal = history::HistoryPrincipal {
            principal_id: clean_principal.to_string(),
            server_scope: server_scope.clone(),
            allowed_libraries: vec![clean_section.to_string()],
            account_scope: clean_account.to_string(),
            allow_titles: false,
        };
        let query = history::HistoryProjectionQuery {
            target_principal_id: clean_principal.to_string(),
            server_scope,
            section_key: Some(clean_section.to_string()),
            account_scope: clean_account.to_string(),
            include_titles: false,
        };

        let complete_before = self.history_complete();
        let mut agg = history::read_history_aggregate(&self.db, &principal, &query)
            .await
            .map_err(redact_scoped_history_error)?;
        if !(complete_before && self.history_complete()) {
            agg.completeness = history::HistoryCompleteness::Unknown;
            agg.total_count = None;
        }

        serde_json::to_value(&agg).map_err(|e| {
            MonarrError::Parse(monarr_core::redact_audit_detail(&format!(
                "failed to serialize scoped history aggregate: {e}"
            )))
        })
    }

    pub async fn get_signed_artwork_bytes(&self, item_id: &str) -> Result<(Vec<u8>, String)> {
        self.get_signed_artwork_bytes_for(item_id, "poster").await
    }

    pub async fn get_signed_artwork_bytes_for(
        &self,
        item_id: &str,
        kind: &str,
    ) -> Result<(Vec<u8>, String)> {
        let cfg = self.current_config();
        if !cfg.enabled {
            return Err(MonarrError::Policy("Plex integration is disabled".into()));
        }
        let client = self.client_for(&cfg)?;
        let Some(plex_item) = self.db.get_plex_item_for_catalog(item_id).await? else {
            return Err(MonarrError::NotFound(format!(
                "no Plex artwork linked for '{item_id}'"
            )));
        };
        let is_fanart = kind.trim().eq_ignore_ascii_case("fanart");
        let raw_path = if is_fanart {
            plex_item.art_path.as_deref()
        } else {
            plex_item.thumb_path.as_deref()
        }
        .filter(|s| !s.is_empty());
        let Some(art_or_thumb) = raw_path else {
            return Err(MonarrError::NotFound(format!(
                "Plex item '{}' has no {} path",
                plex_item.rating_key,
                if is_fanart { "art" } else { "thumb" }
            )));
        };
        let cache_key = format!("plex:{}:{}:{art_or_thumb}", plex_item.rating_key, kind);
        if is_fanart {
            self.artwork
                .get_or_fetch_plex_art(&client, &cache_key, art_or_thumb)
                .await
        } else {
            self.artwork
                .get_or_fetch_plex_thumb(&client, &cache_key, art_or_thumb)
                .await
        }
    }
}

#[async_trait]
impl Module for PlexEngine {
    fn id(&self) -> ModuleId {
        ModuleId::Plex
    }

    fn display_name(&self) -> &'static str {
        "Plex Companion Integration"
    }

    fn description(&self) -> &'static str {
        "Coalesced path-scoped scans, SSE live sessions, watch history telemetry, 3-way drift audit, and signed artwork proxy"
    }

    async fn run(&self, cancel: CancellationToken) -> Result<()> {
        struct InvalidateHistoryOnDrop(PlexEngine);
        impl Drop for InvalidateHistoryOnDrop {
            fn drop(&mut self) {
                self.0.invalidate_history_sync();
            }
        }
        let _stop_guard = InvalidateHistoryOnDrop(self.clone());

        let mut rx = self.events.subscribe();
        let eng_scan = self.clone();
        let scan_cancel = cancel.clone();
        let scan_task = tokio::spawn(async move {
            let mut flush_tick = tokio::time::interval(Duration::from_secs(2));
            loop {
                tokio::select! {
                    _ = scan_cancel.cancelled() => break,
                    recv = rx.recv() => {
                        match recv {
                            Ok(MonarrEvent::FileImported { kind, dest_path, .. }) => {
                                eng_scan.enqueue_import_scan(kind, &dest_path).await;
                            }
                            Ok(_) => {}
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                        }
                    }
                    _ = flush_tick.tick() => {
                        if eng_scan.current_coalescer().pending_count() > 0 {
                            if let Err(e) = eng_scan.flush_pending_scans(false, false).await {
                                warn!(
                                    error = %monarr_core::redact_audit_detail(&e.to_string()),
                                    "plex scan flush failed"
                                );
                            }
                        }
                    }
                }
            }
        });

        let eng_sync = self.clone();
        let sync_cancel = cancel.clone();
        let sync_task = tokio::spawn(async move {
            // Brief startup delay so runtime boot & DB migrations finish first.
            tokio::select! {
                _ = sync_cancel.cancelled() => return,
                _ = tokio::time::sleep(Duration::from_secs(5)) => {}
            }
            loop {
                let cfg = eng_sync.current_config();
                let interval_secs = cfg.sync_interval_secs.max(300);
                if cfg.enabled && eng_sync.client_for(&cfg).is_ok() {
                    match eng_sync.sync_now().await {
                        Ok(rep) => info!(
                            sections = rep.sections_synced,
                            items = rep.items_synced,
                            "plex library sync complete"
                        ),
                        Err(e) => {
                            eng_sync.invalidate_history_sync();
                            debug!(
                                error = %monarr_core::redact_audit_detail(&e.to_string()),
                                "periodic plex library sync skipped/failed"
                            );
                        }
                    }
                } else {
                    eng_sync.invalidate_history_sync();
                }
                tokio::select! {
                    _ = sync_cancel.cancelled() => break,
                    _ = tokio::time::sleep(Duration::from_secs(interval_secs)) => {}
                }
            }
        });

        // Main supervisor loop: SSE real-time notifications + session hydration + circuit breaker
        let mut eof_streak: u32 = 0;
        loop {
            if cancel.is_cancelled() {
                self.invalidate_history_sync();
                break;
            }
            let step_cancel = cancel.child_token();
            {
                let mut rc = self
                    .reload_cancel
                    .write()
                    .unwrap_or_else(|e| e.into_inner());
                rc.cancel();
                *rc = step_cancel.clone();
            }
            let cfg = self.current_config();
            if !cfg.enabled {
                eof_streak = 0;
                {
                    let mut g = self.live.write().unwrap_or_else(|e| e.into_inner());
                    g.health = PlexHealth::Unconfigured;
                    g.active_sessions.clear();
                    g.last_sessions_at = None;
                    g.completed_polls = None;
                }
                self.invalidate_history_sync();
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    _ = step_cancel.cancelled() => continue,
                    _ = tokio::time::sleep(Duration::from_secs(10)) => {}
                }
                continue;
            }
            match self.client_for(&cfg) {
                Ok(client) => {
                    let observation = self.observe_sessions(&cfg);
                    let started = Instant::now();
                    let wait = sessions::run_sse_supervisor_step_with_engine(
                        &client,
                        &self.db,
                        &self.live,
                        &self.events,
                        cfg.mask_usernames_in_ui,
                        cfg.log_player_ips,
                        &step_cancel,
                        cfg.session_poll_fallback_secs,
                        Some(self),
                    )
                    .await;
                    drop(observation);
                    self.invalidate_history_sync();
                    if cancel.is_cancelled() {
                        break;
                    }
                    if step_cancel.is_cancelled() {
                        eof_streak = 0;
                        continue;
                    }
                    let sleep_for = {
                        let is_connected = matches!(
                            self.live.read().unwrap_or_else(|e| e.into_inner()).health,
                            PlexHealth::Connected { .. }
                        );
                        if is_connected && started.elapsed() < Duration::from_secs(30) {
                            eof_streak = eof_streak.saturating_add(1);
                            Duration::from_secs(
                                sessions::backoff_secs_for_failures(eof_streak).max(5),
                            )
                        } else {
                            if started.elapsed() >= Duration::from_secs(30) {
                                eof_streak = 0;
                            }
                            wait
                        }
                    };
                    if sleep_for.is_zero() {
                        continue;
                    }
                    tokio::select! {
                        _ = cancel.cancelled() => break,
                        _ = step_cancel.cancelled() => continue,
                        _ = tokio::time::sleep(sleep_for) => {}
                    }
                }
                Err(_) => {
                    eof_streak = 0;
                    {
                        let mut g = self.live.write().unwrap_or_else(|e| e.into_inner());
                        g.health = PlexHealth::Unconfigured;
                        g.active_sessions.clear();
                        g.last_sessions_at = None;
                        g.completed_polls = None;
                    }
                    self.invalidate_history_sync();
                    tokio::select! {
                        _ = cancel.cancelled() => break,
                        _ = step_cancel.cancelled() => continue,
                        _ = tokio::time::sleep(Duration::from_secs(10)) => {}
                    }
                }
            }
        }

        let _ = scan_task.await;
        let _ = sync_task.await;
        self.invalidate_history_sync();
        Ok(())
    }
}

fn redact_scoped_history_error(err: MonarrError) -> MonarrError {
    match err {
        MonarrError::Policy(msg) => MonarrError::Policy(monarr_core::redact_audit_detail(&msg)),
        MonarrError::Config(msg) => MonarrError::Config(monarr_core::redact_audit_detail(&msg)),
        MonarrError::Database(msg) => MonarrError::Database(monarr_core::redact_audit_detail(&msg)),
        MonarrError::Parse(msg) => MonarrError::Parse(monarr_core::redact_audit_detail(&msg)),
        other => MonarrError::Internal(monarr_core::redact_audit_detail(&other.to_string())),
    }
}

fn normalize_plex_scan_dir(mapped: &str) -> String {
    let p = std::path::Path::new(mapped);
    let is_media_file = p.extension().and_then(|e| e.to_str()).is_some_and(|ext| {
        matches!(
            ext.to_ascii_lowercase().as_str(),
            "mkv"
                | "mp4"
                | "m4v"
                | "avi"
                | "ts"
                | "m2ts"
                | "mov"
                | "wmv"
                | "webm"
                | "flv"
                | "iso"
                | "mpg"
                | "mpeg"
                | "srt"
                | "ass"
                | "ssa"
                | "sub"
                | "idx"
        )
    });
    if is_media_file {
        if let Some(parent) = p.parent() {
            let s = parent.to_string_lossy();
            if !s.is_empty() && s != "/" {
                return s.into_owned();
            }
        }
    }
    mapped.to_string()
}

fn same_url_origin(a: &str, b: &str) -> bool {
    let (Ok(ua), Ok(ub)) = (url::Url::parse(a), url::Url::parse(b)) else {
        return false;
    };
    let norm_host = |u: &url::Url| {
        u.host_str()
            .map(|h| h.trim_matches(['[', ']']).to_ascii_lowercase())
    };
    let norm_path = |u: &url::Url| -> String {
        let trimmed = u.path().trim_end_matches('/');
        if trimmed.is_empty() {
            "/".to_string()
        } else {
            trimmed.to_string()
        }
    };
    ua.scheme().eq_ignore_ascii_case(ub.scheme())
        && norm_host(&ua).is_some()
        && norm_host(&ua) == norm_host(&ub)
        && ua.port_or_known_default() == ub.port_or_known_default()
        && norm_path(&ua) == norm_path(&ub)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        extract::{Path as AxumPath, Query},
        http::{HeaderMap, StatusCode},
        response::IntoResponse,
        routing::{get, post},
        Json, Router,
    };
    use chrono::Utc;
    use monarr_core::{CatalogItem, ExternalIdRef, ExternalIdScheme, PlexPathMapping};
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    type RecordedRequest = (String, String, Option<String>);
    use tempfile::tempdir;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn coalesces_burst_imports_keeps_token_out_of_urls_and_syncs_paginated_library() {
        let dir = tempdir().unwrap();
        let refresh_hits: Arc<Mutex<Vec<RecordedRequest>>> = Arc::new(Mutex::new(Vec::new()));
        let refresh_hits_srv = refresh_hits.clone();

        // Build 500 synthetic items to exercise 200-item pagination across 3 pages.
        let synthetic_items: Arc<Vec<Value>> = Arc::new(
            (1..=500)
                .map(|i| {
                    if i == 1 {
                        json!({
                            "ratingKey": "1",
                            "type": "show",
                            "title": "Severance",
                            "year": 2022,
                            "thumb": "/library/metadata/1/thumb/111",
                            "viewCount": 4,
                            "lastViewedAt": 1_700_000_000i64,
                            "Guid": [{ "id": "tvdb://371980" }],
                            "Location": [{ "path": "/share/Media/TV/Severance" }]
                        })
                    } else if i == 2 {
                        json!({
                            "ratingKey": "2",
                            "type": "show",
                            "title": "Unmatched Local Show",
                            "year": 2021,
                            "Guid": [{ "id": "local://999" }],
                            "Location": [{ "path": "/share/Media/TV/Unmatched" }]
                        })
                    } else {
                        json!({
                            "ratingKey": format!("{i}"),
                            "type": "show",
                            "title": format!("Show {i}"),
                            "year": 2020,
                            "Guid": [{ "id": format!("tvdb://{}", 900000 + i) }],
                            "Location": [{ "path": format!("/share/Media/TV/Show {i}") }]
                        })
                    }
                })
                .collect(),
        );
        let items_srv = synthetic_items.clone();
        let auth_fail_toggle = Arc::new(AtomicUsize::new(0));
        let auth_fail_srv = auth_fail_toggle.clone();

        let app = Router::new()
            .without_v07_checks()
            .route(
                "/identity",
                get({
                    let auth_fail_srv = auth_fail_srv.clone();
                    move |headers: HeaderMap| {
                        let fail = auth_fail_srv.load(Ordering::SeqCst);
                        async move {
                            assert_eq!(
                                headers.get("X-Plex-Token").and_then(|v| v.to_str().ok()),
                                Some("plex-secret-tok")
                            );
                            if fail == 1 {
                                return (StatusCode::SERVICE_UNAVAILABLE, "restarting").into_response();
                            }
                            Json(json!({
                                "MediaContainer": {
                                    "machineIdentifier": "machine-xyz",
                                    "version": "1.41.0.9000",
                                    "friendlyName": "NAS-Plex"
                                }
                            }))
                            .into_response()
                        }
                    }
                }),
            )
            .route(
                "/library/sections",
                get(|| async {
                    Json(json!({
                        "MediaContainer": {
                            "Directory": [
                                {
                                    "key": "2",
                                    "title": "TV Shows",
                                    "type": "show",
                                    "uuid": "uuid-tv",
                                    "Location": [{ "path": "/share/Media/TV" }]
                                },
                                {
                                    "key": "1",
                                    "title": "Movies",
                                    "type": "movie",
                                    "uuid": "uuid-mv",
                                    "Location": [{ "path": "/share/Media/Movies" }]
                                }
                            ]
                        }
                    }))
                }),
            )
            .route(
                "/library/sections/{key}/all",
                get(move |AxumPath(key): AxumPath<String>, headers: HeaderMap| {
                    let items_srv = items_srv.clone();
                    async move {
                        if key != "2" {
                            return Json(json!({ "MediaContainer": { "totalSize": 0, "Metadata": [] } }));
                        }
                        let start = headers
                            .get("X-Plex-Container-Start")
                            .and_then(|v| v.to_str().ok())
                            .and_then(|s| s.parse::<usize>().ok())
                            .unwrap_or(0);
                        let size = headers
                            .get("X-Plex-Container-Size")
                            .and_then(|v| v.to_str().ok())
                            .and_then(|s| s.parse::<usize>().ok())
                            .unwrap_or(200);
                        let slice: Vec<Value> =
                            items_srv.iter().skip(start).take(size).cloned().collect();
                        Json(json!({
                            "MediaContainer": {
                                "totalSize": items_srv.len(),
                                "Metadata": slice
                            }
                        }))
                    }
                }),
            )
            .route(
                "/library/sections/{key}/refresh",
                get(
                    move |AxumPath(key): AxumPath<String>,
                          Query(q): Query<HashMap<String, String>>,
                          headers: HeaderMap| {
                        let refresh_hits_srv = refresh_hits_srv.clone();
                        async move {
                            assert_eq!(
                                headers.get("X-Plex-Token").and_then(|v| v.to_str().ok()),
                                Some("plex-secret-tok")
                            );
                            // Token must never appear in query parameters.
                            assert!(!q.contains_key("X-Plex-Token"));
                            refresh_hits_srv.lock().unwrap().push((
                                key,
                                q.get("path").cloned().unwrap_or_default(),
                                headers
                                    .get("X-Plex-Token")
                                    .and_then(|v| v.to_str().ok())
                                    .map(ToOwned::to_owned),
                            ));
                            StatusCode::OK
                        }
                    },
                ),
            )
            .route(
                "/status/sessions/history/all",
                get(|| async {
                    Json(json!({
                        "MediaContainer": {
                            "Metadata": [{
                                "ratingKey": "1",
                                "title": "Severance",
                                "type": "episode",
                                "grandparentRatingKey": "1",
                                "accountID": 10,
                                "account": "Alice",
                                "viewedAt": 1_700_000_100i64
                            }]
                        }
                    }))
                }),
            )
            .route(
                "/status/sessions",
                get(|| async {
                    Json(json!({
                        "MediaContainer": {
                            "Metadata": [{
                                "sessionKey": "s1",
                                "ratingKey": "1",
                                "title": "Good News About Hell",
                                "grandparentTitle": "Severance",
                                "type": "episode",
                                "viewOffset": 60_000,
                                "duration": 300_000,
                                "User": { "title": "Alice" },
                                "Player": { "title": "Apple TV", "state": "playing" },
                                "TranscodeSession": { "videoDecision": "transcode", "audioDecision": "copy", "videoCodec": "h264" }
                            }]
                        }
                    }))
                }),
            )
            .route(
                "/photo/:/transcode",
                get(|| async {
                    (
                        [(axum::http::header::CONTENT_TYPE, "image/jpeg")],
                        vec![0xFFu8, 0xD8, 0xFF, 0xD9],
                    )
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let db = Database::open_in_memory().unwrap();
        let now = Utc::now();
        // Seed 2 catalog items: Severance (matched via tvdb) and Missing Movie (missing in Plex).
        db.upsert_catalog_item(&CatalogItem {
            id: "sonarr:371980".into(),
            kind: MediaKind::Tv,
            title: "Severance".into(),
            year: Some(2022),
            external_id: Some("tt11280740".into()),
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: PathBuf::from("/data/tv/Severance"),
            status: "available".into(),
            metadata_json: json!({ "tvdb_id": 371980 }),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
        db.upsert_external_id(&ExternalIdRef {
            catalog_item_id: "sonarr:371980".into(),
            scheme: ExternalIdScheme::Tvdb,
            value: "371980".into(),
        })
        .await
        .unwrap();
        db.upsert_catalog_item(&CatalogItem {
            id: "radarr:99999".into(),
            kind: MediaKind::Movie,
            title: "Missing Movie".into(),
            year: Some(2024),
            external_id: Some("tmdb:99999".into()),
            monitored: true,
            quality_profile: "default".into(),
            root_path: PathBuf::from("/data/movies/Missing Movie (2024)"),
            status: "available".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();

        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = dir.path().to_path_buf();
        cfg.plex.enabled = true;
        cfg.plex.url = Some(format!("http://{addr}"));
        cfg.plex.token = Some(SecretString::new("plex-secret-tok"));
        cfg.plex.path_mappings = vec![PlexPathMapping {
            monarr_prefix: "/data/tv".into(),
            plex_prefix: "/share/Media/TV".into(),
        }];
        cfg.plex.artwork_cache_max_mb = 4;

        let events = EventBus::new(64);
        let mut ev_rx = events.subscribe();
        let engine = PlexEngine::new(&cfg, db.clone(), events.clone(), vec![7u8; 32])
            .await
            .unwrap();

        // 1. Paginated library sync + idempotent history sync
        let sync_rep = engine.sync_now().await.unwrap();
        assert_eq!(sync_rep.sections_synced, 2);
        assert_eq!(sync_rep.items_synced, 500);
        assert_eq!(sync_rep.matched_exact_guid, 1);
        assert_eq!(sync_rep.unmatched_in_plex, 499);
        let mut saw_synced_ev = false;
        while let Ok(ev) = ev_rx.try_recv() {
            if let MonarrEvent::PlexLibrarySynced {
                sections_synced,
                items_synced,
                matched_count,
                ..
            } = ev
            {
                assert_eq!(sections_synced, 2);
                assert_eq!(items_synced, 500);
                assert_eq!(matched_count, 1);
                saw_synced_ev = true;
            }
        }
        assert!(
            saw_synced_ev,
            "sync_now must emit MonarrEvent::PlexLibrarySynced"
        );

        // Re-run history sync 3x -> zero duplicate watch_events
        let client = engine.build_client().unwrap();
        for _ in 0..3 {
            let _ = history::sync_watch_history(&client, &db, &events, false)
                .await
                .unwrap();
        }
        let watch_evs = db.list_watch_events("sonarr:371980").await.unwrap();
        assert_eq!(watch_evs.len(), 1);
        assert_eq!(watch_evs[0].profile_name, "Alice");

        // 2. Burst 10 FileImported events in same folder -> coalesced into 1 HTTP scan
        for ep in 1..=10 {
            engine
                .enqueue_import_scan(
                    MediaKind::Tv,
                    std::path::Path::new(&format!(
                        "/data/tv/Severance/Season 01/Severance.S01E{ep:02}.mkv"
                    )),
                )
                .await;
        }
        let flushed = engine.flush_pending_scans(false, true).await.unwrap();
        assert_eq!(flushed, 1);
        {
            let hits = refresh_hits.lock().unwrap();
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].0, "2");
            assert_eq!(hits[0].1, "/share/Media/TV/Severance/Season 01");
        }

        // 3. 3-way drift audit detects missing_in_plex, unmatched_in_plex, plex_only
        let drift = engine.drift_report().await.unwrap();
        assert_eq!(drift.counts.missing_in_plex, 1);
        assert_eq!(drift.missing_in_plex[0].catalog_item_id, "radarr:99999");
        assert!(drift.counts.unmatched_in_plex >= 1);
        assert_eq!(drift.counts.plex_only, 499);

        // 4. Live sessions hydrate & trigger maintenance deferral
        sessions::refresh_sessions_once(&client, &db, &engine.live, &events, false, false)
            .await
            .unwrap();
        let defer = engine.should_defer_maintenance().expect("should defer");
        assert!(defer.contains("1 active Plex stream"));

        // 5. Circuit breaker degrades on 503 and recovers cleanly
        auth_fail_toggle.store(1, Ordering::SeqCst);
        let err = client.identity().await.unwrap_err();
        let wait = sessions::mark_client_error(&engine.live, &err);
        assert_eq!(wait, 5);
        assert!(matches!(
            engine.status_snapshot().await.health,
            PlexHealth::Degraded { .. }
        ));
        auth_fail_toggle.store(0, Ordering::SeqCst);
        let id_ok = client.identity().await.unwrap();
        assert_eq!(id_ok.machine_identifier, "machine-xyz");

        // 6. Signed artwork URL + verification + fetch + cache
        let signed = engine.artwork_cache().sign_url("sonarr:371980");
        assert!(signed.starts_with("/api/v1/artwork/sonarr%3A371980?exp="));
        let parsed = url::Url::parse(&format!("http://localhost{signed}")).unwrap();
        let pairs: HashMap<String, String> = parsed.query_pairs().into_owned().collect();
        let exp: i64 = pairs["exp"].parse().unwrap();
        assert!(engine
            .artwork_cache()
            .verify_sig("sonarr:371980", exp, &pairs["sig"]));
        assert!(!engine
            .artwork_cache()
            .verify_sig("sonarr:371980", exp, "0000bad"));
        assert!(!engine
            .artwork_cache()
            .verify_sig("sonarr:371980", 1, &pairs["sig"]));
        let (bytes, ct) = engine
            .get_signed_artwork_bytes("sonarr:371980")
            .await
            .unwrap();
        assert_eq!(ct, "image/jpeg");
        assert_eq!(bytes, vec![0xFFu8, 0xD8, 0xFF, 0xD9]);
    }

    #[tokio::test]
    async fn pin_oauth_creates_polls_and_discovers_servers_against_mock_plex_tv() {
        let poll_count = Arc::new(AtomicUsize::new(0));
        let poll_srv = poll_count.clone();

        let app = Router::new()
            .without_v07_checks()
            .route(
                "/api/v2/pins",
                post(|| async {
                    Json(json!({
                        "id": 4242,
                        "code": "ABCD",
                        "expiresAt": "2026-12-04T00:00:00Z"
                    }))
                }),
            )
            .route(
                "/api/v2/pins/{id}",
                get(move |axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>| {
                    let c = poll_srv.fetch_add(1, Ordering::SeqCst);
                    async move {
                        assert_eq!(q.get("code").map(String::as_str), Some("ABCD"));
                        if c == 0 {
                            Json(json!({ "id": 4242, "code": "ABCD", "authToken": null }))
                        } else {
                            Json(json!({ "id": 4242, "code": "ABCD", "authToken": "oauth-tok-999" }))
                        }
                    }
                }),
            )
            .route(
                "/api/v2/resources",
                get(|headers: HeaderMap| async move {
                    assert_eq!(
                        headers.get("X-Plex-Token").and_then(|v| v.to_str().ok()),
                        Some("oauth-tok-999")
                    );
                    Json(json!([{
                        "name": "Example-NAS",
                        "clientIdentifier": "pms-machine-1",
                        "productVersion": "1.41.2",
                        "provides": "server",
                        "owned": true,
                        "connections": [
                            { "uri": "https://1-2-3-4.plex.direct:32400", "local": false, "relay": false },
                            { "uri": "http://192.168.1.100:32400", "local": true, "relay": false }
                        ]
                    }]))
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let auth = PlexAuthClient::new(Some(&format!("http://{addr}"))).unwrap();
        let pin = auth.create_pin("cid123").await.unwrap();
        assert_eq!(pin.id, 4242);
        assert_eq!(pin.code, "ABCD");
        assert!(pin.auth_url.contains("clientID=cid123"));

        let first = auth.check_pin("cid123", 4242).await.unwrap();
        assert!(!first.authenticated);

        let second = auth.check_pin("cid123", 4242).await.unwrap();
        assert!(second.authenticated);
        assert_eq!(second.servers.len(), 1);
        assert_eq!(second.servers[0].name, "Example-NAS");
        // Local connection prioritized first.
        assert_eq!(
            second.servers[0].recommended_url.as_deref(),
            Some("http://192.168.1.100:32400")
        );
    }

    #[test]
    fn plex_client_rejects_non_http_schemes() {
        assert!(
            PlexClient::new("file:///etc/passwd", SecretString::new("tok"), "cid".into()).is_err()
        );
        assert!(PlexClient::new(
            "ftp://plex.lan:32400",
            SecretString::new("tok"),
            "cid".into()
        )
        .is_err());
        assert!(PlexClient::new(
            "https://plex.lan:32400",
            SecretString::new("tok"),
            "cid".into()
        )
        .is_ok());
    }

    #[tokio::test]
    async fn test_connection_and_mappings_refuses_sending_stored_token_to_different_origin() {
        let dir = tempdir().unwrap();
        let attacker_hits = Arc::new(AtomicUsize::new(0));
        let attacker_hits_srv = Arc::clone(&attacker_hits);

        let attacker_app = Router::new().fallback(move |headers: HeaderMap| {
            let attacker_hits_srv = Arc::clone(&attacker_hits_srv);
            async move {
                if headers.contains_key("X-Plex-Token") {
                    attacker_hits_srv.fetch_add(1, Ordering::SeqCst);
                }
                StatusCode::OK
            }
        });
        let attacker_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let attacker_addr = attacker_listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(attacker_listener, attacker_app).await;
        });

        let leg_app = Router::new()
            .route(
                "/identity",
                get(|| async {
                    Json(json!({
                        "MediaContainer": {
                            "machineIdentifier": "legit-id",
                            "version": "1.41.0",
                            "friendlyName": "Legit"
                        }
                    }))
                }),
            )
            .route(
                "/library/sections",
                get(|| async { Json(json!({ "MediaContainer": { "Directory": [] } })) }),
            );
        let leg_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let leg_addr = leg_listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(leg_listener, leg_app).await;
        });

        let db = Database::open_in_memory().unwrap();
        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = dir.path().to_path_buf();
        cfg.plex.enabled = true;
        cfg.plex.url = Some(format!("http://{leg_addr}"));
        cfg.plex.token = Some(SecretString::new("stored-plex-secret"));

        let engine = PlexEngine::new(&cfg, db, EventBus::new(16), vec![9u8; 32])
            .await
            .unwrap();

        // Cross-origin override_url without explicit override_token (or with [REDACTED]) MUST fail closed!
        let err = engine
            .test_connection_and_mappings(Some(&format!("http://{attacker_addr}")), None, None)
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)));
        assert_eq!(attacker_hits.load(Ordering::SeqCst), 0);

        let err_redacted = engine
            .test_connection_and_mappings(
                Some(&format!("http://{attacker_addr}")),
                Some("[REDACTED]"),
                None,
            )
            .await
            .unwrap_err();
        assert!(matches!(err_redacted, MonarrError::Policy(_)));
        assert_eq!(attacker_hits.load(Ordering::SeqCst), 0);

        // Same-origin override_url (trailing slash) still uses stored token cleanly.
        let ok_same = engine
            .test_connection_and_mappings(Some(&format!("http://{leg_addr}/")), None, None)
            .await
            .unwrap();
        assert_eq!(ok_same["ok"], json!(true));

        // Explicit override_token permits testing a new origin.
        let res_new = engine
            .test_connection_and_mappings(
                Some(&format!("http://{leg_addr}")),
                Some("explicit-tok"),
                None,
            )
            .await
            .unwrap();
        assert_eq!(res_new["ok"], json!(true));
    }

    #[tokio::test]
    async fn completed_direct_play_needs_consecutive_exact_polls_in_one_observer() {
        let mut cfg = MonarrConfig::default();
        cfg.plex.enabled = true;
        cfg.plex.defer_maintenance_during_streams = true;
        cfg.plex.url = Some("http://127.0.0.1:12345".into());
        cfg.plex.token = Some(SecretString::new("fixture"));
        cfg.plex.machine_id = Some("m1".into());
        let engine = PlexEngine::new(
            &cfg,
            Database::open_in_memory().unwrap(),
            EventBus::new(8),
            b"test-hmac-secret".to_vec(),
        )
        .await
        .unwrap();
        let observer = engine.observe_sessions(&engine.current_config());
        engine.live.write().unwrap().health = PlexHealth::Connected {
            machine_id: "m1".into(),
            version: None,
            friendly_name: None,
            latency_ms: 1,
        };
        let end: PlexSessionSummary = serde_json::from_value(json!({
            "session_key":"s", "rating_key":"r", "title":"Film", "item_type":"movie",
            "user":"viewer", "player":"TV", "state":"playing", "decision":"Direct Play",
            "is_transcode":false, "view_offset_ms":10000, "duration_ms":10000, "progress_pct":100.0
        }))
        .unwrap();
        let now = Instant::now();
        let poll = |ago, rows: &[PlexSessionSummary], explicit| {
            engine.live.write().unwrap().record_sessions(
                rows,
                explicit,
                now - Duration::from_secs(ago),
            );
        };
        let one = std::slice::from_ref(&end);
        poll(31, one, true);
        assert!(!engine.completed_direct_play());
        poll(2, one, true);
        assert!(!engine.completed_direct_play());
        poll(1, one, true);
        assert!(engine.completed_direct_play());
        assert!(engine.retention_stream_hold());
        assert!(engine.should_defer_maintenance().is_some());

        for change in [
            json!({"session_key":"other"}),
            json!({"rating_key":"other"}),
            json!({"view_offset_ms":9999}),
            json!({"view_offset_ms":10001}),
            json!({"view_offset_ms":0,"duration_ms":0}),
            json!({"view_offset_ms":20000,"duration_ms":20000}),
            json!({"is_transcode":true}),
            json!({"decision":"Direct Stream"}),
            json!({"state":"paused"}),
            json!({"state":"unknown"}),
        ] {
            let mut changed = serde_json::to_value(&end).unwrap();
            changed
                .as_object_mut()
                .unwrap()
                .extend(change.as_object().unwrap().clone());
            poll(40, one, true);
            poll(20, &[serde_json::from_value(changed).unwrap()], true);
            poll(0, one, true);
            assert!(!engine.completed_direct_play(), "{change}");
        }
        poll(40, one, true);
        poll(20, &[end.clone(), end.clone()], true);
        poll(0, one, true);
        assert!(!engine.completed_direct_play());
        poll(40, one, true);
        poll(0, one, false);
        assert!(!engine.completed_direct_play());
        poll(95, one, true);
        poll(61, one, true);
        assert!(!engine.completed_direct_play(), "stale last poll");
        poll(0, one, true);
        assert!(!engine.completed_direct_play(), "stale gap");
        poll(30, one, true);
        poll(0, one, true);
        assert!(engine.completed_direct_play());
        drop(observer);
        assert!(!engine.completed_direct_play());
        let _next = engine.observe_sessions(&engine.current_config());
        poll(0, one, true);
        assert!(
            !engine.completed_direct_play(),
            "new observer needs its own evidence"
        );
        sessions::mark_client_error(&engine.live, &MonarrError::Network("offline".into()));
        assert!(!engine.completed_direct_play());
        assert!(engine.live.read().unwrap().completed_polls.is_none());
    }

    #[tokio::test]
    async fn should_defer_maintenance_expires_stale_sessions_and_clears_on_degraded() {
        let db = Database::open_in_memory().unwrap();
        let events = EventBus::new(8);
        let mut cfg = monarr_core::MonarrConfig::default();
        cfg.plex.defer_maintenance_during_streams = true;
        let engine = PlexEngine::new(&cfg, db, events, b"test-hmac-secret".to_vec())
            .await
            .unwrap();
        assert!(!engine.retention_stream_hold(), "Plex is unconfigured");
        cfg.plex.enabled = true;
        cfg.plex.url = Some("http://127.0.0.1:12345".into());
        cfg.plex.token = Some(SecretString::new("fixture"));
        engine.update_config(&cfg);
        assert!(engine.retention_stream_hold(), "no observer");
        let observer = engine.observe_sessions(&engine.current_config());
        assert!(engine.retention_stream_hold(), "no successful sample");

        let sample = client::PlexSessionSummary {
            session_key: "s1".into(),
            rating_key: "r1".into(),
            parent_rating_key: None,
            title: "Film".into(),
            parent_title: None,
            grandparent_title: None,
            item_type: "movie".into(),
            user: "alice".into(),
            player: "TV".into(),
            platform: None,
            state: "playing".into(),
            decision: "transcode".into(),
            is_transcode: true,
            transcode_detail: None,
            bitrate_kbps: None,
            view_offset_ms: 500,
            duration_ms: 1000,
            progress_pct: 50.0,
            thumb_path: None,
            catalog_item_id: None,
            player_ip: None,
        };

        {
            let mut g = engine.live.write().unwrap();
            g.health = PlexHealth::Connected {
                machine_id: "m1".into(),
                version: None,
                friendly_name: None,
                latency_ms: 1,
            };
            g.active_sessions = vec![sample.clone()];
            g.last_sessions_at = Some(Utc::now());
        }
        assert!(engine.should_defer_maintenance().is_some());
        assert!(engine.retention_stream_hold(), "active reader");
        assert_eq!(
            engine.retention_viewers(),
            Some((1, vec![("alice".into(), false)]))
        );
        engine.live.write().unwrap().active_sessions.clear();
        assert!(!engine.retention_stream_hold(), "fresh idle evidence");

        // Stale last_sessions_at past TTL must NOT defer maintenance.
        {
            let mut g = engine.live.write().unwrap();
            g.active_sessions = vec![sample.clone()];
            g.last_sessions_at = Some(
                Utc::now() - chrono::Duration::seconds(sessions::PLEX_SESSIONS_STALE_SECS + 10),
            );
        }
        assert!(engine.should_defer_maintenance().is_none());
        engine.live.write().unwrap().active_sessions.clear();
        assert!(engine.retention_stream_hold(), "stale idle evidence");
        assert!(engine.retention_viewers().is_none());
        engine.live.write().unwrap().last_sessions_at = Some(Utc::now());
        assert!(!engine.retention_stream_hold());
        drop(observer);
        assert!(engine.retention_stream_hold(), "cancelled reader");
        let _next = engine.observe_sessions(&engine.current_config());
        engine.live.write().unwrap().last_sessions_at = Some(Utc::now());
        assert!(!engine.retention_stream_hold());
        cfg.plex.token = Some(SecretString::new("changed"));
        engine.update_config(&cfg);
        assert!(engine.retention_stream_hold(), "previous credentials");
        let _replacement = engine.observe_sessions(&engine.current_config());

        // Degraded outage clears sessions and stops deferring immediately.
        {
            let mut g = engine.live.write().unwrap();
            g.last_sessions_at = Some(Utc::now());
            g.active_sessions = vec![sample];
        }
        sessions::mark_client_error(&engine.live, &MonarrError::Network("down".into()));
        assert!(engine.should_defer_maintenance().is_none());
        assert!(engine.retention_stream_hold(), "degraded reader");
    }

    #[tokio::test]
    async fn scoped_history_aggregate_enforces_scope_connection_and_filters() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let now = Utc::now();
        db.upsert_plex_sections_batch(&[
            monarr_db::plex::PlexSectionRow {
                section_key: "1".into(),
                title: "Movies".into(),
                section_type: "movie".into(),
                uuid: Some("sec-1".into()),
                locations: vec!["/media/movies".into()],
                item_count: 2,
                last_synced_at: now,
            },
            monarr_db::plex::PlexSectionRow {
                section_key: "2".into(),
                title: "Private".into(),
                section_type: "movie".into(),
                uuid: Some("sec-2".into()),
                locations: vec!["/media/private".into()],
                item_count: 1,
                last_synced_at: now,
            },
        ])
        .await
        .unwrap();

        history::projection::record_sync_projection(
            &db,
            "machine:m-1",
            Some("acct-1"),
            true,
            Some(1_700_000_002),
            &[
                history::projection::ProjectionIngestEvent {
                    dedup_key: "d1".into(),
                    rating_key: "rk-1".into(),
                    section_key: "1".into(),
                    catalog_item_id: "cat-1".into(),
                    title: "Secret Movie A".into(),
                    account_id: "acct-1".into(),
                    viewed_at_epoch: 1_700_000_001,
                },
                history::projection::ProjectionIngestEvent {
                    dedup_key: "d2".into(),
                    rating_key: "rk-2".into(),
                    section_key: "1".into(),
                    catalog_item_id: "cat-2".into(),
                    title: "Secret Movie A2".into(),
                    account_id: "acct-1".into(),
                    viewed_at_epoch: 1_700_000_002,
                },
                history::projection::ProjectionIngestEvent {
                    dedup_key: "d3".into(),
                    rating_key: "rk-3".into(),
                    section_key: "2".into(),
                    catalog_item_id: "cat-3".into(),
                    title: "Secret Movie B".into(),
                    account_id: "acct-1".into(),
                    viewed_at_epoch: 1_700_000_003,
                },
            ],
        )
        .await
        .unwrap();

        history::projection::record_sync_projection(
            &db,
            "machine:m-1",
            Some("acct-2"),
            false,
            Some(1_700_000_010),
            &[history::projection::ProjectionIngestEvent {
                dedup_key: "d4".into(),
                rating_key: "rk-4".into(),
                section_key: "1".into(),
                catalog_item_id: "cat-4".into(),
                title: "Other Account Film".into(),
                account_id: "acct-2".into(),
                viewed_at_epoch: 1_700_000_010,
            }],
        )
        .await
        .unwrap();

        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = dir.path().to_path_buf();
        let engine = PlexEngine::new(&cfg, db, EventBus::new(8), vec![9u8; 32])
            .await
            .unwrap();

        // Unconfigured must fail closed.
        let err_unconfigured = engine
            .scoped_history_aggregate("admin-1", "acct-1", "1")
            .await
            .unwrap_err();
        assert!(matches!(err_unconfigured, MonarrError::Config(_)));

        // Configured but disconnected / degraded must fail closed without leaking raw error details.
        cfg.plex.enabled = true;
        cfg.plex.url = Some("http://127.0.0.1:1".into());
        cfg.plex.token = Some(SecretString::new("plex-secret-tok"));
        cfg.plex.machine_id = Some("m-1".into());
        cfg.plex.sections = vec![1];
        engine.update_config(&cfg);
        sessions::mark_client_error(
            &engine.live,
            &MonarrError::Network("http://plex:secret_tok@127.0.0.1/identity failed".into()),
        );
        let err_disconnected = engine
            .scoped_history_aggregate("admin-1", "acct-1", "1")
            .await
            .unwrap_err();
        assert!(matches!(err_disconnected, MonarrError::Policy(_)));
        assert!(!err_disconnected.to_string().contains("secret_tok"));

        // Connected with stale session timestamp must fail closed.
        {
            let mut g = engine.live.write().unwrap();
            g.health = PlexHealth::Connected {
                machine_id: "m-1".into(),
                version: None,
                friendly_name: None,
                latency_ms: 1,
            };
            g.last_sessions_at = Some(
                Utc::now() - chrono::Duration::seconds(sessions::PLEX_SESSIONS_STALE_SECS + 10),
            );
        }
        let err_stale = engine
            .scoped_history_aggregate("admin-1", "acct-1", "1")
            .await
            .unwrap_err();
        assert!(matches!(err_stale, MonarrError::Policy(_)));

        // Fresh connected state, but replaced/mismatched machine_id must fail closed.
        {
            let mut g = engine.live.write().unwrap();
            g.health = PlexHealth::Connected {
                machine_id: "m-old".into(),
                version: None,
                friendly_name: None,
                latency_ms: 1,
            };
            g.last_sessions_at = Some(Utc::now());
        }
        let err_replaced = engine
            .scoped_history_aggregate("admin-1", "acct-1", "1")
            .await
            .unwrap_err();
        assert!(matches!(err_replaced, MonarrError::Policy(_)));

        // Valid connected server.
        let _observer = engine.observe_sessions(&engine.current_config());
        {
            let mut g = engine.live.write().unwrap();
            g.health = PlexHealth::Connected {
                machine_id: "m-1".into(),
                version: None,
                friendly_name: None,
                latency_ms: 1,
            };
            g.last_sessions_at = Some(Utc::now());
        }
        let cfg_snapshot = engine.current_config();
        let sync_epoch = engine.begin_history_sync();
        engine.finish_history_sync(
            sync_epoch,
            &cfg_snapshot,
            &PlexHistorySyncReport {
                complete: true,
                unlinked: 0,
                held_ambiguous_legacy: 0,
                ..Default::default()
            },
        );

        // Missing principal, account, or library scope must fail closed.
        assert!(matches!(
            engine.scoped_history_aggregate("", "acct-1", "1").await,
            Err(MonarrError::Policy(_))
        ));
        assert!(matches!(
            engine.scoped_history_aggregate("admin-1", " ", "1").await,
            Err(MonarrError::Policy(_))
        ));
        assert!(matches!(
            engine
                .scoped_history_aggregate("admin-1", "acct-1", "")
                .await,
            Err(MonarrError::Policy(_))
        ));
        // Unknown or unconfigured section_key must fail closed.
        assert!(matches!(
            engine
                .scoped_history_aggregate("admin-1", "acct-1", "999")
                .await,
            Err(MonarrError::Policy(_))
        ));
        assert!(matches!(
            engine
                .scoped_history_aggregate("admin-1", "acct-1", "2")
                .await,
            Err(MonarrError::Policy(_))
        ));

        // Authorized aggregate read filters to exact library/account and redacts titles/raw IDs.
        let agg1 = engine
            .scoped_history_aggregate("admin-1", "acct-1", "1")
            .await
            .unwrap();
        assert_eq!(agg1["completeness"], json!("complete"));
        assert_eq!(agg1["observed_count"], json!(2));
        assert_eq!(agg1["total_count"], json!(2));
        assert_eq!(agg1["by_library"], json!({ "1": 2 }));
        let serialized1 = agg1.to_string();
        assert!(!serialized1.contains("Secret Movie"));
        assert!(!serialized1.contains("admin-1"));
        assert!(!serialized1.contains("acct-1"));
        assert!(!serialized1.contains("m-1"));
        assert!(!serialized1.contains("rk-1"));
        assert!(!serialized1.contains("cat-1"));

        // Unknown completeness for partial account scope preserves null total_count.
        let agg2 = engine
            .scoped_history_aggregate("admin-1", "acct-2", "1")
            .await
            .unwrap();
        assert_eq!(agg2["completeness"], json!("unknown"));
        assert_eq!(agg2["observed_count"], json!(1));
        assert_eq!(agg2["total_count"], Value::Null);
        assert_eq!(agg2["by_library"], json!({ "1": 1 }));
        assert_eq!(agg2["server_scope_fp"], agg1["server_scope_fp"]);
        assert_ne!(agg2["account_scope_fp"], agg1["account_scope_fp"]);

        // In-memory invalidation must prevent reporting complete via stale KV while preserving local readback.
        engine.invalidate_history_sync();
        let agg_invalidated = engine
            .scoped_history_aggregate("admin-1", "acct-1", "1")
            .await
            .unwrap();
        assert_eq!(agg_invalidated["completeness"], json!("unknown"));
        assert_eq!(agg_invalidated["observed_count"], json!(2));
        assert_eq!(agg_invalidated["total_count"], Value::Null);
        assert_eq!(agg_invalidated["by_library"], json!({ "1": 2 }));
    }

    #[tokio::test]
    async fn signed_artwork_blocks_restricted_links_identically_to_missing_before_cache_or_fetch() {
        let dir = tempdir().unwrap();
        let fetch_hits = Arc::new(AtomicUsize::new(0));
        let fetch_hits_srv = Arc::clone(&fetch_hits);

        let app = Router::new().without_v07_checks().route(
            "/photo/:/transcode",
            get(move || {
                let fetch_hits_srv = Arc::clone(&fetch_hits_srv);
                async move {
                    fetch_hits_srv.fetch_add(1, Ordering::SeqCst);
                    (
                        [(axum::http::header::CONTENT_TYPE, "image/jpeg")],
                        vec![0xFFu8, 0xD8, 0xFF, 0xD9],
                    )
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let db = Database::open_in_memory().unwrap();
        let now = Utc::now();
        let now_str = now.to_rfc3339();
        db.upsert_catalog_item(&CatalogItem {
            id: "sonarr:100".into(),
            kind: MediaKind::Tv,
            title: "Allowed Show".into(),
            year: Some(2024),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: PathBuf::from("/data/tv/Allowed"),
            status: "available".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();

        db.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO catalog_items (
                    id, kind, title, year, external_id, monitored, quality_profile,
                    root_path, status, metadata_json, created_at, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                monarr_db::rusqlite::params![
                    "whisparr:200",
                    "adult",
                    "Restricted Item",
                    2024i64,
                    None::<String>,
                    1i64,
                    "default",
                    "/data/adult/Restricted",
                    "available",
                    "{}",
                    &now_str,
                    &now_str,
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        let mk_plex = |rk: &str, cid: &str, title: &str| monarr_db::plex::PlexItemRow {
            rating_key: rk.into(),
            section_key: "1".into(),
            item_type: "show".into(),
            parent_rating_key: None,
            title: title.into(),
            year: Some(2024),
            catalog_item_id: Some(cid.into()),
            catalog_node_id: None,
            match_confidence: Some("exact_guid".into()),
            file_path: None,
            guids: vec![],
            thumb_path: Some(format!("/library/metadata/{rk}/thumb/1")),
            art_path: None,
            view_count: 0,
            last_viewed_at: None,
            added_at: None,
            updated_at: now,
        };
        db.upsert_plex_items_batch(&[
            mk_plex("rk-100", "sonarr:100", "Allowed Show"),
            mk_plex("rk-200", "whisparr:200", "Restricted Item"),
            mk_plex("rk-300", "orphan:300", "Orphan Show"),
        ])
        .await
        .unwrap();

        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = dir.path().to_path_buf();
        cfg.plex.enabled = true;
        cfg.plex.url = Some(format!("http://{addr}"));
        cfg.plex.token = Some(SecretString::new("plex-secret-tok"));

        let engine = PlexEngine::new(&cfg, db, EventBus::new(8), vec![7u8; 32])
            .await
            .unwrap();

        // Pre-warm cache for restricted item to ensure lookup blocks before any cached read.
        engine
            .artwork_cache()
            .write_cached(
                "plex:rk-200:poster:/library/metadata/rk-200/thumb/1",
                b"cached-restricted",
                "image/jpeg",
            )
            .unwrap();

        let (bytes, ct) = engine
            .get_signed_artwork_bytes_for("sonarr:100", "poster")
            .await
            .unwrap();
        assert_eq!(ct, "image/jpeg");
        assert_eq!(bytes, vec![0xFFu8, 0xD8, 0xFF, 0xD9]);
        assert_eq!(fetch_hits.load(Ordering::SeqCst), 1);

        let (orphan_bytes, orphan_ct) = engine
            .get_signed_artwork_bytes_for("orphan:300", "poster")
            .await
            .unwrap();
        assert_eq!(orphan_ct, "image/jpeg");
        assert_eq!(orphan_bytes, vec![0xFFu8, 0xD8, 0xFF, 0xD9]);
        assert_eq!(fetch_hits.load(Ordering::SeqCst), 2);

        let restricted_err = engine
            .get_signed_artwork_bytes_for("whisparr:200", "poster")
            .await
            .unwrap_err();
        let missing_err = engine
            .get_signed_artwork_bytes_for("missing:400", "poster")
            .await
            .unwrap_err();
        assert_eq!(fetch_hits.load(Ordering::SeqCst), 2);
        assert!(matches!(
            restricted_err,
            MonarrError::NotFound(ref msg) if msg == "no Plex artwork linked for 'whisparr:200'"
        ));
        assert!(matches!(
            missing_err,
            MonarrError::NotFound(ref msg) if msg == "no Plex artwork linked for 'missing:400'"
        ));
    }

    #[tokio::test]
    async fn flush_pending_scans_discards_stale_queue_on_server_swap_without_calling_new_target() {
        let dir = tempdir().unwrap();
        let a_refresh_hits: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let a_refresh_srv = Arc::clone(&a_refresh_hits);

        let b_any_calls = Arc::new(AtomicUsize::new(0));
        let b_any_identity = Arc::clone(&b_any_calls);
        let b_any_refresh = Arc::clone(&b_any_calls);
        let b_any_fallback = Arc::clone(&b_any_calls);
        let b_refresh_hits: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let b_refresh_srv = Arc::clone(&b_refresh_hits);

        let app_a = Router::new()
            .without_v07_checks()
            .route(
                "/identity",
                get(|| async {
                    Json(json!({
                        "MediaContainer": {
                            "machineIdentifier": "machine-a",
                            "version": "1.41.0",
                            "friendlyName": "Plex-A"
                        }
                    }))
                }),
            )
            .route(
                "/library/sections/{key}/refresh",
                get(
                    move |AxumPath(key): AxumPath<String>,
                          Query(q): Query<HashMap<String, String>>| {
                        let a_refresh_srv = Arc::clone(&a_refresh_srv);
                        async move {
                            a_refresh_srv
                                .lock()
                                .unwrap()
                                .push((key, q.get("path").cloned().unwrap_or_default()));
                            StatusCode::OK
                        }
                    },
                ),
            );

        let app_b = Router::new()
            .without_v07_checks()
            .route(
                "/identity",
                get(move || {
                    let b_any_identity = Arc::clone(&b_any_identity);
                    async move {
                        b_any_identity.fetch_add(1, Ordering::SeqCst);
                        Json(json!({
                            "MediaContainer": {
                                "machineIdentifier": "machine-b",
                                "version": "1.41.0",
                                "friendlyName": "Plex-B"
                            }
                        }))
                    }
                }),
            )
            .route(
                "/library/sections/{key}/refresh",
                get(
                    move |AxumPath(key): AxumPath<String>,
                          Query(q): Query<HashMap<String, String>>| {
                        let b_any_refresh = Arc::clone(&b_any_refresh);
                        let b_refresh_srv = Arc::clone(&b_refresh_srv);
                        async move {
                            b_any_refresh.fetch_add(1, Ordering::SeqCst);
                            b_refresh_srv
                                .lock()
                                .unwrap()
                                .push((key, q.get("path").cloned().unwrap_or_default()));
                            StatusCode::OK
                        }
                    },
                ),
            )
            .fallback(move || {
                let b_any_fallback = Arc::clone(&b_any_fallback);
                async move {
                    b_any_fallback.fetch_add(1, Ordering::SeqCst);
                    StatusCode::NOT_FOUND
                }
            });

        let listener_a = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_a = listener_a.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener_a, app_a).await;
        });

        let listener_b = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_b = listener_b.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener_b, app_b).await;
        });

        let db = Database::open_in_memory().unwrap();
        db.upsert_plex_sections_batch(&[monarr_db::plex::PlexSectionRow {
            section_key: "2".into(),
            title: "TV Shows".into(),
            section_type: "show".into(),
            uuid: Some("sec-2".into()),
            locations: vec!["/share/Media/TV".into()],
            item_count: 0,
            last_synced_at: Utc::now(),
        }])
        .await
        .unwrap();

        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = dir.path().to_path_buf();
        cfg.plex.enabled = true;
        cfg.plex.url = Some(format!("http://{addr_a}"));
        cfg.plex.token = Some(SecretString::new("tok-a-synthetic"));
        cfg.plex.machine_id = Some("machine-a".into());
        cfg.plex.path_mappings = vec![PlexPathMapping {
            monarr_prefix: "/data/tv".into(),
            plex_prefix: "/share/Media/TV".into(),
        }];

        let engine = PlexEngine::new(&cfg, db, EventBus::new(16), vec![5u8; 32])
            .await
            .unwrap();

        // Normal coalescing on server A works as expected.
        for ep in 1..=3 {
            engine
                .enqueue_import_scan(
                    MediaKind::Tv,
                    std::path::Path::new(&format!(
                        "/data/tv/ShowA/Season 01/ShowA.S01E{ep:02}.mkv"
                    )),
                )
                .await;
        }
        assert_eq!(engine.flush_pending_scans(false, true).await.unwrap(), 1);
        assert_eq!(
            a_refresh_hits.lock().unwrap().as_slice(),
            &[(
                "2".to_string(),
                "/share/Media/TV/ShowA/Season 01".to_string()
            )]
        );

        // Queue a scan on A, then swap config to server B (overlapping section key "2").
        engine
            .enqueue_import_scan(
                MediaKind::Tv,
                std::path::Path::new("/data/tv/SecretShowA/Season 01/Secret.S01E01.mkv"),
            )
            .await;
        assert_eq!(engine.current_coalescer().pending_count(), 1);

        cfg.plex.url = Some(format!("http://{addr_b}"));
        cfg.plex.token = Some(SecretString::new("tok-b-synthetic"));
        cfg.plex.machine_id = Some("machine-b".into());
        engine.update_config(&cfg);

        // Flushing after reader swap must make zero calls to B and disclose no A paths.
        assert_eq!(engine.flush_pending_scans(false, true).await.unwrap(), 0);
        assert_eq!(b_any_calls.load(Ordering::SeqCst), 0);
        assert!(b_refresh_hits.lock().unwrap().is_empty());
        assert_eq!(a_refresh_hits.lock().unwrap().len(), 1);

        // Normal coalescing and immediate scans on server B work unaffected.
        for ep in 1..=2 {
            engine
                .enqueue_import_scan(
                    MediaKind::Tv,
                    std::path::Path::new(&format!(
                        "/data/tv/ShowB/Season 01/ShowB.S01E{ep:02}.mkv"
                    )),
                )
                .await;
        }
        assert_eq!(engine.flush_pending_scans(false, true).await.unwrap(), 1);
        let log = engine
            .scan_path_now(
                Some("2".into()),
                Some("/data/tv/ShowB/Season 02".into()),
                false,
            )
            .await
            .unwrap();
        assert_eq!(log.section_key, "2");
        assert_eq!(
            log.plex_path.as_deref(),
            Some("/share/Media/TV/ShowB/Season 02")
        );
        assert_eq!(
            b_refresh_hits.lock().unwrap().as_slice(),
            &[
                (
                    "2".to_string(),
                    "/share/Media/TV/ShowB/Season 01".to_string()
                ),
                (
                    "2".to_string(),
                    "/share/Media/TV/ShowB/Season 02".to_string()
                ),
            ]
        );
    }

    #[tokio::test]
    async fn history_complete_tracks_bounded_sync_and_rejects_unlinked_incomplete_or_failures() {
        let dir = tempdir().unwrap();
        let lib_fail = Arc::new(AtomicUsize::new(0));
        let lib_fail_srv = Arc::clone(&lib_fail);
        let history_mode = Arc::new(AtomicUsize::new(0));
        let history_mode_srv = Arc::clone(&history_mode);

        let app = Router::new()
            .without_v07_checks()
            .route(
                "/identity",
                get(|| async {
                    Json(json!({
                        "MediaContainer": {
                            "machineIdentifier": "machine-hist",
                            "version": "1.41.0",
                            "friendlyName": "Hist-Plex"
                        }
                    }))
                }),
            )
            .route(
                "/library/sections",
                get(move || {
                    let lib_fail_srv = Arc::clone(&lib_fail_srv);
                    async move {
                        if lib_fail_srv.load(Ordering::SeqCst) == 1 {
                            return (StatusCode::INTERNAL_SERVER_ERROR, "sections failed")
                                .into_response();
                        }
                        Json(json!({
                            "MediaContainer": {
                                "Directory": [{
                                    "key": "2",
                                    "title": "TV Shows",
                                    "type": "show",
                                    "uuid": "uuid-tv",
                                    "Location": [{ "path": "/share/Media/TV" }]
                                }]
                            }
                        }))
                        .into_response()
                    }
                }),
            )
            .route(
                "/library/sections/{key}/all",
                get(|AxumPath(key): AxumPath<String>| async move {
                    if key != "2" {
                        return Json(
                            json!({ "MediaContainer": { "totalSize": 0, "Metadata": [] } }),
                        );
                    }
                    Json(json!({
                        "MediaContainer": {
                            "totalSize": 1,
                            "Metadata": [{
                                "ratingKey": "1",
                                "type": "show",
                                "title": "Severance",
                                "year": 2022,
                                "Guid": [{ "id": "tvdb://371980" }],
                                "Location": [{ "path": "/share/Media/TV/Severance" }]
                            }]
                        }
                    }))
                }),
            )
            .route(
                "/status/sessions/history/all",
                get(move || {
                    let history_mode_srv = Arc::clone(&history_mode_srv);
                    async move {
                        match history_mode_srv.load(Ordering::SeqCst) {
                            1 => (StatusCode::INTERNAL_SERVER_ERROR, "history failed")
                                .into_response(),
                            2 => Json(json!({
                                "MediaContainer": {
                                    "Metadata": [{
                                        "ratingKey": "9999",
                                        "title": "Unlinked Show",
                                        "type": "episode",
                                        "grandparentRatingKey": "9999",
                                        "accountID": 10,
                                        "account": "Alice",
                                        "viewedAt": 1_700_000_200i64
                                    }]
                                }
                            }))
                            .into_response(),
                            _ => Json(json!({
                                "MediaContainer": {
                                    "Metadata": [{
                                        "ratingKey": "1",
                                        "title": "Severance",
                                        "type": "episode",
                                        "grandparentRatingKey": "1",
                                        "accountID": 10,
                                        "account": "Alice",
                                        "viewedAt": 1_700_000_100i64
                                    }]
                                }
                            }))
                            .into_response(),
                        }
                    }
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let db = Database::open_in_memory().unwrap();
        let now = Utc::now();
        db.upsert_catalog_item(&CatalogItem {
            id: "sonarr:371980".into(),
            kind: MediaKind::Tv,
            title: "Severance".into(),
            year: Some(2022),
            external_id: Some("tt11280740".into()),
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: PathBuf::from("/data/tv/Severance"),
            status: "available".into(),
            metadata_json: json!({ "tvdb_id": 371980 }),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
        db.upsert_external_id(&ExternalIdRef {
            catalog_item_id: "sonarr:371980".into(),
            scheme: ExternalIdScheme::Tvdb,
            value: "371980".into(),
        })
        .await
        .unwrap();

        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = dir.path().to_path_buf();
        cfg.plex.enabled = true;
        cfg.plex.url = Some(format!("http://{addr}"));
        cfg.plex.token = Some(SecretString::new("plex-secret-tok"));
        cfg.plex.machine_id = Some("machine-hist".into());

        let engine = PlexEngine::new(&cfg, db, EventBus::new(16), vec![3u8; 32])
            .await
            .unwrap();
        assert!(!engine.history_complete());

        // Complete bounded sync with 0 unlinked and 0 held legacy rows.
        engine.sync_now().await.unwrap();
        assert!(engine.history_complete());

        // History sync failure preserves sync_now Ok(report) semantics and invalidates completeness.
        history_mode.store(1, Ordering::SeqCst);
        let rep = engine.sync_now().await.unwrap();
        assert_eq!(rep.sections_synced, 1);
        assert!(!engine.history_complete());

        // Recovery restores completeness.
        history_mode.store(0, Ordering::SeqCst);
        engine.sync_now().await.unwrap();
        assert!(engine.history_complete());

        // Unlinked row in history report prevents completeness.
        history_mode.store(2, Ordering::SeqCst);
        engine.sync_now().await.unwrap();
        assert!(!engine.history_complete());

        // Recovery restores completeness.
        history_mode.store(0, Ordering::SeqCst);
        engine.sync_now().await.unwrap();
        assert!(engine.history_complete());

        // Library sync failure returns Err and invalidates completeness.
        lib_fail.store(1, Ordering::SeqCst);
        assert!(engine.sync_now().await.is_err());
        assert!(!engine.history_complete());

        // Direct report checks for complete == false and held_ambiguous_legacy > 0.
        let plex_cfg = engine.current_config();
        let ep1 = engine.begin_history_sync();
        engine.finish_history_sync(
            ep1,
            &plex_cfg,
            &PlexHistorySyncReport {
                complete: false,
                unlinked: 0,
                held_ambiguous_legacy: 0,
                ..Default::default()
            },
        );
        assert!(!engine.history_complete());

        let ep2 = engine.begin_history_sync();
        engine.finish_history_sync(
            ep2,
            &plex_cfg,
            &PlexHistorySyncReport {
                complete: true,
                unlinked: 0,
                held_ambiguous_legacy: 1,
                ..Default::default()
            },
        );
        assert!(!engine.history_complete());
    }

    #[tokio::test]
    async fn history_complete_invalidates_on_reload_disable_disconnect_new_scan_stop_and_late_completion(
    ) {
        let dir = tempdir().unwrap();
        let gate_active = Arc::new(AtomicUsize::new(0));
        let gate_active_srv = Arc::clone(&gate_active);
        let gate_entered = Arc::new(tokio::sync::Notify::new());
        let gate_entered_srv = Arc::clone(&gate_entered);
        let gate_release = Arc::new(tokio::sync::Notify::new());
        let gate_release_srv = Arc::clone(&gate_release);

        let app = Router::new()
            .without_v07_checks()
            .route(
                "/identity",
                get(|| async {
                    Json(json!({
                        "MediaContainer": {
                            "machineIdentifier": "machine-inv",
                            "version": "1.41.0",
                            "friendlyName": "Inv-Plex"
                        }
                    }))
                }),
            )
            .route(
                "/library/sections",
                get(|| async {
                    Json(json!({
                        "MediaContainer": {
                            "Directory": [{
                                "key": "2",
                                "title": "TV Shows",
                                "type": "show",
                                "uuid": "uuid-tv",
                                "Location": [{ "path": "/share/Media/TV" }]
                            }]
                        }
                    }))
                }),
            )
            .route(
                "/library/sections/{key}/all",
                get(|AxumPath(key): AxumPath<String>| async move {
                    if key != "2" {
                        return Json(
                            json!({ "MediaContainer": { "totalSize": 0, "Metadata": [] } }),
                        );
                    }
                    Json(json!({
                        "MediaContainer": {
                            "totalSize": 1,
                            "Metadata": [{
                                "ratingKey": "1",
                                "type": "show",
                                "title": "Severance",
                                "year": 2022,
                                "Guid": [{ "id": "tvdb://371980" }],
                                "Location": [{ "path": "/share/Media/TV/Severance" }]
                            }]
                        }
                    }))
                }),
            )
            .route(
                "/library/sections/{key}/refresh",
                get(|| async { StatusCode::OK }),
            )
            .route(
                "/status/sessions",
                get(|| async { Json(json!({ "MediaContainer": { "Metadata": [] } })) }),
            )
            .route(
                "/:/eventsource/notifications",
                get(|| async { StatusCode::SERVICE_UNAVAILABLE }),
            )
            .route(
                "/status/sessions/history/all",
                get(move || {
                    let gate_active_srv = Arc::clone(&gate_active_srv);
                    let gate_entered_srv = Arc::clone(&gate_entered_srv);
                    let gate_release_srv = Arc::clone(&gate_release_srv);
                    async move {
                        if gate_active_srv.swap(0, Ordering::SeqCst) == 1 {
                            gate_entered_srv.notify_one();
                            gate_release_srv.notified().await;
                        }
                        Json(json!({
                            "MediaContainer": {
                                "Metadata": [{
                                    "ratingKey": "1",
                                    "title": "Severance",
                                    "type": "episode",
                                    "grandparentRatingKey": "1",
                                    "accountID": 10,
                                    "account": "Alice",
                                    "viewedAt": 1_700_000_100i64
                                }]
                            }
                        }))
                    }
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let db = Database::open_in_memory().unwrap();
        let now = Utc::now();
        db.upsert_catalog_item(&CatalogItem {
            id: "sonarr:371980".into(),
            kind: MediaKind::Tv,
            title: "Severance".into(),
            year: Some(2022),
            external_id: Some("tt11280740".into()),
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: PathBuf::from("/data/tv/Severance"),
            status: "available".into(),
            metadata_json: json!({ "tvdb_id": 371980 }),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
        db.upsert_external_id(&ExternalIdRef {
            catalog_item_id: "sonarr:371980".into(),
            scheme: ExternalIdScheme::Tvdb,
            value: "371980".into(),
        })
        .await
        .unwrap();

        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = dir.path().to_path_buf();
        cfg.plex.enabled = true;
        cfg.plex.url = Some(format!("http://{addr}"));
        cfg.plex.token = Some(SecretString::new("plex-secret-tok"));
        cfg.plex.machine_id = Some("machine-inv".into());

        let engine = PlexEngine::new(&cfg, db, EventBus::new(16), vec![4u8; 32])
            .await
            .unwrap();

        // Sync cleanly -> complete.
        engine.sync_now().await.unwrap();
        assert!(engine.history_complete());

        // Reload invalidates.
        engine.update_config(&cfg);
        assert!(!engine.history_complete());
        engine.sync_now().await.unwrap();
        assert!(engine.history_complete());

        // Disabled invalidates.
        cfg.plex.enabled = false;
        engine.update_config(&cfg);
        assert!(!engine.history_complete());
        cfg.plex.enabled = true;
        engine.update_config(&cfg);
        engine.sync_now().await.unwrap();
        assert!(engine.history_complete());

        // Disconnect / degraded invalidates.
        sessions::mark_client_error(&engine.live, &MonarrError::Network("down".into()));
        assert!(!engine.history_complete());
        {
            let mut g = engine.live.write().unwrap();
            g.health = PlexHealth::Connected {
                machine_id: "machine-inv".into(),
                version: None,
                friendly_name: None,
                latency_ms: 1,
            };
        }
        engine.sync_now().await.unwrap();
        assert!(engine.history_complete());

        // A read-only preview must leave history completeness untouched.
        engine
            .scan_path_now(Some("2".into()), None, true)
            .await
            .unwrap();
        assert!(engine.history_complete());
        assert!(engine
            .scan_path_now(Some("2".into()), Some("/other/../private".into()), true)
            .await
            .is_err());
        assert!(engine.history_complete());

        // New scan invalidates.
        engine
            .scan_path_now(Some("2".into()), None, false)
            .await
            .unwrap();
        assert!(!engine.history_complete());

        // Late completion after config reset must not mark history complete.
        gate_active.store(1, Ordering::SeqCst);
        let in_flight_reset = tokio::spawn({
            let eng = engine.clone();
            async move { eng.sync_now().await }
        });
        gate_entered.notified().await;
        engine.update_config(&cfg);
        gate_release.notify_one();
        in_flight_reset.await.unwrap().unwrap();
        assert!(
            !engine.history_complete(),
            "late completion after config reset must be ignored"
        );

        // Late completion after new scan must not mark history complete.
        gate_active.store(1, Ordering::SeqCst);
        let in_flight_scan = tokio::spawn({
            let eng = engine.clone();
            async move { eng.sync_now().await }
        });
        gate_entered.notified().await;
        engine
            .scan_path_now(Some("2".into()), None, false)
            .await
            .unwrap();
        gate_release.notify_one();
        in_flight_scan.await.unwrap().unwrap();
        assert!(
            !engine.history_complete(),
            "late completion after new scan must be ignored"
        );

        // Stop invalidates.
        engine.sync_now().await.unwrap();
        assert!(engine.history_complete());
        let cancel = CancellationToken::new();
        let run_handle = tokio::spawn({
            let eng = engine.clone();
            let c = cancel.clone();
            async move { eng.run(c).await }
        });
        cancel.cancel();
        run_handle.await.unwrap().unwrap();
        assert!(!engine.history_complete());
    }

    #[tokio::test]
    async fn sse_stop_routes_through_engine_lifecycle_and_handles_partial_error_and_invalidation() {
        let dir = tempdir().unwrap();
        let history_mode = Arc::new(AtomicUsize::new(0));
        let history_mode_srv = Arc::clone(&history_mode);
        let history_calls = Arc::new(AtomicUsize::new(0));
        let history_calls_srv = Arc::clone(&history_calls);
        let gate_active = Arc::new(AtomicUsize::new(0));
        let gate_active_srv = Arc::clone(&gate_active);
        let gate_entered = Arc::new(tokio::sync::Notify::new());
        let gate_entered_srv = Arc::clone(&gate_entered);
        let gate_release = Arc::new(tokio::sync::Notify::new());
        let gate_release_srv = Arc::clone(&gate_release);

        let (sse_tx, sse_rx) = tokio::sync::mpsc::channel::<
            std::result::Result<axum::body::Bytes, std::io::Error>,
        >(16);
        let sse_rx = Arc::new(tokio::sync::Mutex::new(Some(sse_rx)));

        let app = Router::new()
            .without_v07_checks()
            .route(
                "/identity",
                get(|| async {
                    Json(json!({
                        "MediaContainer": {
                            "machineIdentifier": "machine-sse",
                            "version": "1.41.0",
                            "friendlyName": "SSE-Plex"
                        }
                    }))
                }),
            )
            .route(
                "/library/sections",
                get(|| async {
                    Json(json!({
                        "MediaContainer": {
                            "Directory": [{
                                "key": "2",
                                "title": "TV Shows",
                                "type": "show",
                                "uuid": "uuid-tv",
                                "Location": [{ "path": "/share/Media/TV" }]
                            }]
                        }
                    }))
                }),
            )
            .route(
                "/library/sections/{key}/all",
                get(|AxumPath(key): AxumPath<String>| async move {
                    if key != "2" {
                        return Json(
                            json!({ "MediaContainer": { "totalSize": 0, "Metadata": [] } }),
                        );
                    }
                    Json(json!({
                        "MediaContainer": {
                            "totalSize": 1,
                            "Metadata": [{
                                "ratingKey": "1",
                                "type": "show",
                                "title": "Severance",
                                "year": 2022,
                                "Guid": [{ "id": "tvdb://371980" }],
                                "Location": [{ "path": "/share/Media/TV/Severance" }]
                            }]
                        }
                    }))
                }),
            )
            .route(
                "/library/sections/{key}/refresh",
                get(|| async { StatusCode::OK }),
            )
            .route(
                "/status/sessions",
                get(|| async { Json(json!({ "MediaContainer": { "Metadata": [] } })) }),
            )
            .route(
                "/:/eventsource/notifications",
                get({
                    let sse_rx = Arc::clone(&sse_rx);
                    move || {
                        let sse_rx = Arc::clone(&sse_rx);
                        async move {
                            let rx = sse_rx.lock().await.take().expect("single SSE connection");
                            let stream = futures::stream::unfold(rx, |mut rx| async move {
                                rx.recv().await.map(|item| (item, rx))
                            });
                            axum::response::Response::builder()
                                .header("content-type", "text/event-stream")
                                .body(axum::body::Body::from_stream(stream))
                                .unwrap()
                        }
                    }
                }),
            )
            .route(
                "/status/sessions/history/all",
                get(move || {
                    let history_mode_srv = Arc::clone(&history_mode_srv);
                    let history_calls_srv = Arc::clone(&history_calls_srv);
                    let gate_active_srv = Arc::clone(&gate_active_srv);
                    let gate_entered_srv = Arc::clone(&gate_entered_srv);
                    let gate_release_srv = Arc::clone(&gate_release_srv);
                    async move {
                        if gate_active_srv.swap(0, Ordering::SeqCst) == 1 {
                            gate_entered_srv.notify_one();
                            gate_release_srv.notified().await;
                        }
                        history_calls_srv.fetch_add(1, Ordering::SeqCst);
                        match history_mode_srv.load(Ordering::SeqCst) {
                            1 => (StatusCode::INTERNAL_SERVER_ERROR, "history failed")
                                .into_response(),
                            2 => Json(json!({
                                "MediaContainer": {
                                    "Metadata": [{
                                        "ratingKey": "9999",
                                        "title": "Unlinked Show",
                                        "type": "episode",
                                        "grandparentRatingKey": "9999",
                                        "accountID": 10,
                                        "account": "Alice",
                                        "viewedAt": 1_700_000_200i64
                                    }]
                                }
                            }))
                            .into_response(),
                            _ => Json(json!({
                                "MediaContainer": {
                                    "Metadata": [{
                                        "ratingKey": "1",
                                        "title": "Severance",
                                        "type": "episode",
                                        "grandparentRatingKey": "1",
                                        "accountID": 10,
                                        "account": "Alice",
                                        "viewedAt": 1_700_000_100i64
                                    }]
                                }
                            }))
                            .into_response(),
                        }
                    }
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let db = Database::open_in_memory().unwrap();
        let now = Utc::now();
        db.upsert_catalog_item(&CatalogItem {
            id: "sonarr:371980".into(),
            kind: MediaKind::Tv,
            title: "Severance".into(),
            year: Some(2022),
            external_id: Some("tt11280740".into()),
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: PathBuf::from("/data/tv/Severance"),
            status: "available".into(),
            metadata_json: json!({ "tvdb_id": 371980 }),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
        db.upsert_external_id(&ExternalIdRef {
            catalog_item_id: "sonarr:371980".into(),
            scheme: ExternalIdScheme::Tvdb,
            value: "371980".into(),
        })
        .await
        .unwrap();

        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = dir.path().to_path_buf();
        cfg.plex.enabled = true;
        cfg.plex.url = Some(format!("http://{addr}"));
        cfg.plex.token = Some(SecretString::new("plex-secret-tok"));
        cfg.plex.machine_id = Some("machine-sse".into());

        let engine = PlexEngine::new(&cfg, db, EventBus::new(16), vec![6u8; 32])
            .await
            .unwrap();
        let _observer = engine.observe_sessions(&engine.current_config());
        let client = engine.build_client().unwrap();
        let cancel = CancellationToken::new();

        let sse_handle = tokio::spawn({
            let eng = engine.clone();
            let c = cancel.clone();
            async move {
                sessions::run_sse_supervisor_step_with_engine(
                    &client,
                    &eng.db,
                    &eng.live,
                    &eng.events,
                    false,
                    false,
                    &c,
                    60,
                    Some(&eng),
                )
                .await
            }
        });

        let wait_for_calls = |target: usize| {
            let history_calls = Arc::clone(&history_calls);
            async move {
                for _ in 0..100 {
                    if history_calls.load(Ordering::SeqCst) >= target {
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                panic!("timed out waiting for history calls >= {target}");
            }
        };

        let stop_frame = axum::body::Bytes::from_static(
            b"data: {\"NotificationContainer\":{\"type\":\"playing\",\"PlaySessionStateNotification\":[{\"state\":\"stopped\"}]}}\n\n",
        );

        // 1. Stop-triggered sync succeeds -> updates last_sync, history_complete, and scoped_history_aggregate.
        sse_tx.send(Ok(stop_frame.clone())).await.unwrap();
        wait_for_calls(1).await;
        for _ in 0..50 {
            if engine.history_complete() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(engine.history_complete());
        let snap = engine.status_snapshot().await;
        assert_eq!(snap.last_sync.as_ref().map(|s| s.sections_synced), Some(1));
        assert_eq!(snap.last_sync.as_ref().map(|s| s.items_synced), Some(1));
        let agg_ok = engine
            .scoped_history_aggregate("admin-1", "10", "2")
            .await
            .unwrap();
        assert_eq!(agg_ok["completeness"], json!("complete"));
        assert_eq!(agg_ok["observed_count"], json!(1));
        assert_eq!(agg_ok["total_count"], json!(1));

        // 2. Subsequent stop-triggered partial/unlinked sync invalidates completeness & scoped aggregate.
        history_mode.store(2, Ordering::SeqCst);
        sse_tx.send(Ok(stop_frame.clone())).await.unwrap();
        wait_for_calls(2).await;
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(!engine.history_complete());
        let agg_partial = engine
            .scoped_history_aggregate("admin-1", "10", "2")
            .await
            .unwrap();
        assert_eq!(agg_partial["completeness"], json!("unknown"));
        assert_eq!(agg_partial["observed_count"], json!(1));
        assert_eq!(agg_partial["total_count"], Value::Null);

        // Recover completeness via stop-triggered sync.
        history_mode.store(0, Ordering::SeqCst);
        sse_tx.send(Ok(stop_frame.clone())).await.unwrap();
        wait_for_calls(3).await;
        for _ in 0..50 {
            if engine.history_complete() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(engine.history_complete());

        // 3. Subsequent stop-triggered history error invalidates completeness & prevents stale KV complete.
        history_mode.store(1, Ordering::SeqCst);
        sse_tx.send(Ok(stop_frame.clone())).await.unwrap();
        wait_for_calls(4).await;
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(!engine.history_complete());
        let agg_err = engine
            .scoped_history_aggregate("admin-1", "10", "2")
            .await
            .unwrap();
        assert_eq!(agg_err["completeness"], json!("unknown"));
        assert_eq!(agg_err["observed_count"], json!(1));
        assert_eq!(agg_err["total_count"], Value::Null);

        // Recover completeness, then verify in-memory invalidation + stale epoch on stop.
        history_mode.store(0, Ordering::SeqCst);
        sse_tx.send(Ok(stop_frame.clone())).await.unwrap();
        wait_for_calls(5).await;
        for _ in 0..50 {
            if engine.history_complete() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(engine.history_complete());

        engine.invalidate_history_sync();
        assert!(!engine.history_complete());
        let agg_inv = engine
            .scoped_history_aggregate("admin-1", "10", "2")
            .await
            .unwrap();
        assert_eq!(agg_inv["completeness"], json!("unknown"));
        assert_eq!(agg_inv["observed_count"], json!(1));
        assert_eq!(agg_inv["total_count"], Value::Null);

        gate_active.store(1, Ordering::SeqCst);
        sse_tx.send(Ok(stop_frame)).await.unwrap();
        gate_entered.notified().await;
        engine.update_config(&cfg);
        gate_release.notify_one();
        wait_for_calls(6).await;
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(!engine.history_complete());
        let agg_stale_epoch = engine
            .scoped_history_aggregate("admin-1", "10", "2")
            .await
            .unwrap();
        assert_eq!(agg_stale_epoch["completeness"], json!("unknown"));
        assert_eq!(agg_stale_epoch["observed_count"], json!(1));
        assert_eq!(agg_stale_epoch["total_count"], Value::Null);

        cancel.cancel();
        let _ = sse_handle.await.unwrap();
    }

    #[test]
    fn same_url_origin_requires_matching_reverse_proxy_base_path() {
        assert!(same_url_origin(
            "https://proxy.example/plex",
            "https://proxy.example/plex/"
        ));
        assert!(!same_url_origin(
            "https://proxy.example/plex-a",
            "https://proxy.example/plex-b"
        ));
        assert!(!same_url_origin(
            "https://proxy.example/",
            "https://proxy.example/other"
        ));
        assert_eq!(
            normalize_plex_scan_dir("/share/Media/TV/Show/Season 01/Ep01.mkv"),
            "/share/Media/TV/Show/Season 01"
        );
    }

    #[tokio::test]
    async fn engine_honors_disabled_restarts_sse_on_config_change_and_serializes_sync() {
        let dir = tempdir().unwrap();
        let hits_a = Arc::new(AtomicUsize::new(0));
        let hits_a_srv = Arc::clone(&hits_a);
        let (sse_a_tx, sse_a_rx) =
            tokio::sync::mpsc::channel::<std::result::Result<axum::body::Bytes, std::io::Error>>(4);
        let sse_a_rx = Arc::new(tokio::sync::Mutex::new(Some(sse_a_rx)));

        let app_a = Router::new()
            .without_v07_checks()
            .route(
                "/identity",
                get({
                    let h = Arc::clone(&hits_a_srv);
                    move || {
                        let h = Arc::clone(&h);
                        async move {
                            h.fetch_add(1, Ordering::SeqCst);
                            Json(json!({ "MediaContainer": { "machineIdentifier": "srv-a" } }))
                        }
                    }
                }),
            )
            .route(
                "/status/sessions",
                get(|| async { Json(json!({ "MediaContainer": { "Metadata": [] } })) }),
            )
            .route(
                "/:/eventsource/notifications",
                get({
                    let sse_a_rx = Arc::clone(&sse_a_rx);
                    move || {
                        let sse_a_rx = Arc::clone(&sse_a_rx);
                        async move {
                            let rx = sse_a_rx.lock().await.take().unwrap();
                            let stream = futures::stream::unfold(rx, |mut rx| async move {
                                rx.recv().await.map(|item| (item, rx))
                            });
                            axum::response::Response::builder()
                                .header("content-type", "text/event-stream")
                                .body(axum::body::Body::from_stream(stream))
                                .unwrap()
                        }
                    }
                }),
            );
        let listener_a = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_a = listener_a.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener_a, app_a).await;
        });

        let (_sse_b_tx, sse_b_rx) =
            tokio::sync::mpsc::channel::<std::result::Result<axum::body::Bytes, std::io::Error>>(4);
        let sse_b_rx = Arc::new(tokio::sync::Mutex::new(Some(sse_b_rx)));
        let refresh_paths = Arc::new(Mutex::new(Vec::<String>::new()));
        let refresh_paths_srv = Arc::clone(&refresh_paths);
        let app_b = Router::new()
            .without_v07_checks()
            .route(
                "/identity",
                get(|| async {
                    Json(json!({ "MediaContainer": { "machineIdentifier": "srv-b" } }))
                }),
            )
            .route(
                "/status/sessions",
                get(|| async { Json(json!({ "MediaContainer": { "Metadata": [] } })) }),
            )
            .route(
                "/status/sessions/history/all",
                get(|| async { Json(json!({ "MediaContainer": { "Metadata": [] } })) }),
            )
            .route(
                "/library/sections",
                get(|| async {
                    Json(json!({
                        "MediaContainer": {
                            "Directory": [{
                                "key": "2",
                                "title": "TV",
                                "type": "show",
                                "uuid": "uuid-b",
                                "Location": [{ "path": "/share/TV" }]
                            }]
                        }
                    }))
                }),
            )
            .route(
                "/library/sections/{key}/all",
                get(|| async {
                    Json(json!({ "MediaContainer": { "totalSize": 0, "Metadata": [] } }))
                }),
            )
            .route(
                "/library/sections/{key}/refresh",
                get(move |Query(q): Query<HashMap<String, String>>| {
                    let rp = Arc::clone(&refresh_paths_srv);
                    async move {
                        rp.lock()
                            .unwrap()
                            .push(q.get("path").cloned().unwrap_or_default());
                        StatusCode::OK
                    }
                }),
            )
            .route(
                "/:/eventsource/notifications",
                get({
                    let sse_b_rx = Arc::clone(&sse_b_rx);
                    move || {
                        let sse_b_rx = Arc::clone(&sse_b_rx);
                        async move {
                            let rx = sse_b_rx.lock().await.take().unwrap();
                            let stream = futures::stream::unfold(rx, |mut rx| async move {
                                rx.recv().await.map(|item| (item, rx))
                            });
                            axum::response::Response::builder()
                                .header("content-type", "text/event-stream")
                                .body(axum::body::Body::from_stream(stream))
                                .unwrap()
                        }
                    }
                }),
            );
        let listener_b = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_b = listener_b.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener_b, app_b).await;
        });

        let db = Database::open_in_memory().unwrap();
        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = dir.path().to_path_buf();
        cfg.plex.enabled = true;
        cfg.plex.url = Some(format!("http://{addr_a}"));
        cfg.plex.token = Some(SecretString::new("tok-a"));
        cfg.plex.machine_id = Some("srv-a".into());
        let engine = PlexEngine::new(&cfg, db, EventBus::new(16), vec![8u8; 32])
            .await
            .unwrap();

        // Simulate `effective_plex_config()` honoring `enabled = false` (patch noted for monarr-core).
        engine.cfg.write().unwrap().enabled = false;
        assert!(!engine.retention_stream_hold());
        assert!(engine.sync_now().await.is_err());
        assert!(engine.scan_path_now(None, None, false).await.is_err());
        assert!(engine.reload_dvr_guide().await.is_err());

        let cancel = CancellationToken::new();
        let run_handle = tokio::spawn({
            let eng = engine.clone();
            let c = cancel.clone();
            async move { eng.run(c).await }
        });
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(hits_a.load(Ordering::SeqCst), 0);
        assert!(!engine.retention_stream_hold());

        // Enable Server A by updating config directly while run() is sleeping.
        // Force reader_changed transition via update_config(&cfg_b) after connecting to A.
        engine.cfg.write().unwrap().enabled = true;
        // Re-trigger via a token toggle -> Server A connects.
        let mut cfg_a_reload = cfg.clone();
        cfg_a_reload.plex.token = Some(SecretString::new("tok-a-2"));
        engine.update_config(&cfg_a_reload);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while engine.retention_stream_hold() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(!engine.retention_stream_hold());
        assert!(matches!(
            engine.status_snapshot().await.health,
            PlexHealth::Connected { ref machine_id, .. } if machine_id == "srv-a"
        ));

        // Switch live to Server B -> Server A SSE must close and Server B must connect.
        let mut cfg_b = cfg.clone();
        cfg_b.plex.url = Some(format!("http://{addr_b}"));
        cfg_b.plex.token = Some(SecretString::new("tok-b"));
        cfg_b.plex.machine_id = Some("srv-b".into());
        engine.update_config(&cfg_b);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < deadline {
            let snap = engine.status_snapshot().await;
            if matches!(
                snap.health,
                PlexHealth::Connected { ref machine_id, .. } if machine_id == "srv-b"
            ) && !snap.retention_stream_hold
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            sse_a_tx.is_closed(),
            "Server A SSE must drop on update_config"
        );
        let snap = engine.status_snapshot().await;
        assert!(snap.last_sessions_at.is_some());
        assert_eq!(snap.machine_id.as_deref(), Some("srv-b"));
        assert!(!snap.retention_stream_hold);

        // Concurrent sync_now calls serialize cleanly and leave history_complete() == true.
        let (r1, r2) = tokio::join!(engine.sync_now(), engine.sync_now());
        assert!(r1.is_ok() && r2.is_ok());
        assert!(engine.history_complete());

        // scan_path_now strips media file path to its parent directory.
        engine
            .scan_path_now(
                Some("2".into()),
                Some("/share/TV/Show/Season 01/Ep01.mkv".into()),
                false,
            )
            .await
            .unwrap();
        assert_eq!(
            *refresh_paths.lock().unwrap(),
            vec!["/share/TV/Show/Season 01".to_string()]
        );

        cancel.cancel();
        let _ = run_handle.await.unwrap();
    }
}
