//! Dedicated Live IPTV, Streaming EPG, 1-to-N MPEG-TS Proxy, Failover & Tuner Emulation crate.
//!
//! Uses `monarr-core`, `monarr-db`, `monarr-kernel`, `monarr-probe` and `monarr-storage` with zero
//! dependencies on other Layer-2 sibling crates and `#![forbid(unsafe_code)]`.

pub mod curation;
pub mod dvr;
pub mod epg;
pub mod ingest;
pub mod logos;
pub mod playout;
pub mod protocols;
pub mod proxy;
#[cfg(test)]
mod source_tests;
mod transport;
pub mod vod;

use crate::curation::{apply_curation_rules, is_adult_group_name, preview_curation_rules, slugify};
use crate::epg::matcher::{apply_automatch, preview_automatch};
use crate::epg::{sync_epg_source_with_allowed_roots, EpgSecretPayload};
use crate::ingest::m3u::parse_m3u_str;
use crate::ingest::{
    deterministic_stream_id, epg_vault_key, store_json_vault_secret, store_source_secret,
    sync_source_with_allowed_roots, SourceSecretPayload,
};
use crate::logos::LogoService;
use crate::protocols::auth::{generate_client_token, generate_xc_password};
use crate::protocols::m3u_out::{escape_m3u_attr, sanitize_m3u_text, sanitize_m3u_url};
use crate::protocols::ssdp::run_ssdp_responder;
use crate::proxy::{cleanup_orphan_hls_dirs, StreamHub};
use async_trait::async_trait;
use axum::Router;
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use monarr_core::{
    escape_xml, redact_url_secrets, ArrArchetype, ArrModuleMeta, EventBus, LifecycleCoordinator,
    LiveChannelSpec, LiveTvModuleConfig, MediaKind, Module, ModuleId, MonarrError, Result,
    SecretString, SecretVault, UiSurfaceSpec,
};
use monarr_db::livetv::{
    encrypt_livetv_stream_url, LiveTvChannelFilter, LiveTvChannelGroupRow,
    LiveTvChannelProfileItemRow, LiveTvChannelProfileRow, LiveTvChannelRow, LiveTvChannelStreamRow,
    LiveTvClientTokenRow, LiveTvCurationRuleRow, LiveTvEpgSourceRow, LiveTvSourceRow,
    LiveTvStreamFilter, LiveTvStreamProfileRow, LiveTvStreamRow, LiveTvVodFilter,
};
use monarr_db::Database;
use monarr_kernel::{
    deterministic_jitter, HttpClientPool, MemoryPressureMonitor, SharedAdmissionController,
};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};
use url::Url;
use uuid::Uuid;

pub const LEGACY_KV_CHANNELS_KEY: &str = "livetv_channels";
pub const LEGACY_KV_MIGRATED_KEY: &str = "livetv_legacy_migrated_v1";
pub const LEGACY_IMPORTED_SOURCE_ID: &str = "legacy-imported";

/// Full Dispatcharr-parity Live TV Engine (`Clone`, `Module`, `LifecycleCoordinator`).
#[derive(Clone)]
pub struct LiveTvEngine {
    cfg: LiveTvModuleConfig,
    data_dir: PathBuf,
    db: Database,
    vault: SecretVault,
    http: HttpClientPool,
    admission: SharedAdmissionController,
    memory: Arc<MemoryPressureMonitor>,
    events: EventBus,
    hub: Arc<StreamHub>,
    dvr_tasks: Arc<dvr::DvrTaskLifecycle>,
    xc_episodes: Arc<protocols::xtream_server::XcEpisodeIndex>,
    logos: LogoService,
    jellyfin_auth_token: Option<SecretString>,
    movie_root: PathBuf,
    tv_root: PathBuf,
    staging_dir: PathBuf,
}

/// Validate a caller-supplied Live TV entity identifier (`^[A-Za-z0-9._-]{1,128}$`,
/// rejecting `.`, `..`, leading `.`, and any path separators or control chars).
pub fn validate_livetv_entity_id(raw: &str) -> Result<&str> {
    let id = raw.trim();
    if id.is_empty()
        || id.len() > 128
        || id == "."
        || id == ".."
        || id.starts_with('.')
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(MonarrError::Parse(format!(
            "invalid Live TV entity id '{id}' (expected 1-128 ASCII [A-Za-z0-9._-], no leading '.')"
        )));
    }
    Ok(id)
}

impl LiveTvEngine {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        cfg: LiveTvModuleConfig,
        data_dir: PathBuf,
        db: Database,
        vault: SecretVault,
        http: HttpClientPool,
        admission: SharedAdmissionController,
        memory: Arc<MemoryPressureMonitor>,
        events: EventBus,
    ) -> Self {
        let hub = Arc::new(StreamHub::new(
            cfg.clone(),
            data_dir.clone(),
            db.clone(),
            vault.clone(),
            http.clone(),
            admission.clone(),
            Arc::clone(&memory),
            events.clone(),
        ));
        let dvr_tasks = Arc::new(dvr::DvrTaskLifecycle::new());
        let logos = LogoService::new(&data_dir, cfg.logo_cache_max_mb, &vault, http.clone())
            .unwrap_or_else(|e| {
                warn!(error = %e, "falling back to temp dir for LiveTv LogoService");
                let fallback = std::env::temp_dir().join("monarr-livetv-logos");
                LogoService::new(&fallback, cfg.logo_cache_max_mb, &vault, http.clone())
                    .unwrap_or_else(|e2| {
                        warn!(error = %e2, "temp dir unwritable; running LiveTv LogoService uncached");
                        LogoService::disabled(&vault, http.clone())
                    })
            });
        let movie_root = data_dir.join("media").join("movies");
        let tv_root = data_dir.join("media").join("tv");
        let staging_dir = data_dir.join("staging");
        Self {
            cfg,
            data_dir,
            db,
            vault,
            http,
            admission,
            memory,
            events,
            hub,
            dvr_tasks,
            xc_episodes: Arc::default(),
            logos,
            jellyfin_auth_token: None,
            movie_root,
            tv_root,
            staging_dir,
        }
    }

    /// Configure canonical library/staging directories for native DVR and on-demand IPTV VOD downloads.
    pub fn with_media_roots(
        mut self,
        movie_root: PathBuf,
        tv_root: PathBuf,
        staging_dir: PathBuf,
    ) -> Self {
        self.movie_root = movie_root;
        self.tv_root = tv_root;
        self.staging_dir = staging_dir;
        self
    }

    pub fn movie_root(&self) -> &PathBuf {
        &self.movie_root
    }

    pub fn tv_root(&self) -> &PathBuf {
        &self.tv_root
    }

    pub fn staging_dir(&self) -> &PathBuf {
        &self.staging_dir
    }

    /// Configure an optional server-side Jellyfin API auth token (for `/LiveTv/*` requests
    /// authenticated by `X-Emby-Token` / `Authorization: MediaBrowser` / `?api_key=`).
    pub fn with_jellyfin_auth_token(mut self, token: impl Into<String>) -> Self {
        let trimmed = token.into();
        let trimmed = trimmed.trim();
        self.jellyfin_auth_token = if trimmed.is_empty() {
            None
        } else {
            Some(SecretString::new(trimmed.to_string()))
        };
        self
    }

    pub fn jellyfin_auth_token(&self) -> Option<&SecretString> {
        self.jellyfin_auth_token.as_ref()
    }

    pub fn config(&self) -> &LiveTvModuleConfig {
        &self.cfg
    }

    pub fn data_dir(&self) -> &PathBuf {
        &self.data_dir
    }

    pub fn db(&self) -> &Database {
        &self.db
    }

    pub fn vault(&self) -> &SecretVault {
        &self.vault
    }

    pub fn http(&self) -> &HttpClientPool {
        &self.http
    }

    pub fn admission(&self) -> &SharedAdmissionController {
        &self.admission
    }

    pub fn memory(&self) -> &Arc<MemoryPressureMonitor> {
        &self.memory
    }

    pub fn events(&self) -> &EventBus {
        &self.events
    }

    pub fn hub(&self) -> &Arc<StreamHub> {
        &self.hub
    }

    pub(crate) fn xc_episodes(&self) -> &protocols::xtream_server::XcEpisodeIndex {
        &self.xc_episodes
    }

    pub(crate) fn dvr_tasks(&self) -> &dvr::DvrTaskLifecycle {
        &self.dvr_tasks
    }

    pub(crate) async fn shutdown_dvr_tasks(&self) {
        self.dvr_tasks.shutdown_and_drain().await;
    }

    pub fn logos(&self) -> &LogoService {
        &self.logos
    }

    /// Downstream protocol router (`/hdhr/*`, `/xc/*`, `/livetv/*`) mounted by `bin/monarr`.
    pub fn protocol_router(&self) -> Router {
        protocols::build_protocol_router(self.clone())
    }

    /// Admin-authenticated web `<video>` fMP4 player & browser download router
    /// (`/api/v1/livetv/channels/{id}/watch`, `/api/v1/livetv/vod/{id}/{watch,download}`).
    pub fn admin_stream_router(
        &self,
        session_hdr_name: &'static str,
        session_hdr_nonce: &'static str,
    ) -> Router {
        proxy::web_player::admin_stream_router(self.clone(), session_hdr_name, session_hdr_nonce)
    }

    /// Mint a 10-minute Vault-HMAC `wt_` query grant scoped to `(scope, id)` for `<video>`/`<a download>`.
    pub async fn livetv_mint_watch_ticket(&self, req: Value) -> Result<Value> {
        let scope = opt_nonempty_str(req.get("scope"))
            .ok_or_else(|| MonarrError::Parse("missing watch ticket scope".into()))?;
        if !matches!(scope.as_str(), "channel" | "vod" | "vod_download") {
            return Err(MonarrError::Parse(format!(
                "invalid watch ticket scope '{scope}' (expected 'channel', 'vod', or 'vod_download')"
            )));
        }
        let resource_id = opt_nonempty_str(req.get("id"))
            .ok_or_else(|| MonarrError::Parse("missing watch ticket resource id".into()))?;
        let token = self.hub.mint_web_watch_token(&scope, &resource_id)?;
        Ok(json!({
            "wt": token,
            "scope": scope,
            "id": resource_id,
            "expires_in_secs": 600,
        }))
    }

    /// Optional Jellyfin-compatible Live TV router (`/LiveTv/*`) merged under `/media`.
    pub fn jellyfin_livetv_router(&self) -> Router {
        protocols::build_jellyfin_livetv_router(self.clone())
    }

    // =========================================================================
    // Idempotent Boot Migration (`kv_settings["livetv_channels"]` -> `0031`)
    // =========================================================================

    /// Idempotently migrate legacy `kv_settings["livetv_channels"]` entries into normalized
    /// `livetv_sources("legacy-imported")` + Vault-encrypted `livetv_streams` + `livetv_channels`.
    /// Sets `kv_settings["livetv_legacy_migrated_v1"] = true` while preserving the original KV key
    /// intact for instant downgrade rollback.
    pub async fn migrate_legacy_kv_channels(&self) -> Result<usize> {
        if let Some(flag) = self.db.get_kv(LEGACY_KV_MIGRATED_KEY).await? {
            if flag.as_bool() == Some(true) {
                return Ok(0);
            }
        }

        let legacy: Vec<LiveChannelSpec> = self
            .db
            .get_kv(LEGACY_KV_CHANNELS_KEY)
            .await?
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default();

        if legacy.is_empty() {
            self.db
                .set_kv(LEGACY_KV_MIGRATED_KEY, &Value::Bool(true))
                .await?;
            return Ok(0);
        }

        let now = Utc::now().to_rfc3339();
        self.ensure_legacy_source(&now).await?;

        let mut migrated = 0usize;
        for spec in &legacy {
            self.mirror_legacy_channel_spec(spec, &now).await?;
            migrated += 1;
        }

        self.db
            .set_kv(LEGACY_KV_MIGRATED_KEY, &Value::Bool(true))
            .await?;
        info!(
            migrated,
            "migrated legacy kv_settings['livetv_channels'] into normalized 0031 tables"
        );
        Ok(migrated)
    }

    async fn ensure_legacy_source(&self, now: &str) -> Result<()> {
        if self
            .db
            .get_livetv_source(LEGACY_IMPORTED_SOURCE_ID)
            .await?
            .is_some()
        {
            return Ok(());
        }
        self.db
            .upsert_livetv_source(&LiveTvSourceRow {
                id: LEGACY_IMPORTED_SOURCE_ID.into(),
                name: "Legacy Imported Channels".into(),
                kind: "custom".into(),
                enabled: true,
                priority: 100,
                host_hint: None,
                vault_secret_key: None,
                user_agent: None,
                max_connections: 4,
                allow_private_ip: false,
                refresh_interval_secs: 86_400,
                filter_groups_json: "[]".into(),
                max_streams_cap: 25_000,
                account_status: Some("active".into()),
                account_expires_at: None,
                upstream_max_conns: None,
                last_sync_at: Some(now.to_string()),
                last_sync_streams: 0,
                last_error: None,
                sync_vod: false,
                sync_series: false,
                filter_vod_categories_json: "[]".into(),
                filter_series_categories_json: "[]".into(),
                dvr_preempt_live: true,
                default_stream_format: "ts".into(),
                created_at: now.to_string(),
                updated_at: now.to_string(),
            })
            .await
    }

    async fn mirror_legacy_channel_spec(&self, spec: &LiveChannelSpec, now: &str) -> Result<()> {
        self.ensure_legacy_source(now).await?;
        let stream_id = deterministic_stream_id(LEGACY_IMPORTED_SOURCE_ID, "live", &spec.id);
        let (ct, nonce, hint) =
            encrypt_livetv_stream_url(&self.vault, &stream_id, &spec.source_url)?;
        let stream_row = LiveTvStreamRow {
            id: stream_id.clone(),
            source_id: LEGACY_IMPORTED_SOURCE_ID.into(),
            external_id: spec.id.clone(),
            stream_kind: "live".into(),
            name: spec.name.clone(),
            tvg_id: spec.epg_id.clone(),
            tvg_name: Some(spec.name.clone()),
            tvg_logo_hint: None,
            group_title: Some("Monarr".into()),
            tvg_chno: Some(f64::from(spec.number)),
            container_ext: Some("ts".into()),
            url_ciphertext: Some(ct),
            url_nonce: Some(nonce),
            url_display_hint: Some(hint),
            codec_hint_json: None,
            catchup_meta_json: None,
            last_seen_at: now.to_string(),
            stale: false,
            consecutive_failures: 0,
            cooldown_until: None,
            last_error: None,
        };
        self.db.upsert_livetv_stream(&stream_row).await?;

        let slug = format!("{}-{}", slugify(&spec.name), slugify(&spec.id));
        let ch_row = LiveTvChannelRow {
            id: spec.id.clone(),
            xc_stream_id: None,
            channel_number: Some(f64::from(spec.number)),
            name: spec.name.clone(),
            slug,
            group_id: None,
            logo_url_hint: None,
            logo_cache_key: None,
            epg_channel_id: None,
            epg_match_mode: "auto".into(),
            dummy_epg_block_mins: 240,
            timeshift_mins: 0,
            stream_profile_id: Some("direct".into()),
            is_hd: true,
            is_favorite: false,
            catchup_mode: None,
            catchup_days: 0,
            catchup_source_template: None,
            enabled: true,
            created_at: now.to_string(),
            updated_at: now.to_string(),
        };
        self.db.upsert_livetv_channel(&ch_row).await?;
        self.db
            .set_livetv_channel_streams(
                &spec.id,
                &[LiveTvChannelStreamRow {
                    channel_id: spec.id.clone(),
                    stream_id,
                    priority: 0,
                    enabled: true,
                    profile_override_id: None,
                }],
            )
            .await?;
        Ok(())
    }

    // =========================================================================
    // 5 Legacy ControlPlane Methods (Preserved Verbatim for Backward Compat)
    // =========================================================================

    pub async fn list_live_channels(&self) -> Result<Value> {
        let channels = self.list_legacy_specs().await?;
        serde_json::to_value(channels).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    pub async fn upsert_live_channel(&self, req: Value) -> Result<Value> {
        let Ok(ch) = serde_json::from_value::<LiveChannelSpec>(req.clone()) else {
            // Additive Studio UI payloads ({ name, channel_number, group_id, ... }) delegate cleanly.
            return self.livetv_upsert_channel(req).await;
        };
        let now = Utc::now().to_rfc3339();
        let _ = self.mirror_legacy_channel_spec(&ch, &now).await;

        let mut list = self.list_legacy_specs().await?;
        list.retain(|existing| existing.id != ch.id);
        list.push(ch);
        list.sort_by_key(|c| c.number);
        let val = serde_json::to_value(&list).map_err(|e| MonarrError::Internal(e.to_string()))?;
        self.db.set_kv(LEGACY_KV_CHANNELS_KEY, &val).await?;
        Ok(val)
    }

    pub async fn livetv_import_m3u(&self, m3u: &str) -> Result<Value> {
        let parsed = parse_m3u_str(m3u, &HashSet::new(), 25_000);
        let imported_count = parsed.len();
        let mut channels = self.list_legacy_specs().await?;
        let mut next_number = channels.iter().map(|c| c.number).max().unwrap_or(0) + 1;
        let now = Utc::now().to_rfc3339();

        for (idx, entry) in parsed.into_iter().enumerate() {
            let number = entry
                .tvg_chno
                .map(|n| n.round() as u32)
                .filter(|n| *n > 0)
                .unwrap_or_else(|| {
                    let n = next_number;
                    next_number += 1;
                    n
                });
            let id = entry
                .tvg_id
                .clone()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| format!("m3u-ch-{}-{}", number, idx + 1));
            let spec = LiveChannelSpec {
                id,
                number,
                name: entry.display_name,
                source_url: entry.stream_url,
                epg_id: entry.tvg_id,
            };
            let _ = self.mirror_legacy_channel_spec(&spec, &now).await;
            channels.retain(|existing| existing.id != spec.id);
            channels.push(spec);
        }
        channels.sort_by_key(|c| c.number);
        let val =
            serde_json::to_value(&channels).map_err(|e| MonarrError::Internal(e.to_string()))?;
        self.db.set_kv(LEGACY_KV_CHANNELS_KEY, &val).await?;
        Ok(json!({
            "imported_count": imported_count,
            "channels": channels,
        }))
    }

    pub async fn livetv_m3u(&self) -> Result<String> {
        let channels = self.list_legacy_specs().await?;
        let mut out = String::from("#EXTM3U\n");
        for ch in channels {
            let tvg_id = ch.epg_id.as_deref().unwrap_or(&ch.id);
            out.push_str(&format!(
                "#EXTINF:-1 tvg-id=\"{}\" tvg-chno=\"{}\" group-title=\"Monarr\",{}\n{}\n",
                escape_m3u_attr(tvg_id),
                ch.number,
                sanitize_m3u_text(&ch.name),
                sanitize_m3u_url(&ch.source_url)
            ));
        }
        Ok(out)
    }

    pub async fn livetv_xmltv(&self) -> Result<String> {
        let channels = self.list_legacy_specs().await?;
        let items = self.db.list_catalog_items(None).await.unwrap_or_default();
        let now = Utc::now();
        let mut out = String::from(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<tv generator-info-name=\"Monarr\">\n",
        );
        for ch in &channels {
            let cid = ch.epg_id.as_deref().unwrap_or(&ch.id);
            out.push_str(&format!(
                "  <channel id=\"{}\">\n    <display-name>{}</display-name>\n  </channel>\n",
                escape_xml(cid),
                escape_xml(&ch.name)
            ));
        }
        for (idx, ch) in channels.iter().enumerate() {
            let cid = ch.epg_id.as_deref().unwrap_or(&ch.id);
            let prog_title = items
                .get(idx % items.len().max(1))
                .map(|i| i.title.as_str())
                .unwrap_or(&ch.name);
            let start = now.format("%Y%m%d%H%M%S +0000");
            let stop = (now + ChronoDuration::hours(1)).format("%Y%m%d%H%M%S +0000");
            out.push_str(&format!(
                "  <programme start=\"{start}\" stop=\"{stop}\" channel=\"{}\">\n    <title>{}</title>\n  </programme>\n",
                escape_xml(cid),
                escape_xml(prog_title)
            ));
        }
        out.push_str("</tv>\n");
        Ok(out)
    }

    async fn list_legacy_specs(&self) -> Result<Vec<LiveChannelSpec>> {
        let v = self.db.get_kv(LEGACY_KV_CHANNELS_KEY).await?;
        let mut channels: Vec<LiveChannelSpec> = v
            .and_then(|x| serde_json::from_value(x).ok())
            .unwrap_or_default();
        channels.sort_by_key(|c| c.number);
        Ok(channels)
    }

    // =========================================================================
    // 49 Additive Dispatcharr-Parity ControlPlane Methods (1-to-1 Signatures)
    // =========================================================================

    pub async fn livetv_status(&self) -> Result<Value> {
        let sources = self.db.list_livetv_sources().await?;
        let epg_sources = self.db.list_livetv_epg_sources().await?;
        let channels = self.db.list_livetv_channels_all().await?;
        let groups = self.db.list_livetv_channel_groups(true, true).await?;
        let clients = self.db.list_livetv_client_tokens().await?;
        let profiles = self.db.list_livetv_channel_profiles().await?;
        let telemetry = self.hub.telemetry_snapshot().await;
        let device_id = self.db.get_or_init_livetv_hdhr_device_id().await?;
        let enabled_channels = channels.iter().filter(|c| c.enabled).count();

        Ok(json!({
            "enabled": true,
            "hdhr_enabled": self.cfg.hdhr_enabled,
            "hdhr_device_id": device_id,
            "hdhr_allow_lan_unauthenticated": self.cfg.hdhr_allow_lan_unauthenticated,
            "hdhr_ssdp_enabled": self.cfg.hdhr_ssdp_enabled,
            "xc_enabled": self.cfg.xc_enabled,
            "source_count": sources.len(),
            "epg_source_count": epg_sources.len(),
            "channel_count": channels.len(),
            "enabled_channel_count": enabled_channels,
            "plex_channel_limit_warning": enabled_channels > 480,
            "group_count": groups.len(),
            "profile_count": profiles.len(),
            "client_count": clients.len(),
            "active_channels": telemetry.active_channels,
            "active_clients": telemetry.active_clients,
            "total_bitrate_bps": telemetry.total_bitrate_bps,
            "max_active_channels": self.cfg.max_active_channels,
            "max_total_clients": self.cfg.max_total_clients,
            "provider_slots": telemetry.provider_slots,
        }))
    }

    pub async fn livetv_list_sources(&self) -> Result<Value> {
        let sources = self.db.list_livetv_sources().await?;
        Ok(json!({ "sources": sources }))
    }

    pub async fn livetv_upsert_source(&self, req: Value) -> Result<Value> {
        let now = Utc::now().to_rfc3339();
        let id = match req
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(s) => validate_livetv_entity_id(s)?.to_string(),
            None => format!("src-{}", &Uuid::new_v4().simple().to_string()[..12]),
        };
        let existing = self.db.get_livetv_source(&id).await?;

        let name = req
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| existing.as_ref().map(|e| e.name.clone()))
            .ok_or_else(|| MonarrError::Parse("source 'name' is required".into()))?;
        let kind = req
            .get("kind")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .or_else(|| existing.as_ref().map(|e| e.kind.clone()))
            .unwrap_or_else(|| "m3u".into());
        if !matches!(
            kind.as_str(),
            "m3u" | "xtream" | "custom" | "monarr_virtual"
        ) {
            return Err(MonarrError::Parse(format!("invalid source kind '{kind}'")));
        }

        // Seal any write-only credentials directly into secrets_vault (zero plaintext in SQLite).
        let url_in = opt_nonempty_str(req.get("url"));
        let file_path_in = opt_nonempty_str(req.get("file_path"));
        let server_url_in = opt_nonempty_str(req.get("server_url"));
        let username_in = opt_nonempty_str(req.get("username"));
        let password_in = opt_nonempty_str(req.get("password"));
        let headers_in: Option<HashMap<String, String>> = req
            .get("headers")
            .and_then(|v| serde_json::from_value(v.clone()).ok());

        let has_secret_update = url_in.is_some()
            || file_path_in.is_some()
            || server_url_in.is_some()
            || username_in.is_some()
            || password_in.is_some()
            || headers_in.is_some();

        let mut vault_secret_key = existing.as_ref().and_then(|e| e.vault_secret_key.clone());
        let mut host_hint = opt_nonempty_str(req.get("host_hint"))
            .or_else(|| existing.as_ref().and_then(|e| e.host_hint.clone()));

        if has_secret_update {
            let mut payload = if let Some(vk) = vault_secret_key.as_deref() {
                ingest::load_source_secret(&self.db, &self.vault, vk)
                    .await?
                    .unwrap_or_default()
            } else {
                SourceSecretPayload::default()
            };
            if let Some(u) = url_in {
                host_hint = Url::parse(&u)
                    .ok()
                    .and_then(|p| p.host_str().map(str::to_string))
                    .or(host_hint);
                if kind == "xtream" && server_url_in.is_none() {
                    payload.server_url = Some(u.clone());
                }
                payload.url = Some(u);
            }
            if let Some(fp) = file_path_in {
                payload.file_path = Some(fp);
            }
            if let Some(su) = server_url_in {
                host_hint = Url::parse(&su)
                    .ok()
                    .and_then(|p| p.host_str().map(str::to_string))
                    .or(host_hint);
                payload.server_url = Some(su);
            }
            if let Some(u) = username_in {
                payload.username = Some(u);
            }
            if let Some(p) = password_in {
                payload.password = Some(p);
            }
            if let Some(h) = headers_in {
                payload.headers = h;
            }
            let vk = store_source_secret(
                &self.db,
                &self.vault,
                &id,
                &format!("Live TV Source: {name}"),
                &payload,
            )
            .await?;
            vault_secret_key = Some(vk);
        }

        let filter_groups_json = if let Some(fg) = req.get("filter_groups") {
            serde_json::to_string(fg).unwrap_or_else(|_| "[]".into())
        } else if let Some(s) = req.get("filter_groups_json").and_then(Value::as_str) {
            s.to_string()
        } else {
            existing
                .as_ref()
                .map(|e| e.filter_groups_json.clone())
                .unwrap_or_else(|| "[]".into())
        };

        let filter_vod_categories_json = if let Some(fg) = req.get("filter_vod_categories") {
            serde_json::to_string(fg).unwrap_or_else(|_| "[]".into())
        } else if let Some(s) = req
            .get("filter_vod_categories_json")
            .and_then(Value::as_str)
        {
            s.to_string()
        } else {
            existing
                .as_ref()
                .map(|e| e.filter_vod_categories_json.clone())
                .unwrap_or_else(|| "[]".into())
        };
        let filter_series_categories_json = if let Some(fg) = req.get("filter_series_categories") {
            serde_json::to_string(fg).unwrap_or_else(|_| "[]".into())
        } else if let Some(s) = req
            .get("filter_series_categories_json")
            .and_then(Value::as_str)
        {
            s.to_string()
        } else {
            existing
                .as_ref()
                .map(|e| e.filter_series_categories_json.clone())
                .unwrap_or_else(|| "[]".into())
        };
        let default_stream_format = opt_nonempty_str(req.get("default_stream_format"))
            .map(|s| s.to_ascii_lowercase())
            .filter(|s| matches!(s.as_str(), "ts" | "m3u8"))
            .or_else(|| existing.as_ref().map(|e| e.default_stream_format.clone()))
            .unwrap_or_else(|| "ts".into());

        let row = LiveTvSourceRow {
            id: id.clone(),
            name,
            kind,
            enabled: req
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or_else(|| existing.as_ref().is_none_or(|e| e.enabled)),
            priority: req
                .get("priority")
                .and_then(Value::as_i64)
                .map(|v| v as i32)
                .unwrap_or_else(|| existing.as_ref().map(|e| e.priority).unwrap_or(100)),
            host_hint,
            vault_secret_key,
            user_agent: opt_nonempty_str(req.get("user_agent"))
                .or_else(|| existing.as_ref().and_then(|e| e.user_agent.clone())),
            max_connections: req
                .get("max_connections")
                .and_then(Value::as_i64)
                .unwrap_or_else(|| existing.as_ref().map(|e| e.max_connections).unwrap_or(1))
                .max(1),
            allow_private_ip: req
                .get("allow_private_ip")
                .and_then(Value::as_bool)
                .unwrap_or_else(|| existing.as_ref().is_some_and(|e| e.allow_private_ip)),
            refresh_interval_secs: req
                .get("refresh_interval_secs")
                .and_then(Value::as_i64)
                .unwrap_or_else(|| {
                    existing
                        .as_ref()
                        .map(|e| e.refresh_interval_secs)
                        .unwrap_or(self.cfg.source_refresh_secs as i64)
                })
                .max(300),
            filter_groups_json,
            max_streams_cap: req
                .get("max_streams_cap")
                .and_then(Value::as_i64)
                .unwrap_or_else(|| {
                    existing
                        .as_ref()
                        .map(|e| e.max_streams_cap)
                        .unwrap_or(100_000)
                })
                .clamp(1, 500_000),
            account_status: existing.as_ref().and_then(|e| e.account_status.clone()),
            account_expires_at: existing.as_ref().and_then(|e| e.account_expires_at),
            upstream_max_conns: existing.as_ref().and_then(|e| e.upstream_max_conns),
            last_sync_at: existing.as_ref().and_then(|e| e.last_sync_at.clone()),
            last_sync_streams: existing.as_ref().map(|e| e.last_sync_streams).unwrap_or(0),
            last_error: existing.as_ref().and_then(|e| e.last_error.clone()),
            sync_vod: req
                .get("sync_vod")
                .and_then(Value::as_bool)
                .unwrap_or_else(|| existing.as_ref().is_none_or(|e| e.sync_vod)),
            sync_series: req
                .get("sync_series")
                .and_then(Value::as_bool)
                .unwrap_or_else(|| existing.as_ref().is_none_or(|e| e.sync_series)),
            filter_vod_categories_json,
            filter_series_categories_json,
            dvr_preempt_live: req
                .get("dvr_preempt_live")
                .and_then(Value::as_bool)
                .unwrap_or_else(|| existing.as_ref().is_none_or(|e| e.dvr_preempt_live)),
            default_stream_format,
            created_at: existing
                .as_ref()
                .map(|e| e.created_at.clone())
                .unwrap_or_else(|| now.clone()),
            updated_at: now,
        };

        self.db.upsert_livetv_source(&row).await?;
        if has_secret_update {
            // An `xtream_epg` guide is fetched from this source's server with these credentials.
            self.db
                .clear_livetv_epg_validators_for_parent(&row.id)
                .await?;
        }
        Ok(json!({ "source": row }))
    }

    pub async fn livetv_delete_source(&self, id: &str) -> Result<Value> {
        if let Some(src) = self.db.get_livetv_source(id).await? {
            if let Some(vk) = src.vault_secret_key {
                let _ = self.db.delete_vault_secret(&vk).await;
            }
        }
        let deleted = self.db.delete_livetv_source(id).await?;
        Ok(json!({ "deleted": deleted, "id": id }))
    }

    pub async fn livetv_sync_source(&self, id: &str) -> Result<Value> {
        let source = self
            .db
            .get_livetv_source(id)
            .await?
            .ok_or_else(|| MonarrError::NotFound(format!("Live TV source '{id}' not found")))?;
        let summary = sync_source_with_allowed_roots(
            &self.db,
            &self.vault,
            &self.http,
            &self.events,
            &self.data_dir,
            &self.cfg.allowed_local_roots,
            &source,
        )
        .await?;
        serde_json::to_value(summary).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    pub async fn livetv_probe_source(&self, req: Value) -> Result<Value> {
        ingest::onboarding::probe_provider(self, req).await
    }

    pub async fn livetv_onboard_source(&self, req: Value) -> Result<Value> {
        ingest::onboarding::onboard_source(self, req).await
    }

    pub async fn livetv_list_stream_profiles(&self) -> Result<Value> {
        let profiles = self.db.list_livetv_stream_profiles().await?;
        Ok(json!({ "stream_profiles": profiles }))
    }

    pub async fn livetv_upsert_stream_profile(&self, req: Value) -> Result<Value> {
        let now = Utc::now().to_rfc3339();
        let id = match opt_nonempty_str(req.get("id")) {
            Some(s) => validate_livetv_entity_id(&s)?.to_string(),
            None => format!("sp-{}", &Uuid::new_v4().simple().to_string()[..10]),
        };
        let existing = self.db.get_livetv_stream_profile(&id).await?;
        let name = opt_nonempty_str(req.get("name"))
            .or_else(|| existing.as_ref().map(|e| e.name.clone()))
            .ok_or_else(|| MonarrError::Parse("stream profile 'name' is required".into()))?;
        let kind = opt_nonempty_str(req.get("kind"))
            .map(|s| s.to_ascii_lowercase())
            .or_else(|| existing.as_ref().map(|e| e.kind.clone()))
            .unwrap_or_else(|| "direct_ts".into());
        if !matches!(
            kind.as_str(),
            "direct_ts" | "redirect" | "hls_to_ts" | "ffmpeg_remux" | "ffmpeg_transcode"
        ) {
            return Err(MonarrError::Parse(format!(
                "invalid stream profile kind '{kind}'"
            )));
        }

        let ffmpeg_args_json = if let Some(arr) = req.get("ffmpeg_args") {
            let parsed: Vec<String> = serde_json::from_value(arr.clone())
                .map_err(|e| MonarrError::Parse(format!("invalid ffmpeg_args array: {e}")))?;
            monarr_kernel::validate_ffmpeg_extra_args(&parsed)?;
            serde_json::to_string(&parsed).unwrap_or_else(|_| "[]".into())
        } else if let Some(s) = req.get("ffmpeg_args_json").and_then(Value::as_str) {
            let parsed: Vec<String> = serde_json::from_str(s)
                .map_err(|e| MonarrError::Parse(format!("invalid ffmpeg_args_json array: {e}")))?;
            monarr_kernel::validate_ffmpeg_extra_args(&parsed)?;
            serde_json::to_string(&parsed).unwrap_or_else(|_| "[]".into())
        } else {
            existing
                .as_ref()
                .map(|e| e.ffmpeg_args_json.clone())
                .unwrap_or_else(|| "[]".into())
        };

        let row = LiveTvStreamProfileRow {
            id,
            name,
            kind,
            output_format: opt_nonempty_str(req.get("output_format"))
                .or_else(|| existing.as_ref().map(|e| e.output_format.clone()))
                .unwrap_or_else(|| "mpegts".into()),
            audio_codec: opt_nonempty_str(req.get("audio_codec"))
                .or_else(|| existing.as_ref().map(|e| e.audio_codec.clone()))
                .unwrap_or_else(|| "copy".into()),
            hw_accel_override: opt_nonempty_str(req.get("hw_accel_override"))
                .or_else(|| existing.as_ref().and_then(|e| e.hw_accel_override.clone())),
            ffmpeg_args_json,
            user_agent_override: opt_nonempty_str(req.get("user_agent_override")).or_else(|| {
                existing
                    .as_ref()
                    .and_then(|e| e.user_agent_override.clone())
            }),
            startup_timeout_secs: req
                .get("startup_timeout_secs")
                .and_then(Value::as_i64)
                .unwrap_or_else(|| {
                    existing
                        .as_ref()
                        .map(|e| e.startup_timeout_secs)
                        .unwrap_or(10)
                })
                .clamp(2, 60),
            read_timeout_secs: req
                .get("read_timeout_secs")
                .and_then(Value::as_i64)
                .unwrap_or_else(|| existing.as_ref().map(|e| e.read_timeout_secs).unwrap_or(12))
                .clamp(2, 120),
            allow_redirect_expose: req
                .get("allow_redirect_expose")
                .and_then(Value::as_bool)
                .unwrap_or_else(|| existing.as_ref().is_some_and(|e| e.allow_redirect_expose)),
            is_default: req
                .get("is_default")
                .and_then(Value::as_bool)
                .unwrap_or_else(|| existing.as_ref().is_some_and(|e| e.is_default)),
            created_at: existing
                .as_ref()
                .map(|e| e.created_at.clone())
                .unwrap_or_else(|| now.clone()),
            updated_at: now,
        };
        self.db.upsert_livetv_stream_profile(&row).await?;
        Ok(json!({ "stream_profile": row }))
    }

    pub async fn livetv_delete_stream_profile(&self, id: &str) -> Result<Value> {
        let deleted = self.db.delete_livetv_stream_profile(id).await?;
        Ok(json!({ "deleted": deleted, "id": id }))
    }

    pub async fn livetv_list_groups(
        &self,
        include_adult: bool,
        include_hidden: bool,
    ) -> Result<Value> {
        let groups = self
            .db
            .list_livetv_channel_groups(include_adult, include_hidden)
            .await?;
        Ok(json!({ "groups": groups }))
    }

    pub async fn livetv_upsert_group(&self, req: Value) -> Result<Value> {
        let now = Utc::now().to_rfc3339();
        let id = match opt_nonempty_str(req.get("id")) {
            Some(s) => validate_livetv_entity_id(&s)?.to_string(),
            None => format!("grp-{}", &Uuid::new_v4().simple().to_string()[..12]),
        };
        let existing = self.db.get_livetv_channel_group(&id).await?;
        let name = opt_nonempty_str(req.get("name"))
            .or_else(|| existing.as_ref().map(|e| e.name.clone()))
            .ok_or_else(|| MonarrError::Parse("group 'name' is required".into()))?;
        let row = LiveTvChannelGroupRow {
            id,
            xc_category_id: req
                .get("xc_category_id")
                .and_then(Value::as_i64)
                .or_else(|| existing.as_ref().and_then(|e| e.xc_category_id)),
            is_adult: req
                .get("is_adult")
                .and_then(Value::as_bool)
                .unwrap_or_else(|| {
                    existing
                        .as_ref()
                        .map(|e| e.is_adult)
                        .unwrap_or_else(|| is_adult_group_name(&name))
                }),
            name,
            sort_order: req
                .get("sort_order")
                .and_then(Value::as_i64)
                .map(|v| v as i32)
                .unwrap_or_else(|| existing.as_ref().map(|e| e.sort_order).unwrap_or(0)),
            hidden: req
                .get("hidden")
                .and_then(Value::as_bool)
                .unwrap_or_else(|| existing.as_ref().is_some_and(|e| e.hidden)),
            created_at: existing
                .as_ref()
                .map(|e| e.created_at.clone())
                .unwrap_or_else(|| now.clone()),
            updated_at: now,
        };
        self.db.upsert_livetv_channel_group(&row).await?;
        Ok(json!({ "group": row }))
    }

    pub async fn livetv_delete_group(&self, id: &str) -> Result<Value> {
        let deleted = self.db.delete_livetv_channel_group(id).await?;
        Ok(json!({ "deleted": deleted, "id": id }))
    }

    pub async fn livetv_list_channels_page(&self, query: Value) -> Result<Value> {
        let filter = LiveTvChannelFilter {
            group_id: opt_nonempty_str(query.get("group_id")),
            profile_id: opt_nonempty_str(query.get("profile_id")),
            search: opt_nonempty_str(query.get("search"))
                .or_else(|| opt_nonempty_str(query.get("q"))),
            enabled_only: query
                .get("enabled_only")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            include_adult: query
                .get("include_adult")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            include_hidden_groups: query
                .get("include_hidden_groups")
                .and_then(Value::as_bool)
                .unwrap_or(true),
            limit: query
                .get("limit")
                .and_then(Value::as_u64)
                .map(|v| v as usize)
                .unwrap_or(100),
            offset: query
                .get("offset")
                .and_then(Value::as_u64)
                .map(|v| v as usize)
                .unwrap_or(0),
        };
        let page = self.db.list_livetv_channels_page(filter).await?;
        let mut val =
            serde_json::to_value(&page).map_err(|e| MonarrError::Internal(e.to_string()))?;
        if let Some(items) = val.get_mut("items").and_then(Value::as_array_mut) {
            for (ch, item) in page.items.iter().zip(items.iter_mut()) {
                if let Some(obj) = item.as_object_mut() {
                    let logo_signed_path = ch
                        .logo_url_hint
                        .as_ref()
                        .map(|_| self.logos.signed_logo_path(&ch.id));
                    obj.insert(
                        "logo_signed_path".into(),
                        logo_signed_path.map(Value::String).unwrap_or(Value::Null),
                    );
                }
            }
        }
        Ok(val)
    }

    pub async fn livetv_get_channel(&self, id: &str) -> Result<Value> {
        let ch = self
            .db
            .get_livetv_channel(id)
            .await?
            .ok_or_else(|| MonarrError::NotFound(format!("channel '{id}' not found")))?;
        let streams = self.db.list_livetv_channel_bound_streams(id).await?;
        let logo_signed_path = ch
            .logo_url_hint
            .as_ref()
            .map(|_| self.logos.signed_logo_path(&ch.id));
        Ok(json!({
            "channel": ch,
            "bound_streams": streams,
            "logo_signed_path": logo_signed_path,
        }))
    }

    pub async fn livetv_upsert_channel(&self, req: Value) -> Result<Value> {
        let now = Utc::now().to_rfc3339();
        let id = match opt_nonempty_str(req.get("id")) {
            Some(s) => validate_livetv_entity_id(&s)?.to_string(),
            None => format!("ch-{}", &Uuid::new_v4().simple().to_string()[..12]),
        };
        let existing = self.db.get_livetv_channel(&id).await?;
        let name = opt_nonempty_str(req.get("name"))
            .or_else(|| existing.as_ref().map(|e| e.name.clone()))
            .ok_or_else(|| MonarrError::Parse("channel 'name' is required".into()))?;
        let slug = opt_nonempty_str(req.get("slug"))
            .or_else(|| existing.as_ref().map(|e| e.slug.clone()))
            .unwrap_or_else(|| {
                let short: String = id
                    .chars()
                    .rev()
                    .take(6)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect();
                format!("{}-{}", slugify(&name), short)
            });

        let epg_channel_id = if req.get("epg_channel_id").is_some() {
            match opt_nonempty_str(req.get("epg_channel_id")) {
                Some(raw_id) if !raw_id.starts_with("ec-") => {
                    match self.db.find_livetv_epg_channel_by_xmltv_id(&raw_id).await? {
                        Some(found) => Some(found.id),
                        None => Some(raw_id),
                    }
                }
                other => other,
            }
        } else {
            existing.as_ref().and_then(|e| e.epg_channel_id.clone())
        };

        let row = LiveTvChannelRow {
            id: id.clone(),
            xc_stream_id: req
                .get("xc_stream_id")
                .and_then(Value::as_i64)
                .or_else(|| existing.as_ref().and_then(|e| e.xc_stream_id)),
            channel_number: req
                .get("channel_number")
                .and_then(Value::as_f64)
                .or_else(|| existing.as_ref().and_then(|e| e.channel_number)),
            name,
            slug,
            group_id: if req.get("group_id").is_some() {
                opt_nonempty_str(req.get("group_id"))
            } else {
                existing.as_ref().and_then(|e| e.group_id.clone())
            },
            logo_url_hint: if req.get("logo_url_hint").is_some() {
                opt_nonempty_str(req.get("logo_url_hint"))
            } else {
                existing.as_ref().and_then(|e| e.logo_url_hint.clone())
            },
            logo_cache_key: existing.as_ref().and_then(|e| e.logo_cache_key.clone()),
            epg_channel_id,
            epg_match_mode: opt_nonempty_str(req.get("epg_match_mode"))
                .or_else(|| existing.as_ref().map(|e| e.epg_match_mode.clone()))
                .unwrap_or_else(|| "auto".into()),
            dummy_epg_block_mins: req
                .get("dummy_epg_block_mins")
                .and_then(Value::as_i64)
                .unwrap_or_else(|| {
                    existing
                        .as_ref()
                        .map(|e| e.dummy_epg_block_mins)
                        .unwrap_or(240)
                })
                .clamp(15, 1440),
            timeshift_mins: req
                .get("timeshift_mins")
                .and_then(Value::as_i64)
                .unwrap_or_else(|| existing.as_ref().map(|e| e.timeshift_mins).unwrap_or(0))
                .clamp(-1440, 1440),
            stream_profile_id: if req.get("stream_profile_id").is_some() {
                opt_nonempty_str(req.get("stream_profile_id"))
            } else {
                existing.as_ref().and_then(|e| e.stream_profile_id.clone())
            },
            is_hd: req
                .get("is_hd")
                .and_then(Value::as_bool)
                .unwrap_or_else(|| existing.as_ref().is_none_or(|e| e.is_hd)),
            is_favorite: req
                .get("is_favorite")
                .and_then(Value::as_bool)
                .unwrap_or_else(|| existing.as_ref().is_some_and(|e| e.is_favorite)),
            catchup_mode: if req.get("catchup_mode").is_some() {
                opt_nonempty_str(req.get("catchup_mode"))
            } else {
                existing.as_ref().and_then(|e| e.catchup_mode.clone())
            },
            catchup_days: req
                .get("catchup_days")
                .and_then(Value::as_i64)
                .unwrap_or_else(|| existing.as_ref().map(|e| e.catchup_days).unwrap_or(0))
                .clamp(0, 30),
            catchup_source_template: if req.get("catchup_source_template").is_some() {
                opt_nonempty_str(req.get("catchup_source_template"))
            } else {
                existing
                    .as_ref()
                    .and_then(|e| e.catchup_source_template.clone())
            },
            enabled: req
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or_else(|| existing.as_ref().is_none_or(|e| e.enabled)),
            created_at: existing
                .as_ref()
                .map(|e| e.created_at.clone())
                .unwrap_or_else(|| now.clone()),
            updated_at: now,
        };
        self.db.upsert_livetv_channel(&row).await?;
        let saved = self.db.get_livetv_channel(&id).await?.unwrap_or(row);
        Ok(json!({ "channel": saved }))
    }

    pub async fn livetv_delete_channel(&self, id: &str) -> Result<Value> {
        let deleted = self.db.delete_livetv_channel(id).await?;
        Ok(json!({ "deleted": deleted, "id": id }))
    }

    pub async fn livetv_get_channel_streams(&self, channel_id: &str) -> Result<Value> {
        let streams = self
            .db
            .list_livetv_channel_bound_streams(channel_id)
            .await?;
        Ok(json!({ "channel_id": channel_id, "streams": streams }))
    }

    pub async fn livetv_set_channel_streams(&self, channel_id: &str, req: Value) -> Result<Value> {
        let raw_items = req
            .get("streams")
            .or_else(|| req.get("bindings"))
            .or_else(|| req.as_array().map(|_| &req))
            .and_then(Value::as_array)
            .ok_or_else(|| {
                MonarrError::Parse("expected 'streams' array for channel bindings".into())
            })?;

        let mut bindings = Vec::with_capacity(raw_items.len());
        for (idx, item) in raw_items.iter().enumerate() {
            let stream_id = item
                .get("stream_id")
                .and_then(Value::as_str)
                .or_else(|| item.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| MonarrError::Parse("binding missing stream_id".into()))?
                .to_string();
            let priority = item
                .get("priority")
                .and_then(Value::as_i64)
                .map(|v| v as i32)
                .unwrap_or(idx as i32);
            let enabled = item.get("enabled").and_then(Value::as_bool).unwrap_or(true);
            let profile_override_id = opt_nonempty_str(item.get("profile_override_id"));
            bindings.push(LiveTvChannelStreamRow {
                channel_id: channel_id.to_string(),
                stream_id,
                priority,
                enabled,
                profile_override_id,
            });
        }
        self.db
            .set_livetv_channel_streams(channel_id, &bindings)
            .await?;
        let updated = self
            .db
            .list_livetv_channel_bound_streams(channel_id)
            .await?;
        Ok(json!({ "channel_id": channel_id, "streams": updated }))
    }

    pub async fn livetv_list_streams_page(&self, query: Value) -> Result<Value> {
        let filter = LiveTvStreamFilter {
            source_id: opt_nonempty_str(query.get("source_id")),
            stream_kind: opt_nonempty_str(query.get("stream_kind")),
            group_title: opt_nonempty_str(query.get("group_title")),
            search: opt_nonempty_str(query.get("search"))
                .or_else(|| opt_nonempty_str(query.get("q"))),
            include_stale: query
                .get("include_stale")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            limit: query
                .get("limit")
                .and_then(Value::as_u64)
                .map(|v| v as usize)
                .unwrap_or(100),
            offset: query
                .get("offset")
                .and_then(Value::as_u64)
                .map(|v| v as usize)
                .unwrap_or(0),
        };
        let include_adult = query
            .get("include_adult")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let mut page = self.db.list_livetv_streams_page(filter).await?;
        if !include_adult {
            page.items
                .retain(|s| !s.group_title.as_deref().is_some_and(is_adult_group_name));
        }
        serde_json::to_value(page).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    pub async fn livetv_list_channel_profiles(&self) -> Result<Value> {
        let profiles = self.db.list_livetv_channel_profiles().await?;
        let mut enriched = Vec::with_capacity(profiles.len());
        for p in profiles {
            let items = self.db.list_livetv_channel_profile_items(&p.id).await?;
            let count = items.len();
            enriched.push(json!({
                "id": p.id,
                "name": p.name,
                "description": p.description,
                "default_stream_profile_id": p.default_stream_profile_id,
                "hdhr_tuner_cap": p.hdhr_tuner_cap,
                "is_hdhr_default": p.is_hdhr_default,
                "created_at": p.created_at,
                "updated_at": p.updated_at,
                "profile": p,
                "channel_count": count,
                "plex_channel_limit_warning": count > 480,
                "items": items,
            }));
        }
        Ok(json!({
            "profiles": enriched,
            "channel_profiles": enriched,
        }))
    }

    pub async fn livetv_upsert_channel_profile(&self, req: Value) -> Result<Value> {
        let now = Utc::now().to_rfc3339();
        let id = match opt_nonempty_str(req.get("id")) {
            Some(s) => validate_livetv_entity_id(&s)?.to_string(),
            None => format!("cp-{}", &Uuid::new_v4().simple().to_string()[..12]),
        };
        let existing = self.db.get_livetv_channel_profile(&id).await?;
        let name = opt_nonempty_str(req.get("name"))
            .or_else(|| existing.as_ref().map(|e| e.name.clone()))
            .ok_or_else(|| MonarrError::Parse("channel profile 'name' is required".into()))?;
        let row = LiveTvChannelProfileRow {
            id,
            name,
            description: opt_nonempty_str(req.get("description"))
                .or_else(|| existing.as_ref().and_then(|e| e.description.clone())),
            default_stream_profile_id: if req.get("default_stream_profile_id").is_some() {
                opt_nonempty_str(req.get("default_stream_profile_id"))
            } else {
                existing
                    .as_ref()
                    .and_then(|e| e.default_stream_profile_id.clone())
            },
            hdhr_tuner_cap: req
                .get("hdhr_tuner_cap")
                .and_then(Value::as_i64)
                .filter(|v| *v > 0)
                .or_else(|| existing.as_ref().and_then(|e| e.hdhr_tuner_cap)),
            is_hdhr_default: req
                .get("is_hdhr_default")
                .and_then(Value::as_bool)
                .unwrap_or_else(|| existing.as_ref().is_some_and(|e| e.is_hdhr_default)),
            created_at: existing
                .as_ref()
                .map(|e| e.created_at.clone())
                .unwrap_or_else(|| now.clone()),
            updated_at: now,
        };
        self.db.upsert_livetv_channel_profile(&row).await?;
        Ok(json!({ "channel_profile": row }))
    }

    pub async fn livetv_delete_channel_profile(&self, id: &str) -> Result<Value> {
        let deleted = self.db.delete_livetv_channel_profile(id).await?;
        Ok(json!({ "deleted": deleted, "id": id }))
    }

    pub async fn livetv_set_channel_profile_items(
        &self,
        profile_id: &str,
        req: Value,
    ) -> Result<Value> {
        let raw_items = req
            .get("items")
            .or_else(|| req.get("channels"))
            .or_else(|| req.as_array().map(|_| &req))
            .and_then(Value::as_array)
            .ok_or_else(|| MonarrError::Parse("expected 'items' array for profile items".into()))?;
        let mut items = Vec::with_capacity(raw_items.len());
        for it in raw_items {
            let channel_id = it
                .get("channel_id")
                .and_then(Value::as_str)
                .or_else(|| it.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| MonarrError::Parse("profile item missing channel_id".into()))?
                .to_string();
            let custom_number = it.get("custom_number").and_then(Value::as_f64);
            items.push(LiveTvChannelProfileItemRow {
                profile_id: profile_id.to_string(),
                channel_id,
                custom_number,
            });
        }
        self.db
            .set_livetv_channel_profile_items(profile_id, &items)
            .await?;
        let count = items.len();
        Ok(json!({
            "profile_id": profile_id,
            "channel_count": count,
            "plex_channel_limit_warning": count > 480,
            "items": items,
        }))
    }

    pub async fn livetv_list_rules(&self) -> Result<Value> {
        let rules = self.db.list_livetv_curation_rules().await?;
        Ok(json!({ "rules": rules }))
    }

    pub async fn livetv_upsert_rule(&self, req: Value) -> Result<Value> {
        let now = Utc::now().to_rfc3339();
        let id = match opt_nonempty_str(req.get("id")) {
            Some(s) => validate_livetv_entity_id(&s)?.to_string(),
            None => format!("rule-{}", &Uuid::new_v4().simple().to_string()[..12]),
        };
        let existing = self
            .db
            .list_livetv_curation_rules()
            .await?
            .into_iter()
            .find(|r| r.id == id);
        let name = opt_nonempty_str(req.get("name"))
            .or_else(|| existing.as_ref().map(|e| e.name.clone()))
            .ok_or_else(|| MonarrError::Parse("curation rule 'name' is required".into()))?;
        let action_kind = opt_nonempty_str(req.get("action_kind"))
            .or_else(|| existing.as_ref().map(|e| e.action_kind.clone()))
            .unwrap_or_else(|| "auto_create_channel".into());
        let action_params_json = if let Some(p) = req.get("action_params") {
            serde_json::to_string(p).unwrap_or_else(|_| "{}".into())
        } else if let Some(s) = req.get("action_params_json").and_then(Value::as_str) {
            s.to_string()
        } else {
            existing
                .as_ref()
                .map(|e| e.action_params_json.clone())
                .unwrap_or_else(|| "{}".into())
        };

        let row = LiveTvCurationRuleRow {
            id,
            name,
            priority: req
                .get("priority")
                .and_then(Value::as_i64)
                .map(|v| v as i32)
                .or_else(|| existing.as_ref().map(|e| e.priority))
                .unwrap_or(100),
            enabled: req
                .get("enabled")
                .and_then(Value::as_bool)
                .or_else(|| existing.as_ref().map(|e| e.enabled))
                .unwrap_or(true),
            match_source_id: if req.get("match_source_id").is_some() {
                opt_nonempty_str(req.get("match_source_id"))
            } else {
                existing.as_ref().and_then(|e| e.match_source_id.clone())
            },
            match_group_regex: if req.get("match_group_regex").is_some() {
                opt_nonempty_str(req.get("match_group_regex"))
            } else {
                existing.as_ref().and_then(|e| e.match_group_regex.clone())
            },
            match_name_regex: if req.get("match_name_regex").is_some() {
                opt_nonempty_str(req.get("match_name_regex"))
            } else {
                existing.as_ref().and_then(|e| e.match_name_regex.clone())
            },
            action_kind,
            action_params_json,
            created_at: existing
                .as_ref()
                .map(|e| e.created_at.clone())
                .unwrap_or_else(|| now.clone()),
            updated_at: now,
        };
        self.db.upsert_livetv_curation_rule(&row).await?;
        Ok(json!({ "rule": row }))
    }

    pub async fn livetv_delete_rule(&self, id: &str) -> Result<Value> {
        let deleted = self.db.delete_livetv_curation_rule(id).await?;
        Ok(json!({ "deleted": deleted, "id": id }))
    }

    pub async fn livetv_rules_preview(&self, req: Value) -> Result<Value> {
        let rule_ids: Option<Vec<String>> =
            req.get("rule_ids").and_then(Value::as_array).map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            });
        let plan = preview_curation_rules(&self.db, rule_ids.as_deref()).await?;
        serde_json::to_value(plan).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    pub async fn livetv_rules_apply(&self, req: Value) -> Result<Value> {
        let rule_ids: Option<Vec<String>> =
            req.get("rule_ids").and_then(Value::as_array).map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            });
        let expected_hash = opt_nonempty_str(req.get("plan_hash"));
        let res =
            apply_curation_rules(&self.db, rule_ids.as_deref(), expected_hash.as_deref()).await?;
        serde_json::to_value(res).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    pub async fn livetv_list_epg_sources(&self) -> Result<Value> {
        let sources = self.db.list_livetv_epg_sources().await?;
        Ok(json!({ "epg_sources": sources }))
    }

    pub async fn livetv_upsert_epg_source(&self, req: Value) -> Result<Value> {
        let now = Utc::now().to_rfc3339();
        let id = match opt_nonempty_str(req.get("id")) {
            Some(s) => validate_livetv_entity_id(&s)?.to_string(),
            None => format!("epg-{}", &Uuid::new_v4().simple().to_string()[..12]),
        };
        let existing = self.db.get_livetv_epg_source(&id).await?;
        let name = opt_nonempty_str(req.get("name"))
            .or_else(|| existing.as_ref().map(|e| e.name.clone()))
            .ok_or_else(|| MonarrError::Parse("EPG source 'name' is required".into()))?;
        let kind = opt_nonempty_str(req.get("kind"))
            .map(|s| s.to_ascii_lowercase())
            .or_else(|| existing.as_ref().map(|e| e.kind.clone()))
            .unwrap_or_else(|| "xmltv_url".into());
        if !matches!(
            kind.as_str(),
            "xmltv_url" | "xmltv_file" | "xtream_epg" | "schedules_direct"
        ) {
            return Err(MonarrError::Parse(format!(
                "invalid EPG source kind '{kind}'"
            )));
        }

        let mut vault_secret_key = existing.as_ref().and_then(|e| e.vault_secret_key.clone());
        let mut url_hint = opt_nonempty_str(req.get("url_hint"))
            .or_else(|| existing.as_ref().and_then(|e| e.url_hint.clone()));
        let mut location_changed = false;

        if kind == "schedules_direct" {
            if let (Some(u), Some(p)) = (
                opt_nonempty_str(req.get("username")),
                opt_nonempty_str(req.get("password"))
                    .or_else(|| opt_nonempty_str(req.get("password_sha1"))),
            ) {
                let vk = epg_vault_key(&id);
                let sd_secret = epg::sd::SchedulesDirectSecret {
                    username: u,
                    password_sha1: opt_nonempty_str(req.get("password_sha1")),
                    password: opt_nonempty_str(req.get("password")).or(Some(p)),
                    api_base: opt_nonempty_str(req.get("api_base")),
                    lineups: req
                        .get("lineups")
                        .and_then(Value::as_array)
                        .map(|a| {
                            a.iter()
                                .filter_map(Value::as_str)
                                .map(str::to_string)
                                .collect()
                        })
                        .unwrap_or_default(),
                };
                store_json_vault_secret(
                    &self.db,
                    &self.vault,
                    &vk,
                    &format!("Live TV Schedules Direct: {name}"),
                    "schedules_direct",
                    &sd_secret,
                )
                .await?;
                vault_secret_key = Some(vk);
            }
        } else {
            let url_in = opt_nonempty_str(req.get("url"));
            let file_in = opt_nonempty_str(req.get("file_path"));
            let headers_in: Option<HashMap<String, String>> = req
                .get("headers")
                .and_then(|v| serde_json::from_value(v.clone()).ok());
            if url_in.is_some() || file_in.is_some() || headers_in.is_some() {
                location_changed = true;
                let vk = epg_vault_key(&id);
                let mut payload: EpgSecretPayload = if vault_secret_key.is_some() {
                    ingest::load_json_vault_secret(&self.db, &self.vault, &vk)
                        .await?
                        .unwrap_or_default()
                } else {
                    EpgSecretPayload::default()
                };
                if let Some(u) = url_in {
                    url_hint = Some(redact_url_secrets(&u));
                    payload.url = Some(u);
                }
                if let Some(fp) = file_in {
                    payload.file_path = Some(fp);
                }
                if let Some(h) = headers_in {
                    payload.headers = h;
                }
                store_json_vault_secret(
                    &self.db,
                    &self.vault,
                    &vk,
                    &format!("Live TV EPG: {name}"),
                    url_hint.as_deref().unwrap_or("configured"),
                    &payload,
                )
                .await?;
                vault_secret_key = Some(vk);
            }
        }

        let mut row = LiveTvEpgSourceRow {
            id,
            name,
            kind,
            source_id: opt_nonempty_str(req.get("source_id"))
                .or_else(|| existing.as_ref().and_then(|e| e.source_id.clone())),
            vault_secret_key,
            url_hint,
            priority: req
                .get("priority")
                .and_then(Value::as_i64)
                .map(|v| v as i32)
                .unwrap_or_else(|| existing.as_ref().map(|e| e.priority).unwrap_or(100)),
            refresh_interval_secs: req
                .get("refresh_interval_secs")
                .and_then(Value::as_i64)
                .unwrap_or_else(|| {
                    existing
                        .as_ref()
                        .map(|e| e.refresh_interval_secs)
                        .unwrap_or(self.cfg.epg_refresh_secs as i64)
                })
                .max(300),
            retention_past_hours: req
                .get("retention_past_hours")
                .and_then(Value::as_i64)
                .unwrap_or_else(|| {
                    existing
                        .as_ref()
                        .map(|e| e.retention_past_hours)
                        .unwrap_or(i64::from(self.cfg.default_retention_past_hours))
                })
                .clamp(1, 168),
            retention_future_hours: req
                .get("retention_future_hours")
                .and_then(Value::as_i64)
                .unwrap_or_else(|| {
                    existing
                        .as_ref()
                        .map(|e| e.retention_future_hours)
                        .unwrap_or(i64::from(self.cfg.default_retention_future_hours))
                })
                .clamp(1, 336),
            ingest_matched_only: req
                .get("ingest_matched_only")
                .and_then(Value::as_bool)
                .unwrap_or_else(|| existing.as_ref().is_none_or(|e| e.ingest_matched_only)),
            allow_private_ip: req
                .get("allow_private_ip")
                .and_then(Value::as_bool)
                .unwrap_or_else(|| existing.as_ref().is_some_and(|e| e.allow_private_ip)),
            enabled: req
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or_else(|| existing.as_ref().is_none_or(|e| e.enabled)),
            etag: existing.as_ref().and_then(|e| e.etag.clone()),
            last_modified: existing.as_ref().and_then(|e| e.last_modified.clone()),
            last_sync_at: existing.as_ref().and_then(|e| e.last_sync_at.clone()),
            last_channel_count: existing.as_ref().map(|e| e.last_channel_count).unwrap_or(0),
            last_programme_count: existing
                .as_ref()
                .map(|e| e.last_programme_count)
                .unwrap_or(0),
            last_error: existing.as_ref().and_then(|e| e.last_error.clone()),
            created_at: existing
                .as_ref()
                .map(|e| e.created_at.clone())
                .unwrap_or_else(|| now.clone()),
            updated_at: now,
        };
        // The validators vouch for a guide fetched and filtered with the old settings.
        if location_changed
            || existing.as_ref().is_some_and(|e| {
                e.kind != row.kind
                    || e.source_id != row.source_id
                    || e.ingest_matched_only != row.ingest_matched_only
                    || e.retention_past_hours != row.retention_past_hours
                    || e.retention_future_hours != row.retention_future_hours
            })
        {
            row.etag = None;
            row.last_modified = None;
        }
        self.db.upsert_livetv_epg_source(&row).await?;
        Ok(json!({ "epg_source": row }))
    }

    pub async fn livetv_delete_epg_source(&self, id: &str) -> Result<Value> {
        if let Some(src) = self.db.get_livetv_epg_source(id).await? {
            if let Some(vk) = src.vault_secret_key {
                let _ = self.db.delete_vault_secret(&vk).await;
            }
        }
        let deleted = self.db.delete_livetv_epg_source(id).await?;
        Ok(json!({ "deleted": deleted, "id": id }))
    }

    pub async fn livetv_sync_epg_source(&self, id: &str) -> Result<Value> {
        let source = self
            .db
            .get_livetv_epg_source(id)
            .await?
            .ok_or_else(|| MonarrError::NotFound(format!("EPG source '{id}' not found")))?;
        let summary = sync_epg_source_with_allowed_roots(
            &self.db,
            &self.vault,
            &self.http,
            &self.admission,
            &self.memory,
            &self.events,
            &self.data_dir,
            &self.cfg.allowed_local_roots,
            &source,
            true,
        )
        .await?;
        serde_json::to_value(summary).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    pub async fn livetv_list_epg_channels(&self, query: Value) -> Result<Value> {
        let epg_source_id = opt_nonempty_str(query.get("epg_source_id"));
        let q = opt_nonempty_str(query.get("q")).map(|s| s.chars().take(128).collect::<String>());
        let limit = query
            .get("limit")
            .and_then(Value::as_u64)
            .map(|v| v as usize)
            .unwrap_or(50)
            .clamp(1, 200);
        let rows = self
            .db
            .search_livetv_epg_channels(epg_source_id.as_deref(), q.as_deref(), limit)
            .await?;
        let source_names: std::collections::HashMap<String, String> = self
            .db
            .list_livetv_epg_sources()
            .await?
            .into_iter()
            .map(|s| (s.id, s.name))
            .collect();
        let epg_channels: Vec<Value> = rows
            .into_iter()
            .map(|r| {
                let src_name = source_names
                    .get(&r.epg_source_id)
                    .cloned()
                    .unwrap_or_default();
                json!({
                    "id": r.id,
                    "epg_source_id": r.epg_source_id,
                    "epg_source_name": src_name,
                    "xmltv_id": r.xmltv_id,
                    "display_name": r.display_name,
                    "normalized_name": r.normalized_name,
                })
            })
            .collect();
        let total_returned = epg_channels.len();
        Ok(json!({
            "epg_channels": epg_channels,
            "total_returned": total_returned,
        }))
    }

    pub async fn livetv_epg_guide(&self, query: Value) -> Result<Value> {
        let now_utc = Utc::now().timestamp();
        let start_utc = query
            .get("start_utc")
            .or_else(|| query.get("start"))
            .and_then(Value::as_i64)
            .unwrap_or(now_utc);
        let hours = query
            .get("hours")
            .and_then(Value::as_i64)
            .unwrap_or(6)
            .clamp(1, 168);
        let end_utc = query
            .get("end_utc")
            .or_else(|| query.get("stop_utc"))
            .or_else(|| query.get("stop"))
            .and_then(Value::as_i64)
            .unwrap_or_else(|| start_utc.saturating_add(hours * 3600));
        let limit = query
            .get("limit")
            .and_then(Value::as_u64)
            .map(|v| v as usize)
            .unwrap_or(5000);
        let include_adult = query
            .get("include_adult")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let filter_channel_ids: Option<HashSet<String>> =
            query.get("channel_ids").and_then(Value::as_array).map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            });

        let page = self
            .db
            .list_livetv_channels_page(LiveTvChannelFilter {
                group_id: opt_nonempty_str(query.get("group_id")),
                profile_id: opt_nonempty_str(query.get("profile_id")),
                enabled_only: true,
                include_adult,
                include_hidden_groups: false,
                limit: 500,
                offset: 0,
                ..Default::default()
            })
            .await?;

        let channels: Vec<LiveTvChannelRow> = page
            .items
            .into_iter()
            .filter(|c| {
                filter_channel_ids
                    .as_ref()
                    .is_none_or(|s| s.contains(&c.id))
            })
            .collect();

        let epg_ids: Vec<String> = channels
            .iter()
            .filter_map(|c| c.epg_channel_id.clone())
            .filter(|id| !id.trim().is_empty())
            .collect();
        let epg_meta = self.db.get_livetv_epg_channels_by_ids(&epg_ids).await?;
        let (progs, playout_revs) = playout::resolve_epg_programmes_with_playout(
            self, &channels, start_utc, end_utc, limit,
        )
        .await?;
        let enriched_channels: Vec<Value> = channels
            .iter()
            .map(|ch| {
                let mut val = serde_json::to_value(ch).unwrap_or_else(|_| json!({}));
                if let Some(obj) = val.as_object_mut() {
                    let ch_progs = progs.get(&ch.id).cloned().unwrap_or_default();
                    obj.insert(
                        "programmes".into(),
                        serde_json::to_value(ch_progs).unwrap_or_else(|_| json!([])),
                    );
                    if let Some(meta) = ch.epg_channel_id.as_deref().and_then(|id| epg_meta.get(id))
                    {
                        obj.insert("epg_channel_display_name".into(), json!(meta.display_name));
                        obj.insert("epg_xmltv_id".into(), json!(meta.xmltv_id));
                    } else {
                        obj.insert("epg_channel_display_name".into(), Value::Null);
                        obj.insert("epg_xmltv_id".into(), Value::Null);
                    }
                    if let Some(rev) = playout_revs.get(&ch.id) {
                        obj.insert("playout_revision".into(), json!(rev));
                    }
                    let logo_signed_path = ch
                        .logo_url_hint
                        .as_ref()
                        .map(|_| self.logos.signed_logo_path(&ch.id));
                    obj.insert(
                        "logo_signed_path".into(),
                        logo_signed_path.map(Value::String).unwrap_or(Value::Null),
                    );
                }
                val
            })
            .collect();
        Ok(json!({
            "start_utc": start_utc,
            "end_utc": end_utc,
            "channels": enriched_channels,
            "programmes": progs,
            "playout_revisions": playout_revs,
        }))
    }

    pub async fn livetv_epg_now(&self, query: Value) -> Result<Value> {
        let now_utc = query
            .get("at_utc")
            .and_then(Value::as_i64)
            .unwrap_or_else(|| Utc::now().timestamp());
        let include_adult = query
            .get("include_adult")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let page = self
            .db
            .list_livetv_channels_page(LiveTvChannelFilter {
                group_id: opt_nonempty_str(query.get("group_id")),
                profile_id: opt_nonempty_str(query.get("profile_id")),
                enabled_only: true,
                include_adult,
                include_hidden_groups: false,
                limit: 500,
                offset: 0,
                ..Default::default()
            })
            .await?;

        let (progs_map, playout_revs) = playout::resolve_epg_programmes_with_playout(
            self,
            &page.items,
            now_utc.saturating_sub(3600),
            now_utc.saturating_add(12 * 3600),
            5000,
        )
        .await?;

        let entries: Vec<Value> = page
            .items
            .iter()
            .map(|ch| {
                let list = progs_map.get(&ch.id).map(Vec::as_slice).unwrap_or(&[]);
                let now_p = list
                    .iter()
                    .find(|p| p.start_utc <= now_utc && p.stop_utc > now_utc);
                let next_p = list.iter().find(|p| p.start_utc > now_utc);
                let logo_signed_path = ch
                    .logo_url_hint
                    .as_ref()
                    .map(|_| self.logos.signed_logo_path(&ch.id));
                json!({
                    "channel_id": ch.id,
                    "channel_number": ch.channel_number,
                    "channel_name": ch.name,
                    "logo_signed_path": logo_signed_path,
                    "playout_revision": playout_revs.get(&ch.id).copied(),
                    "now": now_p,
                    "next": next_p,
                })
            })
            .collect();

        Ok(json!({
            "at_utc": now_utc,
            "items": entries,
            "playout_revisions": playout_revs,
        }))
    }

    pub async fn livetv_epg_automatch_preview(&self, req: Value) -> Result<Value> {
        let channel_ids: Option<Vec<String>> =
            req.get("channel_ids").and_then(Value::as_array).map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            });
        let min_conf = req
            .get("min_confidence")
            .and_then(Value::as_f64)
            .unwrap_or(0.86);
        let preview = preview_automatch(&self.db, channel_ids.as_deref(), min_conf).await?;
        serde_json::to_value(preview).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    pub async fn livetv_epg_automatch_apply(&self, req: Value) -> Result<Value> {
        let explicit: Option<Vec<(String, String)>> = req
            .get("assignments")
            .or_else(|| req.get("matches"))
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|item| {
                        let cid = item.get("channel_id")?.as_str()?.to_string();
                        let eid = item
                            .get("proposed_epg_channel_id")
                            .or_else(|| item.get("epg_channel_id"))?
                            .as_str()?
                            .to_string();
                        Some((cid, eid))
                    })
                    .collect()
            });
        let channel_ids: Option<Vec<String>> =
            req.get("channel_ids").and_then(Value::as_array).map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            });
        let min_conf = req
            .get("min_confidence")
            .and_then(Value::as_f64)
            .unwrap_or(0.86);
        let res = apply_automatch(
            &self.db,
            explicit.as_deref(),
            channel_ids.as_deref(),
            min_conf,
        )
        .await?;
        serde_json::to_value(res).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    pub async fn livetv_list_clients(&self) -> Result<Value> {
        let clients = self.db.list_livetv_client_tokens().await?;
        Ok(json!({ "clients": clients }))
    }

    pub async fn livetv_upsert_client(&self, req: Value) -> Result<Value> {
        let now = Utc::now().to_rfc3339();
        let id = match opt_nonempty_str(req.get("id")) {
            Some(s) => validate_livetv_entity_id(&s)?.to_string(),
            None => format!("cli-{}", &Uuid::new_v4().simple().to_string()[..12]),
        };
        let existing = self.db.get_livetv_client_token(&id).await?;
        let name = opt_nonempty_str(req.get("name"))
            .or_else(|| existing.as_ref().map(|e| e.name.clone()))
            .ok_or_else(|| MonarrError::Parse("client 'name' is required".into()))?;

        // Validate both supported representations before generating any credentials.
        let invalid_network =
            || MonarrError::Parse("Enter valid client IP addresses or CIDR networks".into());
        let allowed_cidrs_json = if let Some(arr) = req.get("allowed_cidrs") {
            serde_json::to_string(arr).map_err(|_| invalid_network())?
        } else if let Some(raw) = req.get("allowed_cidrs_json") {
            raw.as_str().ok_or_else(invalid_network)?.to_owned()
        } else {
            existing
                .as_ref()
                .map(|e| e.allowed_cidrs_json.clone())
                .unwrap_or_else(|| "[]".into())
        };
        let networks: Vec<String> =
            serde_json::from_str(&allowed_cidrs_json).map_err(|_| invalid_network())?;
        for network in networks {
            let cidr = network.trim();
            let address = cidr
                .split('/')
                .next()
                .unwrap_or_default()
                .trim()
                .parse()
                .map_err(|_| invalid_network())?;
            if !protocols::auth::ip_matches_cidr(address, cidr) {
                return Err(invalid_network());
            }
        }

        let (token_prefix, token_hash, raw_token_once) = if let Some(ref ex) = existing {
            (ex.token_prefix.clone(), ex.token_hash.clone(), None)
        } else {
            let (raw, prefix, hash) = generate_client_token()?;
            (prefix, hash, Some(raw))
        };

        let allow_xc = req
            .get("allow_xc")
            .and_then(Value::as_bool)
            .unwrap_or_else(|| existing.as_ref().is_none_or(|e| e.allow_xc));

        let explicit_xc_username = opt_nonempty_str(req.get("xc_username"));
        let xc_username = if let Some(u) = explicit_xc_username {
            Some(u)
        } else if let Some(ref ex) = existing {
            if req
                .get("xc_username")
                .is_some_and(|v| v.as_str().is_some_and(|s| s.trim().is_empty()))
            {
                None
            } else {
                ex.xc_username.clone()
            }
        } else if allow_xc {
            Some(format!("u_{}", &Uuid::new_v4().simple().to_string()[..10]))
        } else {
            None
        };

        let (xc_password_hash, xc_password_once) = if let Some(ref ex) = existing {
            if xc_username.is_some() && ex.xc_password_hash.is_none() {
                let (pw, hash) = generate_xc_password(&self.vault)?;
                (Some(hash), Some(pw))
            } else {
                (ex.xc_password_hash.clone(), None)
            }
        } else if xc_username.is_some() {
            let (pw, hash) = generate_xc_password(&self.vault)?;
            (Some(hash), Some(pw))
        } else {
            (None, None)
        };

        let row = LiveTvClientTokenRow {
            id,
            name,
            user_id: opt_nonempty_str(req.get("user_id"))
                .or_else(|| existing.as_ref().and_then(|e| e.user_id.clone())),
            profile_id: if req.get("profile_id").is_some() {
                opt_nonempty_str(req.get("profile_id"))
            } else {
                existing.as_ref().and_then(|e| e.profile_id.clone())
            },
            stream_profile_id: if req.get("stream_profile_id").is_some() {
                opt_nonempty_str(req.get("stream_profile_id"))
            } else {
                existing.as_ref().and_then(|e| e.stream_profile_id.clone())
            },
            token_prefix,
            token_hash,
            xc_username,
            xc_password_hash,
            allowed_cidrs_json,
            max_concurrent_streams: req
                .get("max_concurrent_streams")
                .and_then(Value::as_i64)
                .unwrap_or_else(|| {
                    existing
                        .as_ref()
                        .map(|e| e.max_concurrent_streams)
                        .unwrap_or(2)
                })
                .clamp(1, 32),
            allow_hdhr: req
                .get("allow_hdhr")
                .and_then(Value::as_bool)
                .unwrap_or_else(|| existing.as_ref().is_none_or(|e| e.allow_hdhr)),
            allow_xc,
            allow_m3u: req
                .get("allow_m3u")
                .and_then(Value::as_bool)
                .unwrap_or_else(|| existing.as_ref().is_none_or(|e| e.allow_m3u)),
            allow_vod: req
                .get("allow_vod")
                .and_then(Value::as_bool)
                .unwrap_or_else(|| existing.as_ref().is_some_and(|e| e.allow_vod)),
            allow_adult_groups: req
                .get("allow_adult_groups")
                .and_then(Value::as_bool)
                .unwrap_or_else(|| existing.as_ref().is_some_and(|e| e.allow_adult_groups)),
            enabled: req
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or_else(|| existing.as_ref().is_none_or(|e| e.enabled)),
            expires_at: if req.get("expires_at").is_some() {
                opt_nonempty_str(req.get("expires_at"))
            } else {
                existing.as_ref().and_then(|e| e.expires_at.clone())
            },
            revoked_at: existing.as_ref().and_then(|e| e.revoked_at.clone()),
            last_used_at: existing.as_ref().and_then(|e| e.last_used_at.clone()),
            last_ip: existing.as_ref().and_then(|e| e.last_ip.clone()),
            created_at: existing
                .as_ref()
                .map(|e| e.created_at.clone())
                .unwrap_or(now),
        };
        self.db
            .save_livetv_client_token(&row, existing.as_ref())
            .await?;
        Ok(json!({
            "client": row,
            "token_once": raw_token_once,
            "raw_token": raw_token_once,
            "xc_username": row.xc_username,
            "xc_password_once": xc_password_once,
            "raw_xc_password": xc_password_once,
        }))
    }

    pub async fn livetv_rotate_client(&self, id: &str) -> Result<Value> {
        let mut row = self
            .db
            .get_livetv_client_token(id)
            .await?
            .ok_or_else(|| MonarrError::NotFound(format!("client token '{id}' not found")))?;
        if !protocols::auth::is_client_active(&row) {
            return Err(MonarrError::Policy(
                "Live TV client is inactive. Issue a new token to grant access.".into(),
            ));
        }
        let existing = row.clone();
        let (raw_token, prefix, hash) = generate_client_token()?;
        row.token_prefix = prefix;
        row.token_hash = hash;
        let xc_password_once = if row.xc_username.is_some() {
            let (pw, pw_hash) = generate_xc_password(&self.vault)?;
            row.xc_password_hash = Some(pw_hash);
            Some(pw)
        } else {
            None
        };
        self.db
            .save_livetv_client_token(&row, Some(&existing))
            .await?;
        Ok(json!({
            "client": row,
            "token_once": raw_token,
            "raw_token": raw_token,
            "xc_username": row.xc_username,
            "xc_password_once": xc_password_once,
            "raw_xc_password": xc_password_once,
        }))
    }

    pub async fn livetv_revoke_client(&self, id: &str) -> Result<Value> {
        let revoked = self.db.revoke_livetv_client_token(id).await?;
        Ok(json!({ "revoked": revoked, "id": id }))
    }

    pub async fn livetv_delete_client(&self, id: &str) -> Result<Value> {
        let deleted = self.db.delete_livetv_client_token(id).await?;
        Ok(json!({ "deleted": deleted, "id": id }))
    }

    pub async fn livetv_endpoints_preview(
        &self,
        client_id: Option<&str>,
        base_url: Option<&str>,
    ) -> Result<Value> {
        let base = base_url
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or(self.cfg.hdhr_base_url.as_deref())
            .unwrap_or("http://127.0.0.1:8787")
            .trim_end_matches('/');
        let device_id = self.db.get_or_init_livetv_hdhr_device_id().await?;

        let client = if let Some(cid) = client_id.filter(|s| !s.trim().is_empty()) {
            self.db.get_livetv_client_token(cid).await?
        } else {
            self.db
                .list_livetv_client_tokens()
                .await?
                .into_iter()
                .next()
        };

        let token_placeholder = client
            .as_ref()
            .map(|c| format!("{}…", c.token_prefix))
            .unwrap_or_else(|| "<CLIENT_TOKEN>".into());
        let xc_user = client
            .as_ref()
            .and_then(|c| c.xc_username.clone())
            .unwrap_or_else(|| "<XC_USERNAME>".into());

        let hdhr_base = format!("{base}/hdhr/{token_placeholder}");
        let m3u_url = format!("{base}/livetv/m3u/{token_placeholder}");
        let xmltv_url = format!("{base}/livetv/epg/{token_placeholder}.xml");
        let xc_url = format!("{base}/xc");

        Ok(json!({
            "base_url": base,
            "hdhr_device_id": device_id,
            "hdhr_allow_lan_unauthenticated": self.cfg.hdhr_allow_lan_unauthenticated,
            "client": client,
            "hdhr_url": hdhr_base,
            "m3u_url": m3u_url,
            "xmltv_url": xmltv_url,
            "xc_url": xc_url,
            "endpoints": {
                "hdhr_discover": format!("{base}/hdhr/{token_placeholder}/discover.json"),
                "hdhr_base": hdhr_base,
                "hdhr_lan_base": if self.cfg.hdhr_allow_lan_unauthenticated {
                    Some(format!("{base}/hdhr"))
                } else {
                    None
                },
                "m3u": m3u_url,
                "xmltv": xmltv_url,
                "xmltv_gz": format!("{base}/livetv/epg/{token_placeholder}.xml.gz"),
                "xc_server": xc_url,
                "xc_username": xc_user,
                "xc_player_api": format!("{base}/xc/player_api.php"),
                "jellyfin_livetv": format!("{base}/media/LiveTv/Info"),
            }
        }))
    }

    pub async fn livetv_list_sessions(&self) -> Result<Value> {
        Ok(self.hub.list_sessions_json().await)
    }

    pub async fn livetv_session_kick(&self, session_id: &str) -> Result<Value> {
        let kicked = self.hub.kick_client(session_id).await?;
        Ok(json!({ "kicked": kicked, "session_id": session_id }))
    }

    pub async fn livetv_channel_kick(&self, channel_id: &str) -> Result<Value> {
        let kicked_count = self.hub.kick_channel(channel_id).await?;
        Ok(json!({
            "kicked": kicked_count > 0,
            "kicked_count": kicked_count,
            "channel_id": channel_id,
        }))
    }

    pub async fn livetv_session_failover(&self, channel_id: &str) -> Result<Value> {
        let signalled = self.hub.force_failover(channel_id).await?;
        Ok(json!({ "signalled": signalled, "channel_id": channel_id }))
    }

    pub async fn livetv_session_reconnect(&self, channel_id: &str) -> Result<Value> {
        let signalled = self.hub.reconnect_channel(channel_id).await?;
        Ok(json!({ "signalled": signalled, "channel_id": channel_id }))
    }

    pub async fn livetv_telemetry_snapshot(&self) -> Result<Value> {
        let snap = self.hub.telemetry_snapshot().await;
        serde_json::to_value(snap).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    pub async fn livetv_telemetry_subscribe(
        &self,
    ) -> Result<tokio::sync::broadcast::Receiver<Value>> {
        Ok(self.hub.telemetry_subscribe())
    }

    pub async fn livetv_vod_mappings(&self, query: Value) -> Result<Value> {
        let source_id = opt_nonempty_str(query.get("source_id"));
        let vod_kind = opt_nonempty_str(query.get("vod_kind"));
        let category_name = opt_nonempty_str(query.get("category_name"));
        let search = opt_nonempty_str(query.get("search"));
        let sort = opt_nonempty_str(query.get("sort"));
        let year_min = query.get("year_min").and_then(Value::as_i64);
        let year_max = query.get("year_max").and_then(Value::as_i64);
        let starts_with = opt_nonempty_str(query.get("starts_with"));
        let container_ext = opt_nonempty_str(query.get("container_ext"));
        let library_status = opt_nonempty_str(query.get("library_status"));
        let limit = query
            .get("limit")
            .and_then(Value::as_u64)
            .map(|v| v as usize)
            .unwrap_or(100);
        let offset = query
            .get("offset")
            .and_then(Value::as_u64)
            .map(|v| v as usize)
            .unwrap_or(0);
        let include_adult = query
            .get("include_adult")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let page = self
            .db
            .list_livetv_vod_mappings_filtered(LiveTvVodFilter {
                source_id,
                vod_kind,
                category_name,
                search,
                sort,
                year_min,
                year_max,
                starts_with,
                container_ext,
                library_status,
                include_adult,
                limit,
                offset,
            })
            .await?;
        let mapping_ids: Vec<String> = page.items.iter().map(|m| m.id.clone()).collect();
        let dl_rows = self
            .db
            .list_livetv_vod_downloads_for_mappings(&mapping_ids)
            .await
            .unwrap_or_default();
        let status_rank = |s: &str| match s {
            "downloading" => 6,
            "importing" => 5,
            "queued" => 4,
            "failed" => 3,
            "completed" => 2,
            "cancelled" => 1,
            _ => 0,
        };
        let mut best_dl: std::collections::HashMap<&str, &monarr_db::livetv::LiveTvVodDownloadRow> =
            std::collections::HashMap::new();
        for dl in &dl_rows {
            best_dl
                .entry(dl.mapping_id.as_str())
                .and_modify(|cur| {
                    if status_rank(&dl.status) > status_rank(&cur.status) {
                        *cur = dl;
                    }
                })
                .or_insert(dl);
        }
        let mut enriched = Vec::with_capacity(page.items.len());
        for row in &page.items {
            if !include_adult
                && row
                    .category_name
                    .as_deref()
                    .is_some_and(is_adult_group_name)
            {
                continue;
            }
            let mut obj = match serde_json::to_value(row)
                .map_err(|e| MonarrError::Internal(e.to_string()))?
            {
                Value::Object(m) => m,
                _ => continue,
            };
            let poster_url = protocols::m3u_out::extract_vod_poster_url(&row.metadata_json)
                .map(|_| self.logos.signed_logo_path(&format!("vod_{}", row.id)));
            let meta_val: Value = serde_json::from_str(&row.metadata_json).unwrap_or(Value::Null);
            let rating = meta_val.get("rating").and_then(|v| {
                v.as_f64()
                    .or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
                    .filter(|n| n.is_finite() && *n > 0.0 && *n <= 10.0)
            });
            let opt_meta_str = |key: &str| -> Option<String> {
                meta_val
                    .get(key)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            };
            let added_at = meta_val.get("added").and_then(|v| {
                v.as_i64()
                    .or_else(|| v.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
                    .filter(|n| *n > 0)
            });
            let dl_opt = best_dl.get(row.id.as_str()).copied();
            let in_library = row.catalog_item_id.is_some()
                || dl_rows
                    .iter()
                    .any(|d| d.mapping_id == row.id && d.status == "completed");
            obj.insert(
                "poster_url".into(),
                poster_url.map(Value::String).unwrap_or(Value::Null),
            );
            obj.insert(
                "rating".into(),
                rating.map(|r| json!(r)).unwrap_or(Value::Null),
            );
            obj.insert(
                "plot".into(),
                opt_meta_str("plot")
                    .map(Value::String)
                    .unwrap_or(Value::Null),
            );
            obj.insert(
                "genre".into(),
                opt_meta_str("genre")
                    .map(Value::String)
                    .unwrap_or(Value::Null),
            );
            obj.insert(
                "added_at".into(),
                added_at.map(|n| json!(n)).unwrap_or(Value::Null),
            );
            obj.insert("in_library".into(), Value::Bool(in_library));
            obj.insert(
                "download_status".into(),
                dl_opt
                    .map(|d| Value::String(d.status.clone()))
                    .unwrap_or(Value::Null),
            );
            obj.insert(
                "download_id".into(),
                dl_opt
                    .map(|d| Value::String(d.id.clone()))
                    .unwrap_or(Value::Null),
            );
            obj.insert(
                "download_bytes".into(),
                dl_opt
                    .map(|d| json!(d.bytes_downloaded))
                    .unwrap_or(Value::Null),
            );
            obj.insert(
                "download_total_bytes".into(),
                dl_opt
                    .and_then(|d| d.total_bytes)
                    .map(|n| json!(n))
                    .unwrap_or(Value::Null),
            );
            obj.insert(
                "download_error".into(),
                dl_opt
                    .and_then(|d| d.error_msg.clone())
                    .map(Value::String)
                    .unwrap_or(Value::Null),
            );
            enriched.push(Value::Object(obj));
        }
        Ok(json!({
            "items": enriched,
            "total": page.total,
            "limit": page.limit,
            "offset": page.offset,
        }))
    }

    pub async fn livetv_vod_sync(&self, req: Value) -> Result<Value> {
        let target_source_id = opt_nonempty_str(req.get("source_id"));
        let background = req
            .get("background")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let sources = self.db.list_livetv_sources().await?;
        let mut results = Vec::new();
        for src in sources
            .into_iter()
            .filter(|s| s.enabled && s.kind.eq_ignore_ascii_case("xtream"))
        {
            if let Some(ref tid) = target_source_id {
                if &src.id != tid {
                    continue;
                }
            }
            if background {
                let started = ingest::onboarding::spawn_background_vod_sync(self, src.clone());
                results.push(json!({
                    "source_id": src.id,
                    "source_name": src.name,
                    "background_started": started,
                }));
            } else {
                let (vod, series, warn_opt) = ingest::xtream::sync_xtream_vod_and_series(
                    &self.db,
                    &self.vault,
                    &self.http,
                    &self.data_dir,
                    &src,
                )
                .await?;
                results.push(json!({
                    "source_id": src.id,
                    "source_name": src.name,
                    "vod_synced": vod,
                    "series_synced": series,
                    "warning": warn_opt,
                }));
            }
        }
        Ok(json!({ "synced": results }))
    }

    // =========================================================================
    // Background Scheduler Helpers
    // =========================================================================

    async fn run_due_source_syncs(&self) {
        let Ok(sources) = self.db.list_livetv_sources().await else {
            return;
        };
        let now = Utc::now();
        for src in sources.into_iter().filter(|s| s.enabled) {
            if matches!(src.kind.as_str(), "custom" | "monarr_virtual") {
                continue;
            }
            let interval = src.refresh_interval_secs.max(300);
            let due = match src
                .last_sync_at
                .as_deref()
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            {
                Some(last) => (now - last.with_timezone(&Utc)).num_seconds() >= interval,
                None => true,
            };
            if due {
                if let Err(e) = sync_source_with_allowed_roots(
                    &self.db,
                    &self.vault,
                    &self.http,
                    &self.events,
                    &self.data_dir,
                    &self.cfg.allowed_local_roots,
                    &src,
                )
                .await
                {
                    warn!(source = %src.id, error = %e, "scheduled Live TV source sync failed");
                }
            }
        }
    }

    async fn run_due_epg_syncs(&self) {
        let Ok(sources) = self.db.list_livetv_epg_sources().await else {
            return;
        };
        let now = Utc::now();
        for src in sources.into_iter().filter(|s| s.enabled) {
            let interval = src.refresh_interval_secs.max(300);
            let due = match src
                .last_sync_at
                .as_deref()
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            {
                Some(last) => (now - last.with_timezone(&Utc)).num_seconds() >= interval,
                None => true,
            };
            if due {
                if let Err(e) = sync_epg_source_with_allowed_roots(
                    &self.db,
                    &self.vault,
                    &self.http,
                    &self.admission,
                    &self.memory,
                    &self.events,
                    &self.data_dir,
                    &self.cfg.allowed_local_roots,
                    &src,
                    false,
                )
                .await
                {
                    debug!(epg_source = %src.id, error = %e, "scheduled Live TV EPG sync skipped/failed");
                }
            }
        }
        // Always prune expired EPG rows even if no source synced this cycle.
        let past_cutoff = now
            .timestamp()
            .saturating_sub(i64::from(self.cfg.default_retention_past_hours.max(1)) * 3600);
        let _ = self.db.prune_livetv_epg_programmes(past_cutoff).await;
    }

    async fn run_maintenance(&self) {
        let _ = self.logos.prune_if_over_quota().await;
        let active = self.hub.active_channel_ids().await;
        let _ = cleanup_orphan_hls_dirs(&self.data_dir, &active);
    }

    // =========================================================================
    // Virtual Library Playout Scheduling (§15.4)
    // =========================================================================

    pub async fn publish_playout_revision(
        &self,
        req: playout::PlayoutPublishRequest,
    ) -> Result<playout::PersistedChannelPlayout> {
        playout::publish_playout_revision(self, req).await
    }

    pub async fn get_playout_state(
        &self,
        channel_id: &str,
    ) -> Result<Option<playout::PersistedChannelPlayout>> {
        playout::load_channel_playout(self, channel_id).await
    }

    pub async fn project_playout_guide(
        &self,
        channel_id: &str,
        window_start_utc: i64,
        window_end_utc: i64,
    ) -> Result<Vec<playout::PlayoutGuideEntry>> {
        playout::project_playout_guide(self, channel_id, window_start_utc, window_end_utc).await
    }

    pub async fn resolve_playout_tune(
        &self,
        channel_id: &str,
        at_utc: i64,
    ) -> Result<playout::PlayoutTuneResolution> {
        playout::resolve_playout_tune(self, channel_id, at_utc).await
    }

    pub async fn handoff_playout_tune(
        &self,
        channel_id: &str,
        at_utc: i64,
    ) -> Result<playout::PlayoutMediaHandoff> {
        playout::handoff_playout_tune(self, channel_id, at_utc).await
    }

    pub async fn livetv_playout_get(&self, channel_id: &str) -> Result<Value> {
        let state = playout::sanitized_playout_status_json(self, channel_id).await?;
        Ok(json!({
            "channel_id": channel_id,
            "configured": state.is_some(),
            "playout": state,
        }))
    }

    pub async fn livetv_playout_publish(&self, channel_id: &str, mut req: Value) -> Result<Value> {
        if let Some(obj) = req.as_object_mut() {
            match obj.get("channel_id").and_then(Value::as_str) {
                Some(body_id) if body_id.trim() != channel_id.trim() => {
                    return Err(MonarrError::Parse(
                        "playout channel_id mismatch between path and payload".into(),
                    ));
                }
                _ => {
                    obj.insert("channel_id".into(), Value::String(channel_id.to_string()));
                }
            }
            obj.entry("published_at_utc".to_string())
                .or_insert_with(|| json!(Utc::now().timestamp()));
            obj.entry("anchor_utc".to_string())
                .or_insert_with(|| json!(Utc::now().timestamp()));
            obj.entry("timezone".to_string()).or_insert_with(|| {
                serde_json::to_value(playout::PlayoutTimezone::utc()).unwrap_or(json!({}))
            });
            obj.entry("order".to_string())
                .or_insert_with(|| json!("ordered"));
        }
        let parsed: playout::PlayoutPublishRequest = serde_json::from_value(req)
            .map_err(|e| MonarrError::Parse(format!("invalid playout publish payload: {e}")))?;
        let state = playout::publish_playout_revision(self, parsed).await?;
        serde_json::to_value(&state).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    pub async fn livetv_playout_guide(&self, channel_id: &str, query: Value) -> Result<Value> {
        let now_utc = Utc::now().timestamp();
        let start_utc = query
            .get("start_utc")
            .and_then(Value::as_i64)
            .unwrap_or(now_utc);
        let hours = query
            .get("hours")
            .and_then(Value::as_i64)
            .unwrap_or(6)
            .clamp(1, 168);
        let end_utc = query
            .get("end_utc")
            .and_then(Value::as_i64)
            .unwrap_or_else(|| start_utc.saturating_add(hours * 3600));
        let entries = playout::project_playout_guide(self, channel_id, start_utc, end_utc).await?;
        Ok(json!({
            "channel_id": channel_id,
            "start_utc": start_utc,
            "end_utc": end_utc,
            "entries": entries,
        }))
    }

    pub async fn livetv_playout_handoff(&self, channel_id: &str, query: Value) -> Result<Value> {
        let at_utc = query
            .get("at_utc")
            .and_then(Value::as_i64)
            .unwrap_or_else(|| Utc::now().timestamp());
        let handoff = playout::handoff_playout_tune(self, channel_id, at_utc).await?;
        let (media_status, media_file_id) = match &handoff.tune.media {
            playout::PlayoutMediaResolution::Primary { media_file_id, .. } => {
                ("primary", Some(media_file_id.clone()))
            }
            playout::PlayoutMediaResolution::ApprovedFiller { media_file_id, .. } => {
                ("approved_filler", Some(media_file_id.clone()))
            }
            playout::PlayoutMediaResolution::Held { .. } => ("held", None),
        };
        Ok(json!({
            "channel_id": handoff.tune.channel_id,
            "revision": handoff.tune.revision,
            "revision_digest_sha256": handoff.revision_digest_sha256,
            "slot_index": handoff.tune.slot_index,
            "start_utc": handoff.tune.start_utc,
            "stop_utc": handoff.tune.stop_utc,
            "offset_secs": handoff.tune.offset_secs,
            "remaining_secs": handoff.tune.remaining_secs,
            "local_start_rfc3339": handoff.tune.local_start_rfc3339,
            "local_stop_rfc3339": handoff.tune.local_stop_rfc3339,
            "local_at_rfc3339": handoff.tune.local_at_rfc3339,
            "timezone_name": handoff.tune.timezone_name,
            "timezone_offset_secs": handoff.tune.timezone_offset_secs,
            "is_dst": handoff.tune.is_dst,
            "display_title": handoff.tune.display_title,
            "media_status": media_status,
            "media_file_id": media_file_id,
            "descriptor_verified": handoff.descriptor.is_some(),
        }))
    }
}

#[async_trait]
impl LifecycleCoordinator for LiveTvEngine {
    fn meta(&self) -> ArrModuleMeta {
        ArrModuleMeta {
            id: ModuleId::LiveTv,
            archetype: ArrArchetype::RequestsAndOps,
            upstream_projects: vec!["Dispatcharr", "Tunarr"],
            display_name: "Live IPTV & Virtual Tuner Proxy (Dispatcharr)",
            shared_foundation: "Pure-Rust 1-to-N StreamHub + Streaming XMLTV + HDHR/XC",
            dissimilar_axes: vec![
                "Multi-provider M3U/Xtream ingestion & multi-stream failover",
                "Streaming XMLTV EPG, 4-tier auto-matcher & HDHomeRun/XC tuner emulation",
            ],
            supported_kinds: vec![MediaKind::LiveChannel],
            default_categories: vec![],
            ui_surface: UiSurfaceSpec {
                primary_tab: "ops",
                supports_provenance: false,
                supports_dry_run: true,
                safety_badges: vec!["Vault Encrypted", "SSRF Pinned", "Scoped Tokens"],
            },
        }
    }

    async fn evaluate_dry_run(&self) -> Result<Value> {
        let plan = preview_curation_rules(&self.db, None).await?;
        serde_json::to_value(plan).map_err(|e| MonarrError::Internal(e.to_string()))
    }
}

#[async_trait]
impl Module for LiveTvEngine {
    fn id(&self) -> ModuleId {
        ModuleId::LiveTv
    }

    fn display_name(&self) -> &'static str {
        "Live IPTV & Virtual Tuner Proxy (Dispatcharr)"
    }

    fn description(&self) -> &'static str {
        "Pure-Rust 1-to-N IPTV proxy, streaming XMLTV EPG, HDHomeRun & Xtream Codes server"
    }

    async fn run(&self, cancel: CancellationToken) -> Result<()> {
        debug!(
            epg_refresh_secs = self.cfg.epg_refresh_secs,
            max_active_channels = self.cfg.max_active_channels,
            "monarr-livetv module starting"
        );

        if let Err(e) = self.migrate_legacy_kv_channels().await {
            warn!(error = %e, "legacy kv_settings['livetv_channels'] migration warning");
        }
        dvr::recover_interrupted_dvr_and_vod(self).await;
        self.dvr_tasks.reset_for_run();

        let device_id = self
            .db
            .get_or_init_livetv_hdhr_device_id()
            .await
            .unwrap_or_else(|_| "00000001".into());

        // Spawn opt-in pure-Rust UDP SSDP responder if enabled.
        let ssdp_handle = if self.cfg.hdhr_enabled && self.cfg.hdhr_ssdp_enabled {
            let base = self
                .cfg
                .hdhr_base_url
                .clone()
                .unwrap_or_else(|| "http://127.0.0.1:8787".into());
            let c = cancel.child_token();
            Some(tokio::spawn(run_ssdp_responder(base, device_id, c)))
        } else {
            None
        };

        // Spawn jittered background maintenance & sync loop.
        let jitter = deterministic_jitter("monarr-livetv-sync", Duration::from_secs(30), 25);
        let engine_bg = self.clone();
        let cancel_bg = cancel.child_token();
        let sync_handle = tokio::spawn(async move {
            tokio::select! {
                _ = cancel_bg.cancelled() => return,
                _ = tokio::time::sleep(jitter) => {}
            }
            let mut sync_tick = tokio::time::interval(Duration::from_secs(300));
            sync_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut maint_tick = tokio::time::interval(Duration::from_secs(900));
            maint_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = cancel_bg.cancelled() => break,
                    _ = sync_tick.tick() => {
                        engine_bg.run_due_source_syncs().await;
                        engine_bg.run_due_epg_syncs().await;
                    }
                    _ = maint_tick.tick() => {
                        engine_bg.run_maintenance().await;
                    }
                }
            }
        });

        // 1 Hz active-only LiveTvTelemetryTick publisher + 15s DVR + 5s VOD queue ticks.
        let mut telemetry_tick = tokio::time::interval(Duration::from_secs(1));
        telemetry_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut dvr_tick = tokio::time::interval(Duration::from_secs(15));
        dvr_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut vod_dl_tick = tokio::time::interval(Duration::from_secs(5));
        vod_dl_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = telemetry_tick.tick() => {
                    self.hub.publish_telemetry_tick_if_active().await;
                }
                _ = dvr_tick.tick() => {
                    self.run_dvr_tick(&cancel).await;
                }
                _ = self.dvr_tasks.capture_ended() => {
                    self.launch_due_dvr_recordings_with_cancel(&cancel).await;
                }
                _ = vod_dl_tick.tick() => {
                    self.run_vod_download_tick(&cancel).await;
                }
            }
        }

        self.shutdown_dvr_tasks().await;
        self.hub.shutdown_all().await;
        let _ = sync_handle.await;
        if let Some(h) = ssdp_handle {
            let _ = h.await;
        }
        Ok(())
    }
}

fn opt_nonempty_str(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}
