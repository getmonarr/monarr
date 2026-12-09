pub mod artwork;
pub mod auth;
pub mod client;
pub mod drift;
pub mod history;
pub mod scanner;
pub mod sessions;
pub mod sync;

pub use artwork::{ArtworkCache, PlexArtworkExt};
pub use auth::{PlexAuthClient, PlexDiscoveredServer, PlexPin, PlexPinCheckResult};
pub use client::{
    PlexClient, PlexCollectionInfo, PlexIdentity, PlexMetadataDetail, PlexMetadataUpdate,
    PlexPlaylistInfo, PlexPosterInfo, PlexSection, PlexSessionSummary,
};
pub use drift::{audit_drift, PlexDriftReport};
pub use history::{sync_watch_history, PlexHistorySyncReport};
pub use scanner::{
    resolve_sections_for_import, PathMapper, PathMappingPreview, PlexScanLogEntry, ScanCoalescer,
};
pub use sessions::{PlexHealth, PlexLiveState};
pub use sync::{sync_library, PlexSyncReport};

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
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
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
}

const PLEX_DRIFT_CACHE_TTL: Duration = Duration::from_secs(15);
const PLEX_DRIFT_STALE_MAX_AGE: Duration = Duration::from_secs(300);

struct ResetAtomicFlagOnDrop(Arc<AtomicBool>);

impl Drop for ResetAtomicFlagOnDrop {
    fn drop(&mut self) {
        self.0.store(false, AtomicOrdering::SeqCst);
    }
}

#[derive(Clone)]
pub struct PlexEngine {
    cfg: Arc<RwLock<monarr_core::PlexConfig>>,
    db: Database,
    events: EventBus,
    live: Arc<RwLock<PlexLiveState>>,
    coalescer: ScanCoalescer,
    artwork: Arc<ArtworkCache>,
    client_id: String,
    drift_cache: Arc<tokio::sync::RwLock<Option<(Instant, PlexDriftReport)>>>,
    drift_refresh_inflight: Arc<AtomicBool>,
    drift_refresh_lock: Arc<tokio::sync::Mutex<()>>,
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

        Ok(Self {
            cfg: Arc::new(RwLock::new(eff)),
            db,
            events,
            live: Arc::new(RwLock::new(PlexLiveState::default())),
            coalescer,
            artwork,
            client_id,
            drift_cache: Arc::new(tokio::sync::RwLock::new(None)),
            drift_refresh_inflight: Arc::new(AtomicBool::new(false)),
            drift_refresh_lock: Arc::new(tokio::sync::Mutex::new(())),
        })
    }

    pub fn update_config(&self, full_cfg: &MonarrConfig) {
        let eff = full_cfg.effective_plex_config();
        let mut g = self.cfg.write().unwrap_or_else(|e| e.into_inner());
        *g = eff;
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
        let cfg = self.current_config();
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

    /// Trigger a Live TV DVR guide reload on the configured Plex server.
    pub async fn reload_dvr_guide(&self) -> Result<usize> {
        let client = self.build_client()?;
        client.reload_dvr_guide().await
    }

    pub fn should_defer_maintenance(&self) -> Option<String> {
        let cfg = self.current_config();
        if !cfg.defer_maintenance_during_streams {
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
        let (health, active_sessions, last_sync) = {
            let g = self.live.read().unwrap_or_else(|e| e.into_inner());
            (
                if configured {
                    g.health.clone()
                } else {
                    PlexHealth::Unconfigured
                },
                g.active_sessions.clone(),
                g.last_sync.clone(),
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
            recent_scans: self.coalescer.recent_logs(),
            last_sync,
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
        let sample_files = self.db.list_media_files(None).await.unwrap_or_default();
        let mut samples: Vec<PathBuf> = sample_files.into_iter().take(3).map(|f| f.path).collect();
        if samples.is_empty() {
            let cat = self.db.list_catalog_items(None).await.unwrap_or_default();
            samples = cat
                .into_iter()
                .filter(|c| !c.root_path.as_os_str().is_empty())
                .take(3)
                .map(|c| c.root_path)
                .collect();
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
        let client = self.build_client()?;
        let cfg = self.current_config();
        let mapper = PathMapper::new(cfg.path_mappings);
        let report = sync_library(&client, &self.db, &mapper, &cfg.sections).await?;
        {
            let mut g = self.live.write().unwrap_or_else(|e| e.into_inner());
            g.last_sync = Some(report.clone());
        }
        let _ =
            history::sync_watch_history(&client, &self.db, &self.events, cfg.mask_usernames_in_ui)
                .await;
        self.events.publish(MonarrEvent::PlexLibrarySynced {
            sections_synced: report.sections_synced,
            items_synced: report.items_synced,
            matched_count: report.matched_exact_guid + report.matched_path + report.matched_fuzzy,
            at: chrono::Utc::now(),
        });
        *self.drift_cache.write().await = None;
        Ok(report)
    }

    pub async fn sync_item_labels(
        &self,
        section_key: &str,
        plex_type: u8,
        rating_key: &str,
        labels: &[String],
        append_only: bool,
    ) -> Result<()> {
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
        let client = self.build_client()?;
        let cfg = self.current_config();
        let mapper = PathMapper::new(cfg.path_mappings);
        let sections = self.db.list_plex_sections().await.unwrap_or_default();

        let mapped_path = monarr_or_plex_path
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(|p| mapper.map_to_plex(std::path::Path::new(p)));

        let sec_key = if let Some(sk) = section_key.filter(|s| !s.trim().is_empty()) {
            sk
        } else if let Some(ref mp) = mapped_path {
            mapper
                .resolve_section(mp, &sections, &cfg.sections)
                .map(|s| s.section_key.clone())
                .or_else(|| sections.first().map(|s| s.section_key.clone()))
                .ok_or_else(|| {
                    MonarrError::Config(
                        "Unable to resolve Plex section; sync Plex sections or specify section_key"
                            .into(),
                    )
                })?
        } else {
            sections
                .first()
                .map(|s| s.section_key.clone())
                .ok_or_else(|| {
                    MonarrError::Config(
                        "No Plex sections synced yet; run Plex sync or specify section_key".into(),
                    )
                })?
        };

        self.coalescer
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
        let cfg = self.current_config();
        let mapper = PathMapper::new(cfg.path_mappings);
        let sections = self.db.list_plex_sections().await.unwrap_or_default();
        let targets = scanner::resolve_sections_for_import_kind(
            &mapper,
            dest_path,
            &sections,
            &cfg.sections,
            kind,
        );
        for (sec_key, dir_opt) in targets {
            self.coalescer.enqueue(sec_key, dir_opt);
        }
    }

    pub async fn flush_pending_scans(&self, dry_run: bool, force_all: bool) -> Result<usize> {
        let Ok(client) = self.build_client() else {
            return Ok(0);
        };
        self.coalescer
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
            match audit_drift(&this.db).await {
                Ok(rep) => {
                    *this.drift_cache.write().await = Some((Instant::now(), rep));
                }
                Err(e) => {
                    debug!(error = %e, "background plex drift refresh failed");
                }
            }
        });
    }

    pub async fn drift_report(&self) -> Result<PlexDriftReport> {
        let stale = {
            let guard = self.drift_cache.read().await;
            if let Some((at, rep)) = guard.as_ref() {
                if at.elapsed() < PLEX_DRIFT_CACHE_TTL {
                    return Ok(rep.clone());
                }
                if at.elapsed() < PLEX_DRIFT_STALE_MAX_AGE {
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
        if let Some((at, rep)) = self.drift_cache.read().await.as_ref() {
            if at.elapsed() < PLEX_DRIFT_CACHE_TTL {
                return Ok(rep.clone());
            }
        }
        let rep = audit_drift(&self.db).await?;
        *self.drift_cache.write().await = Some((Instant::now(), rep.clone()));
        Ok(rep)
    }

    pub async fn get_signed_artwork_bytes(&self, item_id: &str) -> Result<(Vec<u8>, String)> {
        self.get_signed_artwork_bytes_for(item_id, "poster").await
    }

    pub async fn get_signed_artwork_bytes_for(
        &self,
        item_id: &str,
        kind: &str,
    ) -> Result<(Vec<u8>, String)> {
        let client = self.build_client()?;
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
                        if eng_scan.coalescer.pending_count() > 0 {
                            if let Err(e) = eng_scan.flush_pending_scans(false, false).await {
                                warn!(error = %e, "plex scan flush failed");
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
                let interval_secs = eng_sync.current_config().sync_interval_secs.max(300);
                if eng_sync.build_client().is_ok() {
                    match eng_sync.sync_now().await {
                        Ok(rep) => info!(
                            sections = rep.sections_synced,
                            items = rep.items_synced,
                            "plex library sync complete"
                        ),
                        Err(e) => debug!(error = %e, "periodic plex library sync skipped/failed"),
                    }
                }
                tokio::select! {
                    _ = sync_cancel.cancelled() => break,
                    _ = tokio::time::sleep(Duration::from_secs(interval_secs)) => {}
                }
            }
        });

        // Main supervisor loop: SSE real-time notifications + session hydration + circuit breaker
        loop {
            if cancel.is_cancelled() {
                break;
            }
            let cfg = self.current_config();
            match self.build_client() {
                Ok(client) => {
                    let wait = sessions::run_sse_supervisor_step(
                        &client,
                        &self.db,
                        &self.live,
                        &self.events,
                        cfg.mask_usernames_in_ui,
                        cfg.log_player_ips,
                        &cancel,
                        cfg.session_poll_fallback_secs,
                    )
                    .await;
                    if wait.is_zero() || cancel.is_cancelled() {
                        break;
                    }
                    tokio::select! {
                        _ = cancel.cancelled() => break,
                        _ = tokio::time::sleep(wait) => {}
                    }
                }
                Err(_) => {
                    {
                        let mut g = self.live.write().unwrap_or_else(|e| e.into_inner());
                        g.health = PlexHealth::Unconfigured;
                        g.active_sessions.clear();
                    }
                    tokio::select! {
                        _ = cancel.cancelled() => break,
                        _ = tokio::time::sleep(Duration::from_secs(10)) => {}
                    }
                }
            }
        }

        let _ = scan_task.await;
        let _ = sync_task.await;
        Ok(())
    }
}

fn same_url_origin(a: &str, b: &str) -> bool {
    let (Ok(ua), Ok(ub)) = (url::Url::parse(a), url::Url::parse(b)) else {
        return false;
    };
    let norm_host = |u: &url::Url| {
        u.host_str()
            .map(|h| h.trim_matches(['[', ']']).to_ascii_lowercase())
    };
    ua.scheme().eq_ignore_ascii_case(ub.scheme())
        && norm_host(&ua).is_some()
        && norm_host(&ua) == norm_host(&ub)
        && ua.port_or_known_default() == ub.port_or_known_default()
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
    async fn should_defer_maintenance_expires_stale_sessions_and_clears_on_degraded() {
        let db = Database::open_in_memory().unwrap();
        let events = EventBus::new(8);
        let mut cfg = monarr_core::MonarrConfig::default();
        cfg.plex.defer_maintenance_during_streams = true;
        let engine = PlexEngine::new(&cfg, db, events, b"test-hmac-secret".to_vec())
            .await
            .unwrap();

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

        // Stale last_sessions_at past TTL must NOT defer maintenance.
        {
            let mut g = engine.live.write().unwrap();
            g.last_sessions_at = Some(
                Utc::now() - chrono::Duration::seconds(sessions::PLEX_SESSIONS_STALE_SECS + 10),
            );
        }
        assert!(engine.should_defer_maintenance().is_none());

        // Degraded outage clears sessions and stops deferring immediately.
        {
            let mut g = engine.live.write().unwrap();
            g.last_sessions_at = Some(Utc::now());
            g.active_sessions = vec![sample];
        }
        sessions::mark_client_error(&engine.live, &MonarrError::Network("down".into()));
        assert!(engine.should_defer_maintenance().is_none());
    }
}
