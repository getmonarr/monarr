pub mod external;
mod fragmented;
pub mod hls;
mod jellyfin;
pub mod playback_plan;
mod reader;
mod text_tracks;

pub use playback_plan::{
    AudioTrackInfo, ClientCapabilities, Delivery, NegotiatedPlayback, Plan, PlaybackMode,
};

use async_trait::async_trait;
use axum::body::Body;
use axum::extract::{ConnectInfo, Extension, Path as AxumPath, Query, State};
use axum::http::{header, HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::Utc;
use hls::{HlsError, HlsSessionManager, DEFAULT_HLS_IDLE_TIMEOUT, DEFAULT_MAX_HLS_SESSIONS};
use monarr_core::config::{HwAccelMode, MediaServerConfig};
use monarr_core::net::canonicalize_ip;
use monarr_core::{CatalogItem, Module, ModuleId, MonarrError, Result};
use monarr_db::{Database, MediaFileEntry, WatchProgressRow};
use monarr_kernel::admission::SharedAdmissionController;
use monarr_kernel::{validate_http_url_with_policy, HttpClientPool, IpScopePolicy};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::SeekFrom;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::io::ReaderStream;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

pub(crate) const JELLYFIN_TICKS_PER_SEC: f64 = 10_000_000.0;
pub const DEFAULT_VAAPI_DEVICE: &str = "/dev/dri/renderD128";

/// Validate a VAAPI render-node device path (strictly `/dev/dri/<single-safe-node>`).
pub fn validate_vaapi_device(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return Err(MonarrError::Config("VAAPI device path is empty".into()));
    }
    let Some(node) = trimmed.strip_prefix("/dev/dri/") else {
        return Err(MonarrError::Config(
            "VAAPI device path must reside directly under /dev/dri/".into(),
        ));
    };
    if node.is_empty()
        || node == "."
        || node == ".."
        || node.contains('/')
        || node.contains('\\')
        || !node
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
    {
        return Err(MonarrError::Config(
            "VAAPI device node name contains invalid characters".into(),
        ));
    }
    Ok(format!("/dev/dri/{node}"))
}

fn default_vaapi_device_from_env() -> String {
    match std::env::var("MONARR_VAAPI_DEVICE") {
        Ok(raw) if !raw.trim().is_empty() => match validate_vaapi_device(&raw) {
            Ok(valid) => valid,
            Err(err) => {
                warn!(error = %err, "ignoring invalid MONARR_VAAPI_DEVICE; falling back to default");
                DEFAULT_VAAPI_DEVICE.to_string()
            }
        },
        _ => DEFAULT_VAAPI_DEVICE.to_string(),
    }
}

type FeedAccessPolicy = Arc<dyn Fn() -> Option<Vec<PathBuf>> + Send + Sync>;

const KV_JELLYFIN_SERVER_ID: &str = "mediaserver.jellyfin.server_id.v1";
pub(crate) const DEFAULT_JELLYFIN_ITEMS_LIMIT: usize = 100;
pub(crate) const MAX_JELLYFIN_ITEMS_LIMIT: usize = 500;
const PROGRESSIVE_CHUNK_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
pub(crate) const VISIBILITY_CACHE_TTL: Duration = Duration::from_secs(15);
pub(crate) const MAX_VISIBILITY_CACHE_ENTRIES: usize = 65_536;
pub const JELLYFIN_COMPAT_SHIM_SCOPE: &str = "playback_complete_jellyfin_v1";
pub const DLNA_UNSUPPORTED_NOTE: &str =
    "DLNA SSDP/SOAP discovery is unsupported in Monarr; disable enable_dlna or use HTTP/Jellyfin shim";

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct VisibilityCacheKey {
    pub(crate) is_feed: bool,
    pub(crate) dev: u64,
    pub(crate) ino: u64,
    pub(crate) size_bytes: u64,
    pub(crate) path: PathBuf,
}

#[derive(Default)]
pub(crate) struct VisibilityCacheState {
    pub(crate) policy_epoch: u64,
    pub(crate) raw_roots: Vec<PathBuf>,
    pub(crate) raw_feed_roots: Option<Option<Vec<PathBuf>>>,
    pub(crate) roots_cached_at: Option<(std::time::Instant, Vec<PathBuf>, Option<Vec<PathBuf>>)>,
    pub(crate) entries: HashMap<VisibilityCacheKey, (std::time::Instant, bool)>,
}

struct LiveMediaState {
    cfg: MediaServerConfig,
    allowed_media_roots: Arc<Vec<PathBuf>>,
}

#[derive(Clone)]
pub struct MediaServerEngine {
    live: Arc<RwLock<LiveMediaState>>,
    policy_epoch: Arc<AtomicU64>,
    pub(crate) visibility_cache: Arc<std::sync::Mutex<VisibilityCacheState>>,
    jellyfin_server_id: Arc<tokio::sync::OnceCell<String>>,
    pub(crate) db: Database,
    http: reqwest::Client,
    pub(crate) hls: Arc<HlsSessionManager>,
    playback_readers: Arc<AtomicUsize>,
    pub(crate) auth_tokens: Arc<HashMap<String, Option<String>>>,
    pub(crate) jellyfin_sessions: Arc<RwLock<HashMap<String, jellyfin::JellyfinIssuedSession>>>,
    pub(crate) allow_anonymous: bool,
    pub(crate) feed_access_policy: Option<FeedAccessPolicy>,
    trusted_internal_headers: Arc<Vec<(String, String)>>,
    vaapi_device: String,
    hw_sw_fallback: bool,
    pub(crate) admission: Option<SharedAdmissionController>,
    reader_fallback_sem: Arc<tokio::sync::Semaphore>,
    reader_pages: Option<reader::ReaderPagesConfig>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MediaServerStatus {
    pub server_name: String,
    pub web_player_enabled: bool,
    pub jellyfin_compat_enabled: bool,
    pub jellyfin_compat_scope: &'static str,
    pub dlna_enabled: bool,
    pub dlna_supported: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dlna_status_note: Option<&'static str>,
    pub hw_accel: HwAccelMode,
    pub indexed_media_files: usize,
}

#[derive(Debug, Deserialize)]
pub struct ProgressUpdate {
    pub profile_name: Option<String>,
    pub position_secs: f64,
    pub duration_secs: f64,
    pub completed: Option<bool>,
    #[serde(default)]
    pub revision: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct ProfileQuery {
    pub profile: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct ProgressReadQuery {
    #[serde(default)]
    profile: Option<String>,
    #[serde(default)]
    rev: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct RevisionQuery {
    #[serde(default)]
    rev: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct StreamQuery {
    #[serde(default)]
    rev: Option<String>,
    #[serde(default)]
    mode: Option<String>,
    #[serde(default)]
    start: Option<f64>,
    #[serde(default)]
    audio: Option<usize>,
    #[serde(default)]
    audio_stream_index: Option<usize>,
    #[serde(default)]
    audio_ordinal: Option<usize>,
    #[serde(default)]
    containers: Option<String>,
    #[serde(default)]
    video_codecs: Option<String>,
    #[serde(default)]
    audio_codecs: Option<String>,
    #[serde(default)]
    max_width: Option<u64>,
    #[serde(default)]
    max_height: Option<u64>,
    #[serde(default)]
    max_audio_channels: Option<u64>,
    #[serde(default)]
    max_bitrate_bps: Option<u64>,
    #[serde(default)]
    native_hls: Option<bool>,
    #[serde(default)]
    hls_fmp4: Option<bool>,
    #[serde(default)]
    mse_hls: Option<bool>,
    #[serde(default)]
    progressive_mp4: Option<bool>,
    #[serde(default)]
    allow_video_transcode: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
pub struct MediaInfoQuery {
    #[serde(default)]
    pub profile: Option<String>,
    #[serde(default)]
    pub containers: Option<String>,
    #[serde(default)]
    pub video_codecs: Option<String>,
    #[serde(default)]
    pub audio_codecs: Option<String>,
    #[serde(default)]
    pub max_width: Option<u64>,
    #[serde(default)]
    pub max_height: Option<u64>,
    #[serde(default)]
    pub max_audio_channels: Option<u64>,
    #[serde(default)]
    pub max_bitrate_bps: Option<u64>,
    #[serde(default)]
    pub native_hls: Option<bool>,
    #[serde(default)]
    pub hls_fmp4: Option<bool>,
    #[serde(default)]
    pub mse_hls: Option<bool>,
    #[serde(default)]
    pub progressive_mp4: Option<bool>,
    #[serde(default)]
    pub allow_video_transcode: Option<bool>,
    #[serde(default)]
    pub audio: Option<usize>,
    #[serde(default)]
    pub audio_stream_index: Option<usize>,
    #[serde(default)]
    pub audio_ordinal: Option<usize>,
}

#[derive(Debug, Default, Deserialize)]
struct ClientCapabilitiesInput {
    #[serde(default)]
    containers: Option<Vec<String>>,
    #[serde(default)]
    video_codecs: Option<Vec<String>>,
    #[serde(default)]
    audio_codecs: Option<Vec<String>>,
    #[serde(default)]
    max_width: Option<u64>,
    #[serde(default)]
    max_height: Option<u64>,
    #[serde(default)]
    max_audio_channels: Option<u64>,
    #[serde(default)]
    max_bitrate_bps: Option<u64>,
    #[serde(default)]
    supports_native_hls: Option<bool>,
    #[serde(default)]
    supports_hls_fmp4: Option<bool>,
    #[serde(default)]
    supports_mse_hls: Option<bool>,
    #[serde(default)]
    supports_progressive_mp4: Option<bool>,
    #[serde(default)]
    allow_video_transcode: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub struct ResumeQuery {
    pub profile: Option<String>,
    pub limit: Option<usize>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct JellyfinPlayingProgress {
    pub item_id: String,
    #[serde(default)]
    pub position_ticks: i64,
    #[serde(default)]
    pub run_time_ticks: Option<i64>,
    #[serde(default)]
    pub profile_name: Option<String>,
    #[serde(default)]
    pub is_completed: Option<bool>,
    #[serde(default, rename = "Revision", alias = "revision")]
    pub revision: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct ItemsQuery {
    pub kind: Option<String>,
    #[serde(default, alias = "ParentId", alias = "parentId")]
    pub parent_id: Option<String>,
    #[serde(default, alias = "IncludeItemTypes", alias = "includeItemTypes")]
    pub include_item_types: Option<String>,
    #[serde(default, alias = "StartIndex", alias = "startIndex")]
    pub start_index: Option<usize>,
    #[serde(default, alias = "Limit")]
    pub limit: Option<usize>,
}

#[derive(Debug, Deserialize)]
pub struct SeekRequest {
    pub position_secs: f64,
    #[serde(default)]
    pub revision: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct HlsStartRequest {
    #[serde(default)]
    position_secs: Option<f64>,
    #[serde(default)]
    revision: Option<String>,
    #[serde(default)]
    audio_stream_index: Option<usize>,
    #[serde(default)]
    audio_ordinal: Option<usize>,
    #[serde(default)]
    capabilities: Option<ClientCapabilitiesInput>,
}

impl MediaServerEngine {
    pub fn new(cfg: MediaServerConfig, db: Database) -> Self {
        Self::build_with_admission(cfg, db, None)
    }

    pub fn new_with_admission(
        cfg: MediaServerConfig,
        db: Database,
        admission: SharedAdmissionController,
    ) -> Self {
        Self::build_with_admission(cfg, db, Some(admission))
    }

    fn build_with_admission(
        cfg: MediaServerConfig,
        db: Database,
        admission: Option<SharedAdmissionController>,
    ) -> Self {
        let mut hls_mgr = HlsSessionManager::new(
            cfg.ffmpeg_bin.clone(),
            DEFAULT_MAX_HLS_SESSIONS,
            DEFAULT_HLS_IDLE_TIMEOUT,
        );
        if let Some(ref adm) = admission {
            hls_mgr = hls_mgr.with_admission(adm.clone());
        }
        let hls = Arc::new(hls_mgr);
        let http = HttpClientPool::shared().no_redirect_lan_safe().clone();
        Self {
            live: Arc::new(RwLock::new(LiveMediaState {
                cfg,
                allowed_media_roots: Arc::new(Vec::new()),
            })),
            policy_epoch: Arc::new(AtomicU64::new(0)),
            visibility_cache: Arc::new(std::sync::Mutex::new(VisibilityCacheState::default())),
            jellyfin_server_id: Arc::new(tokio::sync::OnceCell::new()),
            db,
            http,
            hls,
            playback_readers: Arc::new(AtomicUsize::new(0)),
            auth_tokens: Arc::new(HashMap::new()),
            jellyfin_sessions: Arc::new(RwLock::new(HashMap::new())),
            allow_anonymous: false,
            feed_access_policy: None,
            trusted_internal_headers: Arc::new(Vec::new()),
            vaapi_device: default_vaapi_device_from_env(),
            hw_sw_fallback: false,
            admission,
            reader_fallback_sem: Arc::new(tokio::sync::Semaphore::new(2)),
            reader_pages: None,
        }
    }

    /// Snapshot the live [`MediaServerConfig`] without blocking async locks.
    pub fn current_config(&self) -> MediaServerConfig {
        self.live
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .cfg
            .clone()
    }

    /// Snapshot the live allowed media roots without blocking async locks.
    pub fn current_allowed_media_roots(&self) -> Arc<Vec<PathBuf>> {
        Arc::clone(
            &self
                .live
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .allowed_media_roots,
        )
    }

    /// Return the monotonic policy epoch bumped on live config/root updates.
    pub fn policy_epoch(&self) -> u64 {
        self.policy_epoch.load(Ordering::Acquire)
    }

    /// Bump the in-memory policy epoch so active `PlaybackReader` instances re-verify immediately.
    pub fn bump_policy_epoch(&self) {
        self.policy_epoch.fetch_add(1, Ordering::AcqRel);
    }

    /// Atomically update runtime [`MediaServerConfig`] across all engine clones.
    pub fn update_config(&self, cfg: MediaServerConfig) {
        {
            let mut guard = self.live.write().unwrap_or_else(|e| e.into_inner());
            guard.cfg = cfg;
        }
        self.bump_policy_epoch();
    }

    /// Atomically update runtime allowed media roots across all engine clones.
    pub fn update_allowed_media_roots(&self, roots: Vec<PathBuf>) {
        let filtered: Vec<PathBuf> = roots
            .into_iter()
            .filter(|p| !p.as_os_str().is_empty())
            .collect();
        {
            let mut guard = self.live.write().unwrap_or_else(|e| e.into_inner());
            guard.allowed_media_roots = Arc::new(filtered);
        }
        self.bump_policy_epoch();
    }

    /// Atomically update both runtime config and allowed media roots across all engine clones.
    pub fn update_live_state(&self, cfg: MediaServerConfig, roots: Vec<PathBuf>) {
        let filtered: Vec<PathBuf> = roots
            .into_iter()
            .filter(|p| !p.as_os_str().is_empty())
            .collect();
        {
            let mut guard = self.live.write().unwrap_or_else(|e| e.into_inner());
            guard.cfg = cfg;
            guard.allowed_media_roots = Arc::new(filtered);
        }
        self.bump_policy_epoch();
    }

    /// Enable one retry from hardware acceleration to software video encoding
    /// when FFmpeg fails with a device/init error before emitting any output.
    pub fn with_hw_sw_fallback(mut self, enabled: bool) -> Self {
        self.hw_sw_fallback = enabled;
        self
    }

    /// Configure an explicit HLS session directory and per-session disk quota
    /// (for example using `data_dir` and [`hls::recommended_hls_session_bytes`]).
    pub fn with_hls_dir_and_quota(
        mut self,
        base_dir: impl Into<PathBuf>,
        max_session_bytes: u64,
    ) -> Self {
        let cfg = self.current_config();
        let mut hls_mgr = HlsSessionManager::with_command_base_dir_and_quota(
            cfg.ffmpeg_bin,
            Vec::new(),
            DEFAULT_MAX_HLS_SESSIONS,
            DEFAULT_HLS_IDLE_TIMEOUT,
            base_dir,
            max_session_bytes,
        );
        if let Some(ref adm) = self.admission {
            hls_mgr = hls_mgr.with_admission(adm.clone());
        }
        self.hls = Arc::new(hls_mgr);
        self
    }

    /// Configure a validated `/dev/dri/<node>` VAAPI render device (defaults to `MONARR_VAAPI_DEVICE`
    /// or `/dev/dri/renderD128`). Invalid paths are rejected and keep the previous safe value.
    pub fn with_vaapi_device(mut self, device: impl Into<String>) -> Self {
        let raw = device.into();
        match validate_vaapi_device(&raw) {
            Ok(valid) => self.vaapi_device = valid,
            Err(err) => {
                warn!(error = %err, "rejected invalid VAAPI device override; keeping safe device");
            }
        }
        self
    }

    /// Return the configured VAAPI render device path.
    pub fn vaapi_device(&self) -> &str {
        &self.vaapi_device
    }

    /// Allow unauthenticated direct loopback requests when no `auth_tokens` are configured.
    /// Fail-closed (`false`) by default, and still requires verified loopback `ConnectInfo`.
    pub fn with_allow_anonymous(mut self, allow: bool) -> Self {
        self.allow_anonymous = allow;
        self
    }

    /// Restrict direct-play, subtitle, and HLS transcode file opens to files whose canonical path
    /// resides within one of these roots (when non-empty).
    pub fn with_allowed_media_roots(self, roots: Vec<PathBuf>) -> Self {
        self.update_allowed_media_roots(roots);
        self
    }

    /// Gate verified `ChannelFeed` playback at use time using a dynamic policy callback.
    /// When set, `None` denies `ChannelFeed` playback even under `allowed_media_roots`, and
    /// `Some(roots)` allows only canonical, non-empty, narrow configured feed roots. All other
    /// media kinds never receive feed-specific access.
    pub fn with_feed_access(
        mut self,
        policy: impl Fn() -> Option<Vec<std::path::PathBuf>> + Send + Sync + 'static,
    ) -> Self {
        self.feed_access_policy = Some(Arc::new(policy));
        self
    }

    /// Register a trusted process-internal header/nonce pair (stripped from client requests by an
    /// outer gateway such as `monarr-web`) for pre-authenticated reverse-proxied requests.
    pub fn with_trusted_internal_header(
        mut self,
        header_name: impl Into<String>,
        nonce: impl Into<String>,
    ) -> Self {
        let name = header_name.into().trim().to_ascii_lowercase();
        let val = nonce.into();
        if !name.is_empty() && !val.is_empty() {
            let mut list = (*self.trusted_internal_headers).clone();
            list.push((name, val));
            self.trusted_internal_headers = Arc::new(list);
        }
        self
    }

    /// Configure a shared server access token (accepts `X-Emby-Token` or `Authorization`).
    pub fn with_auth_token(mut self, token: impl Into<String>) -> Self {
        let tok = token.into();
        if !tok.trim().is_empty() {
            let mut map = (*self.auth_tokens).clone();
            map.insert(tok, None);
            self.auth_tokens = Arc::new(map);
        }
        self
    }

    /// Bind an access token strictly to a specific authenticated user ID.
    pub fn with_user_token(mut self, uid: impl Into<String>, token: impl Into<String>) -> Self {
        let uid_s = uid.into();
        let tok = token.into();
        if !uid_s.trim().is_empty() && !tok.trim().is_empty() {
            let mut map = (*self.auth_tokens).clone();
            map.insert(tok, Some(uid_s));
            self.auth_tokens = Arc::new(map);
        }
        self
    }

    /// Configure multiple user-bound `(uid, token)` pairs.
    pub fn with_user_tokens<I, U, T>(mut self, pairs: I) -> Self
    where
        I: IntoIterator<Item = (U, T)>,
        U: Into<String>,
        T: Into<String>,
    {
        let mut map = (*self.auth_tokens).clone();
        for (u, t) in pairs {
            let uid_s = u.into();
            let tok = t.into();
            if !uid_s.trim().is_empty() && !tok.trim().is_empty() {
                map.insert(tok, Some(uid_s));
            }
        }
        self.auth_tokens = Arc::new(map);
        self
    }

    pub(crate) fn has_auth_tokens(&self) -> bool {
        !self.auth_tokens.is_empty()
    }

    /// Configure native CBZ reader access gating and isolated page extraction.
    #[allow(clippy::type_complexity)]
    pub fn with_reader_pages(
        mut self,
        access: Arc<dyn Fn() -> bool + Send + Sync>,
        extract: Arc<
            dyn Fn(
                    std::fs::File,
                    &str,
                    &monarr_core::VerifiedReaderPage,
                ) -> monarr_core::Result<Vec<u8>>
                + Send
                + Sync,
        >,
    ) -> Self {
        self.reader_pages = Some(reader::ReaderPagesConfig { access, extract });
        self
    }

    /// Override the HLS session manager (primarily for custom `ffmpeg` paths or limits in tests).
    pub fn with_hls_manager(mut self, hls: Arc<HlsSessionManager>) -> Self {
        self.hls = hls;
        self
    }

    pub fn hls_manager(&self) -> &Arc<HlsSessionManager> {
        &self.hls
    }

    pub fn retention_stream_hold(&self) -> bool {
        self.playback_readers.load(Ordering::Acquire) != 0 || self.hls.retention_stream_hold()
    }

    /// A maintenance prompt only needs counts. HLS owners and titles are private.
    pub fn retention_counts(&self) -> (usize, Option<usize>) {
        (
            self.playback_readers.load(Ordering::Acquire),
            self.hls.retention_session_count(),
        )
    }

    /// Re-evaluate live feed access policy for active `ChannelFeed` HLS sessions and shut down
    /// only revoked sessions without holding session or config locks across grant evaluation.
    pub async fn revalidate_active_feed_sessions(&self) {
        let snapshots = self.hls.snapshot_active_sessions();
        if snapshots.is_empty() {
            return;
        }
        let mut revoked = Vec::new();
        for snap in snapshots {
            let Ok(Some(file)) = self.db.get_media_file(&snap.media_file_id).await else {
                continue;
            };
            let Ok(Some(parent)) = self.db.get_catalog_item(&file.catalog_item_id).await else {
                continue;
            };
            if parent.kind != monarr_core::MediaKind::ChannelFeed {
                continue;
            }
            let still_allowed = match open_playback_source(self, &snap.media_file_id).await {
                Ok((entry, _, handle)) => match playback_revision(&entry, &handle) {
                    Some(current_rev) => {
                        snap.revision.is_none()
                            || snap.revision.as_deref() == Some(current_rev.as_str())
                    }
                    None => false,
                },
                Err(_) => false,
            };
            if !still_allowed {
                revoked.push((snap.owner_uid, snap.media_file_id, snap.session_id));
            }
        }
        if !revoked.is_empty() {
            let _ = self.hls.release_sessions_matching(&revoked).await;
        }
    }

    pub(crate) fn begin_playback(&self) -> PlaybackLease {
        self.playback_readers.fetch_add(1, Ordering::AcqRel);
        PlaybackLease(self.playback_readers.clone())
    }

    /// Validate `MediaServerConfig` for general-release capability honesty (`P1-18`),
    /// failing closed when unsupported DLNA SSDP/SOAP discovery is enabled.
    pub fn validate_config(cfg: &MediaServerConfig) -> Result<()> {
        if cfg.enable_dlna {
            return Err(MonarrError::Config(DLNA_UNSUPPORTED_NOTE.into()));
        }
        Ok(())
    }

    pub async fn status(&self) -> Result<MediaServerStatus> {
        let cfg = self.current_config();
        let files = self.db.list_media_files(None).await?;
        Ok(MediaServerStatus {
            server_name: cfg.server_name,
            web_player_enabled: cfg.enable_web_player,
            jellyfin_compat_enabled: cfg.enable_jellyfin_compat,
            jellyfin_compat_scope: JELLYFIN_COMPAT_SHIM_SCOPE,
            dlna_enabled: cfg.enable_dlna,
            dlna_supported: false,
            dlna_status_note: cfg.enable_dlna.then_some(DLNA_UNSUPPORTED_NOTE),
            hw_accel: cfg.hw_accel,
            indexed_media_files: files.len(),
        })
    }

    pub(crate) async fn jellyfin_server_id(&self) -> String {
        if let Some(id) = self.jellyfin_server_id.get() {
            return id.clone();
        }
        match self
            .db
            .get_or_init_kv_string(KV_JELLYFIN_SERVER_ID, || uuid::Uuid::new_v4().to_string())
            .await
        {
            Ok(id) => {
                let _ = self.jellyfin_server_id.set(id.clone());
                id
            }
            Err(_) => uuid::Uuid::new_v4().to_string(),
        }
    }

    /// Build an `ffmpeg` HLS transcode command respecting configured HW acceleration.
    pub fn build_hls_transcode_args(&self, input: &Path, output_m3u8: &Path) -> Vec<String> {
        self.build_hls_transcode_args_at(input, 0.0, output_m3u8)
    }

    /// Build an `ffmpeg` HLS command for the selected delivery plan.
    #[cfg(test)]
    fn build_hls_delivery_args(
        &self,
        input: &Path,
        output_m3u8: &Path,
        delivery: playback_plan::Delivery,
    ) -> Vec<String> {
        self.build_hls_delivery_args_ext(input, 0.0, output_m3u8, delivery, false, 0)
    }

    /// Build an `ffmpeg` HLS command for delivery mode, container (`fmp4` vs TS), start offset, and audio track.
    fn build_hls_delivery_args_ext(
        &self,
        input: &Path,
        start_secs: f64,
        output_m3u8: &Path,
        delivery: playback_plan::Delivery,
        fmp4: bool,
        audio_ordinal: usize,
    ) -> Vec<String> {
        self.build_hls_delivery_args_with_codec(
            input,
            start_secs,
            output_m3u8,
            delivery,
            fmp4,
            audio_ordinal,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn build_hls_delivery_args_with_codec(
        &self,
        input: &Path,
        start_secs: f64,
        output_m3u8: &Path,
        delivery: playback_plan::Delivery,
        fmp4: bool,
        audio_ordinal: usize,
        copy_video_codec: Option<&str>,
    ) -> Vec<String> {
        let positive_seek = start_secs.is_finite() && start_secs > 0.0;
        if positive_seek || matches!(delivery, playback_plan::Delivery::VideoTranscode) {
            let mut args = self.build_video_transcode_preamble(input, start_secs, true);
            push_audio_select_map(&mut args, audio_ordinal);
            args.extend([
                "-c:a".into(),
                "aac".into(),
                "-ac".into(),
                "2".into(),
                "-b:a".into(),
                "128k".into(),
            ]);
            push_hls_mux_args_ext(&mut args, output_m3u8, fmp4);
            return args;
        }
        let mut args = vec![
            "-hide_banner".into(),
            "-nostdin".into(),
            "-y".into(),
            "-re".into(),
            "-protocol_whitelist".into(),
            "file".into(),
            "-i".into(),
            input.to_string_lossy().to_string(),
        ];
        push_audio_select_map(&mut args, audio_ordinal);
        match delivery {
            playback_plan::Delivery::Remux => {
                args.extend(["-c:v".into(), "copy".into(), "-c:a".into(), "copy".into()]);
            }
            playback_plan::Delivery::AudioTranscode => {
                args.extend([
                    "-c:v".into(),
                    "copy".into(),
                    "-c:a".into(),
                    "aac".into(),
                    "-ac".into(),
                    "2".into(),
                    "-b:a".into(),
                    "128k".into(),
                ]);
            }
            playback_plan::Delivery::VideoTranscode => unreachable!(),
        }
        if fmp4 && copy_video_codec == Some("hevc") {
            args.extend(["-tag:v".into(), "hvc1".into()]);
        }
        push_hls_mux_args_ext(&mut args, output_m3u8, fmp4);
        args
    }

    /// Build an `ffmpeg` HLS transcode command starting at `start_secs` (when > 0).
    pub fn build_hls_transcode_args_at(
        &self,
        input: &Path,
        start_secs: f64,
        output_m3u8: &Path,
    ) -> Vec<String> {
        self.build_hls_delivery_args_ext(
            input,
            start_secs,
            output_m3u8,
            playback_plan::Delivery::VideoTranscode,
            false,
            0,
        )
    }

    fn build_video_transcode_preamble(
        &self,
        input: &Path,
        start_secs: f64,
        pace_realtime: bool,
    ) -> Vec<String> {
        let hw_accel = self.current_config().hw_accel;
        self.build_video_transcode_preamble_for_mode(hw_accel, input, start_secs, pace_realtime)
    }

    fn build_video_transcode_preamble_for_mode(
        &self,
        hw_accel: HwAccelMode,
        input: &Path,
        start_secs: f64,
        pace_realtime: bool,
    ) -> Vec<String> {
        let positive_seek = start_secs.is_finite() && start_secs > 0.0;
        // Pace input so a fast encoder cannot evict the beginning before playback starts.
        // Combining `-re` with nonzero `-ss` before `-i` stalls FFmpeg 4.4+, so
        // finite positive seeks pace decoded output with `realtime`/`arealtime` instead.
        let mut args = vec!["-hide_banner".into(), "-nostdin".into(), "-y".into()];
        if pace_realtime && !positive_seek {
            args.push("-re".into());
        }
        args.extend(["-protocol_whitelist".into(), "file".into()]);
        match hw_accel {
            HwAccelMode::Vaapi => {
                args.extend([
                    "-init_hw_device".into(),
                    format!("vaapi=va:{}", self.vaapi_device),
                    "-filter_hw_device".into(),
                    "va".into(),
                    "-hwaccel".into(),
                    "auto".into(),
                ]);
            }
            HwAccelMode::Qsv | HwAccelMode::Nvenc | HwAccelMode::VideoToolbox => {
                // Allow automatic hardware decode with CPU fallback for inputs
                // the GPU cannot decode (e.g., mpeg4/older AV1); hardware encode
                // is configured explicitly below.
                args.extend(["-hwaccel".into(), "auto".into()]);
            }
            HwAccelMode::None => {}
        }
        if positive_seek {
            args.extend(["-ss".into(), format!("{start_secs:.3}")]);
        }
        // Reserve room beyond the 60-second window for mux overhead, the encoder
        // buffer and segments just retired from the playlist.
        let video_kbps = (self.hls.max_session_bytes().saturating_mul(8) / 100_000)
            .saturating_sub(256)
            .clamp(256, 8_000);
        args.extend(["-i".into(), input.to_string_lossy().to_string()]);
        match hw_accel {
            HwAccelMode::Vaapi => {
                if pace_realtime && positive_seek {
                    args.extend([
                        "-vf".into(),
                        "realtime,format=nv12,hwupload".into(),
                        "-af".into(),
                        "arealtime".into(),
                    ]);
                } else {
                    args.extend(["-vf".into(), "format=nv12,hwupload".into()]);
                }
            }
            HwAccelMode::Qsv => {
                if pace_realtime && positive_seek {
                    args.extend([
                        "-vf".into(),
                        "realtime,format=nv12,hwupload=extra_hw_frames=64".into(),
                        "-af".into(),
                        "arealtime".into(),
                    ]);
                } else {
                    args.extend([
                        "-vf".into(),
                        "format=nv12,hwupload=extra_hw_frames=64".into(),
                    ]);
                }
            }
            HwAccelMode::Nvenc | HwAccelMode::VideoToolbox | HwAccelMode::None => {
                if pace_realtime && positive_seek {
                    args.extend([
                        "-vf".into(),
                        "realtime".into(),
                        "-af".into(),
                        "arealtime".into(),
                    ]);
                }
            }
        }
        args.extend([
            "-c:v".into(),
            match hw_accel {
                HwAccelMode::VideoToolbox => "h264_videotoolbox".into(),
                HwAccelMode::Nvenc => "h264_nvenc".into(),
                HwAccelMode::Qsv => "h264_qsv".into(),
                HwAccelMode::Vaapi => "h264_vaapi".into(),
                HwAccelMode::None => "libx264".into(),
            },
            "-maxrate".into(),
            format!("{video_kbps}k"),
            "-bufsize".into(),
            format!("{}k", video_kbps * 2),
            "-force_key_frames".into(),
            "expr:gte(t,n_forced*2)".into(),
        ]);
        match hw_accel {
            HwAccelMode::None => {
                // Avoid libx264 lookahead buffering stalling first playlist emission on low-fps inputs.
                args.extend([
                    "-preset".into(),
                    "veryfast".into(),
                    "-tune".into(),
                    "zerolatency".into(),
                    "-pix_fmt".into(),
                    "yuv420p".into(),
                ]);
            }
            HwAccelMode::Nvenc => {
                // Enforce 8-bit 4:2:0 so 10-bit HEVC inputs stay browser-playable.
                args.extend(["-pix_fmt".into(), "yuv420p".into()]);
            }
            HwAccelMode::VideoToolbox => {
                args.extend([
                    "-allow_sw".into(),
                    "0".into(),
                    "-b:v".into(),
                    format!("{video_kbps}k"),
                    "-bf".into(),
                    "0".into(),
                ]);
            }
            HwAccelMode::Vaapi | HwAccelMode::Qsv => {}
        }
        args
    }

    #[cfg(test)]
    fn build_progressive_mp4_args_at(
        &self,
        input: &Path,
        start_secs: f64,
        delivery: playback_plan::Delivery,
        audio_ordinal: usize,
    ) -> Vec<String> {
        let hw_accel = self.current_config().hw_accel;
        self.build_progressive_mp4_args_for_mode(
            hw_accel,
            input,
            start_secs,
            delivery,
            audio_ordinal,
        )
    }

    fn build_progressive_mp4_args_for_mode(
        &self,
        hw_accel: HwAccelMode,
        input: &Path,
        start_secs: f64,
        delivery: playback_plan::Delivery,
        audio_ordinal: usize,
    ) -> Vec<String> {
        let positive_seek = start_secs.is_finite() && start_secs > 0.0;
        let mut args =
            if positive_seek || matches!(delivery, playback_plan::Delivery::VideoTranscode) {
                self.build_video_transcode_preamble_for_mode(hw_accel, input, start_secs, false)
            } else {
                let mut copy_args = vec![
                    "-hide_banner".into(),
                    "-nostdin".into(),
                    "-protocol_whitelist".into(),
                    "file".into(),
                    "-i".into(),
                    input.to_string_lossy().to_string(),
                    "-c:v".into(),
                    "copy".into(),
                ];
                if matches!(delivery, playback_plan::Delivery::Remux) {
                    copy_args.extend(["-c:a".into(), "copy".into()]);
                }
                copy_args
            };
        push_audio_select_map(&mut args, audio_ordinal);
        if matches!(
            delivery,
            playback_plan::Delivery::AudioTranscode | playback_plan::Delivery::VideoTranscode
        ) || positive_seek
        {
            args.extend([
                "-c:a".into(),
                "aac".into(),
                "-ac".into(),
                "2".into(),
                "-b:a".into(),
                "128k".into(),
            ]);
        }
        args.extend([
            "-f".into(),
            "mp4".into(),
            "-movflags".into(),
            "frag_keyframe+empty_moov+default_base_moof".into(),
            "pipe:1".into(),
        ]);
        args
    }

    /// Notify configured external Plex/Jellyfin servers to refresh their libraries during migration.
    pub async fn notify_external_refresh(&self) -> Vec<(String, std::result::Result<u16, String>)> {
        let cfg = self.current_config();
        let mut results = Vec::new();
        for wh in &cfg.external_webhooks {
            let parsed_url = match validate_http_url_with_policy(
                &wh.url,
                IpScopePolicy::AllowPrivateButBlockMetadata,
            ) {
                Ok(u) => u,
                Err(reason) => {
                    let msg = reason.to_string();
                    warn!(webhook = %wh.name, error = %msg, "rejected unsafe external webhook URL");
                    results.push((wh.name.clone(), Err(msg)));
                    continue;
                }
            };
            let is_plex = wh.kind.eq_ignore_ascii_case("plex");
            let mut req = if is_plex {
                self.http.get(parsed_url)
            } else {
                // Jellyfin and Emby library refresh endpoints require HTTP POST.
                self.http.post(parsed_url)
            }
            .timeout(Duration::from_secs(15));
            if let Some(tok) = &wh.token {
                if is_plex {
                    req = req.header("X-Plex-Token", tok.expose_secret());
                } else {
                    req = req.header("X-Emby-Token", tok.expose_secret());
                }
            }
            let outcome = match req.send().await {
                Ok(r) => Ok(r.status().as_u16()),
                Err(e) => Err(monarr_kernel::redact_error(&e)),
            };
            results.push((wh.name.clone(), outcome));
        }
        results
    }

    /// Mountable Axum router providing direct-play Range streaming, watch progress,
    /// sidecar WebVTT subtitles, bounded HLS transcoding, and an optional Jellyfin-compatible API subset.
    pub fn router(self) -> Router {
        let mut router = Router::new()
            .route("/Videos/{id}/stream", get(stream_media_handler))
            .route("/Videos/{id}/subtitles", get(list_subtitles_handler))
            .route(
                "/Videos/{id}/subtitles/{index}",
                get(serve_subtitle_handler),
            )
            .route("/Videos/{id}/media-info", get(media_info_handler))
            .route("/Videos/{id}/hls/start", post(hls_start_handler))
            .route("/Videos/{id}/hls/master.m3u8", get(hls_master_handler))
            .route("/Videos/{id}/hls/{segment}", get(hls_segment_handler))
            .route("/hls/sessions", get(list_hls_sessions_handler))
            .route(
                "/hls/sessions/{session_id}",
                get(inspect_hls_session_handler).delete(terminate_hls_session_handler),
            )
            .route(
                "/hls/sessions/{session_id}/seek",
                post(seek_hls_session_handler),
            )
            .route(
                "/hls/sessions/{session_id}/stop",
                post(terminate_hls_session_handler),
            )
            .route("/stream/{id}", get(stream_media_handler))
            .route(
                "/progress/{id}",
                get(get_progress_handler).post(update_progress_handler),
            )
            .route("/resume", get(home_resume_handler))
            .route("/reader/items/{id}/manifest", get(reader::manifest_handler))
            .route("/reader/items/{id}/pages/{page}", get(reader::page_handler))
            .route(
                "/reader/items/{id}/progress",
                post(reader::progress_handler),
            );

        // Mount Jellyfin routes unconditionally so runtime config updates take effect immediately;
        // each handler gates on `srv.current_config().enable_jellyfin_compat` (MSV-10).
        {
            router = router
                .route("/System/Info/Public", get(jellyfin_public_info))
                .route("/System/Info", get(jellyfin::system_info_handler))
                .route(
                    "/System/Ping",
                    get(jellyfin::system_ping_handler).post(jellyfin::system_ping_handler),
                )
                .route(
                    "/Users/AuthenticateByName",
                    post(jellyfin::authenticate_by_name_handler),
                )
                .route("/Users/Public", get(jellyfin::users_public_handler))
                .route("/Users/Me", get(jellyfin::users_me_handler))
                .route("/Users/{uid}", get(jellyfin::users_by_id_handler))
                .route("/UserViews", get(jellyfin::user_views_handler))
                .route("/Users/{uid}/Views", get(jellyfin::users_uid_views_handler))
                .route("/Items", get(jellyfin::list_items_handler))
                .route("/Users/{uid}/Items", get(jellyfin::user_list_items_handler))
                .route("/Items/Resume", get(resume_items_handler))
                .route("/Users/{uid}/Items/Resume", get(user_resume_items_handler))
                .route(
                    "/Users/{uid}/Items/Latest",
                    get(jellyfin::user_latest_items_handler),
                )
                .route("/Items/{id}", get(jellyfin::get_item_handler))
                .route(
                    "/Users/{uid}/Items/{id}",
                    get(jellyfin::user_get_item_handler),
                )
                .route(
                    "/Shows/{series_id}/Seasons",
                    get(jellyfin::show_seasons_handler),
                )
                .route(
                    "/Shows/{series_id}/Episodes",
                    get(jellyfin::show_episodes_handler),
                )
                .route("/Shows/NextUp", get(jellyfin::shows_next_up_handler))
                .route(
                    "/Items/{id}/PlaybackInfo",
                    get(jellyfin::playback_info_handler).post(jellyfin::playback_info_handler),
                )
                .route(
                    "/Users/{uid}/Items/{id}/PlaybackInfo",
                    get(jellyfin::user_playback_info_handler)
                        .post(jellyfin::user_playback_info_handler),
                )
                .route(
                    "/Items/{id}/Images/{image_type}",
                    get(jellyfin::item_image_handler),
                )
                .route(
                    "/Items/{id}/Images/{image_type}/{index}",
                    get(jellyfin::item_image_index_handler),
                )
                .route(
                    "/Videos/{id}/master.m3u8",
                    get(jellyfin::video_master_m3u8_handler),
                )
                .route(
                    "/Videos/{id}/main.m3u8",
                    get(jellyfin::video_main_m3u8_handler),
                )
                .route("/Audio/{id}/stream", get(jellyfin::audio_stream_handler))
                .route("/Audio/{id}/universal", get(jellyfin::audio_stream_handler))
                .route(
                    "/Videos/{id}/Trickplay/{width}/{resource}",
                    get(jellyfin::trickplay_resource_handler),
                )
                .route(
                    "/Sessions/Playing",
                    post(jellyfin::sessions_playing_start_handler),
                )
                .route(
                    "/Sessions/Playing/Progress",
                    post(jellyfin_playing_progress_handler),
                )
                .route(
                    "/Sessions/Playing/Stopped",
                    post(jellyfin::sessions_playing_stopped_handler),
                )
                .route(
                    "/Users/{uid}/PlayedItems/{id}",
                    post(jellyfin::mark_item_played_handler)
                        .delete(jellyfin::unmark_item_played_handler),
                )
                .route("/Sessions", get(jellyfin_list_sessions_handler))
                .route(
                    "/Sessions/{session_id}",
                    get(jellyfin_inspect_session_handler)
                        .delete(jellyfin_terminate_session_handler),
                )
                .route(
                    "/Sessions/{session_id}/Playing/Seek",
                    post(jellyfin_seek_session_handler),
                )
                .route(
                    "/Sessions/{session_id}/Playing/Stopped",
                    post(jellyfin_terminate_session_handler),
                );
        }

        router.with_state(self)
    }
}

fn push_audio_select_map(args: &mut Vec<String>, audio_ordinal: usize) {
    args.extend([
        "-map".into(),
        "0:v:0?".into(),
        "-map".into(),
        format!("0:a:{audio_ordinal}?"),
    ]);
}

fn is_hw_device_or_init_error(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("vaapi")
        || lower.contains("nvenc")
        || lower.contains("qsv")
        || lower.contains("videotoolbox")
        || lower.contains("dri/render")
        || lower.contains("hwaccel")
        || lower.contains("device creation failed")
        || lower.contains("cannot load lib")
        || lower.contains("no device available")
        || lower.contains("impossible to convert between the formats")
}

fn push_hls_mux_args_ext(args: &mut Vec<String>, output_m3u8: &Path, fmp4: bool) {
    args.extend([
        "-f".into(),
        "hls".into(),
        "-hls_time".into(),
        "2".into(),
        "-hls_list_size".into(),
        "30".into(),
        "-hls_delete_threshold".into(),
        "3".into(),
        "-hls_flags".into(),
        "delete_segments+temp_file".into(),
    ]);
    if fmp4 {
        args.extend([
            "-hls_segment_type".into(),
            "fmp4".into(),
            "-hls_fmp4_init_filename".into(),
            "init.m4s".into(),
        ]);
        if let Some(dir) = output_m3u8.parent() {
            args.extend([
                "-hls_segment_filename".into(),
                dir.join("seg_%05d.m4s").to_string_lossy().to_string(),
            ]);
        }
    }
    args.push(output_m3u8.to_string_lossy().to_string());
}

pub(crate) fn jellyfin_type_for_parent(parent: Option<&CatalogItem>) -> &'static str {
    match parent.map(|p| p.kind) {
        Some(monarr_core::MediaKind::Movie) | Some(monarr_core::MediaKind::Adult) => "Movie",
        Some(monarr_core::MediaKind::Tv) | Some(monarr_core::MediaKind::ChannelFeed) => "Episode",
        Some(monarr_core::MediaKind::Music) => "Audio",
        Some(monarr_core::MediaKind::Book)
        | Some(monarr_core::MediaKind::Audiobook)
        | Some(monarr_core::MediaKind::Comic)
        | Some(monarr_core::MediaKind::Manga) => "Book",
        Some(monarr_core::MediaKind::LiveChannel) => "TvChannel",
        _ => "Video",
    }
}

pub(crate) fn item_name_for_file(f: &MediaFileEntry, parent: Option<&CatalogItem>) -> String {
    parent.map(|p| p.title.clone()).unwrap_or_else(|| {
        f.path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default()
    })
}

pub(crate) fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub(crate) fn validate_uid(raw: &str) -> std::result::Result<String, Response> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 128
        || trimmed == "."
        || trimmed == ".."
        || trimmed.contains("..")
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'@'))
    {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "invalid authenticated user id" })),
        )
            .into_response());
    }
    Ok(trimmed.to_string())
}

pub(crate) fn parse_mediabrowser_field(header_val: &str, field_name: &str) -> Option<String> {
    let trimmed = header_val.trim();
    let lower = trimmed.to_ascii_lowercase();
    if !lower.starts_with("mediabrowser ") && !lower.starts_with("emby ") {
        return None;
    }
    for part in trimmed.split(',') {
        let kv = part.trim();
        let Some((k, v)) = kv.split_once('=') else {
            continue;
        };
        let key_clean = k.split_ascii_whitespace().last().unwrap_or("");
        if key_clean.eq_ignore_ascii_case(field_name) {
            let val = v.trim().trim_matches('"').trim_matches('\'');
            if !val.is_empty() {
                return Some(val.to_string());
            }
        }
    }
    None
}

fn extract_presented_token(headers: &HeaderMap) -> std::result::Result<Option<String>, Response> {
    for hname in ["x-emby-token", "x-mediabrowser-token"] {
        if let Some(val) = headers.get(hname) {
            let s = val.to_str().map_err(|_| {
                (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({ "error": "invalid token header encoding" })),
                )
                    .into_response()
            })?;
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return Ok(Some(trimmed.to_string()));
            }
        }
    }
    for hname in ["x-emby-authorization", "authorization"] {
        if let Some(val) = headers.get(hname) {
            let s = val.to_str().map_err(|_| {
                (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({ "error": "invalid authorization header encoding" })),
                )
                    .into_response()
            })?;
            if let Some(tok) = parse_mediabrowser_field(s, "token") {
                return Ok(Some(tok));
            }
            if hname == "authorization" {
                if let Some(rest) = s
                    .trim()
                    .strip_prefix("Bearer ")
                    .or_else(|| s.trim().strip_prefix("bearer "))
                {
                    let tok = rest.trim();
                    if !tok.is_empty() {
                        return Ok(Some(tok.to_string()));
                    }
                }
            }
        }
    }
    Ok(None)
}

fn extract_asserted_uid_headers(
    headers: &HeaderMap,
) -> std::result::Result<Option<String>, Response> {
    let mut found: Option<String> = None;
    for hname in ["x-monarr-user", "x-user-id", "x-emby-user-id"] {
        let mut count = 0usize;
        for val in headers.get_all(hname) {
            count += 1;
            if count > 1 {
                return Err((
                    StatusCode::FORBIDDEN,
                    Json(serde_json::json!({ "error": "duplicate user identity headers" })),
                )
                    .into_response());
            }
            let s = val.to_str().map_err(|_| {
                (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({ "error": "invalid user header encoding" })),
                )
                    .into_response()
            })?;
            let uid = validate_uid(s)?;
            if let Some(ref prev) = found {
                if prev != &uid {
                    return Err((
                        StatusCode::FORBIDDEN,
                        Json(serde_json::json!({ "error": "conflicting user identity headers" })),
                    )
                        .into_response());
                }
            } else {
                found = Some(uid);
            }
        }
    }

    for hname in ["x-emby-authorization", "authorization"] {
        let mut count = 0usize;
        for val in headers.get_all(hname) {
            count += 1;
            if count > 1 {
                return Err((
                    StatusCode::FORBIDDEN,
                    Json(serde_json::json!({ "error": "duplicate authorization headers" })),
                )
                    .into_response());
            }
            if let Some(raw_uid) = val
                .to_str()
                .ok()
                .and_then(|s| parse_mediabrowser_field(s, "userid"))
            {
                let uid = validate_uid(&raw_uid)?;
                if let Some(ref prev) = found {
                    if prev != &uid {
                        return Err((
                            StatusCode::FORBIDDEN,
                            Json(
                                serde_json::json!({ "error": "conflicting user identity headers" }),
                            ),
                        )
                            .into_response());
                    }
                } else {
                    found = Some(uid);
                }
            }
        }
    }

    Ok(found)
}

fn percent_decode_query_val(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hi = (bytes[i + 1] as char).to_digit(16)?;
                let lo = (bytes[i + 2] as char).to_digit(16)?;
                out.push(((hi << 4) | lo) as u8);
                i += 3;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

pub(crate) fn extract_query_api_key(query: Option<&str>) -> Option<String> {
    let q = query?;
    for pair in q.split('&') {
        let Some((k, v)) = pair.split_once('=') else {
            continue;
        };
        if k.eq_ignore_ascii_case("api_key") || k.eq_ignore_ascii_case("apikey") {
            if let Some(decoded) = percent_decode_query_val(v) {
                let trimmed = decoded.trim();
                if !trimmed.is_empty() && !trimmed.chars().any(char::is_control) {
                    return Some(trimmed.to_string());
                }
            }
        }
    }
    None
}

fn verify_token_or_session(srv: &MediaServerEngine, presented: &str) -> Option<Option<String>> {
    let mut matched: Option<Option<String>> = None;
    for (tok, bound_uid) in srv.auth_tokens.iter() {
        if ct_eq(tok.as_bytes(), presented.as_bytes()) {
            matched = Some(bound_uid.clone());
        }
    }
    if srv.current_config().enable_jellyfin_compat {
        let sessions = srv
            .jellyfin_sessions
            .read()
            .unwrap_or_else(|e| e.into_inner());
        for (tok, sess) in sessions.iter() {
            if ct_eq(tok.as_bytes(), presented.as_bytes()) && matched.is_none() {
                matched = Some(Some(sess.uid.clone()));
            }
        }
    }
    matched
}

pub(crate) fn has_proxy_forwarding_header(headers: &HeaderMap) -> bool {
    const PROXY_HEADERS: &[&str] = &[
        "x-forwarded-for",
        "x-forwarded-host",
        "x-forwarded-proto",
        "x-real-ip",
        "forwarded",
        "cf-connecting-ip",
        "true-client-ip",
    ];
    PROXY_HEADERS.iter().any(|h| headers.contains_key(*h))
}

pub(crate) fn extract_peer_ip(peer: Option<Extension<ConnectInfo<SocketAddr>>>) -> Option<IpAddr> {
    peer.map(|Extension(ConnectInfo(sa))| canonicalize_ip(sa.ip()))
}

fn has_trusted_internal_header(srv: &MediaServerEngine, headers: &HeaderMap) -> bool {
    srv.trusted_internal_headers.iter().any(|(name, nonce)| {
        headers
            .get(name.as_str())
            .and_then(|v| v.to_str().ok())
            .is_some_and(|val| ct_eq(val.as_bytes(), nonce.as_bytes()))
    })
}

pub(crate) fn extract_authenticated_uid_with_query(
    srv: &MediaServerEngine,
    headers: &HeaderMap,
    query: Option<&str>,
    peer_ip: Option<IpAddr>,
) -> std::result::Result<Option<String>, Response> {
    let asserted_uid = extract_asserted_uid_headers(headers)?;
    let header_tok = extract_presented_token(headers)?;
    let query_tok = if srv.current_config().enable_jellyfin_compat {
        extract_query_api_key(query)
    } else {
        None
    };
    if let (Some(ref h), Some(ref q)) = (&header_tok, &query_tok) {
        if !ct_eq(h.as_bytes(), q.as_bytes()) {
            return Err((
                StatusCode::UNAUTHORIZED,
                Json(serde_json::json!({ "error": "conflicting authentication tokens" })),
            )
                .into_response());
        }
    }
    let presented_tok = header_tok.or(query_tok);

    if has_trusted_internal_header(srv, headers) {
        return Ok(asserted_uid);
    }

    if let Some(ref tok) = presented_tok {
        let Some(bound_uid) = verify_token_or_session(srv, tok) else {
            return Err((
                StatusCode::UNAUTHORIZED,
                Json(serde_json::json!({ "error": "invalid authentication token" })),
            )
                .into_response());
        };
        if let Some(expected_uid) = bound_uid {
            if let Some(ref claimed) = asserted_uid {
                if claimed != &expected_uid {
                    return Err((
                        StatusCode::FORBIDDEN,
                        Json(serde_json::json!({ "error": "asserted user id does not match authenticated token" })),
                    )
                        .into_response());
                }
            }
            return Ok(Some(expected_uid));
        }
        return Ok(asserted_uid);
    }

    if srv.has_auth_tokens() {
        return Err((
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({ "error": "authentication token required" })),
        )
            .into_response());
    }

    // No tokens configured: fail closed unless explicitly opted in for direct loopback / tests.
    // Even with allow_anonymous=true, refuse non-loopback peers, proxy-forwarded requests,
    // and unverified user-identity or token assertions.
    if asserted_uid.is_some() {
        return Err((
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({
                "error": "verified token or session required before asserting user identity"
            })),
        )
            .into_response());
    }
    if has_proxy_forwarding_header(headers) {
        return Err((
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({
                "error": "authentication required for proxy-forwarded requests"
            })),
        )
            .into_response());
    }
    if !srv.allow_anonymous {
        return Err((
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({
                "error": "media server authentication token required (fail-closed)"
            })),
        )
            .into_response());
    }
    if !peer_ip.is_some_and(|ip| ip.is_loopback()) {
        return Err((
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({
                "error": "anonymous access is restricted to verified direct loopback peers"
            })),
        )
            .into_response());
    }

    Ok(None)
}

fn extract_authenticated_uid(
    srv: &MediaServerEngine,
    headers: &HeaderMap,
    peer_ip: Option<IpAddr>,
) -> std::result::Result<Option<String>, Response> {
    extract_authenticated_uid_with_query(srv, headers, None, peer_ip)
}

pub(crate) fn require_authenticated_request_with_query(
    srv: &MediaServerEngine,
    headers: &HeaderMap,
    query: Option<&str>,
    peer_ip: Option<IpAddr>,
) -> std::result::Result<(), Response> {
    extract_authenticated_uid_with_query(srv, headers, query, peer_ip).map(|_| ())
}

#[allow(dead_code)]
fn require_authenticated_request(
    srv: &MediaServerEngine,
    headers: &HeaderMap,
    peer_ip: Option<IpAddr>,
) -> std::result::Result<(), Response> {
    require_authenticated_request_with_query(srv, headers, None, peer_ip)
}

pub(crate) fn resolve_effective_uid_with_query(
    srv: &MediaServerEngine,
    headers: &HeaderMap,
    query: Option<&str>,
    peer_ip: Option<IpAddr>,
) -> std::result::Result<String, Response> {
    Ok(
        extract_authenticated_uid_with_query(srv, headers, query, peer_ip)?
            .unwrap_or_else(|| "default".to_string()),
    )
}

fn resolve_effective_uid(
    srv: &MediaServerEngine,
    headers: &HeaderMap,
    peer_ip: Option<IpAddr>,
) -> std::result::Result<String, Response> {
    resolve_effective_uid_with_query(srv, headers, None, peer_ip)
}

/// Authenticate a reader viewer without permitting anonymous or global fallback identities.
pub(crate) fn resolve_reader_uid(
    srv: &MediaServerEngine,
    headers: &HeaderMap,
    peer_ip: Option<IpAddr>,
) -> std::result::Result<String, Response> {
    match extract_authenticated_uid(srv, headers, peer_ip)? {
        Some(uid) => Ok(uid),
        None => Err((
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({ "error": "authenticated user id required" })),
        )
            .into_response()),
    }
}

pub(crate) fn resolve_profile_for_uid_with_query(
    srv: &MediaServerEngine,
    headers: &HeaderMap,
    query: Option<&str>,
    peer_ip: Option<IpAddr>,
    requested_profile: Option<String>,
) -> std::result::Result<String, Response> {
    match extract_authenticated_uid_with_query(srv, headers, query, peer_ip)? {
        Some(auth_uid) => {
            if let Some(ref req_prof) = requested_profile {
                if req_prof != &auth_uid {
                    return Err((
                        StatusCode::FORBIDDEN,
                        Json(serde_json::json!({
                            "error": "cannot access or mutate another user's playback profile"
                        })),
                    )
                        .into_response());
                }
            }
            Ok(auth_uid)
        }
        None => Ok(requested_profile.unwrap_or_else(|| "default".into())),
    }
}

fn resolve_profile_for_uid(
    srv: &MediaServerEngine,
    headers: &HeaderMap,
    peer_ip: Option<IpAddr>,
    requested_profile: Option<String>,
) -> std::result::Result<String, Response> {
    resolve_profile_for_uid_with_query(srv, headers, None, peer_ip, requested_profile)
}

fn is_safe_feed_root_spec(root: &Path) -> bool {
    if root.as_os_str().is_empty() || !root.is_absolute() {
        return false;
    }
    !root.components().any(|c| {
        matches!(
            c,
            std::path::Component::ParentDir | std::path::Component::CurDir
        )
    })
}

pub(crate) fn canonicalize_narrow_feed_root(root: &Path) -> Option<PathBuf> {
    if !is_safe_feed_root_spec(root) {
        return None;
    }
    let canon = std::fs::canonicalize(root).ok()?;
    if canon.parent().is_none() || !canon.is_dir() {
        return None;
    }
    Some(canon)
}

enum RootAccessMode {
    AllowedMediaRoots(Arc<Vec<PathBuf>>),
    ChannelFeedRoots(Vec<PathBuf>),
}

async fn resolve_path_with_roots(
    raw_path: &Path,
    mode: RootAccessMode,
) -> std::result::Result<PathBuf, Response> {
    let (is_feed, empty_err, outside_err) = match &mode {
        RootAccessMode::AllowedMediaRoots(roots) => {
            if roots.is_empty() {
                return Err((
                    StatusCode::FORBIDDEN,
                    Json(serde_json::json!({
                        "error": "media access denied: allowed_media_roots is not configured (fail-closed)"
                    })),
                )
                    .into_response());
            }
            (
                false,
                "media access denied: allowed_media_roots is not configured (fail-closed)",
                "media file path is outside configured allowed_media_roots",
            )
        }
        RootAccessMode::ChannelFeedRoots(roots) => {
            if roots.is_empty() {
                return Err((
                    StatusCode::FORBIDDEN,
                    Json(serde_json::json!({
                        "error": "channel feed access denied: no valid feed roots configured"
                    })),
                )
                    .into_response());
            }
            (
                true,
                "channel feed access denied: no valid feed roots configured",
                "media file path is outside configured channel feed roots",
            )
        }
    };
    let path = raw_path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let canon_roots: Vec<PathBuf> = match mode {
            RootAccessMode::AllowedMediaRoots(roots) => roots
                .iter()
                .filter_map(|root| std::fs::canonicalize(root).ok())
                .collect(),
            RootAccessMode::ChannelFeedRoots(roots) => roots
                .iter()
                .filter_map(|root| canonicalize_narrow_feed_root(root))
                .collect(),
        };
        if is_feed && canon_roots.is_empty() {
            return Err((
                StatusCode::FORBIDDEN,
                Json(serde_json::json!({ "error": empty_err })),
            )
                .into_response());
        }
        let canon_file = match std::fs::canonicalize(&path) {
            Ok(p) => p,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err((
                    StatusCode::NOT_FOUND,
                    Json(serde_json::json!({ "error": "media file not found" })),
                )
                    .into_response());
            }
            Err(e) => {
                return Err((
                    StatusCode::FORBIDDEN,
                    Json(serde_json::json!({ "error": format!("media file unreadable: {e}") })),
                )
                    .into_response());
            }
        };
        if !canon_file.is_file() {
            return Err((
                StatusCode::FORBIDDEN,
                Json(serde_json::json!({ "error": "media path is not a regular file" })),
            )
                .into_response());
        }
        let allowed = canon_roots
            .iter()
            .any(|canon_root| canon_file.starts_with(canon_root));
        if !allowed {
            return Err((
                StatusCode::FORBIDDEN,
                Json(serde_json::json!({ "error": outside_err })),
            )
                .into_response());
        }
        Ok(canon_file)
    })
    .await
    .unwrap_or_else(|e| {
        Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": e.to_string() })),
        )
            .into_response())
    })
}

pub(crate) async fn resolve_allowed_media_path_for_kind(
    srv: &MediaServerEngine,
    raw_path: &Path,
    kind: monarr_core::MediaKind,
) -> std::result::Result<PathBuf, Response> {
    if kind == monarr_core::MediaKind::ChannelFeed {
        if let Some(policy) = &srv.feed_access_policy {
            let Some(feed_roots) = policy() else {
                return Err((
                    StatusCode::FORBIDDEN,
                    Json(serde_json::json!({
                        "error": "channel feed playback is disabled by policy"
                    })),
                )
                    .into_response());
            };
            return resolve_path_with_roots(raw_path, RootAccessMode::ChannelFeedRoots(feed_roots))
                .await;
        }
    }
    resolve_path_with_roots(
        raw_path,
        RootAccessMode::AllowedMediaRoots(srv.current_allowed_media_roots()),
    )
    .await
}

fn playback_verification_unavailable_response(retry_after_ms: u64) -> Response {
    let retry_after_secs = retry_after_ms.div_ceil(1_000).max(1);
    let body = serde_json::to_vec(&serde_json::json!({
        "error": "media verification temporarily unavailable; retry shortly",
        "code": "verification_unavailable",
        "failure_kind": "server",
    }))
    .unwrap_or_else(|_| b"{}".to_vec());
    build_response(
        Response::builder()
            .status(StatusCode::SERVICE_UNAVAILABLE)
            .header(header::RETRY_AFTER, retry_after_secs.to_string())
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::CACHE_CONTROL, "private, no-store")
            .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        Body::from(body),
    )
}

/// Authorize the root before reading any content. Use the same descriptor for
/// range playback so a path substitution cannot redirect the final open.
pub(crate) async fn open_playback_source(
    srv: &MediaServerEngine,
    id: &str,
) -> std::result::Result<(MediaFileEntry, PathBuf, std::fs::File), Response> {
    let missing = || (StatusCode::NOT_FOUND, "media file not found").into_response();
    let Ok(Some(file)) = srv.db.get_media_file(id).await else {
        return Err(missing());
    };
    let Ok(Some(initial_parent)) = srv.db.get_catalog_item(&file.catalog_item_id).await else {
        return Err(missing());
    };
    if initial_parent.kind.is_restricted() {
        return Err(missing());
    }
    let path = resolve_allowed_media_path_for_kind(srv, &file.path, initial_parent.kind).await?;
    let (active, handle) = match srv.db.open_playback_media_file(id).await {
        Ok(Some(pair)) => pair,
        Ok(None) => return Err(missing()),
        Err(MonarrError::RateLimited { retry_after_ms }) => {
            warn!(
                media_file_id = %id,
                retry_after_ms,
                "playback verification rate-limited; returning 503"
            );
            return Err(playback_verification_unavailable_response(retry_after_ms));
        }
        Err(MonarrError::Policy(msg)) => {
            warn!(
                media_file_id = %id,
                error = %msg,
                "playback verification blocked by policy/capacity; returning 503"
            );
            return Err(playback_verification_unavailable_response(1_000));
        }
        Err(err) => {
            warn!(
                media_file_id = %id,
                error = %err,
                "playback media file verification failed"
            );
            return Err(missing());
        }
    };
    if active.path != file.path || active.catalog_item_id != file.catalog_item_id {
        return Err(missing());
    }
    let Ok(Some(parent)) = srv.db.get_catalog_item(&active.catalog_item_id).await else {
        return Err(missing());
    };
    if parent.kind.is_restricted() || parent.kind != initial_parent.kind {
        return Err(missing());
    }
    Ok((active, path, handle))
}

/// FFmpeg opens its standard input under this name as a seekable regular file.
/// The verified descriptor is bound there, so no mutable path reaches the encoder.
#[cfg(unix)]
const VERIFIED_ENCODER_INPUT: Option<&str> = Some("/dev/fd/0");
#[cfg(not(unix))]
const VERIFIED_ENCODER_INPUT: Option<&str> = None;

/// Compact deterministic RFC 6234 SHA-256 hex digest (first 32 hex chars) so file
/// revisions are opaque and never leak host paths in URLs or JSON.
fn sha256_hex_32(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let mut padded = Vec::with_capacity(data.len() + 72);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&((data.len() as u64) * 8).to_be_bytes());
    for block in padded.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (i, chunk) in block.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        for (dst, v) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *dst = dst.wrapping_add(v);
        }
    }
    let mut out = String::with_capacity(32);
    for word in &h[..4] {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{word:08x}");
    }
    out
}

/// Name the bytes behind a verified descriptor. The catalog never changes the
/// digest recorded for one media file, so the mapping and inode identify them.
pub(crate) fn playback_revision(entry: &MediaFileEntry, handle: &std::fs::File) -> Option<String> {
    let meta = handle.metadata().ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if (meta.dev(), meta.ino()) != (entry.dev, entry.ino) {
            return None;
        }
    }
    (meta.is_file() && meta.len() == entry.size_bytes).then(|| {
        format!(
            "{}\n{}\n{}\n{}:{}:{}",
            entry.id,
            entry.catalog_item_id,
            entry.path.display(),
            entry.dev,
            entry.ino,
            entry.size_bytes
        )
    })
}

pub(crate) fn playback_revision_token(
    entry: &MediaFileEntry,
    handle: &std::fs::File,
) -> Option<String> {
    playback_revision(entry, handle).map(|raw| sha256_hex_32(raw.as_bytes()))
}

fn revision_conflict_response() -> Response {
    build_response(
        Response::builder()
            .status(StatusCode::CONFLICT)
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::CACHE_CONTROL, "private, no-store"),
        Body::from(
            serde_json::to_vec(&serde_json::json!({
                "error": "media file revision changed; reload playback metadata",
                "code": "revision_mismatch"
            }))
            .unwrap_or_else(|_| b"{}".to_vec()),
        ),
    )
}

pub(crate) fn verify_requested_revision(
    requested: Option<&str>,
    entry: &MediaFileEntry,
    handle: &std::fs::File,
) -> std::result::Result<(String, String), Response> {
    let missing = || (StatusCode::NOT_FOUND, "media file not found").into_response();
    let internal_rev = playback_revision(entry, handle).ok_or_else(missing)?;
    let token = sha256_hex_32(internal_rev.as_bytes());
    if let Some(raw_req) = requested {
        let trimmed = raw_req.trim();
        if trimmed.is_empty() || !ct_eq(trimmed.as_bytes(), token.as_bytes()) {
            return Err(revision_conflict_response());
        }
    }
    Ok((internal_rev, token))
}

pub(crate) fn parse_csv_tokens(raw: Option<&str>, fallback: &[&str]) -> Vec<String> {
    let Some(raw) = raw else {
        return fallback.iter().map(|s| (*s).to_string()).collect();
    };
    let parsed: Vec<String> = raw
        .split(',')
        .map(str::trim)
        .filter(|s| {
            !s.is_empty()
                && s.len() <= 24
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        })
        .take(16)
        .map(str::to_ascii_lowercase)
        .collect();
    parsed
}

fn filter_client_tokens(list: Vec<String>) -> Vec<String> {
    list.into_iter()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| {
            !s.is_empty()
                && s.len() <= 24
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        })
        .take(16)
        .collect()
}

impl MediaInfoQuery {
    fn has_strict_audio_selector(&self) -> bool {
        self.audio_stream_index.is_some() || self.audio_ordinal.is_some()
    }

    fn to_capabilities(&self, allow_stream_copy: bool) -> ClientCapabilities {
        let mut caps = ClientCapabilities::default_browser(allow_stream_copy);
        if self.containers.is_some() {
            caps.containers = parse_csv_tokens(self.containers.as_deref(), &["mp4"]);
        }
        if self.video_codecs.is_some() {
            caps.video_codecs = parse_csv_tokens(self.video_codecs.as_deref(), &["h264"]);
        }
        if self.audio_codecs.is_some() {
            caps.audio_codecs = parse_csv_tokens(self.audio_codecs.as_deref(), &["aac"]);
        }
        if let Some(mw) = self.max_width {
            caps.max_width = Some(mw);
        }
        if let Some(mh) = self.max_height {
            caps.max_height = Some(mh);
        }
        if let Some(mc) = self.max_audio_channels {
            caps.max_audio_channels = Some(mc);
        }
        if let Some(mb) = self.max_bitrate_bps {
            caps.max_bitrate_bps = Some(mb);
        }
        if let Some(v) = self.native_hls {
            caps.supports_native_hls = v;
        }
        if let Some(v) = self.hls_fmp4 {
            caps.supports_hls_fmp4 = v;
        }
        if let Some(v) = self.mse_hls {
            caps.supports_mse_hls = v;
        }
        if let Some(v) = self.progressive_mp4 {
            caps.supports_progressive_mp4 = v;
        }
        if let Some(v) = self.allow_video_transcode {
            caps.allow_video_transcode = v;
        }
        caps.preferred_audio_index = self.audio_stream_index.or(self.audio);
        caps.preferred_audio_ordinal = self.audio_ordinal;
        caps
    }
}

impl ClientCapabilitiesInput {
    fn into_capabilities(
        self,
        allow_stream_copy: bool,
        preferred_audio_index: Option<usize>,
    ) -> ClientCapabilities {
        let mut caps = ClientCapabilities::default_browser(allow_stream_copy);
        if let Some(c) = self.containers {
            caps.containers = filter_client_tokens(c);
        }
        if let Some(v) = self.video_codecs {
            caps.video_codecs = filter_client_tokens(v);
        }
        if let Some(a) = self.audio_codecs {
            caps.audio_codecs = filter_client_tokens(a);
        }
        if let Some(mw) = self.max_width {
            caps.max_width = Some(mw);
        }
        if let Some(mh) = self.max_height {
            caps.max_height = Some(mh);
        }
        if let Some(mc) = self.max_audio_channels {
            caps.max_audio_channels = Some(mc);
        }
        if let Some(mb) = self.max_bitrate_bps {
            caps.max_bitrate_bps = Some(mb);
        }
        if let Some(v) = self.supports_native_hls {
            caps.supports_native_hls = v;
        }
        if let Some(v) = self.supports_hls_fmp4 {
            caps.supports_hls_fmp4 = v;
        }
        if let Some(v) = self.supports_mse_hls {
            caps.supports_mse_hls = v;
        }
        if let Some(v) = self.supports_progressive_mp4 {
            caps.supports_progressive_mp4 = v;
        }
        if let Some(v) = self.allow_video_transcode {
            caps.allow_video_transcode = v;
        }
        caps.preferred_audio_index = preferred_audio_index;
        caps
    }
}

impl StreamQuery {
    fn has_strict_audio_selector(&self) -> bool {
        self.audio_stream_index.is_some() || self.audio_ordinal.is_some()
    }

    fn to_capabilities(&self, allow_stream_copy: bool) -> ClientCapabilities {
        MediaInfoQuery {
            profile: None,
            containers: self.containers.clone(),
            video_codecs: self.video_codecs.clone(),
            audio_codecs: self.audio_codecs.clone(),
            max_width: self.max_width,
            max_height: self.max_height,
            max_audio_channels: self.max_audio_channels,
            max_bitrate_bps: self.max_bitrate_bps,
            native_hls: self.native_hls,
            hls_fmp4: self.hls_fmp4,
            mse_hls: self.mse_hls,
            progressive_mp4: self.progressive_mp4,
            allow_video_transcode: self.allow_video_transcode,
            audio: self.audio,
            audio_stream_index: self.audio_stream_index,
            audio_ordinal: self.audio_ordinal,
        }
        .to_capabilities(allow_stream_copy)
    }
}

/// Prepare a verified descriptor for the encoder and return its revision with
/// the input name that reads it. Fails closed where no descriptor name exists.
pub(crate) fn verified_encoder_source(
    entry: &MediaFileEntry,
    mut handle: std::fs::File,
) -> std::result::Result<(String, std::fs::File, &'static Path), Response> {
    let Some(input) = VERIFIED_ENCODER_INPUT else {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            Json(serde_json::json!({
                "error": "HLS transcoding needs descriptor-bound encoder input on this platform"
            })),
        )
            .into_response());
    };
    let missing = || (StatusCode::NOT_FOUND, "media file not found").into_response();
    let revision = playback_revision(entry, &handle).ok_or_else(missing)?;
    std::io::Seek::rewind(&mut handle).map_err(|_| missing())?;
    Ok((revision, handle, Path::new(input)))
}

pub(crate) fn jellyfin_disabled_response() -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(serde_json::json!({ "error": "Jellyfin compatibility API is disabled" })),
    )
        .into_response()
}

pub(crate) fn hls_err_response(err: HlsError) -> Response {
    let mut resp = match err {
        HlsError::Forbidden => (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({
                "error": "access denied: session belongs to another user",
                "code": "forbidden",
                "failure_kind": "server",
            })),
        )
            .into_response(),
        HlsError::SessionNotFound => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({
                "error": "no active HLS session",
                "code": "session_not_found",
                "failure_kind": "server",
            })),
        )
            .into_response(),
        HlsError::InvalidSegment(seg) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": format!("invalid HLS segment: {seg}"),
                "code": "invalid_segment",
                "failure_kind": "server",
            })),
        )
            .into_response(),
        HlsError::InvalidSeek(msg) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": msg,
                "code": "invalid_seek",
                "failure_kind": "server",
            })),
        )
            .into_response(),
        HlsError::CapacityExceeded { max } => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({
                "error": format!("HLS transcode capacity exceeded (max {max} concurrent sessions)"),
                "code": "capacity_exceeded",
                "failure_kind": "server",
            })),
        )
            .into_response(),
        HlsError::EncoderFailed(msg) => {
            let lower = msg.to_ascii_lowercase();
            let code = if lower.contains("device")
                || lower.contains("vaapi")
                || lower.contains("nvenc")
                || lower.contains("videotoolbox")
                || lower.contains("qsv")
                || lower.contains("dri/render")
            {
                "device_lost"
            } else {
                "encoder_failed"
            };
            (
                StatusCode::BAD_GATEWAY,
                Json(serde_json::json!({
                    "error": msg,
                    "code": code,
                    "failure_kind": "device",
                })),
            )
                .into_response()
        }
        e => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({
                "error": e.to_string(),
                "code": "internal_error",
                "failure_kind": "server",
            })),
        )
            .into_response(),
    };
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    resp
}

fn require_playback_enabled(srv: &MediaServerEngine) -> std::result::Result<(), Response> {
    let cfg = srv.current_config();
    if cfg.enable_web_player || cfg.enable_jellyfin_compat {
        return Ok(());
    }
    Err((
        StatusCode::FORBIDDEN,
        Json(serde_json::json!({
            "error": "playback is disabled in media server settings",
            "code": "playback_disabled",
        })),
    )
        .into_response())
}

async fn jellyfin_public_info(State(srv): State<MediaServerEngine>) -> Response {
    let cfg = srv.current_config();
    if !cfg.enable_jellyfin_compat {
        return jellyfin_disabled_response();
    }
    let server_id = srv.jellyfin_server_id().await;
    Json(serde_json::json!({
        "ServerName": cfg.server_name,
        "Version": "10.9.0-monarr",
        "ProductName": "Monarr MediaServer",
        "Id": server_id,
        "StartupWizardCompleted": true
    }))
    .into_response()
}

pub(crate) fn media_file_visible_on_disk(file: &MediaFileEntry, canon_roots: &[PathBuf]) -> bool {
    if canon_roots.is_empty() {
        return false;
    }
    let Ok(meta) = file.path.symlink_metadata() else {
        return false;
    };
    if !meta.is_file() || file.size_bytes == 0 || meta.len() != file.size_bytes {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if (meta.dev(), meta.ino()) != (file.dev, file.ino) {
            return false;
        }
    }
    let Ok(canon_file) = std::fs::canonicalize(&file.path) else {
        return false;
    };
    canon_file.is_file() && canon_roots.iter().any(|root| canon_file.starts_with(root))
}

// Display metadata only, after the caller has authorized and selected the
// response rows. A failed lookup must never grant or revoke media access.
pub(crate) async fn display_file_badges(
    db: &Database,
    ids: &[String],
) -> HashMap<String, MediaFileEntry> {
    db.monarr_verified_files(ids).await.unwrap_or_default()
}

async fn build_resume_items_response(
    srv: &MediaServerEngine,
    profile: String,
    limit: Option<usize>,
) -> Response {
    let progress_rows = srv
        .db
        .list_watch_progress_for_profile(&profile)
        .await
        .unwrap_or_default();
    let mut progress_by_file: HashMap<String, WatchProgressRow> =
        HashMap::with_capacity(progress_rows.len());
    for progress in progress_rows {
        if !progress.completed && progress.position_secs > 0.0 {
            progress_by_file.insert(progress.media_file_id.clone(), progress);
        }
    }

    // Most Home visits have no unfinished playback. Avoid reading the entire
    // library for an empty shelf and keep the same private response headers.
    if progress_by_file.is_empty() || limit == Some(0) {
        return Json(serde_json::json!({"TotalRecordCount": 0, "Items": []})).into_response();
    }
    let files = srv.db.list_media_files(None).await.unwrap_or_default();
    let catalog = srv.db.list_catalog_items(None).await.unwrap_or_default();
    let catalog_by_id: HashMap<&str, &CatalogItem> =
        catalog.iter().map(|c| (c.id.as_str(), c)).collect();

    // Choose the most recent candidates before opening files on storage.
    // Count only verified, accessible files toward the requested shelf size.
    let mut candidates: Vec<_> = files
        .into_iter()
        .filter(|f| {
            catalog_by_id
                .get(f.catalog_item_id.as_str())
                .is_some_and(|p| !p.kind.is_restricted())
        })
        .filter_map(|f| progress_by_file.remove(&f.id))
        .collect();
    candidates.sort_by(|a, b| {
        b.updated_at
            .cmp(&a.updated_at)
            .then_with(|| a.media_file_id.cmp(&b.media_file_id))
    });

    let mut pairs = Vec::new();
    for progress in candidates {
        if let Ok((active, _, _)) = open_playback_source(srv, &progress.media_file_id).await {
            pairs.push((active, progress));
            if limit == Some(pairs.len()) {
                break;
            }
        }
    }

    let ids: Vec<_> = pairs.iter().map(|(file, _)| file.id.clone()).collect();
    let badges = display_file_badges(&srv.db, &ids).await;
    let items: Vec<serde_json::Value> = pairs
        .into_iter()
        .map(|(f, progress)| {
            let parent = catalog_by_id.get(f.catalog_item_id.as_str()).copied();
            let ticks = (progress.position_secs.max(0.0) * JELLYFIN_TICKS_PER_SEC) as i64;
            serde_json::json!({
                "Id": f.id,
                "Name": item_name_for_file(&f, parent),
                "Type": jellyfin_type_for_parent(parent),
                "ProductionYear": parent.and_then(|p| p.year),
                "Size": f.size_bytes,
                "Quality": f.quality_label,
                "monarrVerified": f.is_monarr_verified(&badges),
                "StreamUrl": format!("/media/stream/{}", f.id),
                "PositionSecs": progress.position_secs,
                "DurationSecs": progress.duration_secs,
                "Completed": progress.completed,
                "UpdatedAt": progress.updated_at.to_rfc3339(),
                "ProfileName": progress.profile_name,
                "UserData": {
                    "PlaybackPositionTicks": ticks,
                    "Played": progress.completed,
                },
            })
        })
        .collect();

    Json(serde_json::json!({
        "TotalRecordCount": items.len(),
        "Items": items
    }))
    .into_response()
}

// The native Home shelf always uses the authenticated playback profile.
// It does not require the optional Jellyfin compatibility routes.
async fn home_resume_handler(
    State(srv): State<MediaServerEngine>,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
) -> Response {
    if let Err(resp) = require_playback_enabled(&srv) {
        return resp;
    }
    let profile = match resolve_profile_for_uid(&srv, &headers, extract_peer_ip(peer), None) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let mut response = build_resume_items_response(&srv, profile, Some(6)).await;
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("private, no-store"),
    );
    response
}

async fn resume_items_handler(
    State(srv): State<MediaServerEngine>,
    uri: Uri,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    Query(q): Query<ResumeQuery>,
) -> Response {
    if !srv.current_config().enable_jellyfin_compat {
        return jellyfin_disabled_response();
    }
    let profile = match resolve_profile_for_uid_with_query(
        &srv,
        &headers,
        uri.query(),
        extract_peer_ip(peer),
        q.profile,
    ) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    build_resume_items_response(&srv, profile, q.limit).await
}

async fn user_resume_items_handler(
    State(srv): State<MediaServerEngine>,
    uri: Uri,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    AxumPath(uid): AxumPath<String>,
    Query(q): Query<ResumeQuery>,
) -> Response {
    if !srv.current_config().enable_jellyfin_compat {
        return jellyfin_disabled_response();
    }
    let auth_uid = match extract_authenticated_uid_with_query(
        &srv,
        &headers,
        uri.query(),
        extract_peer_ip(peer),
    ) {
        Ok(Some(u)) => u,
        Ok(None) => {
            return (
                StatusCode::UNAUTHORIZED,
                Json(serde_json::json!({ "error": "authenticated user id required" })),
            )
                .into_response();
        }
        Err(resp) => return resp,
    };
    if auth_uid != uid {
        return (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({ "error": "cannot inspect another user's resume items" })),
        )
            .into_response();
    }
    if let Some(ref p) = q.profile {
        if p != &auth_uid {
            return (
                StatusCode::FORBIDDEN,
                Json(serde_json::json!({ "error": "cannot inspect another user's profile" })),
            )
                .into_response();
        }
    }
    build_resume_items_response(&srv, auth_uid, q.limit).await
}

async fn get_progress_handler(
    State(srv): State<MediaServerEngine>,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    AxumPath(id): AxumPath<String>,
    Query(q): Query<ProgressReadQuery>,
) -> Response {
    if let Err(resp) = require_playback_enabled(&srv) {
        return resp;
    }
    let profile = match resolve_profile_for_uid(&srv, &headers, extract_peer_ip(peer), q.profile) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let (entry, _, handle) = match open_playback_source(&srv, &id).await {
        Ok(source) => source,
        Err(resp) => return resp,
    };
    if let Err(resp) = verify_requested_revision(q.rev.as_deref(), &entry, &handle) {
        return resp;
    }
    match srv.db.get_watch_progress(&id, &profile).await {
        Ok(Some(row)) => (StatusCode::OK, Json(row)).into_response(),
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "watch progress not found" })),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

fn validate_progress_secs(
    position_secs: f64,
    duration_secs: f64,
) -> std::result::Result<(), &'static str> {
    if !position_secs.is_finite() || position_secs < 0.0 {
        return Err("position_secs must be a finite non-negative number");
    }
    if !duration_secs.is_finite() || duration_secs < 0.0 {
        return Err("duration_secs must be a finite non-negative number");
    }
    Ok(())
}

async fn update_progress_handler(
    State(srv): State<MediaServerEngine>,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<ProgressUpdate>,
) -> Response {
    if let Err(resp) = require_playback_enabled(&srv) {
        return resp;
    }
    let profile_name =
        match resolve_profile_for_uid(&srv, &headers, extract_peer_ip(peer), body.profile_name) {
            Ok(p) => p,
            Err(resp) => return resp,
        };
    if let Err(msg) = validate_progress_secs(body.position_secs, body.duration_secs) {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": msg })),
        )
            .into_response();
    }
    let (entry, _, handle) = match open_playback_source(&srv, &id).await {
        Ok(source) => source,
        Err(resp) => return resp,
    };
    if let Err(resp) = verify_requested_revision(body.revision.as_deref(), &entry, &handle) {
        return resp;
    }
    let completed = body.completed.unwrap_or_else(|| {
        body.duration_secs > 0.0 && body.position_secs / body.duration_secs >= 0.9
    });
    let row = WatchProgressRow {
        media_file_id: id,
        profile_name,
        position_secs: body.position_secs,
        duration_secs: body.duration_secs,
        completed,
        updated_at: Utc::now(),
    };
    match srv.db.upsert_watch_progress(&row).await {
        Ok(()) => {
            if srv.current_config().record_playback_history {
                srv.hls.note_progress(&row.profile_name, &row);
            }
            (StatusCode::OK, Json(serde_json::json!({ "ok": true }))).into_response()
        }
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

async fn jellyfin_playing_progress_handler(
    State(srv): State<MediaServerEngine>,
    uri: Uri,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    Json(body): Json<JellyfinPlayingProgress>,
) -> Response {
    if !srv.current_config().enable_jellyfin_compat {
        return jellyfin_disabled_response();
    }
    let profile_name = match resolve_profile_for_uid_with_query(
        &srv,
        &headers,
        uri.query(),
        extract_peer_ip(peer),
        body.profile_name,
    ) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let (entry, _, handle) = match open_playback_source(&srv, &body.item_id).await {
        Ok(source) => source,
        Err(resp) => return resp,
    };
    if let Err(resp) = verify_requested_revision(body.revision.as_deref(), &entry, &handle) {
        return resp;
    }
    let position_secs = (body.position_ticks.max(0) as f64) / JELLYFIN_TICKS_PER_SEC;
    let duration_secs = match body.run_time_ticks {
        Some(rt) => (rt.max(0) as f64) / JELLYFIN_TICKS_PER_SEC,
        None => srv
            .db
            .get_watch_progress(&body.item_id, &profile_name)
            .await
            .ok()
            .flatten()
            .map(|r| r.duration_secs)
            .unwrap_or(0.0),
    };
    let completed = body
        .is_completed
        .unwrap_or_else(|| duration_secs > 0.0 && position_secs / duration_secs >= 0.9);
    let row = WatchProgressRow {
        media_file_id: body.item_id,
        profile_name,
        position_secs,
        duration_secs,
        completed,
        updated_at: Utc::now(),
    };
    match srv.db.upsert_watch_progress(&row).await {
        Ok(()) => {
            if srv.current_config().record_playback_history {
                srv.hls.note_progress(&row.profile_name, &row);
            }
            (
                StatusCode::OK,
                Json(serde_json::json!({
                    "ok": true,
                    "position_secs": position_secs,
                    "duration_secs": duration_secs,
                    "completed": completed
                })),
            )
                .into_response()
        }
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

pub(crate) fn build_response(builder: axum::http::response::Builder, body: Body) -> Response {
    builder.body(body).unwrap_or_else(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": format!("failed to build response: {e}") })),
        )
            .into_response()
    })
}

async fn list_subtitles_handler(
    State(srv): State<MediaServerEngine>,
    uri: Uri,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if let Err(resp) = require_playback_enabled(&srv) {
        return resp;
    }
    if let Err(resp) =
        require_authenticated_request_with_query(&srv, &headers, uri.query(), extract_peer_ip(peer))
    {
        return resp;
    }
    let (entry, path, handle) = match open_playback_source(&srv, &id).await {
        Ok(source) => source,
        Err(resp) => return resp,
    };
    let rev = playback_revision_token(&entry, &handle);
    let infos = text_tracks::list(&id, path, handle).await;
    let badges = display_file_badges(&srv.db, std::slice::from_ref(&entry.id)).await;
    build_response(
        Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::CACHE_CONTROL, "private, no-store")
            .header(header::VARY, "Authorization, Cookie"),
        Body::from(
            serde_json::to_vec(&serde_json::json!({
                "media_file_id": id,
                "monarr_verified": entry.is_monarr_verified(&badges),
                "revision": rev,
                "tracks": infos
            }))
            .unwrap_or_else(|_| b"{}".to_vec()),
        ),
    )
}

async fn serve_subtitle_handler(
    State(srv): State<MediaServerEngine>,
    uri: Uri,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    AxumPath((id, raw_index)): AxumPath<(String, String)>,
    Query(q): Query<RevisionQuery>,
) -> Response {
    if let Some(idx_str) = raw_index.strip_suffix(".m3u8") {
        let Ok(index) = idx_str.parse::<usize>() else {
            return (StatusCode::BAD_REQUEST, "invalid subtitle track index").into_response();
        };
        return jellyfin::serve_video_subtitle_m3u8(srv, uri, headers, peer, id, index).await;
    }
    let Ok(index) = raw_index.parse::<usize>() else {
        return (StatusCode::BAD_REQUEST, "invalid subtitle track index").into_response();
    };
    if let Err(resp) = require_playback_enabled(&srv) {
        return resp;
    }
    if let Err(resp) =
        require_authenticated_request_with_query(&srv, &headers, uri.query(), extract_peer_ip(peer))
    {
        return resp;
    }
    let (entry, path, handle) = match open_playback_source(&srv, &id).await {
        Ok(source) => source,
        Err(resp) => return resp,
    };
    let (_, expected_rev) = match verify_requested_revision(q.rev.as_deref(), &entry, &handle) {
        Ok(pair) => pair,
        Err(resp) => return resp,
    };
    let loaded = tokio::task::spawn_blocking(move || text_tracks::load(index, &path, handle)).await;
    // Re-verify ownership and file revision after disk I/O so file substitution or
    // revocation mid-read never delivers stale/unintended subtitle bytes.
    let (post_entry, _, post_handle) = match open_playback_source(&srv, &id).await {
        Ok(source) => source,
        Err(resp) => return resp,
    };
    if let Err(resp) = verify_requested_revision(Some(&expected_rev), &post_entry, &post_handle) {
        return resp;
    }
    match loaded {
        Ok(Ok(vtt)) => build_response(
            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "text/vtt; charset=utf-8")
                .header(header::CACHE_CONTROL, "private, no-store")
                .header(header::VARY, "Authorization, Cookie"),
            Body::from(vtt),
        ),
        Ok(Err(MonarrError::NotFound(_))) => {
            (StatusCode::NOT_FOUND, "subtitle file not found").into_response()
        }
        Ok(Err(MonarrError::Policy(m))) => {
            let lower = m.to_ascii_lowercase();
            if lower.contains("exceed") || lower.contains("limit") {
                (
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "subtitle file exceeds maximum size limit",
                )
                    .into_response()
            } else {
                (
                    StatusCode::FORBIDDEN,
                    "subtitle file rejected by security policy",
                )
                    .into_response()
            }
        }
        Ok(Err(_)) | Err(_) => {
            (StatusCode::INTERNAL_SERVER_ERROR, "failed to load subtitle").into_response()
        }
    }
}

fn extract_primary_video_codec(header: Option<&serde_json::Value>) -> Option<String> {
    let streams = header?.get("streams")?.as_array()?;
    for stream in streams {
        if stream.get("codec_type").and_then(serde_json::Value::as_str) != Some("video") {
            continue;
        }
        let Some(codec) = stream.get("codec_name").and_then(serde_json::Value::as_str) else {
            continue;
        };
        if matches!(codec, "mjpeg" | "png" | "bmp" | "webp" | "gif") {
            continue;
        }
        if stream
            .get("disposition")
            .and_then(|d| d.get("attached_pic"))
            .and_then(serde_json::Value::as_u64)
            == Some(1)
        {
            continue;
        }
        return Some(codec.to_ascii_lowercase());
    }
    None
}

pub(crate) async fn plan_and_negotiate_from_verified_handle_with_mode(
    mut handle: std::fs::File,
    file_size: u64,
    session_bytes: u64,
    allow_stream_copy: bool,
    caps: ClientCapabilities,
    strict_audio_index: bool,
) -> std::result::Result<
    (
        std::fs::File,
        playback_plan::Plan,
        NegotiatedPlayback,
        Vec<AudioTrackInfo>,
        Option<String>,
        Vec<text_tracks::Embedded>,
    ),
    Response,
> {
    tokio::task::spawn_blocking(move || {
        let header = match monarr_probe::probe_verified_header(&mut handle) {
            Ok(h) => Some(h),
            Err(e) => {
                debug!(error = %e, "native header probe failed; falling back to full video transcode");
                None
            }
        };
        if std::io::Seek::rewind(&mut handle).is_err() {
            return Err((StatusCode::NOT_FOUND, "media file not found").into_response());
        }
        let partial = header.as_ref().and_then(|h| h.partial.as_ref());
        let plan =
            playback_plan::Plan::from_header(partial, file_size, session_bytes, allow_stream_copy);
        let negotiated = if strict_audio_index {
            playback_plan::Plan::negotiate_with_audio_strict(
                partial,
                file_size,
                session_bytes,
                &caps,
                caps.preferred_audio_index,
                caps.preferred_audio_ordinal,
            )
        } else {
            playback_plan::Plan::negotiate(partial, file_size, session_bytes, &caps)
        };
        let audio_tracks = playback_plan::extract_audio_tracks(partial);
        let video_codec = extract_primary_video_codec(partial);
        let embedded = text_tracks::embedded(partial);
        Ok((handle, plan, negotiated, audio_tracks, video_codec, embedded))
    })
    .await
    .unwrap_or_else(|e| {
        Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": e.to_string() })),
        )
            .into_response())
    })
}

// Keep the same track and client limits if a client follows this URL directly
// without rebuilding the request from the negotiation response.
fn progressive_play_url(
    id: &str,
    caps: &ClientCapabilities,
    negotiated: NegotiatedPlayback,
    start: f64,
) -> String {
    use std::fmt::Write;
    let mut url = format!("/media/Videos/{id}/stream?mode=transcode");
    if start > 0.0 {
        let _ = write!(url, "&start={start}");
    }
    if negotiated.has_audio
        && (caps.preferred_audio_index.is_some() || caps.preferred_audio_ordinal.is_some())
    {
        let _ = write!(
            url,
            "&audio_stream_index={}&audio_ordinal={}",
            negotiated.audio_stream_index, negotiated.audio_ordinal
        );
    }
    let defaults = ClientCapabilities::default_browser(true);
    for (name, value, default) in [
        ("max_width", caps.max_width, defaults.max_width),
        ("max_height", caps.max_height, defaults.max_height),
        (
            "max_bitrate_bps",
            caps.max_bitrate_bps,
            defaults.max_bitrate_bps,
        ),
        (
            "max_audio_channels",
            caps.max_audio_channels,
            defaults.max_audio_channels,
        ),
    ] {
        if let Some(value) = value.filter(|v| Some(*v) != default) {
            let _ = write!(url, "&{name}={value}");
        }
    }
    // Both capability parsers restrict each token to letters, digits, dot,
    // underscore and hyphen. The query parser expects comma-separated tokens.
    for (name, actual, default) in [
        ("containers", &caps.containers, &defaults.containers),
        ("video_codecs", &caps.video_codecs, &defaults.video_codecs),
        ("audio_codecs", &caps.audio_codecs, &defaults.audio_codecs),
    ] {
        if actual != default {
            let _ = write!(url, "&{name}={}", actual.join(","));
        }
    }
    if !caps.allow_video_transcode {
        url.push_str("&allow_video_transcode=false");
    }
    if caps.supports_hls_fmp4 {
        url.push_str("&hls_fmp4=true");
    }
    url
}

async fn media_info_handler(
    State(srv): State<MediaServerEngine>,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    AxumPath(id): AxumPath<String>,
    Query(q): Query<MediaInfoQuery>,
) -> Response {
    if let Err(resp) = require_playback_enabled(&srv) {
        return resp;
    }
    let profile =
        match resolve_profile_for_uid(&srv, &headers, extract_peer_ip(peer), q.profile.clone()) {
            Ok(p) => p,
            Err(resp) => return resp,
        };
    let (file_entry, path, handle) = match open_playback_source(&srv, &id).await {
        Ok(source) => source,
        Err(resp) => return resp,
    };
    let rev_token = playback_revision_token(&file_entry, &handle);
    let allow_stream_copy = true;
    let session_bytes = srv.hls.max_session_bytes();
    let strict_audio = q.has_strict_audio_selector();
    let client_caps = q.to_capabilities(allow_stream_copy);
    let (_, plan, negotiated, audio_tracks, _, embedded) =
        match plan_and_negotiate_from_verified_handle_with_mode(
            handle,
            file_entry.size_bytes,
            session_bytes,
            allow_stream_copy,
            client_caps.clone(),
            strict_audio,
        )
        .await
        {
            Ok(res) => res,
            Err(resp) => return resp,
        };
    let progress = srv
        .db
        .get_watch_progress(&id, &profile)
        .await
        .ok()
        .flatten();
    let subtitle_id = id.clone();
    let subtitles =
        tokio::task::spawn_blocking(move || text_tracks::infos(&subtitle_id, &path, embedded))
            .await
            .unwrap_or_default();
    let container = file_entry
        .path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    let mime = mime_for_path(&file_entry.path);
    let badges = display_file_badges(&srv.db, std::slice::from_ref(&file_entry.id)).await;

    build_response(
        Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::CACHE_CONTROL, "private, no-store")
            .header(header::VARY, "Authorization, Cookie"),
        Body::from(
            serde_json::to_vec(&serde_json::json!({
                "id": file_entry.id,
                "catalog_item_id": file_entry.catalog_item_id,
                "monarr_verified": file_entry.is_monarr_verified(&badges),
                "revision": rev_token,
                "web_player_enabled": srv.current_config().enable_web_player,
                "name": file_entry.path.file_name().map(|n| n.to_string_lossy()),
                "container": container,
                "mime_type": mime,
                "size_bytes": file_entry.size_bytes,
                "quality_label": file_entry.quality_label,
                "direct_play_url": format!("/media/Videos/{id}/stream"),
                "progressive_play_url": progressive_play_url(&id, &client_caps, negotiated, 0.0),
                "hls_start_url": format!("/media/Videos/{id}/hls/start"),
                "playback": plan.summary(),
                "negotiation": negotiated.summary(),
                "audio_tracks": audio_tracks,
                "subtitles": subtitles,
                "progress": progress,
            }))
            .unwrap_or_else(|_| b"{}".to_vec()),
        ),
    )
}

fn parse_hls_start_request(body: &[u8]) -> std::result::Result<(f64, HlsStartRequest), Response> {
    if body.iter().all(|b| b.is_ascii_whitespace()) {
        return Ok((0.0, HlsStartRequest::default()));
    }
    let req: HlsStartRequest = serde_json::from_slice(body).map_err(|e| {
        (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": format!("invalid HLS start payload: {e}") })),
        )
            .into_response()
    })?;
    let raw_pos = req.position_secs.unwrap_or(0.0);
    if !raw_pos.is_finite() || raw_pos < 0.0 {
        return Err(hls_err_response(HlsError::InvalidSeek(format!(
            "position_secs must be finite and >= 0 (got {raw_pos})"
        ))));
    }
    Ok((if raw_pos == 0.0 { 0.0 } else { raw_pos }, req))
}

async fn hls_start_handler(
    State(srv): State<MediaServerEngine>,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    AxumPath(id): AxumPath<String>,
    body: axum::body::Bytes,
) -> Response {
    if let Err(resp) = require_playback_enabled(&srv) {
        return resp;
    }
    let uid = match resolve_effective_uid(&srv, &headers, extract_peer_ip(peer)) {
        Ok(u) => u,
        Err(resp) => return resp,
    };
    let (position_secs, req) = match parse_hls_start_request(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let _lease = srv.begin_playback();
    let (entry, handle) = match open_playback_source(&srv, &id).await {
        Ok((entry, _, handle)) => (entry, handle),
        Err(resp) => {
            if resp.status() != StatusCode::SERVICE_UNAVAILABLE {
                srv.hls.release_session_for_user(&uid, &id).await;
            }
            return resp;
        }
    };
    let (_, rev_token) = match verify_requested_revision(req.revision.as_deref(), &entry, &handle) {
        Ok(pair) => pair,
        Err(resp) => {
            if resp.status() != StatusCode::SERVICE_UNAVAILABLE {
                srv.hls.release_session_for_user(&uid, &id).await;
            }
            return resp;
        }
    };
    let allow_stream_copy = true;
    let session_bytes = srv.hls.max_session_bytes();
    let audio_pref = req.audio_stream_index;
    let mut caps = req
        .capabilities
        .map(|c| c.into_capabilities(allow_stream_copy, audio_pref))
        .unwrap_or_else(|| {
            let mut d = ClientCapabilities::default_browser(allow_stream_copy);
            d.preferred_audio_index = audio_pref;
            d
        });
    caps.preferred_audio_ordinal = req.audio_ordinal;
    let (handle, plan, negotiated, _, video_codec, _) =
        match plan_and_negotiate_from_verified_handle_with_mode(
            handle,
            entry.size_bytes,
            session_bytes,
            allow_stream_copy,
            caps.clone(),
            audio_pref.is_some() || req.audio_ordinal.is_some(),
        )
        .await
        {
            Ok(res) => res,
            Err(resp) => {
                if resp.status() != StatusCode::SERVICE_UNAVAILABLE {
                    srv.hls.release_session_for_user(&uid, &id).await;
                }
                return resp;
            }
        };
    if !negotiated.supported {
        srv.hls.release_session_for_user(&uid, &id).await;
        return build_response(
            Response::builder()
                .status(StatusCode::UNPROCESSABLE_ENTITY)
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::CACHE_CONTROL, "no-store"),
            Body::from(
                serde_json::to_vec(&serde_json::json!({
                    "error": format!("unsupported playback combination: {}", negotiated.reason),
                    "code": "unsupported_combination",
                    "failure_kind": "unsupported",
                    "reason": negotiated.reason,
                    "negotiation": negotiated.summary(),
                }))
                .unwrap_or_else(|_| b"{}".to_vec()),
            ),
        );
    }
    if negotiated.mode == PlaybackMode::ProgressiveMp4Transcode {
        return build_response(
            Response::builder()
                .status(StatusCode::UNPROCESSABLE_ENTITY)
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::CACHE_CONTROL, "no-store"),
            Body::from(
                serde_json::to_vec(&serde_json::json!({
                    "error": "HLS playback unavailable for this client capability profile; use progressive_play_url",
                    "code": "progressive_only",
                    "failure_kind": "unsupported",
                    "reason": negotiated.reason,
                    "progressive_play_url": progressive_play_url(&id, &caps, negotiated, position_secs),
                    "negotiation": negotiated.summary(),
                }))
                .unwrap_or_else(|_| b"{}".to_vec()),
            ),
        );
    }
    let fmp4 = matches!(negotiated.mode, PlaybackMode::HlsFmp4)
        || (matches!(negotiated.mode, PlaybackMode::DirectStream)
            && negotiated.container == "fmp4")
        || (matches!(negotiated.mode, PlaybackMode::DirectPlay) && caps.supports_hls_fmp4);
    let audio_ordinal = negotiated.audio_ordinal;
    // The Rust writer checks the actual rolling window against the disk quota,
    // so compatible direct-play tracks can also be packaged for HLS. Keep the
    // encoder's original conservative plan when native setup declines.
    let effective_delivery = negotiated.hls_delivery(plan);
    let native_delivery = if negotiated.mode == PlaybackMode::DirectPlay
        && caps.allow_stream_copy
        && (fmp4 || video_codec.as_deref() == Some("h264"))
    {
        negotiated.delivery
    } else {
        effective_delivery
    };
    let copy_hevc =
        fmp4 && matches!(
            effective_delivery,
            playback_plan::Delivery::Remux | playback_plan::Delivery::AudioTranscode
        ) && video_codec.as_deref() == Some("hevc");
    let variant_key = if copy_hevc {
        format!(
            "{}:a{}:hevc",
            if fmp4 { "hls_fmp4" } else { "hls_ts" },
            audio_ordinal
        )
    } else {
        format!(
            "{}:a{}",
            if fmp4 { "hls_fmp4" } else { "hls_ts" },
            audio_ordinal
        )
    };
    let (revision, input, input_path) = match verified_encoder_source(&entry, handle) {
        Ok(bound) => bound,
        Err(resp) => {
            if resp.status() != StatusCode::SERVICE_UNAVAILABLE {
                srv.hls.release_session_for_user(&uid, &id).await;
            }
            return resp;
        }
    };
    let copy_codec_for_args = copy_hevc.then_some("hevc");

    match srv
        .hls
        .start_session_with_variant(
            &uid,
            &id,
            position_secs,
            Some(&revision),
            Some(&variant_key),
            Some(input),
            fragmented::Request::for_delivery(
                native_delivery,
                negotiated.has_audio.then_some(audio_ordinal),
                &caps,
                matches!(srv.current_config().hw_accel, HwAccelMode::None),
                !fmp4,
                session_bytes,
            ),
            |out_m3u8| {
                srv.build_hls_delivery_args_with_codec(
                    input_path,
                    position_secs,
                    out_m3u8,
                    effective_delivery,
                    fmp4,
                    audio_ordinal,
                    copy_codec_for_args,
                )
            },
        )
        .await
    {
        Ok(outcome) => build_response(
            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::CACHE_CONTROL, "private, no-store")
                .header(header::VARY, "Authorization, Cookie"),
            Body::from(
                serde_json::to_vec(&serde_json::json!({
                    "session_id": outcome.session_id,
                    "owner_uid": uid,
                    "media_file_id": id,
                    "revision": rev_token,
                    "master_url": format!("/media/Videos/{id}/hls/master.m3u8"),
                    "reused": outcome.reused,
                    "position_secs": outcome.position_secs,
                    "actual_start_secs": outcome.actual_start_secs,
                    "container": if fmp4 { "fmp4" } else { "mpegts" },
                    "audio_ordinal": negotiated.has_audio.then_some(audio_ordinal),
                    "negotiation": negotiated.summary(),
                }))
                .unwrap_or_else(|_| b"{}".to_vec()),
            ),
        ),
        Err(e) => hls_err_response(e),
    }
}

async fn hls_master_handler(
    State(srv): State<MediaServerEngine>,
    uri: Uri,
    AxumPath(id): AxumPath<String>,
    Query(q): Query<RevisionQuery>,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
) -> Response {
    serve_hls_segment(
        &srv,
        uri.query(),
        &headers,
        extract_peer_ip(peer),
        &id,
        "master.m3u8",
        q.rev.as_deref(),
    )
    .await
}

async fn hls_segment_handler(
    State(srv): State<MediaServerEngine>,
    uri: Uri,
    AxumPath((id, segment)): AxumPath<(String, String)>,
    Query(q): Query<RevisionQuery>,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
) -> Response {
    serve_hls_segment(
        &srv,
        uri.query(),
        &headers,
        extract_peer_ip(peer),
        &id,
        &segment,
        q.rev.as_deref(),
    )
    .await
}

pub(crate) async fn verify_hls_session_grant(
    srv: &MediaServerEngine,
    uid: &str,
    media_file_id: &str,
    requested_rev: Option<&str>,
) -> std::result::Result<String, Response> {
    match open_playback_source(srv, media_file_id).await {
        Ok((entry, _, handle)) => match verify_requested_revision(requested_rev, &entry, &handle) {
            Ok((rev, _)) => Ok(rev),
            Err(resp) => {
                srv.hls.release_session_for_user(uid, media_file_id).await;
                Err(resp)
            }
        },
        Err(resp) => {
            if resp.status() != StatusCode::SERVICE_UNAVAILABLE {
                srv.hls.release_session_for_user(uid, media_file_id).await;
            }
            Err(resp)
        }
    }
}

pub(crate) async fn verify_hls_master_wait_grant(
    srv: &MediaServerEngine,
    uid: &str,
    media_file_id: &str,
    requested_rev: Option<&str>,
) -> std::result::Result<String, Response> {
    let missing = || (StatusCode::NOT_FOUND, "media file not found").into_response();
    let revoke = || async {
        srv.hls.release_session_for_user(uid, media_file_id).await;
    };
    let Ok(Some(entry)) = srv.db.get_media_file(media_file_id).await else {
        revoke().await;
        return Err(missing());
    };
    let Ok(Some(parent)) = srv.db.get_catalog_item(&entry.catalog_item_id).await else {
        revoke().await;
        return Err(missing());
    };
    if parent.kind.is_restricted() {
        revoke().await;
        return Err(missing());
    }
    if let Err(resp) = resolve_allowed_media_path_for_kind(srv, &entry.path, parent.kind).await {
        revoke().await;
        return Err(resp);
    }
    let rev = format!(
        "{}\n{}\n{}\n{}:{}:{}",
        entry.id,
        entry.catalog_item_id,
        entry.path.display(),
        entry.dev,
        entry.ino,
        entry.size_bytes
    );
    if let Some(raw_req) = requested_rev {
        let token = sha256_hex_32(rev.as_bytes());
        let trimmed = raw_req.trim();
        if trimmed.is_empty() || !ct_eq(trimmed.as_bytes(), token.as_bytes()) {
            revoke().await;
            return Err(revision_conflict_response());
        }
    }
    Ok(rev)
}

async fn serve_hls_segment(
    srv: &MediaServerEngine,
    query: Option<&str>,
    headers: &HeaderMap,
    peer_ip: Option<IpAddr>,
    id: &str,
    segment: &str,
    requested_rev: Option<&str>,
) -> Response {
    if let Err(resp) = require_playback_enabled(srv) {
        return resp;
    }
    let uid = match resolve_effective_uid_with_query(srv, headers, query, peer_ip) {
        Ok(u) => u,
        Err(resp) => return resp,
    };
    if let Err(e) = hls::validate_segment_name(segment) {
        return hls_err_response(e);
    }
    // Only the master can require a wait. Check its grant throughout startup,
    // then do the same full authorization as a segment immediately before serving.
    if segment == "master.m3u8" {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(12);
        let mut poll_delay = Duration::from_millis(50);
        loop {
            let revision = match verify_hls_master_wait_grant(srv, &uid, id, requested_rev).await {
                Ok(rev) => rev,
                Err(resp) => return resp,
            };
            let (path, running) = match srv
                .hls
                .resolve_verified_segment_for_user(&uid, id, segment, &revision)
                .await
            {
                Ok(res) => res,
                Err(e) => return hls_err_response(e),
            };
            if !running
                || tokio::fs::metadata(path)
                    .await
                    .is_ok_and(|m| m.is_file() && m.len() > 0)
            {
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    [(header::RETRY_AFTER, "1")],
                    "HLS encoder is still preparing the first segment",
                )
                    .into_response();
            }
            tokio::time::sleep(poll_delay).await;
            poll_delay = (poll_delay * 2).min(Duration::from_millis(200));
        }
    }

    // Recheck the grant and revision on every request. A denial releases the
    // encoder so no further output of a withdrawn revision reaches the viewer.
    let revision = match verify_hls_session_grant(srv, &uid, id, requested_rev).await {
        Ok(rev) => rev,
        Err(resp) => return resp,
    };
    let seg_path = match srv
        .hls
        .resolve_verified_segment_for_user(&uid, id, segment, &revision)
        .await
    {
        Ok((path, _)) => path,
        Err(e) => return hls_err_response(e),
    };
    let Some(session_id) = srv
        .hls
        .list_sessions_for_user(&uid)
        .await
        .into_iter()
        .find(|s| s.media_file_id == id)
        .map(|s| s.session_id)
    else {
        return hls_err_response(HlsError::SessionNotFound);
    };
    let file = match tokio::fs::File::open(&seg_path).await {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return (StatusCode::NOT_FOUND, "HLS segment not found").into_response();
        }
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    };
    // Fail-closed output integrity: never cache or serve a 0-byte transcode segment/playlist as 200 OK.
    let seg_len = match file.metadata().await {
        Ok(m) => m.len(),
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    };
    if seg_len == 0 {
        drop(file);
        srv.hls
            .revoke_broken_segment_for_user(&uid, id, segment)
            .await;
        return hls_err_response(HlsError::EncoderFailed(format!(
            "empty (0-byte) HLS segment '{segment}' revoked"
        )));
    }
    let lease = srv.begin_playback();
    match serve_open_range_file(
        file,
        &seg_path,
        headers.get(header::RANGE),
        Some(lease),
        Some(PlaybackAuthority {
            srv: srv.clone(),
            media_file_id: id.to_string(),
            expected_revision: revision,
            hls: Some(HlsPlaybackBinding {
                owner_uid: uid,
                session_id,
                segment: segment.to_string(),
                expected_seg_path: seg_path.clone(),
            }),
            cache: None,
        }),
    )
    .await
    {
        Ok(resp) => resp,
        Err(MonarrError::NotFound(_)) => {
            (StatusCode::NOT_FOUND, "HLS segment not found").into_response()
        }
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

async fn list_hls_sessions_handler(
    State(srv): State<MediaServerEngine>,
    uri: Uri,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
) -> Response {
    if let Err(resp) = require_playback_enabled(&srv) {
        return resp;
    }
    let uid = match resolve_effective_uid_with_query(
        &srv,
        &headers,
        uri.query(),
        extract_peer_ip(peer),
    ) {
        Ok(u) => u,
        Err(resp) => return resp,
    };
    let raw_sessions = srv.hls.list_sessions_for_user(&uid).await;
    let mut sessions = Vec::with_capacity(raw_sessions.len());
    for s in raw_sessions {
        let Ok(revision) = verify_hls_session_grant(&srv, &uid, &s.media_file_id, None).await
        else {
            continue;
        };
        if srv
            .hls
            .resolve_verified_segment_for_user(&uid, &s.media_file_id, "master.m3u8", &revision)
            .await
            .is_err()
        {
            continue;
        }
        if let Ok(fresh) = srv.hls.inspect_session_for_user(&uid, &s.session_id).await {
            sessions.push(fresh);
        }
    }
    (
        StatusCode::OK,
        Json(serde_json::json!({ "owner_uid": uid, "sessions": sessions })),
    )
        .into_response()
}

async fn inspect_hls_session_handler(
    State(srv): State<MediaServerEngine>,
    uri: Uri,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    AxumPath(session_id): AxumPath<String>,
) -> Response {
    if let Err(resp) = require_playback_enabled(&srv) {
        return resp;
    }
    let uid = match resolve_effective_uid_with_query(
        &srv,
        &headers,
        uri.query(),
        extract_peer_ip(peer),
    ) {
        Ok(u) => u,
        Err(resp) => return resp,
    };
    let info = match srv.hls.inspect_session_for_user(&uid, &session_id).await {
        Ok(info) => info,
        Err(e) => return hls_err_response(e),
    };
    let revision = match verify_hls_session_grant(&srv, &uid, &info.media_file_id, None).await {
        Ok(rev) => rev,
        Err(resp) => return resp,
    };
    if let Err(e) = srv
        .hls
        .resolve_verified_segment_for_user(&uid, &info.media_file_id, "master.m3u8", &revision)
        .await
    {
        return hls_err_response(e);
    }
    let info = match srv.hls.inspect_session_for_user(&uid, &session_id).await {
        Ok(info) => info,
        Err(e) => return hls_err_response(e),
    };
    let mut resp = (StatusCode::OK, Json(info)).into_response();
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("private, no-store"),
    );
    resp
}

fn parse_variant_key(raw: Option<&str>) -> (bool, usize, Option<&'static str>) {
    let Some(raw) = raw else {
        return (false, 0, None);
    };
    let mut parts = raw.split(':');
    let fmp4 = matches!(parts.next(), Some("hls_fmp4"));
    let audio_ord = parts
        .next()
        .and_then(|s| s.strip_prefix('a'))
        .and_then(|n| n.parse::<usize>().ok())
        .unwrap_or(0);
    let copy_codec = parts.next().and_then(|c| (c == "hevc").then_some("hevc"));
    (fmp4, audio_ord, copy_codec)
}

async fn seek_hls_session_handler(
    State(srv): State<MediaServerEngine>,
    uri: Uri,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    AxumPath(session_id): AxumPath<String>,
    Json(body): Json<SeekRequest>,
) -> Response {
    if let Err(resp) = require_playback_enabled(&srv) {
        return resp;
    }
    let uid = match resolve_effective_uid_with_query(
        &srv,
        &headers,
        uri.query(),
        extract_peer_ip(peer),
    ) {
        Ok(u) => u,
        Err(resp) => return resp,
    };
    let info = match srv.hls.inspect_session_for_user(&uid, &session_id).await {
        Ok(i) => i,
        Err(e) => return hls_err_response(e),
    };
    let variant = srv.hls.session_variant_for_user(&uid, &session_id).await;
    let (fmp4, audio_ordinal, copy_codec) = parse_variant_key(variant.as_deref());
    let _lease = srv.begin_playback();
    let source = match open_playback_source(&srv, &info.media_file_id).await {
        Ok((entry, _, handle)) => {
            if let Err(resp) = verify_requested_revision(body.revision.as_deref(), &entry, &handle)
            {
                Err(resp)
            } else {
                verified_encoder_source(&entry, handle)
            }
        }
        Err(resp) => Err(resp),
    };
    let (revision, input, input_path) = match source {
        Ok(bound) => bound,
        Err(resp) => {
            if resp.status() != StatusCode::SERVICE_UNAVAILABLE {
                srv.hls
                    .release_session_for_user(&uid, &info.media_file_id)
                    .await;
            }
            return resp;
        }
    };
    match srv
        .hls
        .seek_verified_session_for_user(
            &uid,
            &session_id,
            body.position_secs,
            &revision,
            input,
            |_mf, pos, out| {
                srv.build_hls_delivery_args_with_codec(
                    input_path,
                    pos,
                    out,
                    playback_plan::Delivery::VideoTranscode,
                    fmp4,
                    audio_ordinal,
                    copy_codec,
                )
            },
        )
        .await
    {
        Ok(updated) => (StatusCode::OK, Json(updated)).into_response(),
        Err(e) => hls_err_response(e),
    }
}

pub(crate) async fn record_stopped_playback_history(
    srv: &MediaServerEngine,
    uid: &str,
    stopped: hls::StoppedPlayback,
) -> std::result::Result<(), Response> {
    if !srv.current_config().record_playback_history {
        return Ok(());
    }
    let Some(expected_revision) = stopped.revision.as_deref() else {
        return Ok(());
    };
    if stopped.event_id.trim().is_empty() {
        return Ok(());
    }
    let Some(progress) = stopped.progress else {
        return Ok(());
    };
    if progress.profile_name != uid
        || progress.media_file_id != stopped.media_file_id
        || !progress.position_secs.is_finite()
        || progress.position_secs <= 0.0
        || !progress.duration_secs.is_finite()
        || progress.duration_secs < 0.0
    {
        return Ok(());
    }

    let Ok((entry, _, handle)) = open_playback_source(srv, &stopped.media_file_id).await else {
        return Ok(());
    };
    let Some(current_revision) = playback_revision(&entry, &handle) else {
        return Ok(());
    };
    if current_revision != expected_revision {
        return Ok(());
    }

    let ev = monarr_core::WatchTelemetryEvent {
        id: stopped.event_id,
        catalog_item_id: entry.catalog_item_id,
        media_file_id: entry.id,
        profile_name: progress.profile_name,
        position_secs: progress.position_secs,
        duration_secs: progress.duration_secs,
        completed: progress.completed,
        watched_at: Utc::now(),
    };
    if let Err(err) = srv.db.record_playback_stop_once(&ev).await {
        if matches!(err, MonarrError::NotFound(_)) {
            return Ok(());
        }
        warn!("failed to record playback watch event on session stop");
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": "failed to record playback history" })),
        )
            .into_response());
    }
    Ok(())
}

async fn terminate_hls_session_handler(
    State(srv): State<MediaServerEngine>,
    uri: Uri,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    AxumPath(session_id): AxumPath<String>,
) -> Response {
    if let Err(resp) = require_playback_enabled(&srv) {
        return resp;
    }
    let uid = match resolve_effective_uid_with_query(
        &srv,
        &headers,
        uri.query(),
        extract_peer_ip(peer),
    ) {
        Ok(u) => u,
        Err(resp) => return resp,
    };
    let stopped = match srv.hls.take_playback_for_stop(&uid, &session_id).await {
        Ok(stopped) => stopped,
        Err(e) => return hls_err_response(e),
    };
    if let Err(resp) = record_stopped_playback_history(&srv, &uid, stopped).await {
        return resp;
    }
    (
        StatusCode::OK,
        Json(serde_json::json!({ "ok": true, "terminated": session_id })),
    )
        .into_response()
}

async fn jellyfin_list_sessions_handler(
    State(srv): State<MediaServerEngine>,
    uri: Uri,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
) -> Response {
    if !srv.current_config().enable_jellyfin_compat {
        return jellyfin_disabled_response();
    }
    list_hls_sessions_handler(State(srv), uri, headers, peer).await
}

async fn jellyfin_inspect_session_handler(
    State(srv): State<MediaServerEngine>,
    uri: Uri,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    path: AxumPath<String>,
) -> Response {
    if !srv.current_config().enable_jellyfin_compat {
        return jellyfin_disabled_response();
    }
    inspect_hls_session_handler(State(srv), uri, headers, peer, path).await
}

async fn jellyfin_seek_session_handler(
    State(srv): State<MediaServerEngine>,
    uri: Uri,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    path: AxumPath<String>,
    body: Json<SeekRequest>,
) -> Response {
    if !srv.current_config().enable_jellyfin_compat {
        return jellyfin_disabled_response();
    }
    seek_hls_session_handler(State(srv), uri, headers, peer, path, body).await
}

async fn jellyfin_terminate_session_handler(
    State(srv): State<MediaServerEngine>,
    uri: Uri,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    path: AxumPath<String>,
) -> Response {
    if !srv.current_config().enable_jellyfin_compat {
        return jellyfin_disabled_response();
    }
    terminate_hls_session_handler(State(srv), uri, headers, peer, path).await
}

struct ProgressiveChildGuard {
    child: tokio::process::Child,
    stderr_task: Option<tokio::task::JoinHandle<()>>,
    _permit: Option<monarr_kernel::admission::AdmissionPermit>,
    _lease: PlaybackLease,
}

impl Drop for ProgressiveChildGuard {
    fn drop(&mut self) {
        let _ = self.child.start_kill();
        if let Some(handle) = self.stderr_task.take() {
            handle.abort();
        }
    }
}

async fn serve_progressive_transcode(
    srv: &MediaServerEngine,
    id: &str,
    q: &StreamQuery,
    entry: MediaFileEntry,
    handle: std::fs::File,
) -> Response {
    let start_secs = q.start.unwrap_or(0.0);
    if !start_secs.is_finite() || start_secs < 0.0 {
        return hls_err_response(HlsError::InvalidSeek(format!(
            "start must be finite and >= 0 (got {start_secs})"
        )));
    }
    let allow_stream_copy = true;
    let session_bytes = srv.hls.max_session_bytes();
    let strict_audio = q.has_strict_audio_selector();
    let caps = q.to_capabilities(allow_stream_copy);
    let (handle, _, negotiated, _, _, _) = match plan_and_negotiate_from_verified_handle_with_mode(
        handle,
        entry.size_bytes,
        session_bytes,
        allow_stream_copy,
        caps.clone(),
        strict_audio,
    )
    .await
    {
        Ok(res) => res,
        Err(resp) => return resp,
    };
    if !negotiated.supported {
        return build_response(
            Response::builder()
                .status(StatusCode::UNPROCESSABLE_ENTITY)
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::CACHE_CONTROL, "no-store"),
            Body::from(
                serde_json::to_vec(&serde_json::json!({
                    "error": format!("unsupported playback combination: {}", negotiated.reason),
                    "code": "unsupported_combination",
                    "failure_kind": "unsupported",
                    "reason": negotiated.reason,
                    "negotiation": negotiated.summary(),
                }))
                .unwrap_or_else(|_| b"{}".to_vec()),
            ),
        );
    }

    let (expected_revision, input, input_path) = match verified_encoder_source(&entry, handle) {
        Ok(bound) => bound,
        Err(resp) => return resp,
    };
    let configured_hw = srv.current_config().hw_accel;
    let mut attempt_modes = vec![configured_hw];
    if srv.hw_sw_fallback && !matches!(configured_hw, HwAccelMode::None) {
        attempt_modes.push(HwAccelMode::None);
    }

    let mut last_err = None;
    let mut started = None;
    let mut tried_native = false;
    for (attempt_idx, mode) in attempt_modes.iter().copied().enumerate() {
        let mut attempt_input = match input.try_clone() {
            Ok(mut f) => {
                let _ = std::io::Seek::rewind(&mut f);
                f
            }
            Err(e) => return hls_err_response(HlsError::Io(e.to_string())),
        };
        let permit = match srv.hls.acquire_ffmpeg_permit_for_stream().await {
            Ok(p) => p,
            Err(e) => return hls_err_response(e),
        };
        let lease = srv.begin_playback();
        let (bin, prefix) = srv.hls.ffmpeg_bin_and_prefix();
        if !tried_native && prefix.is_empty() {
            if let Some(req) = fragmented::Request::for_delivery(
                negotiated.delivery,
                negotiated.has_audio.then_some(negotiated.audio_ordinal),
                &caps,
                matches!(mode, HwAccelMode::None),
                false,
                session_bytes,
            ) {
                tried_native = true;
                match fragmented::prepare(&mut attempt_input, req, start_secs, None).await {
                    Ok(Some(native)) => {
                        return progressive_response(
                            srv,
                            id,
                            expected_revision,
                            native.progressive(permit),
                            Some(lease),
                            None,
                        )
                    }
                    Ok(None) => {}
                    Err(e) => return hls_err_response(HlsError::Io(e.to_string())),
                }
            }
        }
        let args = srv.build_progressive_mp4_args_for_mode(
            mode,
            input_path,
            start_secs,
            negotiated.delivery,
            negotiated.audio_ordinal,
        );
        let mut cmd = hls::sanitized_command(bin);
        if !prefix.is_empty() {
            cmd.args(prefix);
        }
        let mut child = match cmd
            .args(&args)
            .stdin(std::process::Stdio::from(attempt_input))
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
        {
            Ok(c) => c,
            Err(e) => return hls_err_response(HlsError::SpawnFailed(e.to_string())),
        };
        let Some(mut stdout) = child.stdout.take() else {
            let _ = child.start_kill();
            return hls_err_response(HlsError::SpawnFailed(
                "progressive encoder stdout unavailable".into(),
            ));
        };
        let (stderr_tail, stderr_task) = hls::spawn_stderr_tail_collector(child.stderr.take());
        let mut guard = ProgressiveChildGuard {
            child,
            stderr_task,
            _permit: permit,
            _lease: lease,
        };

        // Probe initial encoded bytes before committing HTTP 200 so immediate device or
        // codec failure returns structured 502 with stderr tail instead of empty 200 OK.
        let mut head_buf = vec![0u8; 64 * 1024];
        match tokio::time::timeout(Duration::from_secs(12), stdout.read(&mut head_buf)).await {
            Ok(Ok(n)) if n > 0 => {
                head_buf.truncate(n);
                started = Some((head_buf, stdout, guard));
                break;
            }
            Ok(Ok(_)) => {
                let status = match tokio::time::timeout(
                    Duration::from_millis(250),
                    guard.child.wait(),
                )
                .await
                {
                    Ok(Ok(s)) => s.to_string(),
                    _ => "exited with empty output".into(),
                };
                let tail = hls::drain_and_format_encoder_stderr_tail(
                    &stderr_tail,
                    guard.stderr_task.take(),
                )
                .await;
                let msg = format!("progressive encoder failed ({status}){tail}");
                drop(guard);
                if attempt_idx + 1 < attempt_modes.len() && is_hw_device_or_init_error(&tail) {
                    warn!(error = %msg, "hardware transcode failed before first output, trying configured software fallback");
                    last_err = Some(msg);
                    continue;
                }
                return hls_err_response(HlsError::EncoderFailed(msg));
            }
            Ok(Err(e)) => return hls_err_response(HlsError::Io(e.to_string())),
            Err(_) => {
                return hls_err_response(HlsError::EncoderFailed(
                    "progressive encoder timed out before initial output".into(),
                ));
            }
        }
    }
    let Some((head_buf, stdout, guard)) = started else {
        return hls_err_response(HlsError::EncoderFailed(
            last_err.unwrap_or_else(|| "progressive encoder failed".into()),
        ));
    };

    progressive_response(
        srv,
        id,
        expected_revision,
        tokio::io::AsyncReadExt::chain(std::io::Cursor::new(head_buf), stdout),
        None,
        Some(guard),
    )
}

fn progressive_response(
    srv: &MediaServerEngine,
    id: &str,
    expected_revision: String,
    inner: impl tokio::io::AsyncRead + Unpin + Send + 'static,
    lease: Option<PlaybackLease>,
    guard: Option<ProgressiveChildGuard>,
) -> Response {
    let timed_inner = IdleTimeoutReader::new(inner, PROGRESSIVE_CHUNK_IDLE_TIMEOUT);
    let reader = PlaybackReader {
        inner: timed_inner,
        _lease: lease,
        _progressive: guard,
        authority: Some(PlaybackAuthority {
            srv: srv.clone(),
            media_file_id: id.to_string(),
            expected_revision,
            hls: None,
            cache: None,
        }),
        state: PlaybackReadState::NeedsVerify,
    };

    build_response(
        Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "video/mp4")
            .header(header::CACHE_CONTROL, "private, no-store")
            .header(header::VARY, "Authorization, Cookie"),
        Body::from_stream(ReaderStream::with_capacity(reader, 64 * 1024)),
    )
}

async fn stream_media_handler(
    State(srv): State<MediaServerEngine>,
    uri: Uri,
    method: axum::http::Method,
    AxumPath(id): AxumPath<String>,
    Query(q): Query<StreamQuery>,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
) -> Response {
    if let Err(resp) = require_playback_enabled(&srv) {
        return resp;
    }
    if let Err(resp) =
        require_authenticated_request_with_query(&srv, &headers, uri.query(), extract_peer_ip(peer))
    {
        return resp;
    }
    let (entry, media_path, handle) = match open_playback_source(&srv, &id).await {
        Ok(source) => source,
        Err(resp) => return resp,
    };
    let (expected_revision, _) = match verify_requested_revision(q.rev.as_deref(), &entry, &handle)
    {
        Ok(pair) => pair,
        Err(resp) => return resp,
    };
    if q.mode.as_deref() == Some("transcode") {
        if method == axum::http::Method::HEAD {
            return build_response(
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "video/mp4")
                    .header(header::CACHE_CONTROL, "private, no-store")
                    .header(header::VARY, "Authorization, Cookie"),
                Body::empty(),
            );
        }
        return serve_progressive_transcode(&srv, &id, &q, entry, handle).await;
    }
    let lease = srv.begin_playback();
    match serve_open_range_file(
        tokio::fs::File::from_std(handle),
        &media_path,
        headers.get(header::RANGE),
        Some(lease),
        Some(PlaybackAuthority {
            srv,
            media_file_id: id,
            expected_revision,
            hls: None,
            cache: None,
        }),
    )
    .await
    {
        Ok(resp) => resp,
        Err(MonarrError::NotFound(_)) => {
            (StatusCode::NOT_FOUND, "media file missing on disk").into_response()
        }
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParsedByteRange {
    Satisfiable(u64, u64),
    Unsatisfiable,
    Ignore,
}

fn classify_byte_range(header_val: &str, total_len: u64) -> ParsedByteRange {
    let Some(spec) = header_val.trim().strip_prefix("bytes=") else {
        return ParsedByteRange::Ignore;
    };
    let spec = spec.trim();
    // RFC 9110 §14.1.2: ignore multi-range or non-single-range headers by serving 200 OK.
    if spec.contains(',') {
        return ParsedByteRange::Ignore;
    }
    let Some((start_s, end_s)) = spec.split_once('-') else {
        return ParsedByteRange::Ignore;
    };
    let (start_s, end_s) = (start_s.trim(), end_s.trim());
    if start_s.is_empty() && end_s.is_empty() {
        return ParsedByteRange::Ignore;
    }
    if start_s.is_empty() {
        let Ok(suffix) = end_s.parse::<u64>() else {
            return ParsedByteRange::Ignore;
        };
        if total_len == 0 || suffix == 0 {
            return ParsedByteRange::Unsatisfiable;
        }
        let start = total_len.saturating_sub(suffix);
        return ParsedByteRange::Satisfiable(start, total_len - 1);
    }
    let Ok(start) = start_s.parse::<u64>() else {
        return ParsedByteRange::Ignore;
    };
    if end_s.is_empty() {
        if start >= total_len {
            return ParsedByteRange::Unsatisfiable;
        }
        return ParsedByteRange::Satisfiable(start, total_len - 1);
    }
    let Ok(raw_end) = end_s.parse::<u64>() else {
        return ParsedByteRange::Ignore;
    };
    if raw_end < start {
        return ParsedByteRange::Ignore;
    }
    if start >= total_len {
        return ParsedByteRange::Unsatisfiable;
    }
    ParsedByteRange::Satisfiable(start, raw_end.min(total_len - 1))
}

pub fn parse_byte_range(header_val: &str, total_len: u64) -> Option<(u64, u64)> {
    match classify_byte_range(header_val, total_len) {
        ParsedByteRange::Satisfiable(start, end) => Some((start, end)),
        ParsedByteRange::Unsatisfiable | ParsedByteRange::Ignore => None,
    }
}

fn mime_for_path(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "mp4" | "m4v" => "video/mp4",
        "mkv" => "video/x-matroska",
        "webm" => "video/webm",
        "m3u8" => "application/vnd.apple.mpegurl",
        "ts" => "video/mp2t",
        "m4s" => "video/iso.segment",
        "flac" => "audio/flac",
        "mp3" => "audio/mpeg",
        "m4a" | "m4b" | "alac" => "audio/mp4",
        "ogg" | "opus" => "audio/ogg",
        "wav" => "audio/wav",
        "aac" => "audio/aac",
        "mov" => "video/quicktime",
        "mpg" | "mpeg" => "video/mpeg",
        "vtt" => "text/vtt",
        "srt" => "application/x-subrip",
        "epub" => "application/epub+zip",
        _ => "application/octet-stream",
    }
}

pub(crate) struct PlaybackLease(Arc<AtomicUsize>);

impl Drop for PlaybackLease {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

#[derive(Clone)]
struct HlsPlaybackBinding {
    owner_uid: String,
    session_id: String,
    segment: String,
    expected_seg_path: PathBuf,
}

#[derive(Clone)]
struct VerifiedPlaybackCache {
    policy_epoch: u64,
    db_changes: u64,
    entry_path: PathBuf,
    entry_dev: u64,
    entry_ino: u64,
    entry_size: u64,
    kind: monarr_core::MediaKind,
    feed_roots: Option<Option<Vec<PathBuf>>>,
}

pub(crate) struct PlaybackAuthority {
    pub(crate) srv: MediaServerEngine,
    pub(crate) media_file_id: String,
    pub(crate) expected_revision: String,
    pub(crate) hls: Option<HlsPlaybackBinding>,
    pub(crate) cache: Option<VerifiedPlaybackCache>,
}

type VerifyFuture = std::pin::Pin<
    Box<dyn std::future::Future<Output = std::io::Result<VerifiedPlaybackCache>> + Send>,
>;

enum PlaybackReadState {
    NeedsVerify,
    Verifying(VerifyFuture),
    AuthorizedForChunk,
    Failed,
}

async fn verify_hls_binding_only(
    srv: &MediaServerEngine,
    media_file_id: &str,
    expected_revision: &str,
    binding: &HlsPlaybackBinding,
) -> std::io::Result<()> {
    let denied = || std::io::Error::other("media playback unavailable");
    let info = srv
        .hls
        .inspect_session_for_user(&binding.owner_uid, &binding.session_id)
        .await
        .map_err(|_| denied())?;
    if info.media_file_id != media_file_id {
        return Err(denied());
    }
    let (resolved_path, _) = srv
        .hls
        .resolve_verified_segment_for_user(
            &binding.owner_uid,
            media_file_id,
            &binding.segment,
            expected_revision,
        )
        .await
        .map_err(|_| denied())?;
    if resolved_path != binding.expected_seg_path {
        return Err(denied());
    }
    Ok(())
}

async fn verify_playback_revision(
    srv: MediaServerEngine,
    media_file_id: String,
    expected_revision: String,
    hls: Option<HlsPlaybackBinding>,
    prev_cache: Option<VerifiedPlaybackCache>,
) -> std::io::Result<VerifiedPlaybackCache> {
    let denied = || std::io::Error::other("media playback unavailable");
    // Fast path: skip SQLite table queries and root/file canonicalize when neither policy epoch,
    // DB write count, dynamic ChannelFeed roots, nor file metadata changed since the last frame.
    if let Some(cached) = prev_cache {
        let epoch_ok = srv.policy_epoch() == cached.policy_epoch;
        let feed_ok = if cached.kind == monarr_core::MediaKind::ChannelFeed {
            srv.feed_access_policy.as_ref().map(|p| p()) == cached.feed_roots
        } else {
            true
        };
        let db_ok = epoch_ok
            && feed_ok
            && srv
                .db
                .with_conn(|conn| Ok(conn.total_changes()))
                .await
                .is_ok_and(|ch| ch == cached.db_changes);
        if db_ok {
            let meta_ok = tokio::fs::symlink_metadata(&cached.entry_path)
                .await
                .is_ok_and(|disk_meta| {
                    if !disk_meta.is_file() || disk_meta.len() != cached.entry_size {
                        return false;
                    }
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::MetadataExt;
                        (disk_meta.dev(), disk_meta.ino()) == (cached.entry_dev, cached.entry_ino)
                    }
                    #[cfg(not(unix))]
                    {
                        true
                    }
                });
            if meta_ok {
                if let Some(ref binding) = hls {
                    verify_hls_binding_only(&srv, &media_file_id, &expected_revision, binding)
                        .await?;
                }
                return Ok(cached);
            }
        }
    }

    let release_hls = || async {
        if let Some(binding) = &hls {
            srv.hls
                .release_session_for_user(&binding.owner_uid, &media_file_id)
                .await;
        }
    };
    let policy_epoch = srv.policy_epoch();
    let db_changes = match srv.db.with_conn(|conn| Ok(conn.total_changes())).await {
        Ok(ch) => ch,
        Err(_) => {
            release_hls().await;
            return Err(denied());
        }
    };
    let Ok(Some(entry)) = srv.db.get_media_file(&media_file_id).await else {
        release_hls().await;
        return Err(denied());
    };
    let Ok(Some(parent)) = srv.db.get_catalog_item(&entry.catalog_item_id).await else {
        release_hls().await;
        return Err(denied());
    };
    let feed_roots: Option<Option<Vec<PathBuf>>> =
        if parent.kind == monarr_core::MediaKind::ChannelFeed {
            srv.feed_access_policy.as_ref().map(|p| p())
        } else {
            None
        };
    if parent.kind.is_restricted()
        || resolve_allowed_media_path_for_kind(&srv, &entry.path, parent.kind)
            .await
            .is_err()
    {
        release_hls().await;
        return Err(denied());
    }
    let Ok(disk_meta) = tokio::fs::symlink_metadata(&entry.path).await else {
        release_hls().await;
        return Err(denied());
    };
    if !disk_meta.is_file() || disk_meta.len() != entry.size_bytes {
        release_hls().await;
        return Err(denied());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if (disk_meta.dev(), disk_meta.ino()) != (entry.dev, entry.ino) {
            release_hls().await;
            return Err(denied());
        }
    }
    let actual_revision = format!(
        "{}\n{}\n{}\n{}:{}:{}",
        entry.id,
        entry.catalog_item_id,
        entry.path.display(),
        entry.dev,
        entry.ino,
        entry.size_bytes
    );
    if actual_revision != expected_revision {
        release_hls().await;
        return Err(denied());
    }
    if let Some(binding) = &hls {
        verify_hls_binding_only(&srv, &media_file_id, &expected_revision, binding).await?;
    }
    Ok(VerifiedPlaybackCache {
        policy_epoch,
        db_changes,
        entry_path: entry.path,
        entry_dev: entry.dev,
        entry_ino: entry.ino,
        entry_size: entry.size_bytes,
        kind: parent.kind,
        feed_roots,
    })
}

struct IdleTimeoutReader<R> {
    inner: R,
    idle_timeout: Duration,
    deadline: Option<std::pin::Pin<Box<tokio::time::Sleep>>>,
}

impl<R> IdleTimeoutReader<R> {
    fn new(inner: R, idle_timeout: Duration) -> Self {
        Self {
            inner,
            idle_timeout,
            deadline: None,
        }
    }
}

impl<R: tokio::io::AsyncRead + Unpin> tokio::io::AsyncRead for IdleTimeoutReader<R> {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let this = self.get_mut();
        match tokio::io::AsyncRead::poll_read(std::pin::Pin::new(&mut this.inner), cx, buf) {
            std::task::Poll::Ready(Ok(())) => {
                this.deadline = None;
                std::task::Poll::Ready(Ok(()))
            }
            std::task::Poll::Ready(Err(err)) => {
                this.deadline = None;
                std::task::Poll::Ready(Err(err))
            }
            std::task::Poll::Pending => {
                let timer = this
                    .deadline
                    .get_or_insert_with(|| Box::pin(tokio::time::sleep(this.idle_timeout)));
                if std::future::Future::poll(timer.as_mut(), cx).is_ready() {
                    this.deadline = None;
                    return std::task::Poll::Ready(Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "progressive transcode stream idle timeout",
                    )));
                }
                std::task::Poll::Pending
            }
        }
    }
}

// Keep the lease with the open reader through EOF, cancellation or a dropped
// HTTP response. Returning response headers alone does not end direct play.
struct PlaybackReader<R> {
    inner: R,
    _lease: Option<PlaybackLease>,
    _progressive: Option<ProgressiveChildGuard>,
    authority: Option<PlaybackAuthority>,
    state: PlaybackReadState,
}

impl<R: tokio::io::AsyncRead + Unpin> tokio::io::AsyncRead for PlaybackReader<R> {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let this = self.get_mut();
        if this.authority.is_none() {
            return tokio::io::AsyncRead::poll_read(std::pin::Pin::new(&mut this.inner), cx, buf);
        }
        if buf.remaining() == 0 {
            return std::task::Poll::Ready(Ok(()));
        }

        loop {
            match &mut this.state {
                PlaybackReadState::NeedsVerify => {
                    let Some(auth) = this.authority.as_ref() else {
                        this.state = PlaybackReadState::Failed;
                        return std::task::Poll::Ready(Err(std::io::Error::other(
                            "media playback unavailable",
                        )));
                    };
                    let fut = Box::pin(verify_playback_revision(
                        auth.srv.clone(),
                        auth.media_file_id.clone(),
                        auth.expected_revision.clone(),
                        auth.hls.clone(),
                        auth.cache.clone(),
                    ));
                    this.state = PlaybackReadState::Verifying(fut);
                }
                PlaybackReadState::Verifying(fut) => match fut.as_mut().poll(cx) {
                    std::task::Poll::Pending => return std::task::Poll::Pending,
                    std::task::Poll::Ready(Ok(next_cache)) => {
                        if let Some(auth) = this.authority.as_mut() {
                            auth.cache = Some(next_cache);
                        }
                        this.state = PlaybackReadState::AuthorizedForChunk;
                    }
                    std::task::Poll::Ready(Err(err)) => {
                        this.state = PlaybackReadState::Failed;
                        return std::task::Poll::Ready(Err(err));
                    }
                },
                PlaybackReadState::AuthorizedForChunk => {
                    let before = buf.filled().len();
                    let poll = tokio::io::AsyncRead::poll_read(
                        std::pin::Pin::new(&mut this.inner),
                        cx,
                        buf,
                    );
                    match poll {
                        std::task::Poll::Pending => return std::task::Poll::Pending,
                        std::task::Poll::Ready(Ok(())) => {
                            if buf.filled().len() > before {
                                this.state = PlaybackReadState::NeedsVerify;
                            }
                            return std::task::Poll::Ready(Ok(()));
                        }
                        std::task::Poll::Ready(Err(err)) => {
                            this.state = PlaybackReadState::Failed;
                            return std::task::Poll::Ready(Err(err));
                        }
                    }
                }
                PlaybackReadState::Failed => {
                    return std::task::Poll::Ready(Err(std::io::Error::other(
                        "media playback unavailable",
                    )));
                }
            }
        }
    }
}

fn stream_file_region(
    file: tokio::fs::File,
    limit: u64,
    lease: Option<PlaybackLease>,
    authority: Option<PlaybackAuthority>,
) -> Body {
    let reader = PlaybackReader {
        inner: file,
        _lease: lease,
        _progressive: None,
        authority,
        state: PlaybackReadState::NeedsVerify,
    };
    Body::from_stream(ReaderStream::with_capacity(reader.take(limit), 64 * 1024))
}

#[cfg(test)]
async fn serve_range_file(
    path: &Path,
    range_hdr: Option<&axum::http::HeaderValue>,
) -> Result<Response> {
    let f = match tokio::fs::File::open(path).await {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(MonarrError::NotFound("media file missing on disk".into()));
        }
        Err(e) => return Err(e.into()),
    };
    serve_open_range_file(f, path, range_hdr, None, None).await
}

pub(crate) async fn serve_open_range_file(
    mut f: tokio::fs::File,
    path: &Path,
    range_hdr: Option<&axum::http::HeaderValue>,
    lease: Option<PlaybackLease>,
    authority: Option<PlaybackAuthority>,
) -> Result<Response> {
    let total_len = f.metadata().await?.len();
    let mime = mime_for_path(path);

    if let Some(hdr) = range_hdr.and_then(|v| v.to_str().ok()) {
        match classify_byte_range(hdr, total_len) {
            ParsedByteRange::Satisfiable(start, end) => {
                let chunk_len = end - start + 1;
                f.seek(SeekFrom::Start(start)).await?;

                return Ok(build_response(
                    Response::builder()
                        .status(StatusCode::PARTIAL_CONTENT)
                        .header(header::CONTENT_TYPE, mime)
                        .header(header::ACCEPT_RANGES, "bytes")
                        .header(header::CONTENT_LENGTH, chunk_len.to_string())
                        .header(
                            header::CONTENT_RANGE,
                            format!("bytes {start}-{end}/{total_len}"),
                        )
                        .header(header::CACHE_CONTROL, "private, no-store")
                        .header(header::VARY, "Authorization, Cookie, Range"),
                    stream_file_region(f, chunk_len, lease, authority),
                ));
            }
            ParsedByteRange::Unsatisfiable => {
                return Ok(build_response(
                    Response::builder()
                        .status(StatusCode::RANGE_NOT_SATISFIABLE)
                        .header(header::CONTENT_RANGE, format!("bytes */{total_len}"))
                        .header(header::CACHE_CONTROL, "private, no-store")
                        .header(header::VARY, "Authorization, Cookie, Range"),
                    Body::empty(),
                ));
            }
            ParsedByteRange::Ignore => {}
        }
    }

    Ok(build_response(
        Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, mime)
            .header(header::ACCEPT_RANGES, "bytes")
            .header(header::CONTENT_LENGTH, total_len.to_string())
            .header(header::CACHE_CONTROL, "private, no-store")
            .header(header::VARY, "Authorization, Cookie, Range"),
        stream_file_region(f, total_len, lease, authority),
    ))
}

#[async_trait]
impl Module for MediaServerEngine {
    fn id(&self) -> ModuleId {
        ModuleId::MediaServer
    }

    fn display_name(&self) -> &'static str {
        "Built-In Media Server"
    }

    fn description(&self) -> &'static str {
        "Zero-rescan HTTP Range direct-play streamer, playback-complete Jellyfin API surface, Web Player, optional ffmpeg HW transcode, and Plex refresh hooks (DLNA unsupported)"
    }

    async fn run(&self, cancel: CancellationToken) -> Result<()> {
        let cfg = self.current_config();
        debug!(server = %cfg.server_name, "media server module active");
        let orphans = self.hls.cleanup_orphan_dirs().await;
        if orphans > 0 {
            debug!(orphans, "cleaned up orphan HLS transcode directories");
        }
        if cfg.enable_dlna {
            warn!(
                server = %cfg.server_name,
                dlna_enabled = true,
                dlna_supported = false,
                "enable_dlna=true is configured, but DLNA SSDP/SOAP discovery is not yet supported"
            );
        }
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(15));
        loop {
            tokio::select! {
                _ = cancel.cancelled() => {
                    self.hls.shutdown_all().await;
                    break;
                }
                _ = interval.tick() => {
                    let reaped = self.hls.reap_expired().await;
                    if reaped > 0 {
                        debug!(reaped, "reaped idle HLS transcode sessions");
                    }
                    let pruned = self.hls.enforce_disk_quotas().await;
                    if pruned > 0 {
                        debug!(pruned, "pruned HLS segments exceeding per-session disk quota");
                    }
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::Request;
    use monarr_core::{CatalogItem, MediaKind};
    use monarr_db::MediaFileEntry;
    use std::path::PathBuf;
    use std::time::Duration;
    use tempfile::tempdir;
    use tower::ServiceExt;

    fn with_loopback(mut req: Request<Body>) -> Request<Body> {
        req.extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 5000))));
        req
    }

    async fn seed_media_item(
        db: &Database,
        cat_id: &str,
        title: &str,
        mf_id: &str,
        path: PathBuf,
        size_bytes: u64,
        ino: u64,
    ) {
        db.upsert_catalog_item(&CatalogItem {
            id: cat_id.into(),
            kind: MediaKind::Movie,
            title: title.into(),
            year: Some(2025),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: path.parent().unwrap().to_path_buf(),
            status: "available".into(),
            metadata_json: serde_json::json!({}),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        })
        .await
        .unwrap();
        let observed = std::fs::metadata(&path)
            .ok()
            .map(|meta| MediaFileEntry::discovered(cat_id, path.clone(), &meta));
        db.insert_media_file(&MediaFileEntry {
            id: mf_id.into(),
            catalog_item_id: cat_id.into(),
            path,
            size_bytes: observed.as_ref().map_or(size_bytes, |f| f.size_bytes),
            dev: observed.as_ref().map_or(1, |f| f.dev),
            ino: observed.as_ref().map_or(ino, |f| f.ino),
            quality_label: "1080p".into(),
            score: 1000,
            source_info_hash: None,
            imported_at: Utc::now(),
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn verified_playback_rejects_in_place_edit_and_uses_open_handle() {
        let dir = tempdir().unwrap();
        let video = dir.path().join("demo.mp4");
        let original = dir.path().join("original.mp4");
        std::fs::write(&video, b"original").unwrap();
        let db = Database::open_in_memory().unwrap();
        seed_media_item(&db, "cat1", "Demo", "mf1", video.clone(), 8, 1).await;
        let srv = MediaServerEngine::new(MediaServerConfig::default(), db.clone())
            .with_allow_anonymous(true)
            .with_allowed_media_roots(vec![dir.path().to_path_buf()]);
        let app = srv.router();
        let stream = || {
            with_loopback(
                Request::builder()
                    .uri("/Videos/mf1/stream")
                    .body(Body::empty())
                    .unwrap(),
            )
        };
        assert_eq!(
            &axum::body::to_bytes(app.clone().oneshot(stream()).await.unwrap().into_body(), 64)
                .await
                .unwrap()[..],
            b"original"
        );
        let response = app.clone().oneshot(stream()).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        std::fs::rename(&video, &original).unwrap();
        std::fs::write(&video, b"newbytes").unwrap();
        assert!(axum::body::to_bytes(response.into_body(), 64)
            .await
            .is_err());
        std::fs::remove_file(&video).unwrap();
        assert_eq!(
            app.clone().oneshot(stream()).await.unwrap().status(),
            StatusCode::NOT_FOUND
        );
        assert!(!db.catalog_item_has_identity_hold("cat1").await.unwrap());
        std::fs::rename(&original, &video).unwrap();
        assert_eq!(
            app.clone().oneshot(stream()).await.unwrap().status(),
            StatusCode::OK
        );
        let modified = std::fs::metadata(&video).unwrap().modified().unwrap();
        std::fs::write(&video, b"newbytes").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&video)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        assert_eq!(
            app.oneshot(stream()).await.unwrap().status(),
            StatusCode::NOT_FOUND
        );
        assert!(db.catalog_item_has_identity_hold("cat1").await.unwrap());
        assert_eq!(std::fs::read(video).unwrap(), b"newbytes");
    }

    #[tokio::test]
    async fn streams_206_partial_content_range_and_exposes_jellyfin_public_info() {
        let dir = tempdir().unwrap();
        let video = dir.path().join("demo.mp4");
        std::fs::write(&video, b"0123456789abcdefghij").unwrap();

        let db = Database::open_in_memory().unwrap();
        seed_media_item(&db, "cat1", "Demo Film", "mf1", video, 20, 1).await;

        let srv = MediaServerEngine::new(MediaServerConfig::default(), db)
            .with_allow_anonymous(true)
            .with_allowed_media_roots(vec![dir.path().to_path_buf()]);
        let app = srv.clone().router();

        // Check Jellyfin-compatible Public Info endpoint.
        let res_info = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/System/Info/Public")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res_info.status(), StatusCode::OK);

        // Check HTTP 206 Range direct-play streaming.
        assert!(!srv.retention_stream_hold());
        let extra = |range| {
            app.clone().oneshot(with_loopback(
                Request::builder()
                    .uri("/Videos/mf1/stream")
                    .header(header::RANGE, range)
                    .body(Body::empty())
                    .unwrap(),
            ))
        };
        let invalid = extra("bytes=500-600").await.unwrap();
        assert_eq!(invalid.status(), StatusCode::RANGE_NOT_SATISFIABLE);
        assert!(!srv.retention_stream_hold());
        let cancelled = extra("bytes=0-").await.unwrap();
        assert!(srv.retention_stream_hold());
        let res_stream = app
            .oneshot(with_loopback(
                Request::builder()
                    .uri("/Videos/mf1/stream")
                    .header(header::RANGE, "bytes=5-9")
                    .body(Body::empty())
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(res_stream.status(), StatusCode::PARTIAL_CONTENT);
        drop(cancelled);
        assert!(srv.retention_stream_hold());
        assert_eq!(
            res_stream.headers().get(header::CONTENT_RANGE).unwrap(),
            "bytes 5-9/20"
        );
        let bytes = axum::body::to_bytes(res_stream.into_body(), 1024)
            .await
            .unwrap();
        assert_eq!(&bytes[..], b"56789");
        assert!(!srv.retention_stream_hold());

        // Verify HW accel ffmpeg builder.
        let args = MediaServerEngine::new(
            MediaServerConfig {
                hw_accel: HwAccelMode::VideoToolbox,
                ..Default::default()
            },
            Database::open_in_memory().unwrap(),
        )
        .build_hls_transcode_args(&PathBuf::from("in.mkv"), &PathBuf::from("out.m3u8"));
        assert!(args.contains(&"h264_videotoolbox".to_string()));
        assert!(args.contains(&"-hls_list_size".to_string()));
        assert!(args.contains(&"30".to_string()));
        assert!(args.contains(&"delete_segments+temp_file".to_string()));
        assert!(args.contains(&"-re".to_string()));
        assert!(args.windows(2).any(|pair| pair == ["-hls_time", "2"]));
    }

    #[tokio::test]
    async fn streams_full_and_ranged_large_file_in_bounded_chunks() {
        let dir = tempdir().unwrap();
        let video = dir.path().join("chunked.mkv");
        let payload: Vec<u8> = (0..(200 * 1024)).map(|i| (i % 251) as u8).collect();
        std::fs::write(&video, &payload).unwrap();

        let db = Database::open_in_memory().unwrap();
        seed_media_item(
            &db,
            "cat_chunk",
            "Chunked Film",
            "mf_chunk",
            video,
            payload.len() as u64,
            2,
        )
        .await;

        let srv = MediaServerEngine::new(MediaServerConfig::default(), db)
            .with_allow_anonymous(true)
            .with_allowed_media_roots(vec![dir.path().to_path_buf()]);
        let app = srv.clone().router();

        // Full-file 200 OK stream without Range header
        let full_res = app
            .clone()
            .oneshot(with_loopback(
                Request::builder()
                    .uri("/stream/mf_chunk")
                    .body(Body::empty())
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(full_res.status(), StatusCode::OK);
        assert_eq!(
            full_res.headers().get(header::CONTENT_LENGTH).unwrap(),
            &payload.len().to_string()
        );
        let full_bytes = axum::body::to_bytes(full_res.into_body(), 1024 * 1024)
            .await
            .unwrap();
        assert_eq!(full_bytes.as_ref(), payload.as_slice());

        // Cross-chunk 206 Range request (> 64 KiB)
        let range_res = app
            .oneshot(with_loopback(
                Request::builder()
                    .uri("/Videos/mf_chunk/stream")
                    .header(header::RANGE, "bytes=10000-150000")
                    .body(Body::empty())
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(range_res.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            range_res.headers().get(header::CONTENT_RANGE).unwrap(),
            &format!("bytes 10000-150000/{}", payload.len())
        );
        let range_bytes = axum::body::to_bytes(range_res.into_body(), 1024 * 1024)
            .await
            .unwrap();
        assert_eq!(range_bytes.as_ref(), &payload[10000..=150000]);
    }

    #[tokio::test]
    async fn progress_roundtrip_and_resume_ordering() {
        let dir = tempdir().unwrap();
        let v1 = dir.path().join("first.mkv");
        let v2 = dir.path().join("second.mkv");
        let v3 = dir.path().join("completed.mkv");
        std::fs::write(&v1, b"1").unwrap();
        std::fs::write(&v2, b"2").unwrap();
        std::fs::write(&v3, b"3").unwrap();

        let db = Database::open_in_memory().unwrap();
        seed_media_item(&db, "c1", "First Movie", "mf1", v1, 1, 10).await;
        seed_media_item(&db, "c2", "Second Movie", "mf2", v2, 1, 11).await;
        seed_media_item(&db, "c3", "Done Movie", "mf3", v3, 1, 12).await;

        let srv = MediaServerEngine::new(MediaServerConfig::default(), db)
            .with_allow_anonymous(true)
            .with_allowed_media_roots(vec![dir.path().to_path_buf()]);
        let app = srv.clone().router();

        // Missing progress returns 404.
        let missing = app
            .clone()
            .oneshot(with_loopback(
                Request::builder()
                    .uri("/progress/mf1")
                    .body(Body::empty())
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);

        // Post progress for mf1, then mf2, then completed mf3.
        let p1 = app
            .clone()
            .oneshot(with_loopback(
                Request::builder()
                    .method("POST")
                    .uri("/progress/mf1")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"position_secs": 120.5, "duration_secs": 3600.0}"#,
                    ))
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(p1.status(), StatusCode::OK);

        tokio::time::sleep(Duration::from_millis(15)).await;

        let p2 = app
            .clone()
            .oneshot(with_loopback(
                Request::builder()
                    .method("POST")
                    .uri("/progress/mf2")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"position_secs": 45.0, "duration_secs": 1800.0}"#,
                    ))
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(p2.status(), StatusCode::OK);

        let p3 = app
            .clone()
            .oneshot(with_loopback(
                Request::builder()
                    .method("POST")
                    .uri("/progress/mf3")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"position_secs": 950.0, "duration_secs": 1000.0}"#,
                    ))
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(p3.status(), StatusCode::OK);

        // GET /progress/mf1
        let get_p1 = app
            .clone()
            .oneshot(with_loopback(
                Request::builder()
                    .uri("/progress/mf1")
                    .body(Body::empty())
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(get_p1.status(), StatusCode::OK);
        let p1_json: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(get_p1.into_body(), 16 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(p1_json["media_file_id"], "mf1");
        assert!((p1_json["position_secs"].as_f64().unwrap() - 120.5).abs() < 1e-6);
        assert_eq!(p1_json["completed"], false);

        let home = app
            .clone()
            .oneshot(with_loopback(
                Request::builder()
                    .uri("/resume")
                    .body(Body::empty())
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(home.status(), StatusCode::OK);
        assert_eq!(home.headers()[header::CACHE_CONTROL], "private, no-store");
        let shelf: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(home.into_body(), 16 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(shelf["Items"][0]["Id"], "mf2");
        assert_eq!(shelf["Items"].as_array().unwrap().len(), 2);

        // GET /Items/Resume should return mf2 before mf1 (most recently updated), excluding mf3 (completed).
        let resume = app
            .clone()
            .oneshot(with_loopback(
                Request::builder()
                    .uri("/Items/Resume")
                    .body(Body::empty())
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(resume.status(), StatusCode::OK);
        let resume_json: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(resume.into_body(), 16 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(resume_json["TotalRecordCount"], 2);
        let items = resume_json["Items"].as_array().unwrap();
        assert!(items.iter().all(|row| row["monarrVerified"].is_boolean()));
        assert_eq!(items[0]["Id"], "mf2");
        assert_eq!(items[1]["Id"], "mf1");

        // GET /Items/Resume?limit=1 returns top default-profile item (mf2)
        let limited_default = app
            .clone()
            .oneshot(with_loopback(
                Request::builder()
                    .uri("/Items/Resume?limit=1")
                    .body(Body::empty())
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(limited_default.status(), StatusCode::OK);
        let limited_default_json: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(limited_default.into_body(), 16 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(limited_default_json["TotalRecordCount"], 1);
        assert_eq!(limited_default_json["Items"][0]["Id"], "mf2");

        // Unauthenticated x-monarr-user header must be rejected (cannot impersonate alice).
        let spoof_p = app
            .clone()
            .oneshot(with_loopback(
                Request::builder()
                    .method("POST")
                    .uri("/progress/mf1")
                    .header("x-monarr-user", "alice")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"position_secs": 300.0, "duration_secs": 3600.0}"#,
                    ))
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(spoof_p.status(), StatusCode::UNAUTHORIZED);

        // Post progress as authenticated user alice (with verified token) and query /Users/alice/Items/Resume
        let authed_app = srv.with_user_token("alice", "alice-tok").router();
        let alice_p = authed_app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/progress/mf1")
                    .header("x-emby-token", "alice-tok")
                    .header("x-monarr-user", "alice")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"position_secs": 300.0, "duration_secs": 3600.0}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(alice_p.status(), StatusCode::OK);

        let limited = authed_app
            .oneshot(
                Request::builder()
                    .uri("/Users/alice/Items/Resume?limit=1")
                    .header("x-emby-token", "alice-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(limited.status(), StatusCode::OK);
        let limited_json: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(limited.into_body(), 16 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(limited_json["TotalRecordCount"], 1);
        assert_eq!(limited_json["Items"][0]["Id"], "mf1");
    }

    #[tokio::test]
    async fn jellyfin_playing_progress_converts_ticks_to_seconds() {
        let dir = tempdir().unwrap();
        let v1 = dir.path().join("jf.mkv");
        std::fs::write(&v1, b"1").unwrap();

        let db = Database::open_in_memory().unwrap();
        seed_media_item(&db, "cjf", "Jellyfin Movie", "mf_jf", v1, 1, 20).await;

        let srv = MediaServerEngine::new(MediaServerConfig::default(), db)
            .with_allow_anonymous(true)
            .with_allowed_media_roots(vec![dir.path().to_path_buf()]);
        let app = srv.clone().router();

        // 125.5 seconds = 1_255_000_000 ticks; 1000s = 10_000_000_000 ticks
        let res = app
            .clone()
            .oneshot(with_loopback(
                Request::builder()
                    .method("POST")
                    .uri("/Sessions/Playing/Progress")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"ItemId": "mf_jf", "PositionTicks": 1255000000, "RunTimeTicks": 10000000000}"#,
                    ))
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);

        let get_res = app
            .oneshot(with_loopback(
                Request::builder()
                    .uri("/progress/mf_jf")
                    .body(Body::empty())
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(get_res.status(), StatusCode::OK);
        let body: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(get_res.into_body(), 16 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert!((body["position_secs"].as_f64().unwrap() - 125.5).abs() < 1e-6);
        assert!((body["duration_secs"].as_f64().unwrap() - 1000.0).abs() < 1e-6);
        assert_eq!(body["completed"], false);
    }

    #[tokio::test]
    async fn jellyfin_list_items_excludes_held_missing_and_missing_parent_media() {
        let dir = tempdir().unwrap();
        let ok_video = dir.path().join("ok.mkv");
        let ok_video_2 = dir.path().join("ok2.mkv");
        let ok_video_3 = dir.path().join("ok3.mkv");
        let ok_video_4 = dir.path().join("ok4.mkv");
        let held_video = dir.path().join("held.mkv");
        let missing_video = dir.path().join("missing.mkv");
        let orphan_video = dir.path().join("orphan.mkv");
        std::fs::write(&ok_video, b"ok-bytes").unwrap();
        std::fs::write(&ok_video_2, b"ok-bytes-2").unwrap();
        std::fs::write(&ok_video_3, b"ok-bytes-3").unwrap();
        std::fs::write(&ok_video_4, b"ok-bytes-4").unwrap();
        std::fs::write(&held_video, b"held-bytes").unwrap();
        std::fs::write(&missing_video, b"miss-bytes").unwrap();
        std::fs::write(&orphan_video, b"orphan-bytes").unwrap();

        let db = Database::open_in_memory().unwrap();
        seed_media_item(&db, "c_ok", "Visible Movie", "mf_ok", ok_video, 8, 10).await;
        seed_media_item(
            &db,
            "c_ok_2",
            "Visible Movie 2",
            "mf_ok_2",
            ok_video_2,
            10,
            14,
        )
        .await;
        seed_media_item(
            &db,
            "c_ok_3",
            "Visible Movie 3",
            "mf_ok_3",
            ok_video_3,
            10,
            15,
        )
        .await;
        seed_media_item(
            &db,
            "c_ok_4",
            "Visible Movie 4",
            "mf_ok_4",
            ok_video_4,
            10,
            16,
        )
        .await;
        seed_media_item(
            &db,
            "c_held",
            "Held Movie",
            "mf_held",
            held_video.clone(),
            10,
            11,
        )
        .await;
        seed_media_item(
            &db,
            "c_miss",
            "Missing Movie",
            "mf_miss",
            missing_video.clone(),
            10,
            12,
        )
        .await;
        seed_media_item(
            &db,
            "c_orphan",
            "Orphan Movie",
            "mf_orphan",
            orphan_video,
            12,
            13,
        )
        .await;

        let srv = MediaServerEngine::new(MediaServerConfig::default(), db.clone())
            .with_auth_token("tok")
            .with_allowed_media_roots(vec![dir.path().to_path_buf()]);
        let app = srv.router();

        // Trigger an identity hold on mf_held via in-place modification + verified open.
        std::fs::write(&held_video, b"tampered-bytes").unwrap();
        let held_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/Videos/mf_held/stream")
                    .header("x-emby-token", "tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(held_res.status(), StatusCode::NOT_FOUND);
        assert!(db.catalog_item_has_identity_hold("c_held").await.unwrap());

        // Remove mf_missing from disk.
        std::fs::remove_file(&missing_video).unwrap();

        // Remove mf_orphan's parent catalog row without cascading media_files.
        db.with_conn(|conn| {
            // A legacy file without checksum evidence stays visible in the listing.
            conn.execute(
                "DELETE FROM media_file_revisions WHERE media_file_id='mf_ok_4'",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            conn.execute("PRAGMA foreign_keys = OFF", [])
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            conn.execute("DELETE FROM catalog_items WHERE id = 'c_orphan'", [])
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            conn.execute("PRAGMA foreign_keys = ON", [])
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        let get_items = |uri: &str| {
            let app = app.clone();
            let uri = uri.to_string();
            async move {
                let res = app
                    .oneshot(
                        Request::builder()
                            .uri(&uri)
                            .header("x-emby-token", "tok")
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(res.status(), StatusCode::OK);
                serde_json::from_slice::<serde_json::Value>(
                    &axum::body::to_bytes(res.into_body(), 16 * 1024)
                        .await
                        .unwrap(),
                )
                .unwrap()
            }
        };
        let item_ids = |body: &serde_json::Value| -> Vec<String> {
            body["Items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v["Id"].as_str().unwrap().to_string())
                .collect()
        };

        let body = get_items("/Items").await;
        assert_eq!(body["TotalRecordCount"], 4);
        assert!(body["Items"][0]["monarrVerified"].is_boolean());
        assert_eq!(body["Items"][3]["monarrVerified"], false);
        assert_eq!(
            item_ids(&body),
            vec!["mf_ok", "mf_ok_2", "mf_ok_3", "mf_ok_4"]
        );

        let page_a = get_items("/Items?StartIndex=1&Limit=2").await;
        let page_b = get_items("/Items?StartIndex=1&Limit=2").await;
        assert_eq!(page_a["TotalRecordCount"], 4);
        assert_eq!(page_a, page_b);
        assert_eq!(item_ids(&page_a), vec!["mf_ok_2", "mf_ok_3"]);

        let tail = get_items("/Items?start_index=3&limit=5").await;
        assert_eq!(tail["TotalRecordCount"], 4);
        assert_eq!(item_ids(&tail), vec!["mf_ok_4"]);

        let head = get_items("/Items?startIndex=0&Limit=1").await;
        assert_eq!(head["TotalRecordCount"], 4);
        assert_eq!(item_ids(&head), vec!["mf_ok"]);

        let past_end = get_items("/Items?StartIndex=10&Limit=2").await;
        assert_eq!(past_end["TotalRecordCount"], 4);
        assert!(item_ids(&past_end).is_empty());

        let tv_body = get_items("/Items?kind=tv").await;
        assert_eq!(tv_body["TotalRecordCount"], 0);
        assert!(item_ids(&tv_body).is_empty());
    }

    #[tokio::test]
    async fn jellyfin_list_items_returns_500_on_db_error() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        db.with_conn(|conn| {
            conn.execute("DROP TABLE media_files", [])
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        let srv = MediaServerEngine::new(MediaServerConfig::default(), db)
            .with_auth_token("tok")
            .with_allowed_media_roots(vec![dir.path().to_path_buf()]);
        let app = srv.router();

        let res = app
            .oneshot(
                Request::builder()
                    .uri("/Items")
                    .header("x-emby-token", "tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[tokio::test]
    async fn subtitle_discovery_media_info_and_srt_to_vtt_serving() {
        let dir = tempdir().unwrap();
        let video = dir.path().join("Film.2025.mkv");
        std::fs::write(&video, b"video-bytes").unwrap();
        std::fs::write(
            dir.path().join("Film.2025.en.srt"),
            "1\n00:00:01,000 --> 00:00:03,500\nHello, world!\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("Film.2025.fr.vtt"),
            "WEBVTT\n\n00:00:01.000 --> 00:00:02.000\nBonjour\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("Film.2025.Extended.mkv"), b"ext-video").unwrap();
        std::fs::write(
            dir.path().join("Film.2025.Extended.en.srt"),
            "1\n00:00:01,000 --> 00:00:02,000\nExtended EN\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("Film.2025.Extended.fr.vtt"),
            "WEBVTT\n\n00:00:01.000 --> 00:00:02.000\nExtended FR\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("Film.2025.Extended.srt"),
            "1\n00:00:01,000 --> 00:00:02,000\nExtended Und\n",
        )
        .unwrap();

        let db = Database::open_in_memory().unwrap();
        seed_media_item(&db, "c_sub", "Film 2025", "mf_sub", video, 11, 30).await;

        let srv = MediaServerEngine::new(MediaServerConfig::default(), db)
            .with_auth_token("sub-tok")
            .with_allowed_media_roots(vec![dir.path().to_path_buf()]);
        let app = Router::new().nest("/media", srv.router());

        // GET /media/Videos/mf_sub/subtitles
        let list_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/media/Videos/mf_sub/subtitles")
                    .header("x-emby-token", "sub-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(list_res.status(), StatusCode::OK);
        let list_json: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(list_res.into_body(), 16 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        let tracks = list_json["tracks"].as_array().unwrap();
        assert!(list_json["monarr_verified"].is_boolean());
        assert!(tracks
            .iter()
            .all(|track| track.get("monarr_verified").is_none()));
        assert_eq!(tracks.len(), 2);
        assert_eq!(tracks[0]["language"], "en");
        assert_eq!(tracks[0]["format"], "srt");
        assert_eq!(tracks[0]["url"], "/media/Videos/mf_sub/subtitles/0");
        assert_eq!(tracks[1]["language"], "fr");
        assert_eq!(tracks[1]["format"], "vtt");

        // Sibling A.Extended.* subtitles must not be exposed via authenticated serve.
        let sibling_sub = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/media/Videos/mf_sub/subtitles/2")
                    .header("x-emby-token", "sub-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(sibling_sub.status(), StatusCode::NOT_FOUND);

        // GET /media/Videos/mf_sub/subtitles/0 -> converted to WebVTT
        let sub_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(tracks[0]["url"].as_str().unwrap())
                    .header("x-emby-token", "sub-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(sub_res.status(), StatusCode::OK);
        assert_eq!(
            sub_res.headers().get(header::CONTENT_TYPE).unwrap(),
            "text/vtt; charset=utf-8"
        );
        let vtt_bytes = axum::body::to_bytes(sub_res.into_body(), 16 * 1024)
            .await
            .unwrap();
        let vtt_text = std::str::from_utf8(&vtt_bytes).unwrap();
        assert!(vtt_text.starts_with("WEBVTT\n\n"));
        assert!(vtt_text.contains("00:00:01.000 --> 00:00:03.500\nHello, world!"));

        // GET /media/Videos/mf_sub/media-info
        let info_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/media/Videos/mf_sub/media-info")
                    .header("x-emby-token", "sub-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(info_res.status(), StatusCode::OK);
        let info_json: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(info_res.into_body(), 16 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(info_json["container"], "mkv");
        assert_eq!(info_json["monarr_verified"], list_json["monarr_verified"]);
        assert_eq!(info_json["direct_play_url"], "/media/Videos/mf_sub/stream");
        assert_eq!(info_json["hls_start_url"], "/media/Videos/mf_sub/hls/start");
        assert_eq!(info_json["subtitles"], list_json["tracks"]);

        let stream = app
            .oneshot(
                Request::builder()
                    .uri(info_json["direct_play_url"].as_str().unwrap())
                    .header("x-emby-token", "sub-tok")
                    .header(header::RANGE, "bytes=0-4")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(stream.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            &axum::body::to_bytes(stream.into_body(), 16).await.unwrap()[..],
            b"video"
        );
    }

    #[allow(clippy::too_many_arguments)]
    async fn collect_and_verify_hls_stream(
        app: &Router,
        manager: &HlsSessionManager,
        master_url: &str,
        captured_path: &Path,
        poll_interval: Duration,
        min_segments: usize,
        expected_duration_secs: f64,
        duration_tolerance_secs: f64,
    ) {
        use std::io::Write;
        use std::process::Command;

        let started = tokio::time::Instant::now();
        let mut file = std::fs::File::create(captured_path).unwrap();
        let mut seen = std::collections::HashSet::new();
        loop {
            assert!(
                started.elapsed() < Duration::from_secs(105),
                "HLS never finished"
            );
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("GET")
                        .uri(master_url)
                        .header("x-emby-token", "alice-token")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let bytes = axum::body::to_bytes(response.into_body(), 65536)
                .await
                .unwrap();
            let playlist = std::str::from_utf8(&bytes).unwrap();
            let segments: Vec<_> = playlist
                .lines()
                .filter(|s| !s.is_empty() && !s.starts_with('#'))
                .collect();
            assert!(!segments.is_empty() && segments.len() <= 30);
            if seen.is_empty() {
                eprintln!("first playlist in {:?}", started.elapsed());
                assert!(playlist.contains("#EXT-X-MEDIA-SEQUENCE:0\n"));
            }
            for name in segments {
                if !seen.insert(name.to_string()) {
                    continue;
                }
                let seg_url = format!("/media/Videos/real/hls/{name}");
                let response = app
                    .clone()
                    .oneshot(
                        Request::builder()
                            .method("GET")
                            .uri(&seg_url)
                            .header("x-emby-token", "alice-token")
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::OK);
                let bytes = axum::body::to_bytes(response.into_body(), 8 * 1024 * 1024)
                    .await
                    .unwrap();
                assert!(!bytes.is_empty());
                file.write_all(&bytes).unwrap();
            }
            manager.enforce_disk_quotas().await;
            if playlist.contains("#EXT-X-ENDLIST") {
                break;
            }
            tokio::time::sleep(poll_interval).await;
        }
        drop(file);
        eprintln!(
            "served {} segments, {} bytes",
            seen.len(),
            captured_path.metadata().unwrap().len()
        );
        assert!(
            seen.len() >= min_segments,
            "expected at least {min_segments} segments, got {}",
            seen.len()
        );
        let probe = Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-show_entries",
                "stream=codec_type,codec_name,width,height:format=duration",
                "-of",
                "json",
            ])
            .arg(captured_path)
            .output()
            .unwrap();
        assert!(probe.status.success());
        let report: serde_json::Value = serde_json::from_slice(&probe.stdout).unwrap();
        let streams = report["streams"].as_array().unwrap();
        let video_stream = streams
            .iter()
            .find(|s| s["codec_type"] == "video")
            .expect("missing video stream");
        let audio_stream = streams
            .iter()
            .find(|s| s["codec_type"] == "audio")
            .expect("missing audio stream");
        assert_eq!(video_stream["codec_name"], "h264");
        assert_eq!(video_stream["width"], 640);
        assert_eq!(audio_stream["codec_name"], "aac");
        let duration: f64 = report["format"]["duration"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        assert!(
            (duration - expected_duration_secs).abs() < duration_tolerance_secs,
            "expected duration ~{expected_duration_secs}s (±{duration_tolerance_secs}s), got {duration}s"
        );
        assert!(Command::new("ffmpeg")
            .args(["-v", "error", "-xerror", "-i"])
            .arg(captured_path)
            .args(["-f", "null", "-"])
            .status()
            .unwrap()
            .success());
    }

    async fn run_real_ffmpeg_hls_playback_and_seek(hw_accel: HwAccelMode) {
        use std::process::Command;
        let dir = tempdir().unwrap();
        let video = dir.path().join("input.mkv");
        let status = Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=640x360:rate=24",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000",
                "-t",
                "66",
                "-vf",
                "noise=alls=40:allf=t",
                "-c:v",
                "mpeg4",
                "-q:v",
                "4",
                "-c:a",
                "pcm_s16le",
            ])
            .arg(&video)
            .status()
            .unwrap();
        assert!(status.success());
        let db = Database::open_in_memory().unwrap();
        let size = video.metadata().unwrap().len();
        seed_media_item(&db, "film", "Fixture", "real", video, size, 1).await;
        let base = tempdir().unwrap();
        let manager = Arc::new(HlsSessionManager::with_base_dir(
            "ffmpeg",
            2,
            Duration::from_secs(120),
            base.path(),
        ));
        let srv = MediaServerEngine::new(
            MediaServerConfig {
                hw_accel,
                ..Default::default()
            },
            db,
        )
        .with_hls_manager(manager.clone())
        .with_user_token("alice", "alice-token")
        .with_user_token("bob", "bob-token")
        .with_allowed_media_roots(vec![dir.path().to_path_buf()]);
        let expected_encoder = match hw_accel {
            HwAccelMode::None => "libx264",
            HwAccelMode::VideoToolbox => "h264_videotoolbox",
            other => panic!("unsupported HwAccelMode for real FFmpeg test: {other:?}"),
        };
        let configured_args =
            srv.build_hls_transcode_args(Path::new("in.mkv"), Path::new("out.m3u8"));
        assert!(
            configured_args
                .windows(2)
                .any(|pair| pair == ["-c:v", expected_encoder]),
            "expected -c:v {expected_encoder} in {configured_args:?}"
        );
        if matches!(hw_accel, HwAccelMode::VideoToolbox) {
            // Decode uses `-hwaccel auto` so CPU fallback handles codecs VideoToolbox
            // cannot decode (e.g. mpeg4), while encode strictly requires
            // `h264_videotoolbox` hardware via `-allow_sw 0`.
            assert!(
                configured_args
                    .windows(2)
                    .any(|pair| pair == ["-hwaccel", "auto"]),
                "expected -hwaccel auto in {configured_args:?}"
            );
            assert!(
                !configured_args
                    .windows(2)
                    .any(|pair| pair == ["-hwaccel", "videotoolbox"]),
                "VideoToolbox decode must not force -hwaccel videotoolbox: {configured_args:?}"
            );
            assert!(
                configured_args
                    .windows(2)
                    .any(|pair| pair == ["-allow_sw", "0"]),
                "expected -allow_sw 0 in {configured_args:?}"
            );
            assert!(
                configured_args.windows(2).any(|pair| pair == ["-bf", "0"]),
                "expected -bf 0 in {configured_args:?}"
            );
            let maxrate = configured_args
                .windows(2)
                .find_map(|pair| (pair[0] == "-maxrate").then(|| pair[1].as_str()))
                .expect("expected -maxrate in VideoToolbox args");
            assert!(
                configured_args
                    .windows(2)
                    .any(|pair| pair == ["-b:v", maxrate]),
                "expected -b:v {maxrate} in {configured_args:?}"
            );
            assert!(
                !configured_args.iter().any(|arg| arg == "libx264"),
                "VideoToolbox test must not fall back to libx264: {configured_args:?}"
            );
            let encoders = Command::new("ffmpeg")
                .args(["-hide_banner", "-encoders"])
                .output()
                .unwrap();
            assert!(encoders.status.success(), "ffmpeg -encoders failed");
            assert!(
                String::from_utf8_lossy(&encoders.stdout).contains("h264_videotoolbox"),
                "ffmpeg does not support h264_videotoolbox; refusing silent fallback"
            );
        }
        let app = Router::new().nest("/media", srv.router());
        let request = |method: &str, url: &str, body: &'static str| {
            app.clone().oneshot(
                Request::builder()
                    .method(method)
                    .uri(url)
                    .header("x-emby-token", "alice-token")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
        };
        async fn response_json(response: Response) -> serde_json::Value {
            assert_eq!(response.status(), StatusCode::OK);
            serde_json::from_slice(
                &axum::body::to_bytes(response.into_body(), 65536)
                    .await
                    .unwrap(),
            )
            .unwrap()
        }
        let info = response_json(
            request("GET", "/media/Videos/real/media-info", "")
                .await
                .unwrap(),
        )
        .await;
        let start = response_json(
            request("POST", info["hls_start_url"].as_str().unwrap(), "")
                .await
                .unwrap(),
        )
        .await;
        let url = start["master_url"].as_str().unwrap();
        let denied = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(url)
                    .header("x-emby-token", "bob-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(denied.status(), StatusCode::NOT_FOUND);
        collect_and_verify_hls_stream(
            &app,
            &manager,
            url,
            &dir.path().join("played.ts"),
            Duration::from_secs(4),
            31,
            66.0,
            0.5,
        )
        .await;
        let sid = start["session_id"].as_str().unwrap();
        let seek = response_json(
            request(
                "POST",
                &format!("/media/hls/sessions/{sid}/seek"),
                r#"{"position_secs":62.0}"#,
            )
            .await
            .unwrap(),
        )
        .await;
        assert_eq!(seek["position_secs"], 62.0);
        let sought_sid = seek["session_id"].as_str().unwrap();
        assert_ne!(sought_sid, sid);
        collect_and_verify_hls_stream(
            &app,
            &manager,
            url,
            &dir.path().join("sought.ts"),
            Duration::from_secs(1),
            2,
            4.0,
            1.5,
        )
        .await;
        assert_eq!(
            request(
                "POST",
                &format!("/media/hls/sessions/{sought_sid}/stop"),
                ""
            )
            .await
            .unwrap()
            .status(),
            StatusCode::OK
        );
        assert_eq!(manager.active_count().await, 0);
        assert_eq!(std::fs::read_dir(base.path()).unwrap().count(), 0);
    }

    /// Run with real binaries on PATH. This exercises more than one playlist
    /// window at playback speed and never reads segments behind the router.
    #[tokio::test]
    #[ignore = "needs FFmpeg with libx264, AAC and ffprobe on PATH"]
    async fn real_ffmpeg_hls_playback_and_seek() {
        run_real_ffmpeg_hls_playback_and_seek(HwAccelMode::None).await;
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    #[ignore = "needs FFmpeg with h264_videotoolbox, AAC and ffprobe on PATH"]
    async fn real_ffmpeg_hls_videotoolbox_playback_and_seek() {
        run_real_ffmpeg_hls_playback_and_seek(HwAccelMode::VideoToolbox).await;
    }

    #[test]
    fn videotoolbox_hls_args_use_auto_decode_and_strict_hardware_encode() {
        let db = Database::open_in_memory().unwrap();
        let vt = MediaServerEngine::new(
            MediaServerConfig {
                hw_accel: HwAccelMode::VideoToolbox,
                ..Default::default()
            },
            db.clone(),
        )
        .build_hls_transcode_args(&PathBuf::from("in.mkv"), &PathBuf::from("out.m3u8"));

        assert!(vt.windows(2).any(|p| p == ["-hwaccel", "auto"]));
        assert!(!vt.windows(2).any(|p| p == ["-hwaccel", "videotoolbox"]));
        assert!(vt.windows(2).any(|p| p == ["-c:v", "h264_videotoolbox"]));
        assert!(vt.windows(2).any(|p| p == ["-allow_sw", "0"]));
        assert!(vt.windows(2).any(|p| p == ["-bf", "0"]));
        assert!(!vt.iter().any(|a| a == "libx264"));
        assert!(!vt.iter().any(|a| a == "-tune"));
        assert!(vt.contains(&"-re".to_string()));
        let maxrate = vt
            .windows(2)
            .find_map(|p| (p[0] == "-maxrate").then(|| p[1].as_str()))
            .unwrap();
        assert!(vt.windows(2).any(|p| p == ["-b:v", maxrate]));

        let sw = MediaServerEngine::new(
            MediaServerConfig {
                hw_accel: HwAccelMode::None,
                ..Default::default()
            },
            db,
        )
        .build_hls_transcode_args(&PathBuf::from("in.mkv"), &PathBuf::from("out.m3u8"));
        assert!(!sw.iter().any(|a| a == "-hwaccel"));
        assert!(sw.windows(2).any(|p| p == ["-c:v", "libx264"]));
        assert!(sw.windows(2).any(|p| p == ["-preset", "veryfast"]));
        assert!(sw.windows(2).any(|p| p == ["-tune", "zerolatency"]));
        assert!(sw.windows(2).any(|p| p == ["-pix_fmt", "yuv420p"]));
        assert!(!sw.iter().any(|a| a == "-allow_sw"));
    }

    #[test]
    fn cpu_hls_args_use_zerolatency_tune_only_for_software_encode() {
        let db = Database::open_in_memory().unwrap();
        let sw_zero = MediaServerEngine::new(
            MediaServerConfig {
                hw_accel: HwAccelMode::None,
                ..Default::default()
            },
            db.clone(),
        )
        .build_hls_transcode_args_at(
            &PathBuf::from("in.mkv"),
            0.0,
            &PathBuf::from("out.m3u8"),
        );
        assert!(sw_zero.contains(&"-re".to_string()));
        assert!(!sw_zero
            .iter()
            .any(|a| a == "-ss" || a == "-vf" || a == "-af"));

        let sw = MediaServerEngine::new(
            MediaServerConfig {
                hw_accel: HwAccelMode::None,
                ..Default::default()
            },
            db.clone(),
        )
        .build_hls_transcode_args_at(
            &PathBuf::from("in.mkv"),
            12.5,
            &PathBuf::from("out.m3u8"),
        );

        assert!(sw.windows(2).any(|p| p == ["-ss", "12.500"]));
        assert!(sw.windows(2).any(|p| p == ["-protocol_whitelist", "file"]));
        assert!(!sw.iter().any(|a| a == "-re"));
        assert!(!sw.iter().any(|a| a == "-noaccurate_seek"));
        assert!(sw.windows(2).any(|p| p == ["-vf", "realtime"]));
        assert!(sw.windows(2).any(|p| p == ["-af", "arealtime"]));
        assert!(sw.windows(2).any(|p| p == ["-c:v", "libx264"]));
        assert!(sw.windows(2).any(|p| p == ["-preset", "veryfast"]));
        assert!(sw.windows(2).any(|p| p == ["-tune", "zerolatency"]));
        assert!(sw
            .windows(2)
            .any(|p| p == ["-force_key_frames", "expr:gte(t,n_forced*2)"]));

        for hw_accel in [
            HwAccelMode::VideoToolbox,
            HwAccelMode::Vaapi,
            HwAccelMode::Qsv,
            HwAccelMode::Nvenc,
        ] {
            let hw = MediaServerEngine::new(
                MediaServerConfig {
                    hw_accel,
                    ..Default::default()
                },
                db.clone(),
            )
            .build_hls_transcode_args_at(
                &PathBuf::from("in.mkv"),
                12.5,
                &PathBuf::from("out.m3u8"),
            );
            assert!(
                !hw.iter().any(|a| a == "-tune" || a == "zerolatency"),
                "hardware mode {hw_accel:?} must not emit -tune zerolatency: {hw:?}"
            );
            assert!(
                hw.windows(2).any(|p| p == ["-ss", "12.500"]),
                "hardware mode {hw_accel:?} must emit -ss 12.500: {hw:?}"
            );
            assert!(
                !hw.iter().any(|a| a == "-re"),
                "hardware mode {hw_accel:?} must not emit -re on positive seek: {hw:?}"
            );
            assert!(
                !hw.iter().any(|a| a == "-noaccurate_seek"),
                "hardware mode {hw_accel:?} must not emit -noaccurate_seek: {hw:?}"
            );
            let expected_seek_vf = match hw_accel {
                HwAccelMode::Vaapi => "realtime,format=nv12,hwupload",
                HwAccelMode::Qsv => "realtime,format=nv12,hwupload=extra_hw_frames=64",
                _ => "realtime",
            };
            assert!(
                hw.windows(2).any(|p| p == ["-vf", expected_seek_vf]),
                "hardware mode {hw_accel:?} must emit -vf {expected_seek_vf} on positive seek: {hw:?}"
            );
            assert!(
                hw.windows(2).any(|p| p == ["-af", "arealtime"]),
                "hardware mode {hw_accel:?} must emit -af arealtime on positive seek: {hw:?}"
            );
        }
    }

    #[test]
    fn hls_transcode_args_pace_zero_and_invalid_seeks_with_re_and_positive_seeks_with_realtime_filters(
    ) {
        let db = Database::open_in_memory().unwrap();
        let modes = [
            HwAccelMode::None,
            HwAccelMode::VideoToolbox,
            HwAccelMode::Vaapi,
            HwAccelMode::Qsv,
            HwAccelMode::Nvenc,
        ];

        for hw_accel in modes {
            let srv = MediaServerEngine::new(
                MediaServerConfig {
                    hw_accel,
                    ..Default::default()
                },
                db.clone(),
            );

            for zero_or_invalid in [0.0, -0.0, -1.5, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
                let args = srv.build_hls_transcode_args_at(
                    &PathBuf::from("in.mp4"),
                    zero_or_invalid,
                    &PathBuf::from("out.m3u8"),
                );
                let input_pos = args.iter().position(|a| a == "-i").unwrap();
                let re_pos = args
                    .iter()
                    .position(|a| a == "-re")
                    .expect("zero/invalid seek must keep -re");
                assert!(re_pos < input_pos, "-re must precede -i for {hw_accel:?}");
                assert!(
                    !args
                        .iter()
                        .any(|a| a == "-ss" || a == "-af" || a.contains("realtime") || a == "arealtime"),
                    "zero/invalid seek {zero_or_invalid:?} must not emit -ss or realtime filters for {hw_accel:?}: {args:?}"
                );
                if matches!(hw_accel, HwAccelMode::Vaapi | HwAccelMode::Qsv) {
                    assert!(
                        args.iter().any(|a| a == "-vf"),
                        "hwupload filter required for {hw_accel:?}: {args:?}"
                    );
                } else {
                    assert!(
                        !args.iter().any(|a| a == "-vf"),
                        "zero/invalid seek {zero_or_invalid:?} must not emit -vf for {hw_accel:?}: {args:?}"
                    );
                }
            }

            let seek_args = srv.build_hls_transcode_args_at(
                &PathBuf::from("in.mp4"),
                4.5,
                &PathBuf::from("out.m3u8"),
            );
            let input_pos = seek_args.iter().position(|a| a == "-i").unwrap();
            let ss_pos = seek_args
                .windows(2)
                .position(|p| p == ["-ss", "4.500"])
                .expect("positive seek must emit -ss 4.500");
            let expected_seek_vf = match hw_accel {
                HwAccelMode::Vaapi => "realtime,format=nv12,hwupload",
                HwAccelMode::Qsv => "realtime,format=nv12,hwupload=extra_hw_frames=64",
                _ => "realtime",
            };
            let vf_pos = seek_args
                .windows(2)
                .position(|p| p == ["-vf", expected_seek_vf])
                .expect("positive seek must emit -vf realtime");
            let af_pos = seek_args
                .windows(2)
                .position(|p| p == ["-af", "arealtime"])
                .expect("positive seek must emit -af arealtime");
            let out_pos = seek_args.len() - 1;

            assert!(ss_pos < input_pos, "-ss must precede -i for {hw_accel:?}");
            assert!(vf_pos > input_pos && vf_pos < out_pos);
            assert!(af_pos > input_pos && af_pos < out_pos);
            assert!(!seek_args.iter().any(|a| a == "-re"));
            assert!(!seek_args.iter().any(|a| a == "-noaccurate_seek"));
            assert!(seek_args
                .windows(2)
                .any(|p| p == ["-protocol_whitelist", "file"]));
            assert!(seek_args.windows(2).any(|p| p == ["-f", "hls"]));
        }
    }

    fn mock_hls_manager(
        script_body: &str,
        max_sessions: usize,
        base_dir: &Path,
    ) -> Arc<HlsSessionManager> {
        Arc::new(HlsSessionManager::with_command_and_base_dir(
            "/bin/sh",
            vec!["-c".into(), script_body.into(), "mock-ffmpeg".into()],
            max_sessions,
            Duration::from_secs(60),
            base_dir,
        ))
    }

    #[tokio::test]
    async fn hls_rejects_traversal_and_enforces_max_two_concurrent_sessions() {
        let dir = tempdir().unwrap();
        let hls_base = tempdir().unwrap();

        let v1 = dir.path().join("h1.mkv");
        let v2 = dir.path().join("h2.mkv");
        let v3 = dir.path().join("h3.mkv");
        std::fs::write(&v1, b"1").unwrap();
        std::fs::write(&v2, b"2").unwrap();
        std::fs::write(&v3, b"3").unwrap();

        let db = Database::open_in_memory().unwrap();
        seed_media_item(&db, "ch1", "H1", "mf_h1", v1, 1, 40).await;
        seed_media_item(&db, "ch2", "H2", "mf_h2", v2, 1, 41).await;
        seed_media_item(&db, "ch3", "H3", "mf_h3", v3, 1, 42).await;

        // Write seg_000.ts before master.m3u8 (matching real ffmpeg) via system `/bin/sh -c`
        // to avoid newly-created script verification stalls and guarantee segment visibility.
        let hls_mgr = mock_hls_manager(
            "out=\"\"; for arg in \"$@\"; do out=\"$arg\"; done; dir=$(dirname \"$out\"); printf 'TSDATA' > \"$dir/seg_000.ts\"; printf '#EXTM3U\\n#EXT-X-VERSION:3\\n#EXTINF:6.0,\\nseg_000.ts\\n' > \"$out\"; exec sleep 60",
            2,
            hls_base.path(),
        );
        let srv = MediaServerEngine::new(MediaServerConfig::default(), db)
            .with_hls_manager(hls_mgr.clone())
            .with_allow_anonymous(true)
            .with_allowed_media_roots(vec![dir.path().to_path_buf()]);
        let app = Router::new().nest("/media", srv.router());

        // Start session 1
        let r1 = app
            .clone()
            .oneshot(with_loopback(
                Request::builder()
                    .method("POST")
                    .uri("/media/Videos/mf_h1/hls/start")
                    .body(Body::empty())
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(r1.status(), StatusCode::OK);
        let start: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(r1.into_body(), 16 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(start["master_url"], "/media/Videos/mf_h1/hls/master.m3u8");

        // Fetch master.m3u8 and seg_000.ts for session 1
        let m1 = app
            .clone()
            .oneshot(with_loopback(
                Request::builder()
                    .uri(start["master_url"].as_str().unwrap())
                    .body(Body::empty())
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(m1.status(), StatusCode::OK);
        let m1_body = axum::body::to_bytes(m1.into_body(), 16 * 1024)
            .await
            .unwrap();
        assert!(std::str::from_utf8(&m1_body).unwrap().contains("#EXTM3U"));

        let seg1 = app
            .clone()
            .oneshot(with_loopback(
                Request::builder()
                    .uri("/media/Videos/mf_h1/hls/seg_000.ts")
                    .body(Body::empty())
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(seg1.status(), StatusCode::OK);
        let seg1_body = axum::body::to_bytes(seg1.into_body(), 16 * 1024)
            .await
            .unwrap();
        assert_eq!(&seg1_body[..], b"TSDATA");

        // Segment traversal / invalid extension rejections
        for bad_uri in [
            "/media/Videos/mf_h1/hls/..",
            "/media/Videos/mf_h1/hls/..%2Fsecret.ts",
            "/media/Videos/mf_h1/hls/sub%2Fseg.ts",
            "/media/Videos/mf_h1/hls/evil.mkv",
        ] {
            let bad = app
                .clone()
                .oneshot(with_loopback(
                    Request::builder().uri(bad_uri).body(Body::empty()).unwrap(),
                ))
                .await
                .unwrap();
            assert_eq!(
                bad.status(),
                StatusCode::BAD_REQUEST,
                "expected 400 for {bad_uri}"
            );
        }

        // Start session 2 -> OK
        let r2 = app
            .clone()
            .oneshot(with_loopback(
                Request::builder()
                    .method("POST")
                    .uri("/media/Videos/mf_h2/hls/start")
                    .body(Body::empty())
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(r2.status(), StatusCode::OK);

        // Start session 3 while 2 are active -> 503 Service Unavailable
        let r3 = app
            .clone()
            .oneshot(with_loopback(
                Request::builder()
                    .method("POST")
                    .uri("/media/Videos/mf_h3/hls/start")
                    .body(Body::empty())
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(r3.status(), StatusCode::SERVICE_UNAVAILABLE);

        // Reusing session 1 still succeeds
        let r1_reuse = app
            .oneshot(with_loopback(
                Request::builder()
                    .method("POST")
                    .uri("/media/Videos/mf_h1/hls/start")
                    .body(Body::empty())
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(r1_reuse.status(), StatusCode::OK);

        hls_mgr.shutdown_all().await;
    }

    #[tokio::test]
    async fn hls_master_waits_for_slow_startup_and_fails_fast_on_crash() {
        let dir = tempdir().unwrap();
        let slow_video = dir.path().join("slow.mkv");
        let crash_video = dir.path().join("crash.mkv");
        std::fs::write(&slow_video, b"slow").unwrap();
        std::fs::write(&crash_video, b"crash").unwrap();

        let db = Database::open_in_memory().unwrap();
        seed_media_item(&db, "c_slow", "Slow", "mf_slow", slow_video, 4, 43).await;
        seed_media_item(&db, "c_crash", "Crash", "mf_crash", crash_video, 5, 44).await;

        // Slow startup (>500ms) still becomes ready within the widened polling window.
        let slow_base = tempdir().unwrap();
        let slow_mgr = mock_hls_manager(
            "out=\"\"; for arg in \"$@\"; do out=\"$arg\"; done; sleep 1; printf '#EXTM3U\\n' > \"$out\"; exec sleep 60",
            2,
            slow_base.path(),
        );
        let slow_app = MediaServerEngine::new(MediaServerConfig::default(), db.clone())
            .with_hls_manager(slow_mgr.clone())
            .with_allow_anonymous(true)
            .with_allowed_media_roots(vec![dir.path().to_path_buf()])
            .router();

        let start_slow = slow_app
            .clone()
            .oneshot(with_loopback(
                Request::builder()
                    .method("POST")
                    .uri("/Videos/mf_slow/hls/start")
                    .body(Body::empty())
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(start_slow.status(), StatusCode::OK);

        let master_slow = slow_app
            .oneshot(with_loopback(
                Request::builder()
                    .uri("/Videos/mf_slow/hls/master.m3u8")
                    .body(Body::empty())
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(master_slow.status(), StatusCode::OK);
        let body = axum::body::to_bytes(master_slow.into_body(), 16 * 1024)
            .await
            .unwrap();
        assert!(std::str::from_utf8(&body).unwrap().contains("#EXTM3U"));
        slow_mgr.shutdown_all().await;

        // Immediate child exit breaks out of polling early rather than hanging for 5s.
        let crash_base = tempdir().unwrap();
        let crash_mgr = mock_hls_manager("exit 1", 2, crash_base.path());
        let crash_app = MediaServerEngine::new(MediaServerConfig::default(), db)
            .with_hls_manager(crash_mgr.clone())
            .with_allow_anonymous(true)
            .with_allowed_media_roots(vec![dir.path().to_path_buf()])
            .router();

        let start_crash = crash_app
            .clone()
            .oneshot(with_loopback(
                Request::builder()
                    .method("POST")
                    .uri("/Videos/mf_crash/hls/start")
                    .body(Body::empty())
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(start_crash.status(), StatusCode::OK);

        let t0 = tokio::time::Instant::now();
        let master_crash = crash_app
            .oneshot(with_loopback(
                Request::builder()
                    .uri("/Videos/mf_crash/hls/master.m3u8")
                    .body(Body::empty())
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(master_crash.status(), StatusCode::BAD_GATEWAY);
        let crash_json: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(master_crash.into_body(), 16 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(crash_json["code"], "encoder_failed");
        assert_eq!(crash_json["failure_kind"], "device");
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "expected fast 502 on exited ffmpeg child, took {:?}",
            t0.elapsed()
        );
        crash_mgr.shutdown_all().await;
    }

    #[tokio::test]
    async fn byte_range_edge_cases_follow_rfc9110() {
        assert_eq!(parse_byte_range("bytes=-0", 100), None);
        assert_eq!(parse_byte_range("bytes=-5", 100), Some((95, 99)));
        assert_eq!(
            parse_byte_range("bytes=10-", 10_000_000),
            Some((10, 9_999_999))
        );
        assert_eq!(parse_byte_range("bytes=100-200", 100), None);
        assert_eq!(parse_byte_range("bytes=0-1, 2-3", 100), None);

        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let media_path = dir.path().join("range.mp4");
        tokio::fs::write(&media_path, b"0123456789abcdef")
            .await
            .unwrap();
        seed_media_item(&db, "cat_r", "RangeTest", "mf_rng", media_path, 16, 1).await;

        let srv = MediaServerEngine::new(MediaServerConfig::default(), db)
            .with_allow_anonymous(true)
            .with_allowed_media_roots(vec![dir.path().to_path_buf()]);
        let app = srv.clone().router();

        // Suffix -0 -> 416 with Content-Range: bytes */16 (no integer underflow panic)
        let r_zero = app
            .clone()
            .oneshot(with_loopback(
                Request::builder()
                    .uri("/Videos/mf_rng/stream")
                    .header(header::RANGE, "bytes=-0")
                    .body(Body::empty())
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(r_zero.status(), StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(
            r_zero.headers().get(header::CONTENT_RANGE).unwrap(),
            "bytes */16"
        );

        // Out-of-bounds single range -> 416 with Content-Range: bytes */16
        let r_oob = app
            .clone()
            .oneshot(with_loopback(
                Request::builder()
                    .uri("/Videos/mf_rng/stream")
                    .header(header::RANGE, "bytes=16-20")
                    .body(Body::empty())
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(r_oob.status(), StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(
            r_oob.headers().get(header::CONTENT_RANGE).unwrap(),
            "bytes */16"
        );

        // Multi-range / malformed -> 200 OK per RFC 9110 §14.1.2
        for bad in ["bytes=0-2, 5-7", "bytes=abc-def", "items=0-5", "bytes=10-5"] {
            let r_bad = app
                .clone()
                .oneshot(with_loopback(
                    Request::builder()
                        .uri("/Videos/mf_rng/stream")
                        .header(header::RANGE, bad)
                        .body(Body::empty())
                        .unwrap(),
                ))
                .await
                .unwrap();
            assert_eq!(r_bad.status(), StatusCode::OK, "expected 200 for '{bad}'");
            let body = axum::body::to_bytes(r_bad.into_body(), 1024).await.unwrap();
            assert_eq!(&body[..], b"0123456789abcdef");
        }

        // Open-ended range streams to total_len - 1
        let r_open = app
            .oneshot(with_loopback(
                Request::builder()
                    .uri("/Videos/mf_rng/stream")
                    .header(header::RANGE, "bytes=10-")
                    .body(Body::empty())
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(r_open.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            r_open.headers().get(header::CONTENT_RANGE).unwrap(),
            "bytes 10-15/16"
        );
        let body = axum::body::to_bytes(r_open.into_body(), 1024)
            .await
            .unwrap();
        assert_eq!(&body[..], b"abcdef");
    }

    #[tokio::test]
    async fn jellyfin_compat_routes_return_404_when_disabled() {
        let dir = tempdir().unwrap();
        let video = dir.path().join("gated.mp4");
        std::fs::write(&video, b"0123456789").unwrap();

        let db = Database::open_in_memory().unwrap();
        seed_media_item(&db, "c_gate", "Gated Film", "mf_gate", video, 10, 50).await;

        let cfg = MediaServerConfig {
            enable_jellyfin_compat: false,
            ..Default::default()
        };
        let srv = MediaServerEngine::new(cfg, db)
            .with_allow_anonymous(true)
            .with_allowed_media_roots(vec![dir.path().to_path_buf()]);
        assert!(!srv.status().await.unwrap().jellyfin_compat_enabled);
        let app = srv.router();

        for (method, uri, body) in [
            ("GET", "/System/Info/Public", Body::empty()),
            ("GET", "/Items", Body::empty()),
            ("GET", "/Items/Resume", Body::empty()),
            ("GET", "/Users/alice/Items/Resume", Body::empty()),
            (
                "POST",
                "/Sessions/Playing/Progress",
                Body::from(r#"{"ItemId":"mf_gate","PositionTicks":10000000}"#),
            ),
            ("GET", "/Sessions", Body::empty()),
            ("GET", "/Sessions/monarr-hls-1-1", Body::empty()),
            (
                "POST",
                "/Sessions/monarr-hls-1-1/Playing/Seek",
                Body::from(r#"{"position_secs":10.0}"#),
            ),
            (
                "POST",
                "/Sessions/monarr-hls-1-1/Playing/Stopped",
                Body::empty(),
            ),
        ] {
            let res = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(uri)
                        .header(header::CONTENT_TYPE, "application/json")
                        .header("x-monarr-user", "alice")
                        .body(body)
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                res.status(),
                StatusCode::NOT_FOUND,
                "expected 404 for disabled Jellyfin route {method} {uri}"
            );
        }

        // Core direct-play & native media-info routes remain active.
        let stream_res = app
            .oneshot(with_loopback(
                Request::builder()
                    .uri("/Videos/mf_gate/stream")
                    .body(Body::empty())
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(stream_res.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn strictly_isolates_per_user_playback_sessions_and_stream_state_by_uid() {
        let dir = tempdir().unwrap();
        let hls_base = tempdir().unwrap();

        let v1 = dir.path().join("iso.mkv");
        std::fs::write(&v1, b"video-data").unwrap();
        let db = Database::open_in_memory().unwrap();
        seed_media_item(&db, "c_iso", "Iso Film", "mf_iso", v1, 10, 60).await;

        let hls_mgr = mock_hls_manager(
            "out=\"\"; for arg in \"$@\"; do out=\"$arg\"; done; printf '#EXTM3U\\n' > \"$out\"; exec sleep 60",
            4,
            hls_base.path(),
        );
        let srv = MediaServerEngine::new(MediaServerConfig::default(), db)
            .with_hls_manager(hls_mgr.clone())
            .with_user_token("alice", "alice-tok")
            .with_user_token("bob", "bob-tok")
            .with_allowed_media_roots(vec![dir.path().to_path_buf()]);
        let app = srv.router();

        // Alice starts an HLS playback session (authenticated via MediaBrowser Token= + UserId=)
        let start_a = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/Videos/mf_iso/hls/start")
                    .header(
                        "authorization",
                        r#"MediaBrowser Client="Test", Token="alice-tok", UserId="alice""#,
                    )
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(start_a.status(), StatusCode::OK);
        let start_a_json: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(start_a.into_body(), 16 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        let alice_sid = start_a_json["session_id"].as_str().unwrap().to_string();
        assert_eq!(start_a_json["owner_uid"], "alice");

        // Bob cannot impersonate Alice by pairing Bob's token with x-monarr-user: alice
        let spoof_a = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/hls/sessions")
                    .header("x-emby-token", "bob-tok")
                    .header("x-monarr-user", "alice")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(spoof_a.status(), StatusCode::FORBIDDEN);

        // Bob cannot see Alice's session in /hls/sessions or /Sessions
        let list_bob = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/hls/sessions")
                    .header("x-emby-token", "bob-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(list_bob.status(), StatusCode::OK);
        let list_bob_json: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(list_bob.into_body(), 16 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(list_bob_json["sessions"].as_array().unwrap().len(), 0);

        // Bob cannot inspect, seek, or terminate Alice's session (native or Jellyfin routes)
        for (method, uri, body) in [
            ("GET", format!("/hls/sessions/{alice_sid}"), Body::empty()),
            ("GET", format!("/Sessions/{alice_sid}"), Body::empty()),
            (
                "POST",
                format!("/hls/sessions/{alice_sid}/seek"),
                Body::from(r#"{"position_secs": 30.0}"#),
            ),
            (
                "POST",
                format!("/Sessions/{alice_sid}/Playing/Seek"),
                Body::from(r#"{"position_secs": 30.0}"#),
            ),
            (
                "DELETE",
                format!("/hls/sessions/{alice_sid}"),
                Body::empty(),
            ),
            (
                "POST",
                format!("/hls/sessions/{alice_sid}/stop"),
                Body::empty(),
            ),
            ("DELETE", format!("/Sessions/{alice_sid}"), Body::empty()),
            (
                "POST",
                format!("/Sessions/{alice_sid}/Playing/Stopped"),
                Body::empty(),
            ),
        ] {
            let res = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(&uri)
                        .header("x-emby-token", "bob-tok")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(body)
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                res.status(),
                StatusCode::FORBIDDEN,
                "expected 403 Forbidden for bob accessing alice session via {method} {uri}"
            );
        }

        // Bob cannot stream Alice's HLS playlist without his own session
        let seg_bob = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/Videos/mf_iso/hls/master.m3u8")
                    .header("x-emby-token", "bob-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(seg_bob.status(), StatusCode::NOT_FOUND);

        // Bob cannot inspect Alice's /Users/alice/Items/Resume or ?profile=alice
        let resume_bob_as_alice = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/Users/alice/Items/Resume")
                    .header("x-emby-token", "bob-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resume_bob_as_alice.status(), StatusCode::FORBIDDEN);

        let unauth_resume = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/Users/alice/Items/Resume")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth_resume.status(), StatusCode::UNAUTHORIZED);

        let prog_spoof = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/progress/mf_iso?profile=alice")
                    .header("x-emby-token", "bob-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(prog_spoof.status(), StatusCode::FORBIDDEN);

        // Alice records progress; Bob cannot read or overwrite Alice's progress.
        let alice_prog = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/progress/mf_iso")
                    .header("x-emby-token", "alice-tok")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"position_secs": 25.0, "duration_secs": 120.0}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(alice_prog.status(), StatusCode::OK);

        let bob_prog_write = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/progress/mf_iso")
                    .header("x-emby-token", "bob-tok")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"profile_name": "alice", "position_secs": 99.0, "duration_secs": 120.0}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bob_prog_write.status(), StatusCode::FORBIDDEN);

        let bob_jf_prog_write = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/Sessions/Playing/Progress")
                    .header("x-emby-token", "bob-tok")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"ItemId": "mf_iso", "PositionTicks": 990000000, "ProfileName": "alice"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bob_jf_prog_write.status(), StatusCode::FORBIDDEN);

        let bob_own_prog = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/progress/mf_iso")
                    .header("x-emby-token", "bob-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bob_own_prog.status(), StatusCode::NOT_FOUND);

        // Alice can inspect, seek, and terminate her own session cleanly
        let seek_a = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/hls/sessions/{alice_sid}/seek"))
                    .header("x-emby-token", "alice-tok")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"position_secs": 45.0}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(seek_a.status(), StatusCode::OK);
        let seek_a_json: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(seek_a.into_body(), 16 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        let new_alice_sid = seek_a_json["session_id"].as_str().unwrap().to_string();
        assert_eq!(seek_a_json["position_secs"], 45.0);

        // Bob cannot inspect, seek, or terminate Alice's sought session either.
        for (method, uri, body) in [
            (
                "GET",
                format!("/hls/sessions/{new_alice_sid}"),
                Body::empty(),
            ),
            (
                "POST",
                format!("/hls/sessions/{new_alice_sid}/seek"),
                Body::from(r#"{"position_secs": 60.0}"#),
            ),
            (
                "DELETE",
                format!("/hls/sessions/{new_alice_sid}"),
                Body::empty(),
            ),
        ] {
            let res = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(&uri)
                        .header("x-emby-token", "bob-tok")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(body)
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::FORBIDDEN);
        }

        let term_a = app
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri(format!("/hls/sessions/{new_alice_sid}"))
                    .header("x-emby-token", "alice-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(term_a.status(), StatusCode::OK);

        hls_mgr.shutdown_all().await;
    }

    /// The fake encoder swaps the media path just before it opens its input and
    /// restores it afterwards. Only the verified bytes may reach the viewer.
    #[cfg(unix)]
    #[tokio::test]
    async fn hls_encoder_reads_verified_descriptor_and_releases_revoked_session() {
        let dir = tempdir().unwrap();
        let hls_base = tempdir().unwrap();
        let video = dir.path().join("swap.mkv");
        let bob_video = dir.path().join("bob.mkv");
        let held = dir.path().join("held.mkv");
        let marker = dir.path().join("swapped-once");
        std::fs::write(&video, b"verified-bytes").unwrap();
        std::fs::write(&bob_video, b"bob-verified-bytes").unwrap();
        let db = Database::open_in_memory().unwrap();
        seed_media_item(&db, "c_swap", "Swap", "mf_swap", video.clone(), 14, 70).await;
        seed_media_item(&db, "c_bob", "Bob Film", "mf_bob", bob_video, 18, 71).await;
        let script = format!(
            "out=''; prev=''; input=''; quiet=''; \
             for arg in \"$@\"; do \
               if [ \"$prev\" = -i ]; then input=\"$arg\"; fi; \
               if [ \"$arg\" = -nostdin ]; then quiet=1; fi; \
               prev=\"$arg\"; out=\"$arg\"; \
             done; \
             [ -n \"$quiet\" ] || exit 3; \
             [ \"$input\" = /dev/fd/0 ] || exit 4; \
             seg=\"$(dirname \"$out\")/seg_000.ts\"; \
             if [ ! -e '{marker}' ]; then \
               : > '{marker}'; mv '{video}' '{held}'; printf REPLACED > '{video}'; \
               cat \"$input\" > \"$seg\"; mv '{held}' '{video}'; \
             else cat \"$input\" > \"$seg\"; fi; \
             printf '#EXTM3U\\n#EXTINF:2.0,\\nseg_000.ts\\n' > \"$out\"; exec sleep 60",
            marker = marker.display(),
            video = video.display(),
            held = held.display(),
        );
        let hls_mgr = mock_hls_manager(&script, 2, hls_base.path());
        let srv = MediaServerEngine::new(MediaServerConfig::default(), db)
            .with_hls_manager(hls_mgr.clone())
            .with_user_token("alice", "alice-tok")
            .with_user_token("bob", "bob-tok")
            .with_allowed_media_roots(vec![dir.path().to_path_buf()]);
        let app = srv.router();
        let send = |method: &str, uri: String, token: &str, body: &'static str| {
            app.clone().oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .header("x-emby-token", token)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
        };
        async fn read(response: Response) -> (StatusCode, Vec<u8>) {
            let status = response.status();
            let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
                .await
                .unwrap();
            (status, body.to_vec())
        }
        let master = || "/Videos/mf_swap/hls/master.m3u8".to_string();
        let segment = || "/Videos/mf_swap/hls/seg_000.ts".to_string();

        let start = "/Videos/mf_swap/hls/start".to_string();
        let (status, body) = read(send("POST", start, "alice-tok", "").await.unwrap()).await;
        assert_eq!(status, StatusCode::OK);
        let start: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let sid = start["session_id"].as_str().unwrap().to_string();
        let (status, _) = read(send("GET", master(), "alice-tok", "").await.unwrap()).await;
        assert_eq!(status, StatusCode::OK);
        assert!(marker.exists(), "fixture never swapped the path");
        let (status, body) = read(send("GET", segment(), "alice-tok", "").await.unwrap()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, b"verified-bytes");

        // A second independently authorized viewer runs an active session concurrently.
        let (status, bob_start_body) = read(
            send(
                "POST",
                "/Videos/mf_bob/hls/start".to_string(),
                "bob-tok",
                "",
            )
            .await
            .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let bob_start: serde_json::Value = serde_json::from_slice(&bob_start_body).unwrap();
        let bob_sid = bob_start["session_id"].as_str().unwrap().to_string();
        assert_ne!(bob_sid, sid);
        let (status, _) = read(
            send(
                "GET",
                "/Videos/mf_bob/hls/master.m3u8".to_string(),
                "bob-tok",
                "",
            )
            .await
            .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, bob_seg) = read(
            send(
                "GET",
                "/Videos/mf_bob/hls/seg_000.ts".to_string(),
                "bob-tok",
                "",
            )
            .await
            .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(bob_seg, b"bob-verified-bytes");

        // A second user can neither move the session nor read its output or progress.
        let seek_uri = format!("/hls/sessions/{sid}/seek");
        let seek_body = r#"{"position_secs": 30.0}"#;
        let (status, _) = read(
            send("POST", seek_uri.clone(), "bob-tok", seek_body)
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, body) = read(send("GET", segment(), "bob-tok", "").await.unwrap()).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(!String::from_utf8_lossy(&body).contains("verified"));

        let (status, _) = read(
            send(
                "POST",
                "/progress/mf_swap".to_string(),
                "alice-tok",
                r#"{"position_secs": 12.0, "duration_secs": 60.0}"#,
            )
            .await
            .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = read(
            send(
                "POST",
                "/progress/mf_swap".to_string(),
                "bob-tok",
                r#"{"profile_name": "alice", "position_secs": 55.0, "duration_secs": 60.0}"#,
            )
            .await
            .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) = read(
            send(
                "GET",
                "/progress/mf_swap?profile=alice".to_string(),
                "bob-tok",
                "",
            )
            .await
            .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        let (status, body) = read(
            send("POST", seek_uri, "alice-tok", seek_body)
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let sought: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(sought["position_secs"], 30.0);
        assert!(sought.get("revision").is_none());
        let sought_sid = sought["session_id"].as_str().unwrap().to_string();
        assert_ne!(sought_sid, sid);
        for (method, uri, req_body) in [
            ("GET", format!("/hls/sessions/{sid}"), ""),
            ("POST", format!("/hls/sessions/{sid}/seek"), seek_body),
        ] {
            let (status, _) = read(send(method, uri, "alice-tok", req_body).await.unwrap()).await;
            assert_eq!(status, StatusCode::NOT_FOUND);
        }
        let (status, _) = read(
            send("GET", format!("/hls/sessions/{sought_sid}"), "bob-tok", "")
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) = read(send("GET", master(), "alice-tok", "").await.unwrap()).await;
        assert_eq!(status, StatusCode::OK);
        let (status, body) = read(send("GET", segment(), "alice-tok", "").await.unwrap()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, b"verified-bytes");

        // Revoke access after the seek. The next request releases only Alice's encoder.
        std::fs::rename(&video, &held).unwrap();
        std::fs::write(&video, b"REPLACEMENT!!!").unwrap();
        let assert_no_private_leak = |body: &[u8]| {
            let text = String::from_utf8_lossy(body);
            for private in ["verified", "REPLACEMENT", "swap.mkv", "#EXTM3U", "mf_swap"] {
                assert!(!text.contains(private), "denial leaked {private}");
            }
        };
        for (method, uri, req_body) in [
            ("GET", format!("/hls/sessions/{sought_sid}"), ""),
            ("GET", master(), ""),
            ("GET", segment(), ""),
            (
                "POST",
                format!("/hls/sessions/{sought_sid}/seek"),
                seek_body,
            ),
            ("GET", "/progress/mf_swap".to_string(), ""),
            (
                "POST",
                "/progress/mf_swap".to_string(),
                r#"{"position_secs": 40.0, "duration_secs": 60.0}"#,
            ),
        ] {
            let (status, body) =
                read(send(method, uri, "alice-tok", req_body).await.unwrap()).await;
            assert_eq!(status, StatusCode::NOT_FOUND);
            assert_no_private_leak(&body);
        }
        let (status, list_alice_body) = read(
            send("GET", "/hls/sessions".to_string(), "alice-tok", "")
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let list_alice: serde_json::Value = serde_json::from_slice(&list_alice_body).unwrap();
        assert!(list_alice["sessions"].as_array().unwrap().is_empty());
        let (status, resume_alice_body) = read(
            send("GET", "/Items/Resume".to_string(), "alice-tok", "")
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_no_private_leak(&resume_alice_body);
        let resume_alice: serde_json::Value = serde_json::from_slice(&resume_alice_body).unwrap();
        assert_eq!(resume_alice["TotalRecordCount"], 0);

        // Grant loss drained only Alice's session; Bob's independent session stays live.
        assert!(hls_mgr.list_sessions_for_user("alice").await.is_empty());
        assert_eq!(hls_mgr.list_sessions_for_user("bob").await.len(), 1);
        assert_eq!(std::fs::read_dir(hls_base.path()).unwrap().count(), 1);
        let (status, _) = read(
            send("GET", format!("/hls/sessions/{bob_sid}"), "bob-tok", "")
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, bob_seg) = read(
            send(
                "GET",
                "/Videos/mf_bob/hls/seg_000.ts".to_string(),
                "bob-tok",
                "",
            )
            .await
            .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(bob_seg, b"bob-verified-bytes");
        let (status, bob_seek_body) = read(
            send(
                "POST",
                format!("/hls/sessions/{bob_sid}/seek"),
                "bob-tok",
                r#"{"position_secs": 15.0}"#,
            )
            .await
            .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let bob_sought: serde_json::Value = serde_json::from_slice(&bob_seek_body).unwrap();
        assert_eq!(bob_sought["position_secs"], 15.0);

        hls_mgr.shutdown_all().await;
        assert_eq!(std::fs::read_dir(hls_base.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn enforces_auth_on_stream_subtitles_and_items_when_tokens_configured() {
        let dir = tempdir().unwrap();
        let video = dir.path().join("auth_movie.mp4");
        let sub = dir.path().join("auth_movie.en.srt");
        std::fs::write(&video, b"0123456789").unwrap();
        std::fs::write(&sub, "1\n00:00:01,000 --> 00:00:02,000\nHello\n").unwrap();

        let db = Database::open_in_memory().unwrap();
        seed_media_item(&db, "c_auth", "Auth Movie", "mf_auth", video, 10, 77).await;

        let srv = MediaServerEngine::new(MediaServerConfig::default(), db)
            .with_auth_token("shared-secret")
            .with_allowed_media_roots(vec![dir.path().to_path_buf()]);
        let app = srv.router();

        for uri in [
            "/Videos/mf_auth/stream",
            "/stream/mf_auth",
            "/Videos/mf_auth/subtitles",
            "/Videos/mf_auth/subtitles/0",
            "/Items",
        ] {
            let unauth = app
                .clone()
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(
                unauth.status(),
                StatusCode::UNAUTHORIZED,
                "expected 401 for {uri}"
            );

            let forged_header = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(uri)
                        .header("x-monarr-user", "admin")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                forged_header.status(),
                StatusCode::UNAUTHORIZED,
                "expected 401 when forging user header without token for {uri}"
            );

            let ok = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(uri)
                        .header("x-emby-token", "shared-secret")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                ok.status(),
                StatusCode::OK,
                "expected 200 with valid token for {uri}"
            );
        }
    }

    #[tokio::test]
    async fn notify_external_refresh_rejects_ssrf_targets_and_dlna_reports_unsupported() {
        use monarr_core::config::ExternalMediaWebhook;

        let db = Database::open_in_memory().unwrap();
        let cfg = MediaServerConfig {
            enable_dlna: true,
            external_webhooks: vec![
                ExternalMediaWebhook {
                    name: "aws-meta".into(),
                    kind: "jellyfin".into(),
                    url: "http://169.254.169.254/latest/meta-data/".into(),
                    token: None,
                },
                ExternalMediaWebhook {
                    name: "local-file".into(),
                    kind: "plex".into(),
                    url: "file:///etc/passwd".into(),
                    token: None,
                },
                ExternalMediaWebhook {
                    name: "bad-url".into(),
                    kind: "jellyfin".into(),
                    url: "not a valid url".into(),
                    token: None,
                },
            ],
            ..Default::default()
        };
        let srv = MediaServerEngine::new(cfg, db);
        let st = srv.status().await.unwrap();
        assert!(st.dlna_enabled);
        assert!(!st.dlna_supported);

        let outcomes = srv.notify_external_refresh().await;
        assert_eq!(outcomes.len(), 3);
        for (name, res) in outcomes {
            assert!(
                res.is_err(),
                "expected SSRF rejection for {name}, got {res:?}"
            );
        }
    }

    #[tokio::test]
    async fn fails_closed_when_auth_tokens_empty_and_guards_non_loopback_peers() {
        let dir = tempdir().unwrap();
        let video = dir.path().join("private.mp4");
        std::fs::write(&video, b"secret-bytes").unwrap();
        let db = Database::open_in_memory().unwrap();
        seed_media_item(&db, "c_fc", "FailClosed", "mf_fc", video, 12, 88).await;

        // Default MediaServerEngine with empty auth_tokens MUST fail closed (401) everywhere
        // except /System/Info/Public.
        let closed = MediaServerEngine::new(MediaServerConfig::default(), db.clone());
        let closed_app = closed.router();

        let pub_res = closed_app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/System/Info/Public")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(pub_res.status(), StatusCode::OK);

        for uri in [
            "/Items",
            "/Videos/mf_fc/stream",
            "/Videos/mf_fc/subtitles",
            "/hls/sessions",
        ] {
            let mut req_remote = Request::builder().uri(uri).body(Body::empty()).unwrap();
            req_remote
                .extensions_mut()
                .insert(ConnectInfo(SocketAddr::from(([192, 168, 1, 44], 5000))));
            assert_eq!(
                closed_app
                    .clone()
                    .oneshot(req_remote)
                    .await
                    .unwrap()
                    .status(),
                StatusCode::UNAUTHORIZED,
                "default fail-closed must reject non-loopback {uri}"
            );

            let mut req_loopback = Request::builder().uri(uri).body(Body::empty()).unwrap();
            req_loopback
                .extensions_mut()
                .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 5000))));
            assert_eq!(
                closed_app
                    .clone()
                    .oneshot(req_loopback)
                    .await
                    .unwrap()
                    .status(),
                StatusCode::UNAUTHORIZED,
                "default fail-closed must reject even loopback {uri} when allow_anonymous=false"
            );
        }

        // With allow_anonymous(true), direct loopback succeeds while non-loopback, missing
        // ConnectInfo, or proxy-forwarded requests still fail closed with 401!
        let anon = MediaServerEngine::new(MediaServerConfig::default(), db)
            .with_allow_anonymous(true)
            .with_allowed_media_roots(vec![dir.path().to_path_buf()]);
        let anon_app = anon.router();

        // Missing ConnectInfo (peer_ip == None) must fail closed even when allow_anonymous=true.
        let missing_peer = Request::builder()
            .uri("/Videos/mf_fc/stream")
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            anon_app
                .clone()
                .oneshot(missing_peer)
                .await
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED
        );

        let mut remote = Request::builder()
            .uri("/Videos/mf_fc/stream")
            .body(Body::empty())
            .unwrap();
        remote
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([192, 168, 1, 44], 5000))));
        assert_eq!(
            anon_app.clone().oneshot(remote).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );

        let mut proxied_loopback = Request::builder()
            .uri("/Videos/mf_fc/stream")
            .header("x-forwarded-for", "127.0.0.1")
            .body(Body::empty())
            .unwrap();
        proxied_loopback
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 5000))));
        assert_eq!(
            anon_app
                .clone()
                .oneshot(proxied_loopback)
                .await
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED
        );

        let mut ok_loopback = Request::builder()
            .uri("/Videos/mf_fc/stream")
            .body(Body::empty())
            .unwrap();
        ok_loopback
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 5000))));
        assert_eq!(
            anon_app.oneshot(ok_loopback).await.unwrap().status(),
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn allowed_media_roots_confines_file_opens_and_blocks_symlink_escape() {
        let allowed_root = tempdir().unwrap();
        let outside_dir = tempdir().unwrap();

        let good_file = allowed_root.path().join("movie.mp4");
        let outside_file = outside_dir.path().join("secret.txt");
        let symlink_escape = allowed_root.path().join("escape.mp4");
        std::fs::write(&good_file, b"ok-movie").unwrap();
        std::fs::write(&outside_file, b"top-secret").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside_file, &symlink_escape).unwrap();

        let db = Database::open_in_memory().unwrap();
        seed_media_item(&db, "c_ok", "Ok", "mf_ok", good_file, 8, 91).await;
        seed_media_item(&db, "c_out", "Out", "mf_out", outside_file, 10, 92).await;
        seed_media_item(&db, "c_sym", "Sym", "mf_sym", symlink_escape, 10, 93).await;

        let srv = MediaServerEngine::new(MediaServerConfig::default(), db)
            .with_auth_token("tok")
            .with_allowed_media_roots(vec![allowed_root.path().to_path_buf()]);
        let app = srv.router();

        let ok = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/Videos/mf_ok/stream")
                    .header("x-emby-token", "tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok.status(), StatusCode::OK);

        let denied_out = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/Videos/mf_out/stream")
                    .header("x-emby-token", "tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(denied_out.status(), StatusCode::FORBIDDEN);

        #[cfg(unix)]
        {
            let denied_sym = app
                .oneshot(
                    Request::builder()
                        .uri("/Videos/mf_sym/stream")
                        .header("x-emby-token", "tok")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(denied_sym.status(), StatusCode::FORBIDDEN);
        }
    }

    #[tokio::test]
    async fn fails_closed_when_allowed_media_roots_empty() {
        let dir = tempdir().unwrap();
        let video = dir.path().join("unconfined.mp4");
        std::fs::write(&video, b"bytes").unwrap();
        let db = Database::open_in_memory().unwrap();
        seed_media_item(&db, "c_emp", "EmptyRoots", "mf_emp", video, 5, 94).await;

        let srv = MediaServerEngine::new(MediaServerConfig::default(), db).with_auth_token("tok");
        let app = srv.router();

        for uri in [
            "/Videos/mf_emp/stream",
            "/Videos/mf_emp/subtitles",
            "/Videos/mf_emp/media-info",
        ] {
            let res = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(uri)
                        .header("x-emby-token", "tok")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                res.status(),
                StatusCode::FORBIDDEN,
                "expected 403 fail-closed when allowed_media_roots is empty for {uri}"
            );
        }
    }

    #[tokio::test]
    async fn not_found_responses_do_not_leak_server_filesystem_paths() {
        let dir = tempdir().unwrap();
        let missing_video = dir.path().join("secret-sentinel-filename-999.mp4");
        let db = Database::open_in_memory().unwrap();
        seed_media_item(
            &db,
            "c_miss",
            "Missing",
            "mf_miss",
            missing_video.clone(),
            10,
            95,
        )
        .await;

        let srv = MediaServerEngine::new(MediaServerConfig::default(), db)
            .with_auth_token("tok")
            .with_allowed_media_roots(vec![dir.path().to_path_buf()]);
        let app = srv.router();

        let res = app
            .oneshot(
                Request::builder()
                    .uri("/Videos/mf_miss/stream")
                    .header("x-emby-token", "tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
        let body = axum::body::to_bytes(res.into_body(), 4096).await.unwrap();
        let text = String::from_utf8_lossy(&body);
        assert!(
            !text.contains("secret-sentinel-filename-999")
                && !text.contains(&dir.path().to_string_lossy().to_string()),
            "404 body leaked server path: {text}"
        );

        let err = serve_range_file(&missing_video, None).await.unwrap_err();
        assert!(
            !err.to_string().contains("secret-sentinel-filename-999"),
            "serve_range_file error leaked server path: {err}"
        );
    }

    #[tokio::test]
    async fn update_progress_rejects_negative_and_non_finite_values() {
        assert!(validate_progress_secs(f64::NAN, 100.0).is_err());
        assert!(validate_progress_secs(10.0, f64::INFINITY).is_err());
        assert!(validate_progress_secs(f64::NEG_INFINITY, 100.0).is_err());
        assert!(validate_progress_secs(-1.0, 100.0).is_err());
        assert!(validate_progress_secs(10.0, -5.0).is_err());
        assert!(validate_progress_secs(0.0, 0.0).is_ok());

        let db = Database::open_in_memory().unwrap();
        let srv = MediaServerEngine::new(MediaServerConfig::default(), db).with_auth_token("tok");
        let app = srv.router();

        for payload in [
            r#"{"position_secs": -1.5, "duration_secs": 100.0}"#,
            r#"{"position_secs": 10.0, "duration_secs": -100.0}"#,
        ] {
            let res = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/progress/mf1")
                        .header("x-emby-token", "tok")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(payload))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        }
    }

    #[tokio::test]
    async fn progress_and_resume_enforce_allowed_roots_and_player_ownership() {
        let allowed_dir = tempdir().unwrap();
        let denied_dir = tempdir().unwrap();
        let allowed_video = allowed_dir.path().join("allowed-sentinel.mp4");
        let denied_video = denied_dir.path().join("secret-outside-sentinel.mp4");
        std::fs::write(&allowed_video, b"allowed").unwrap();
        std::fs::write(&denied_video, b"outside").unwrap();

        let db = Database::open_in_memory().unwrap();
        seed_media_item(
            &db,
            "c_allow",
            "Allowed Movie",
            "mf_allow",
            allowed_video.clone(),
            7,
            101,
        )
        .await;
        seed_media_item(
            &db,
            "c_deny",
            "Secret Outside Movie",
            "mf_deny",
            denied_video,
            7,
            102,
        )
        .await;

        // Default empty allowed_media_roots fails closed on progress reads and writes with zero write.
        let empty_roots_app = MediaServerEngine::new(MediaServerConfig::default(), db.clone())
            .with_user_token("alice", "alice-tok")
            .router();
        for (method, uri, body) in [
            (
                "POST",
                "/progress/mf_allow",
                Body::from(r#"{"position_secs": 10.0, "duration_secs": 100.0}"#),
            ),
            (
                "POST",
                "/Sessions/Playing/Progress",
                Body::from(
                    r#"{"ItemId": "mf_allow", "PositionTicks": 100000000, "RunTimeTicks": 1000000000}"#,
                ),
            ),
            ("GET", "/progress/mf_allow", Body::empty()),
        ] {
            let res = empty_roots_app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(uri)
                        .header("x-emby-token", "alice-tok")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(body)
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::FORBIDDEN);
        }
        assert!(db
            .get_watch_progress("mf_allow", "alice")
            .await
            .unwrap()
            .is_none());

        let app = MediaServerEngine::new(MediaServerConfig::default(), db.clone())
            .with_user_token("alice", "alice-tok")
            .with_user_token("bob", "bob-tok")
            .with_allowed_media_roots(vec![allowed_dir.path().to_path_buf()])
            .router();

        // Outside-root media denies progress writes with zero DB mutation.
        for (uri, body) in [
            (
                "/progress/mf_deny",
                r#"{"position_secs": 20.0, "duration_secs": 100.0}"#,
            ),
            (
                "/Sessions/Playing/Progress",
                r#"{"ItemId": "mf_deny", "PositionTicks": 200000000, "RunTimeTicks": 1000000000}"#,
            ),
        ] {
            let res = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(uri)
                        .header("x-emby-token", "alice-tok")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::FORBIDDEN);
        }
        assert!(db
            .get_watch_progress("mf_deny", "alice")
            .await
            .unwrap()
            .is_none());

        // Pre-existing progress for an inaccessible root must stay hidden from reads and resume listings.
        db.upsert_watch_progress(&WatchProgressRow {
            media_file_id: "mf_deny".into(),
            profile_name: "alice".into(),
            position_secs: 42.0,
            duration_secs: 120.0,
            completed: false,
            updated_at: Utc::now(),
        })
        .await
        .unwrap();

        let deny_read = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/progress/mf_deny")
                    .header("x-emby-token", "alice-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(deny_read.status(), StatusCode::FORBIDDEN);
        let deny_read_body = axum::body::to_bytes(deny_read.into_body(), 16 * 1024)
            .await
            .unwrap();
        let deny_read_text = String::from_utf8_lossy(&deny_read_body);
        assert!(!deny_read_text.contains("42"));
        assert!(!deny_read_text.contains("mf_deny"));
        assert!(!deny_read_text.contains("secret-outside-sentinel"));

        let allow_write = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/progress/mf_allow")
                    .header("x-emby-token", "alice-tok")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"position_secs": 15.0, "duration_secs": 100.0}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(allow_write.status(), StatusCode::OK);

        for resume_uri in ["/resume", "/Items/Resume", "/Users/alice/Items/Resume"] {
            let resume = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(resume_uri)
                        .header("x-emby-token", "alice-tok")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resume.status(), StatusCode::OK);
            let bytes = axum::body::to_bytes(resume.into_body(), 16 * 1024)
                .await
                .unwrap();
            let text = String::from_utf8_lossy(&bytes);
            assert!(!text.contains("mf_deny"));
            assert!(!text.contains("Secret Outside Movie"));
            assert!(!text.contains("secret-outside-sentinel"));
            let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(json["TotalRecordCount"], 1);
            assert_eq!(json["Items"][0]["Id"], "mf_allow");
        }

        // Cross-user progress reads, writes, and resume listings must be denied with zero write.
        for (method, uri, body) in [
            ("GET", "/progress/mf_allow?profile=alice", Body::empty()),
            (
                "POST",
                "/progress/mf_allow",
                Body::from(
                    r#"{"profile_name": "alice", "position_secs": 88.0, "duration_secs": 100.0}"#,
                ),
            ),
            (
                "POST",
                "/Sessions/Playing/Progress",
                Body::from(
                    r#"{"ItemId": "mf_allow", "PositionTicks": 880000000, "ProfileName": "alice"}"#,
                ),
            ),
            ("GET", "/Items/Resume?profile=alice", Body::empty()),
            ("GET", "/Users/alice/Items/Resume", Body::empty()),
        ] {
            let res = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(uri)
                        .header("x-emby-token", "bob-tok")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(body)
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::FORBIDDEN);
        }

        let alice_saved = db
            .get_watch_progress("mf_allow", "alice")
            .await
            .unwrap()
            .unwrap();
        assert!((alice_saved.position_secs - 15.0).abs() < 1e-6);

        let bob_resume = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/Items/Resume")
                    .header("x-emby-token", "bob-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bob_resume.status(), StatusCode::OK);
        let bob_resume_json: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(bob_resume.into_body(), 16 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(bob_resume_json["TotalRecordCount"], 0);

        // Replacing the file on disk revokes progress access and hides it from resume listings.
        std::fs::write(&allowed_video, b"replaced-bytes").unwrap();
        for (method, uri, body) in [
            ("GET", "/progress/mf_allow", Body::empty()),
            (
                "POST",
                "/progress/mf_allow",
                Body::from(r#"{"position_secs": 55.0, "duration_secs": 100.0}"#),
            ),
            (
                "POST",
                "/Sessions/Playing/Progress",
                Body::from(r#"{"ItemId": "mf_allow", "PositionTicks": 550000000}"#),
            ),
        ] {
            let res = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(uri)
                        .header("x-emby-token", "alice-tok")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(body)
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::NOT_FOUND);
        }
        assert!(db
            .get_watch_progress("mf_allow", "alice")
            .await
            .unwrap()
            .is_none());
        // A held file hides progress. Inspect the stored value independently
        // to prove that neither rejected write changed the prior position.
        let saved: f64 = db.with_conn(|conn| {
            conn.query_row(
                "SELECT position_secs FROM watch_progress WHERE media_file_id='mf_allow' AND profile_name='alice'",
                [], |r| r.get(0),
            ).map_err(|e| MonarrError::Database(e.to_string()))
        }).await.unwrap();
        assert!((saved - 15.0).abs() < 1e-6);

        let resume_after_revoke = app
            .oneshot(
                Request::builder()
                    .uri("/Items/Resume")
                    .header("x-emby-token", "alice-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resume_after_revoke.status(), StatusCode::OK);
        let resume_after_revoke_json: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(resume_after_revoke.into_body(), 16 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(resume_after_revoke_json["TotalRecordCount"], 0);
    }

    #[test]
    fn vaapi_device_is_configurable_and_rejects_unsafe_paths() {
        assert_eq!(
            validate_vaapi_device("/dev/dri/renderD129").unwrap(),
            "/dev/dri/renderD129"
        );
        for bad in [
            "",
            "/etc/passwd",
            "/dev/dri/..",
            "/dev/dri/../tty0",
            "/dev/dri/sub/renderD128",
            "/dev/dri/renderD128\0",
            "/dev/dri/render D128",
        ] {
            assert!(
                validate_vaapi_device(bad).is_err(),
                "expected rejection for '{bad}'"
            );
        }

        let db = Database::open_in_memory().unwrap();
        let srv = MediaServerEngine::new(
            MediaServerConfig {
                hw_accel: HwAccelMode::Vaapi,
                ..Default::default()
            },
            db,
        )
        .with_vaapi_device("/dev/dri/renderD129")
        .with_vaapi_device("/etc/passwd");
        assert_eq!(srv.vaapi_device(), "/dev/dri/renderD129");
        let args =
            srv.build_hls_transcode_args(&PathBuf::from("in.mkv"), &PathBuf::from("out.m3u8"));
        assert!(args
            .windows(2)
            .any(|w| w == ["-init_hw_device", "vaapi=va:/dev/dri/renderD129"]));
        assert!(args.windows(2).any(|w| w == ["-filter_hw_device", "va"]));
        assert!(!args.iter().any(|a| a.contains("/etc/passwd")));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn p13a_restricted_denial_matrix_blocks_guessed_cached_and_revoked_access() {
        let dir = tempdir().unwrap();
        let hls_base = tempdir().unwrap();

        let norm_dir = dir.path().join("normal");
        let restr_dir = dir.path().join("restricted");
        let rev_dir = dir.path().join("revoked");
        std::fs::create_dir_all(&norm_dir).unwrap();
        std::fs::create_dir_all(&restr_dir).unwrap();
        std::fs::create_dir_all(&rev_dir).unwrap();

        let norm_video = norm_dir.join("normal-public.mkv");
        let norm_sub = norm_dir.join("normal-public.en.srt");
        let restr_video = restr_dir.join("restricted-sentinel.mkv");
        let restr_sub = restr_dir.join("restricted-sentinel.en.srt");
        let rev_video = rev_dir.join("revoked-sentinel.mkv");
        let rev_sub = rev_dir.join("revoked-sentinel.en.srt");

        std::fs::write(&norm_video, b"normal-verified-bytes").unwrap();
        std::fs::write(&norm_sub, "1\n00:00:01,000 --> 00:00:02,000\nNormal Sub\n").unwrap();
        std::fs::write(&restr_video, b"restricted-secret-bytes").unwrap();
        std::fs::write(
            &restr_sub,
            "1\n00:00:01,000 --> 00:00:02,000\nRestricted Sub\n",
        )
        .unwrap();
        std::fs::write(&rev_video, b"revoked-secret-bytes").unwrap();
        std::fs::write(&rev_sub, "1\n00:00:01,000 --> 00:00:02,000\nRevoked Sub\n").unwrap();

        let db = Database::open_in_memory().unwrap();
        seed_media_item(
            &db,
            "c_norm",
            "Normal Public Film",
            "mf_norm",
            norm_video.clone(),
            21,
            201,
        )
        .await;
        seed_media_item(
            &db,
            "c_rev",
            "Revoked Transition Film",
            "mf_rev",
            rev_video.clone(),
            20,
            202,
        )
        .await;

        // Seed an inert synthetic restricted ('adult') catalog + verified file + stored progress.
        let restr_meta = std::fs::metadata(&restr_video).unwrap();
        let restr_entry = MediaFileEntry {
            id: "mf_restr".into(),
            catalog_item_id: "c_restr".into(),
            path: restr_video.clone(),
            size_bytes: restr_meta.len(),
            dev: {
                use std::os::unix::fs::MetadataExt;
                restr_meta.dev()
            },
            ino: {
                use std::os::unix::fs::MetadataExt;
                restr_meta.ino()
            },
            quality_label: "1080p".into(),
            score: 1000,
            source_info_hash: None,
            imported_at: Utc::now(),
        };
        let restr_rev = Database::capture_media_revision(&restr_entry)
            .await
            .unwrap();
        let restr_root = restr_dir.to_string_lossy().into_owned();
        let restr_path_s = restr_video.to_string_lossy().into_owned();
        let now_s = Utc::now().to_rfc3339();
        db.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO catalog_items (id, kind, title, year, external_id, monitored, quality_profile, root_path, status, metadata_json, created_at, updated_at)
                 VALUES ('c_restr', 'adult', 'Private Restricted Sentinel', 2025, NULL, 1, 'default', ?1, 'available', '{}', ?2, ?2)",
                monarr_db::rusqlite::params![restr_root, now_s],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            conn.execute(
                "INSERT INTO media_files (id, catalog_item_id, path, size_bytes, dev, ino, quality_label, score, source_info_hash, imported_at, superseded)
                 VALUES ('mf_restr', 'c_restr', ?1, ?2, ?3, ?4, '1080p', 1000, NULL, ?5, 0)",
                monarr_db::rusqlite::params![
                    restr_path_s,
                    restr_entry.size_bytes as i64,
                    restr_entry.dev as i64,
                    restr_entry.ino as i64,
                    now_s,
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            restr_rev.record(conn, "mf_restr")?;
            conn.execute(
                "INSERT INTO watch_progress (media_file_id, profile_name, position_secs, duration_secs, completed, updated_at)
                 VALUES ('mf_restr', 'alice', 33.0, 120.0, 0, ?1)",
                monarr_db::rusqlite::params![now_s],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        let hls_mgr = mock_hls_manager(
            "out=''; prev=''; input=''; \
             for arg in \"$@\"; do \
               if [ \"$prev\" = -i ]; then input=\"$arg\"; fi; \
               prev=\"$arg\"; out=\"$arg\"; \
             done; \
             [ \"$input\" = /dev/fd/0 ] || exit 4; \
             seg=\"$(dirname \"$out\")/seg_000.ts\"; \
             cat \"$input\" > \"$seg\"; \
             printf '#EXTM3U\\n#EXTINF:2.0,\\nseg_000.ts\\n' > \"$out\"; \
             exec sleep 60",
            2,
            hls_base.path(),
        );
        let srv = MediaServerEngine::new(MediaServerConfig::default(), db.clone())
            .with_hls_manager(hls_mgr.clone())
            .with_user_token("alice", "alice-tok")
            .with_allowed_media_roots(vec![dir.path().to_path_buf()]);
        let app = srv.router();

        let send = |method: &str, uri: String, body: &'static str| {
            app.clone().oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .header("x-emby-token", "alice-tok")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
        };
        async fn read(response: Response) -> (StatusCode, Vec<u8>) {
            let status = response.status();
            let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
                .await
                .unwrap();
            (status, body.to_vec())
        }
        let assert_no_restricted_leak = |body: &[u8]| {
            let text = String::from_utf8_lossy(body);
            for secret in [
                "Private Restricted Sentinel",
                "restricted-sentinel",
                "restricted-secret-bytes",
                "Restricted Sub",
                "mf_restr",
                "#EXTM3U",
            ] {
                assert!(!text.contains(secret), "response leaked {secret}: {text}");
            }
        };
        let assert_no_private_leak = |body: &[u8]| {
            assert_no_restricted_leak(body);
            let text = String::from_utf8_lossy(body);
            for secret in [
                "Revoked Transition Film",
                "revoked-sentinel",
                "revoked-secret-bytes",
                "Revoked Sub",
                "mf_rev",
            ] {
                assert!(!text.contains(secret), "response leaked {secret}: {text}");
            }
        };

        // 1. Direct guessed-ID denial for restricted record across playback, HLS, subtitles,
        //    metadata, and progress routes.
        for (method, uri, req_body) in [
            ("GET", "/Videos/mf_restr/stream", ""),
            ("GET", "/stream/mf_restr", ""),
            ("GET", "/Videos/mf_restr/media-info", ""),
            ("GET", "/Videos/mf_restr/subtitles", ""),
            ("GET", "/Videos/mf_restr/subtitles/0", ""),
            ("POST", "/Videos/mf_restr/hls/start", ""),
            ("GET", "/Videos/mf_restr/hls/master.m3u8", ""),
            ("GET", "/progress/mf_restr", ""),
            (
                "POST",
                "/progress/mf_restr",
                r#"{"position_secs": 77.0, "duration_secs": 120.0}"#,
            ),
            (
                "POST",
                "/Sessions/Playing/Progress",
                r#"{"ItemId": "mf_restr", "PositionTicks": 770000000}"#,
            ),
        ] {
            let (status, body) = read(send(method, uri.to_string(), req_body).await.unwrap()).await;
            assert_eq!(
                status,
                StatusCode::NOT_FOUND,
                "expected 404 for {method} {uri}"
            );
            assert_no_restricted_leak(&body);
        }

        // Listings and resume endpoints must omit restricted records and stored progress.
        for list_uri in [
            "/Items",
            "/Items?kind=adult",
            "/Items/Resume",
            "/Users/alice/Items/Resume",
        ] {
            let (status, body) = read(send("GET", list_uri.to_string(), "").await.unwrap()).await;
            assert_eq!(status, StatusCode::OK);
            assert_no_restricted_leak(&body);
        }

        // Stored restricted progress must remain unmutated.
        let restr_pos: f64 = db
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT position_secs FROM watch_progress WHERE media_file_id='mf_restr' AND profile_name='alice'",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .unwrap();
        assert!((restr_pos - 33.0).abs() < 1e-6);

        // 2. Cached/active HLS session + progress on a normal item, then revoke to restricted.
        let (status, rev_start_body) = read(
            send("POST", "/Videos/mf_rev/hls/start".to_string(), "")
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let rev_start: serde_json::Value = serde_json::from_slice(&rev_start_body).unwrap();
        let rev_sid = rev_start["session_id"].as_str().unwrap().to_string();

        let (status, _) = read(
            send("GET", "/Videos/mf_rev/hls/master.m3u8".to_string(), "")
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = read(
            send(
                "POST",
                "/progress/mf_rev".to_string(),
                r#"{"position_secs": 12.0, "duration_secs": 120.0}"#,
            )
            .await
            .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        // Transition c_rev to restricted ('adult'), revoking grant on the cached session.
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE catalog_items SET kind = 'adult' WHERE id = 'c_rev'",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        for (method, uri, req_body) in [
            ("GET", format!("/hls/sessions/{rev_sid}"), ""),
            ("GET", format!("/Sessions/{rev_sid}"), ""),
            (
                "POST",
                format!("/hls/sessions/{rev_sid}/seek"),
                r#"{"position_secs": 20.0}"#,
            ),
            (
                "POST",
                format!("/Sessions/{rev_sid}/Playing/Seek"),
                r#"{"position_secs": 20.0}"#,
            ),
            ("GET", "/Videos/mf_rev/hls/master.m3u8".to_string(), ""),
            ("GET", "/Videos/mf_rev/hls/seg_000.ts".to_string(), ""),
            ("GET", "/Videos/mf_rev/stream".to_string(), ""),
            ("GET", "/Videos/mf_rev/media-info".to_string(), ""),
            ("GET", "/Videos/mf_rev/subtitles".to_string(), ""),
            ("GET", "/Videos/mf_rev/subtitles/0".to_string(), ""),
            ("GET", "/progress/mf_rev".to_string(), ""),
            (
                "POST",
                "/progress/mf_rev".to_string(),
                r#"{"position_secs": 88.0, "duration_secs": 120.0}"#,
            ),
            (
                "POST",
                "/Sessions/Playing/Progress".to_string(),
                r#"{"ItemId": "mf_rev", "PositionTicks": 880000000}"#,
            ),
        ] {
            let (status, body) = read(send(method, uri.clone(), req_body).await.unwrap()).await;
            assert_eq!(
                status,
                StatusCode::NOT_FOUND,
                "expected 404 after revocation for {method} {uri}"
            );
            assert_no_private_leak(&body);
        }

        let rev_pos: f64 = db
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT position_secs FROM watch_progress WHERE media_file_id='mf_rev' AND profile_name='alice'",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .unwrap();
        assert!((rev_pos - 12.0).abs() < 1e-6);

        for sess_uri in ["/hls/sessions", "/Sessions"] {
            let (status, body) = read(send("GET", sess_uri.to_string(), "").await.unwrap()).await;
            assert_eq!(status, StatusCode::OK);
            assert_no_private_leak(&body);
            let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert!(json["sessions"].as_array().unwrap().is_empty());
        }

        // 3. Authorized normal item control remains unaffected.
        let (status, items_body) = read(send("GET", "/Items".to_string(), "").await.unwrap()).await;
        assert_eq!(status, StatusCode::OK);
        assert_no_private_leak(&items_body);
        let items_json: serde_json::Value = serde_json::from_slice(&items_body).unwrap();
        assert_eq!(items_json["TotalRecordCount"], 1);
        assert_eq!(items_json["Items"][0]["Id"], "mf_norm");

        let (status, info_body) = read(
            send("GET", "/Videos/mf_norm/media-info".to_string(), "")
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let info_json: serde_json::Value = serde_json::from_slice(&info_body).unwrap();
        assert_eq!(info_json["id"], "mf_norm");

        let (status, sub_body) = read(
            send("GET", "/Videos/mf_norm/subtitles/0".to_string(), "")
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(std::str::from_utf8(&sub_body)
            .unwrap()
            .contains("Normal Sub"));

        let stream_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/Videos/mf_norm/stream")
                    .header("x-emby-token", "alice-tok")
                    .header(header::RANGE, "bytes=0-5")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(stream_res.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            axum::body::to_bytes(stream_res.into_body(), 64)
                .await
                .unwrap()
                .as_ref(),
            b"normal"
        );

        let (status, norm_start_body) = read(
            send("POST", "/Videos/mf_norm/hls/start".to_string(), "")
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let norm_start: serde_json::Value = serde_json::from_slice(&norm_start_body).unwrap();
        let norm_sid = norm_start["session_id"].as_str().unwrap().to_string();

        let (status, _) = read(
            send("GET", "/Videos/mf_norm/hls/master.m3u8".to_string(), "")
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, norm_seg) = read(
            send("GET", "/Videos/mf_norm/hls/seg_000.ts".to_string(), "")
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(norm_seg, b"normal-verified-bytes");

        let (status, seek_body) = read(
            send(
                "POST",
                format!("/hls/sessions/{norm_sid}/seek"),
                r#"{"position_secs": 10.0}"#,
            )
            .await
            .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let seek_json: serde_json::Value = serde_json::from_slice(&seek_body).unwrap();
        let sought_norm_sid = seek_json["session_id"].as_str().unwrap().to_string();

        let (status, _) = read(
            send(
                "POST",
                "/progress/mf_norm".to_string(),
                r#"{"position_secs": 25.0, "duration_secs": 120.0}"#,
            )
            .await
            .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        let (status, resume_body) =
            read(send("GET", "/Items/Resume".to_string(), "").await.unwrap()).await;
        assert_eq!(status, StatusCode::OK);
        assert_no_private_leak(&resume_body);
        let resume_json: serde_json::Value = serde_json::from_slice(&resume_body).unwrap();
        assert_eq!(resume_json["TotalRecordCount"], 1);
        assert_eq!(resume_json["Items"][0]["Id"], "mf_norm");

        let (status, _) = read(
            send("DELETE", format!("/hls/sessions/{sought_norm_sid}"), "")
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        hls_mgr.shutdown_all().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn p13a_restricted_denial_matrix_blocks_normal_aliases_and_preserves_siblings() {
        use std::os::unix::fs::MetadataExt;

        let dir = tempdir().unwrap();
        let hls_base = tempdir().unwrap();

        let alias_same_path = dir.path().join("alias-same-path.mkv");
        let restr_hl_backing = dir.path().join("restr-hl-backing.mkv");
        let alias_hardlink = dir.path().join("alias-hardlink.mkv");

        let restr_root = dir.path().join("scoped");
        let alias_nested_dir = restr_root.join("nested");
        let alias_in_root = alias_nested_dir.join("inside-scoped.mkv");

        let near_sibling_dir = dir.path().join("scoped_extra");
        let sibling_video = near_sibling_dir.join("neighbor-public.mkv");

        std::fs::create_dir_all(&alias_nested_dir).unwrap();
        std::fs::create_dir_all(&near_sibling_dir).unwrap();

        std::fs::write(&alias_same_path, b"alias-same-path-bytes").unwrap();
        std::fs::write(&restr_hl_backing, b"alias-hardlink-bytes").unwrap();
        std::fs::hard_link(&restr_hl_backing, &alias_hardlink).unwrap();
        std::fs::write(&alias_in_root, b"alias-in-root-bytes").unwrap();
        std::fs::write(&sibling_video, b"near-prefix-sibling-bytes").unwrap();

        let db = Database::open_in_memory().unwrap();
        seed_media_item(
            &db,
            "c_alias_path",
            "Normal Alias Same Path",
            "mf_alias_path",
            alias_same_path.clone(),
            21,
            601,
        )
        .await;
        seed_media_item(
            &db,
            "c_alias_hl",
            "Normal Alias Hardlink",
            "mf_alias_hl",
            alias_hardlink.clone(),
            20,
            602,
        )
        .await;
        seed_media_item(
            &db,
            "c_alias_root",
            "Normal Alias In Root",
            "mf_alias_root",
            alias_in_root.clone(),
            19,
            603,
        )
        .await;
        seed_media_item(
            &db,
            "c_sibling",
            "Near Prefix Sibling",
            "mf_sibling",
            sibling_video.clone(),
            25,
            604,
        )
        .await;

        let hls_mgr = mock_hls_manager(
            "out=''; prev=''; input=''; \
             for arg in \"$@\"; do \
               if [ \"$prev\" = -i ]; then input=\"$arg\"; fi; \
               prev=\"$arg\"; out=\"$arg\"; \
             done; \
             [ \"$input\" = /dev/fd/0 ] || exit 4; \
             seg=\"$(dirname \"$out\")/seg_000.ts\"; \
             cat \"$input\" > \"$seg\"; \
             printf '#EXTM3U\\n#EXTINF:2.0,\\nseg_000.ts\\n' > \"$out\"; \
             exec sleep 60",
            4,
            hls_base.path(),
        );
        let srv = MediaServerEngine::new(MediaServerConfig::default(), db.clone())
            .with_hls_manager(hls_mgr.clone())
            .with_user_token("alice", "alice-tok")
            .with_allowed_media_roots(vec![dir.path().to_path_buf()]);
        let app = srv.router();

        let send = |method: &str, uri: String, body: &'static str| {
            app.clone().oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .header("x-emby-token", "alice-tok")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
        };
        async fn read(response: Response) -> (StatusCode, Vec<u8>) {
            let status = response.status();
            let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
                .await
                .unwrap();
            (status, body.to_vec())
        }

        // 1. Initially all normal files are playable, probeable, and support progress + HLS.
        for (id, expected_bytes) in [
            ("mf_alias_path", b"alias-same-path-bytes".as_slice()),
            ("mf_alias_hl", b"alias-hardlink-bytes".as_slice()),
            ("mf_alias_root", b"alias-in-root-bytes".as_slice()),
            ("mf_sibling", b"near-prefix-sibling-bytes".as_slice()),
        ] {
            let (status, info_body) = read(
                send("GET", format!("/Videos/{id}/media-info"), "")
                    .await
                    .unwrap(),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "initial media-info failed for {id}");
            let info_json: serde_json::Value = serde_json::from_slice(&info_body).unwrap();
            assert_eq!(info_json["id"], id);

            let (status, stream_body) = read(
                send("GET", format!("/Videos/{id}/stream"), "")
                    .await
                    .unwrap(),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "initial stream failed for {id}");
            assert_eq!(stream_body.as_slice(), expected_bytes);

            let (status, _) = read(
                send(
                    "POST",
                    format!("/progress/{id}"),
                    r#"{"position_secs": 14.0, "duration_secs": 120.0}"#,
                )
                .await
                .unwrap(),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "initial progress failed for {id}");
        }

        let (status, start_body) = read(
            send("POST", "/Videos/mf_alias_path/hls/start".to_string(), "")
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let start_json: serde_json::Value = serde_json::from_slice(&start_body).unwrap();
        let alias_sid = start_json["session_id"].as_str().unwrap().to_string();

        let (status, _) = read(
            send(
                "GET",
                "/Videos/mf_alias_path/hls/master.m3u8".to_string(),
                "",
            )
            .await
            .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, seg_body) = read(
            send(
                "GET",
                "/Videos/mf_alias_path/hls/seg_000.ts".to_string(),
                "",
            )
            .await
            .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(seg_body, b"alias-same-path-bytes");

        // 2. Seed inert restricted ('adult') catalog records under separate scopes:
        //    - exact matching file path via restricted root_path
        //    - matching (dev, ino) via hardlink at a distinct path
        //    - padded trailing-slash restricted root covering alias_in_root
        let hl_meta = std::fs::metadata(&restr_hl_backing).unwrap();
        let hl_dev = hl_meta.dev() as i64;
        let hl_ino = hl_meta.ino() as i64;
        let hl_size = hl_meta.len() as i64;
        let same_path_s = alias_same_path.to_string_lossy().into_owned();
        let hl_backing_s = restr_hl_backing.to_string_lossy().into_owned();
        let other_root_s = dir
            .path()
            .join("other-restr")
            .to_string_lossy()
            .into_owned();
        let padded_restr_root_s = format!("{}/", restr_root.display());
        let now_s = Utc::now().to_rfc3339();

        db.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO catalog_items (id, kind, title, year, external_id, monitored, quality_profile, root_path, status, metadata_json, created_at, updated_at)
                 VALUES ('c_restr_path', 'adult', 'Inert Path Owner', 2025, NULL, 1, 'default', ?1, 'available', '{}', ?2, ?2)",
                monarr_db::rusqlite::params![same_path_s, now_s],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;

            conn.execute(
                "INSERT INTO catalog_items (id, kind, title, year, external_id, monitored, quality_profile, root_path, status, metadata_json, created_at, updated_at)
                 VALUES ('c_restr_hl', 'adult', 'Inert Hardlink Owner', 2025, NULL, 1, 'default', ?1, 'available', '{}', ?2, ?2)",
                monarr_db::rusqlite::params![other_root_s, now_s],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            conn.execute(
                "INSERT INTO media_files (id, catalog_item_id, path, size_bytes, dev, ino, quality_label, score, source_info_hash, imported_at, superseded)
                 VALUES ('mf_restr_hl', 'c_restr_hl', ?1, ?2, ?3, ?4, '1080p', 1000, NULL, ?5, 0)",
                monarr_db::rusqlite::params![hl_backing_s, hl_size, hl_dev, hl_ino, now_s],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;

            conn.execute(
                "INSERT INTO catalog_items (id, kind, title, year, external_id, monitored, quality_profile, root_path, status, metadata_json, created_at, updated_at)
                 VALUES ('c_restr_root', 'adult', 'Inert Root Owner', 2025, NULL, 1, 'default', ?1, 'available', '{}', ?2, ?2)",
                monarr_db::rusqlite::params![padded_restr_root_s, now_s],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        // All three normal-media aliases must now be denied like missing (404), including
        // cached media-info/probe and active HLS session routes, without identity holds.
        for alias_id in ["mf_alias_path", "mf_alias_hl", "mf_alias_root"] {
            for (method, path_tpl, body_tpl) in [
                ("GET", "/Videos/{id}/stream", ""),
                ("GET", "/stream/{id}", ""),
                ("GET", "/Videos/{id}/media-info", ""),
                ("POST", "/Videos/{id}/hls/start", ""),
                ("GET", "/progress/{id}", ""),
                (
                    "POST",
                    "/progress/{id}",
                    r#"{"position_secs": 55.0, "duration_secs": 120.0}"#,
                ),
            ] {
                let alias_res = read(
                    send(method, path_tpl.replace("{id}", alias_id), body_tpl)
                        .await
                        .unwrap(),
                )
                .await;
                let missing_res = read(
                    send(method, path_tpl.replace("{id}", "mf_missing"), body_tpl)
                        .await
                        .unwrap(),
                )
                .await;
                assert_eq!(
                    alias_res.0,
                    StatusCode::NOT_FOUND,
                    "expected 404 for {alias_id} on {method} {path_tpl}"
                );
                assert_eq!(
                    alias_res, missing_res,
                    "alias {alias_id} diverged from missing ID on {method} {path_tpl}"
                );
            }
        }

        // Existing HLS session for mf_alias_path must also be denied like missing.
        for (method, uri, req_body) in [
            ("GET", format!("/hls/sessions/{alias_sid}"), ""),
            (
                "POST",
                format!("/hls/sessions/{alias_sid}/seek"),
                r#"{"position_secs": 20.0}"#,
            ),
            (
                "GET",
                "/Videos/mf_alias_path/hls/master.m3u8".to_string(),
                "",
            ),
            (
                "GET",
                "/Videos/mf_alias_path/hls/seg_000.ts".to_string(),
                "",
            ),
        ] {
            let (status, body) = read(send(method, uri.clone(), req_body).await.unwrap()).await;
            assert_eq!(
                status,
                StatusCode::NOT_FOUND,
                "expected 404 for active HLS alias route {method} {uri}"
            );
            let text = String::from_utf8_lossy(&body);
            assert!(!text.contains("#EXTM3U"));
            assert!(!text.contains("alias-same-path-bytes"));
        }

        let (status, sess_body) =
            read(send("GET", "/hls/sessions".to_string(), "").await.unwrap()).await;
        assert_eq!(status, StatusCode::OK);
        let sess_json: serde_json::Value = serde_json::from_slice(&sess_body).unwrap();
        assert!(sess_json["sessions"].as_array().unwrap().is_empty());

        for cat_id in ["c_alias_path", "c_alias_hl", "c_alias_root"] {
            assert!(
                !db.catalog_item_has_identity_hold(cat_id).await.unwrap(),
                "privacy filtering must not place identity hold on {cat_id}"
            );
        }

        // Near-name sibling outside restricted root boundary stays visible and playable.
        let (status, sib_info) = read(
            send("GET", "/Videos/mf_sibling/media-info".to_string(), "")
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let sib_json: serde_json::Value = serde_json::from_slice(&sib_info).unwrap();
        assert_eq!(sib_json["id"], "mf_sibling");

        let (status, sib_stream) = read(
            send("GET", "/Videos/mf_sibling/stream".to_string(), "")
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(sib_stream, b"near-prefix-sibling-bytes");

        let (status, resume_body) =
            read(send("GET", "/Items/Resume".to_string(), "").await.unwrap()).await;
        assert_eq!(status, StatusCode::OK);
        let resume_json: serde_json::Value = serde_json::from_slice(&resume_body).unwrap();
        assert_eq!(resume_json["TotalRecordCount"], 1);
        assert_eq!(resume_json["Items"][0]["Id"], "mf_sibling");

        // 3. Remove restricted scope -> ordinary availability and prior progress are restored.
        db.with_conn(|conn| {
            conn.execute(
                "DELETE FROM media_files WHERE id = 'mf_restr_hl'",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            conn.execute(
                "DELETE FROM catalog_items WHERE id IN ('c_restr_path', 'c_restr_hl', 'c_restr_root')",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        for (id, expected_bytes) in [
            ("mf_alias_path", b"alias-same-path-bytes".as_slice()),
            ("mf_alias_hl", b"alias-hardlink-bytes".as_slice()),
            ("mf_alias_root", b"alias-in-root-bytes".as_slice()),
        ] {
            let (status, _) = read(
                send("GET", format!("/Videos/{id}/media-info"), "")
                    .await
                    .unwrap(),
            )
            .await;
            assert_eq!(
                status,
                StatusCode::OK,
                "restored media-info failed for {id}"
            );

            let (status, stream_body) = read(
                send("GET", format!("/Videos/{id}/stream"), "")
                    .await
                    .unwrap(),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "restored stream failed for {id}");
            assert_eq!(stream_body.as_slice(), expected_bytes);

            let (status, prog_body) =
                read(send("GET", format!("/progress/{id}"), "").await.unwrap()).await;
            assert_eq!(status, StatusCode::OK, "restored progress failed for {id}");
            let prog_json: serde_json::Value = serde_json::from_slice(&prog_body).unwrap();
            assert!((prog_json["position_secs"].as_f64().unwrap() - 14.0).abs() < 1e-6);
        }

        hls_mgr.shutdown_all().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn hls_authority_replacement_and_revocation_hide_stale_sessions_and_abort_master_wait() {
        let dir = tempdir().unwrap();
        let hls_base = tempdir().unwrap();

        let v1_path = dir.path().join("rep-v1.mkv");
        let v2_path = dir.path().join("rep-v2.mkv");
        let bob_path = dir.path().join("bob-ctrl.mkv");
        let wait_path = dir.path().join("wait-revoke.mkv");

        std::fs::write(&v1_path, b"v1-verified-bytes").unwrap();
        std::fs::write(&v2_path, b"v2-replacement-bytes").unwrap();
        std::fs::write(&bob_path, b"bob-verified-bytes").unwrap();
        std::fs::write(&wait_path, b"wait-verified-bytes").unwrap();

        let db = Database::open_in_memory().unwrap();
        seed_media_item(
            &db,
            "c_rep",
            "Replaced Film",
            "mf_rep",
            v1_path.clone(),
            17,
            301,
        )
        .await;
        seed_media_item(&db, "c_bob", "Bob Film", "mf_bob", bob_path, 18, 302).await;
        seed_media_item(
            &db,
            "c_wait",
            "Wait Revoke Film",
            "mf_wait",
            wait_path,
            19,
            303,
        )
        .await;

        let script = "out=''; prev=''; input=''; \
             for arg in \"$@\"; do \
               if [ \"$prev\" = -i ]; then input=\"$arg\"; fi; \
               prev=\"$arg\"; out=\"$arg\"; \
             done; \
             [ \"$input\" = /dev/fd/0 ] || exit 4; \
             bytes=$(cat \"$input\"); \
             if [ \"$bytes\" = \"wait-verified-bytes\" ]; then \
               exec sleep 60; \
             fi; \
             seg=\"$(dirname \"$out\")/seg_000.ts\"; \
             printf '%s' \"$bytes\" > \"$seg\"; \
             printf '#EXTM3U\\n#EXTINF:2.0,\\nseg_000.ts\\n' > \"$out\"; \
             exec sleep 60";
        let hls_mgr = mock_hls_manager(script, 4, hls_base.path());
        let srv = MediaServerEngine::new(MediaServerConfig::default(), db.clone())
            .with_hls_manager(hls_mgr.clone())
            .with_user_token("alice", "alice-tok")
            .with_user_token("bob", "bob-tok")
            .with_allowed_media_roots(vec![dir.path().to_path_buf()]);
        let app = srv.router();

        let send = |method: &str, uri: String, token: &str| {
            app.clone().oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .header("x-emby-token", token)
                    .body(Body::empty())
                    .unwrap(),
            )
        };
        async fn read(response: Response) -> (StatusCode, Vec<u8>) {
            let status = response.status();
            let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
                .await
                .unwrap();
            (status, body.to_vec())
        }

        // Start Alice's v1 session and Bob's independent control session.
        let (status, alice_start_body) = read(
            send("POST", "/Videos/mf_rep/hls/start".into(), "alice-tok")
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let alice_start: serde_json::Value = serde_json::from_slice(&alice_start_body).unwrap();
        let v1_sid = alice_start["session_id"].as_str().unwrap().to_string();

        let (status, _) = read(
            send("GET", "/Videos/mf_rep/hls/master.m3u8".into(), "alice-tok")
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        let (status, bob_start_body) = read(
            send("POST", "/Videos/mf_bob/hls/start".into(), "bob-tok")
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let bob_start: serde_json::Value = serde_json::from_slice(&bob_start_body).unwrap();
        let bob_sid = bob_start["session_id"].as_str().unwrap().to_string();

        // Cross-user inspect still returns 403 Forbidden.
        let (status, _) = read(
            send("GET", format!("/hls/sessions/{v1_sid}"), "bob-tok")
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // Replace mf_rep in DB to point at v2_path with a new verified revision.
        // Production Revision::record forbids mutating an existing media_file_id's digest,
        // so this out-of-band confirmed replacement updates the file row and replaces the
        // revision row inside a single test-only transaction.
        let v2_meta = std::fs::metadata(&v2_path).unwrap();
        let v2_entry = MediaFileEntry::discovered("c_rep", v2_path.clone(), &v2_meta);
        let v2_rev = Database::capture_media_revision(&v2_entry).await.unwrap();
        let v2_path_s = v2_path.to_string_lossy().into_owned();
        db.with_conn(move |conn| {
            let tx = conn
                .transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            tx.execute(
                "UPDATE media_files SET path = ?1, size_bytes = ?2, dev = ?3, ino = ?4 WHERE id = 'mf_rep'",
                monarr_db::rusqlite::params![
                    v2_path_s,
                    v2_entry.size_bytes as i64,
                    v2_entry.dev as i64,
                    v2_entry.ino as i64,
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            tx.execute(
                "DELETE FROM media_file_revisions WHERE media_file_id = 'mf_rep'",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            v2_rev.record(&tx, "mf_rep")?;
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        // Stale v1 session must be hidden from list and inspect (404), and evicted without touching Bob.
        for list_uri in ["/hls/sessions", "/Sessions"] {
            let (status, body) =
                read(send("GET", list_uri.into(), "alice-tok").await.unwrap()).await;
            assert_eq!(status, StatusCode::OK);
            let text = String::from_utf8_lossy(&body);
            assert!(!text.contains(&v1_sid), "list leaked stale session: {text}");
            assert!(
                !text.contains("mf_rep"),
                "list leaked stale media id: {text}"
            );
            let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert!(json["sessions"].as_array().unwrap().is_empty());
        }
        for inspect_uri in [
            format!("/hls/sessions/{v1_sid}"),
            format!("/Sessions/{v1_sid}"),
        ] {
            let (status, body) = read(send("GET", inspect_uri, "alice-tok").await.unwrap()).await;
            assert_eq!(status, StatusCode::NOT_FOUND);
            let text = String::from_utf8_lossy(&body);
            assert!(!text.contains(&v1_sid));
            assert!(!text.contains("mf_rep"));
        }

        // Bob's session remains live and inspectable.
        let (status, bob_list_body) = read(
            send("GET", "/hls/sessions".into(), "bob-tok")
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let bob_list: serde_json::Value = serde_json::from_slice(&bob_list_body).unwrap();
        assert_eq!(bob_list["sessions"].as_array().unwrap().len(), 1);
        assert_eq!(bob_list["sessions"][0]["session_id"], bob_sid);

        // Revoking grant while master.m3u8 wait loop is in progress aborts promptly with 404.
        let (status, _) = read(
            send("POST", "/Videos/mf_wait/hls/start".into(), "alice-tok")
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        let db_revoke = db.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(80)).await;
            db_revoke
                .with_conn(|conn| {
                    conn.execute(
                        "UPDATE catalog_items SET kind = 'adult' WHERE id = 'c_wait'",
                        [],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                    Ok(())
                })
                .await
                .unwrap();
        });

        let wait_resp = tokio::time::timeout(
            Duration::from_secs(3),
            send("GET", "/Videos/mf_wait/hls/master.m3u8".into(), "alice-tok"),
        )
        .await
        .expect("master.m3u8 wait loop did not abort promptly after revocation")
        .unwrap();
        let (status, wait_body) = read(wait_resp).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(!String::from_utf8_lossy(&wait_body).contains("#EXTM3U"));
        assert!(hls_mgr.list_sessions_for_user("alice").await.is_empty());

        hls_mgr.shutdown_all().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn hls_replacement_evicts_stale_session_and_serves_new_verified_revision() {
        let dir = tempdir().unwrap();
        let hls_base = tempdir().unwrap();

        let v1_path = dir.path().join("rep-v1.mkv");
        let v2_path = dir.path().join("rep-v2.mkv");
        std::fs::write(&v1_path, b"v1-verified-bytes").unwrap();
        std::fs::write(&v2_path, b"v2-replacement-bytes").unwrap();

        let db = Database::open_in_memory().unwrap();
        seed_media_item(&db, "c_rep", "Replaced Film", "mf_rep", v1_path, 17, 304).await;

        let script = "out=''; prev=''; input=''; \
             for arg in \"$@\"; do \
               if [ \"$prev\" = -i ]; then input=\"$arg\"; fi; \
               prev=\"$arg\"; out=\"$arg\"; \
             done; \
             [ \"$input\" = /dev/fd/0 ] || exit 4; \
             bytes=$(cat \"$input\"); \
             seg=\"$(dirname \"$out\")/seg_000.ts\"; \
             printf '%s' \"$bytes\" > \"$seg\"; \
             printf '#EXTM3U\\n#EXTINF:2.0,\\nseg_000.ts\\n' > \"$out\"; \
             exec sleep 60";
        let hls_mgr = mock_hls_manager(script, 2, hls_base.path());
        let srv = MediaServerEngine::new(MediaServerConfig::default(), db.clone())
            .with_hls_manager(hls_mgr.clone())
            .with_user_token("alice", "alice-tok")
            .with_allowed_media_roots(vec![dir.path().to_path_buf()]);
        let app = srv.router();

        let send = |method: &str, uri: String| {
            app.clone().oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .header("x-emby-token", "alice-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
        };
        async fn read(response: Response) -> (StatusCode, Vec<u8>) {
            let status = response.status();
            let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
                .await
                .unwrap();
            (status, body.to_vec())
        }

        let (status, v1_start_body) = read(
            send("POST", "/Videos/mf_rep/hls/start".into())
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let v1_start: serde_json::Value = serde_json::from_slice(&v1_start_body).unwrap();
        let v1_sid = v1_start["session_id"].as_str().unwrap().to_string();

        let (status, _) = read(
            send("GET", "/Videos/mf_rep/hls/master.m3u8".into())
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, v1_seg) = read(
            send("GET", "/Videos/mf_rep/hls/seg_000.ts".into())
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(v1_seg, b"v1-verified-bytes");

        let v2_meta = std::fs::metadata(&v2_path).unwrap();
        let v2_entry = MediaFileEntry::discovered("c_rep", v2_path.clone(), &v2_meta);
        let v2_rev = Database::capture_media_revision(&v2_entry).await.unwrap();
        let v2_path_s = v2_path.to_string_lossy().into_owned();
        db.with_conn(move |conn| {
            let tx = conn
                .transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            tx.execute(
                "UPDATE media_files SET path = ?1, size_bytes = ?2, dev = ?3, ino = ?4 WHERE id = 'mf_rep'",
                monarr_db::rusqlite::params![
                    v2_path_s,
                    v2_entry.size_bytes as i64,
                    v2_entry.dev as i64,
                    v2_entry.ino as i64,
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            tx.execute(
                "DELETE FROM media_file_revisions WHERE media_file_id = 'mf_rep'",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            v2_rev.record(&tx, "mf_rep")?;
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        let (status, _) = read(
            send("GET", format!("/hls/sessions/{v1_sid}"))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (status, v2_start_body) = read(
            send("POST", "/Videos/mf_rep/hls/start".into())
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let v2_start: serde_json::Value = serde_json::from_slice(&v2_start_body).unwrap();
        let v2_sid = v2_start["session_id"].as_str().unwrap().to_string();
        assert_ne!(v2_sid, v1_sid);

        let (status, _) = read(
            send("GET", "/Videos/mf_rep/hls/master.m3u8".into())
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, v2_seg) = read(
            send("GET", "/Videos/mf_rep/hls/seg_000.ts".into())
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(v2_seg, b"v2-replacement-bytes");

        hls_mgr.shutdown_all().await;
    }

    #[tokio::test]
    async fn p13a_restricted_status_counts_and_disallowed_path_match_missing_id() {
        let allowed_dir = tempdir().unwrap();
        let outside_dir = tempdir().unwrap();

        let pub_video = allowed_dir.path().join("public-feature.mkv");
        let hidden_video = outside_dir.path().join("hidden-outside-root.mkv");
        std::fs::write(&pub_video, b"public-verified-bytes").unwrap();
        std::fs::write(&hidden_video, b"hidden-outside-bytes").unwrap();

        let db = Database::open_in_memory().unwrap();
        seed_media_item(
            &db,
            "c_pub",
            "Public Feature",
            "mf_pub",
            pub_video.clone(),
            21,
            401,
        )
        .await;

        let hidden_meta = std::fs::metadata(&hidden_video).unwrap();
        let hidden_entry =
            MediaFileEntry::discovered("c_hidden", hidden_video.clone(), &hidden_meta);
        let hidden_rev = Database::capture_media_revision(&hidden_entry)
            .await
            .unwrap();
        let hidden_root = outside_dir.path().to_string_lossy().into_owned();
        let hidden_path_s = hidden_video.to_string_lossy().into_owned();
        let now_s = Utc::now().to_rfc3339();
        db.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO catalog_items (id, kind, title, year, external_id, monitored, quality_profile, root_path, status, metadata_json, created_at, updated_at)
                 VALUES ('c_hidden', 'adult', 'Inert Hidden Outside Root', 2025, NULL, 1, 'default', ?1, 'available', '{}', ?2, ?2)",
                monarr_db::rusqlite::params![hidden_root, now_s],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            conn.execute(
                "INSERT INTO media_files (id, catalog_item_id, path, size_bytes, dev, ino, quality_label, score, source_info_hash, imported_at, superseded)
                 VALUES ('mf_hidden', 'c_hidden', ?1, ?2, ?3, ?4, '1080p', 1000, NULL, ?5, 0)",
                monarr_db::rusqlite::params![
                    hidden_path_s,
                    hidden_entry.size_bytes as i64,
                    hidden_entry.dev as i64,
                    hidden_entry.ino as i64,
                    now_s,
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            hidden_rev.record(conn, "mf_hidden")?;
            Ok(())
        })
        .await
        .unwrap();

        let srv = MediaServerEngine::new(MediaServerConfig::default(), db.clone())
            .with_user_token("alice", "alice-tok")
            .with_allowed_media_roots(vec![allowed_dir.path().to_path_buf()]);

        // Status counts must include only public media files, excluding restricted items.
        let status = srv.status().await.unwrap();
        assert_eq!(status.indexed_media_files, 1);

        let app = srv.router();
        let send = |router: Router, method: &str, uri: String, body: String| {
            router.oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .header("x-emby-token", "alice-tok")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
        };
        async fn read(response: Response) -> (StatusCode, Vec<u8>) {
            let status = response.status();
            let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
                .await
                .unwrap();
            (status, body.to_vec())
        }

        // Hidden item with a disallowed path must be indistinguishable from a missing ID (404, not 403).
        for (method, path_tpl, body_tpl) in [
            ("GET", "/Videos/{id}/stream", ""),
            ("GET", "/stream/{id}", ""),
            ("GET", "/Videos/{id}/media-info", ""),
            ("GET", "/Videos/{id}/subtitles", ""),
            ("GET", "/Videos/{id}/subtitles/0", ""),
            ("POST", "/Videos/{id}/hls/start", ""),
            ("GET", "/Videos/{id}/hls/master.m3u8", ""),
            ("GET", "/progress/{id}", ""),
            (
                "POST",
                "/progress/{id}",
                r#"{"position_secs": 15.0, "duration_secs": 120.0}"#,
            ),
            (
                "POST",
                "/Sessions/Playing/Progress",
                r#"{"ItemId": "{id}", "PositionTicks": 150000000}"#,
            ),
        ] {
            let hidden_res = read(
                send(
                    app.clone(),
                    method,
                    path_tpl.replace("{id}", "mf_hidden"),
                    body_tpl.replace("{id}", "mf_hidden"),
                )
                .await
                .unwrap(),
            )
            .await;
            let missing_res = read(
                send(
                    app.clone(),
                    method,
                    path_tpl.replace("{id}", "mf_missing"),
                    body_tpl.replace("{id}", "mf_missing"),
                )
                .await
                .unwrap(),
            )
            .await;
            assert_eq!(
                hidden_res.0,
                StatusCode::NOT_FOUND,
                "expected 404 for hidden item on {method} {path_tpl}"
            );
            assert_eq!(
                hidden_res, missing_res,
                "hidden item response diverged from missing ID on {method} {path_tpl}"
            );
        }

        // Public control remains accessible when inside allowed_media_roots.
        let (pub_status, _) = read(
            send(
                app.clone(),
                "GET",
                "/Videos/mf_pub/media-info".into(),
                String::new(),
            )
            .await
            .unwrap(),
        )
        .await;
        assert_eq!(pub_status, StatusCode::OK);

        // Even with no allowed_media_roots configured, hidden items return 404 (not 403).
        let unrooted_app = MediaServerEngine::new(MediaServerConfig::default(), db)
            .with_user_token("alice", "alice-tok")
            .router();
        let hidden_unrooted = read(
            send(
                unrooted_app.clone(),
                "GET",
                "/Videos/mf_hidden/media-info".into(),
                String::new(),
            )
            .await
            .unwrap(),
        )
        .await;
        let missing_unrooted = read(
            send(
                unrooted_app.clone(),
                "GET",
                "/Videos/mf_missing/media-info".into(),
                String::new(),
            )
            .await
            .unwrap(),
        )
        .await;
        assert_eq!(hidden_unrooted.0, StatusCode::NOT_FOUND);
        assert_eq!(hidden_unrooted, missing_unrooted);
        let pub_unrooted = read(
            send(
                unrooted_app,
                "GET",
                "/Videos/mf_pub/media-info".into(),
                String::new(),
            )
            .await
            .unwrap(),
        )
        .await;
        assert_eq!(pub_unrooted.0, StatusCode::FORBIDDEN);
    }

    async fn next_body_frame(body: &mut Body) -> Option<std::result::Result<Vec<u8>, axum::Error>> {
        use axum::body::HttpBody;
        std::future::poll_fn(|cx| std::pin::Pin::new(&mut *body).poll_frame(cx))
            .await
            .map(|res| res.map(|frame| frame.into_data().map(|b| b.to_vec()).unwrap_or_default()))
    }

    #[tokio::test]
    async fn direct_play_206_midstream_revocation_and_replacement_fail_closed() {
        let dir = tempdir().unwrap();

        let rev_dir = dir.path().join("rev");
        let first_dir = dir.path().join("first");
        let rep_dir = dir.path().join("rep");
        std::fs::create_dir_all(&rev_dir).unwrap();
        std::fs::create_dir_all(&first_dir).unwrap();
        std::fs::create_dir_all(&rep_dir).unwrap();

        let rev_path = rev_dir.join("rev-multi.mp4");
        let mut rev_bytes = vec![b'A'; 64 * 1024];
        rev_bytes.extend(std::iter::repeat_n(b'B', 64 * 1024));
        rev_bytes.extend(std::iter::repeat_n(b'C', 64 * 1024));
        std::fs::write(&rev_path, &rev_bytes).unwrap();

        let first_path = first_dir.join("rev-first.mp4");
        std::fs::write(&first_path, vec![b'F'; 128 * 1024]).unwrap();

        let rep_path = rep_dir.join("rep-same-path.mp4");
        let mut rep_v1_bytes = vec![b'1'; 64 * 1024];
        rep_v1_bytes.extend(std::iter::repeat_n(b'X', 64 * 1024));
        std::fs::write(&rep_path, &rep_v1_bytes).unwrap();

        let db = Database::open_in_memory().unwrap();
        seed_media_item(
            &db,
            "c_rev",
            "Revoked Midstream Film",
            "mf_rev",
            rev_path.clone(),
            rev_bytes.len() as u64,
            501,
        )
        .await;
        seed_media_item(
            &db,
            "c_first",
            "Revoked First Chunk Film",
            "mf_first",
            first_path,
            128 * 1024,
            502,
        )
        .await;
        seed_media_item(
            &db,
            "c_rep",
            "Replaced Same Path Film",
            "mf_rep",
            rep_path.clone(),
            rep_v1_bytes.len() as u64,
            503,
        )
        .await;

        let srv = MediaServerEngine::new(MediaServerConfig::default(), db.clone())
            .with_allow_anonymous(true)
            .with_allowed_media_roots(vec![dir.path().to_path_buf()]);
        let app = srv.clone().router();

        // 1. Multi-chunk 206: poll one frame, revoke catalog authority, next frame fails closed and releases lease.
        let res = app
            .clone()
            .oneshot(with_loopback(
                Request::builder()
                    .uri("/Videos/mf_rev/stream")
                    .header(header::RANGE, "bytes=0-196607")
                    .body(Body::empty())
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            res.headers().get(header::CONTENT_RANGE).unwrap(),
            "bytes 0-196607/196608"
        );
        assert!(srv.retention_stream_hold());
        let mut body = res.into_body();
        let frame1 = next_body_frame(&mut body)
            .await
            .expect("expected first 206 frame")
            .expect("first 206 frame should succeed");
        assert_eq!(frame1.len(), 64 * 1024);
        assert!(frame1.iter().all(|&b| b == b'A'));
        assert!(srv.retention_stream_hold());

        db.with_conn(|conn| {
            conn.execute(
                "UPDATE catalog_items SET kind = 'adult' WHERE id = 'c_rev'",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        let frame2 = next_body_frame(&mut body)
            .await
            .expect("expected error on revoked second frame");
        let err = frame2.expect_err("revoked second frame must fail closed");
        let err_text = err.to_string();
        assert!(!err_text.contains("Revoked Midstream Film"));
        assert!(!err_text.contains("mf_rev"));
        assert!(!err_text.contains(&rev_path.to_string_lossy().to_string()));
        drop(body);
        assert!(!srv.retention_stream_hold());

        // 2. Revoking catalog authority before polling the first chunk also fails closed with no bytes.
        let res_first = app
            .clone()
            .oneshot(with_loopback(
                Request::builder()
                    .uri("/Videos/mf_first/stream")
                    .header(header::RANGE, "bytes=0-")
                    .body(Body::empty())
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(res_first.status(), StatusCode::PARTIAL_CONTENT);
        assert!(srv.retention_stream_hold());

        db.with_conn(|conn| {
            conn.execute(
                "UPDATE catalog_items SET kind = 'adult' WHERE id = 'c_first'",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        let mut first_body = res_first.into_body();
        let denied_first = next_body_frame(&mut first_body)
            .await
            .expect("expected error on revoked first frame");
        assert!(denied_first.is_err());
        drop(first_body);
        assert!(!srv.retention_stream_hold());

        // 3. Replacement identity under the same path invalidates active stream's next chunk.
        let res_rep = app
            .clone()
            .oneshot(with_loopback(
                Request::builder()
                    .uri("/Videos/mf_rep/stream")
                    .header(header::RANGE, "bytes=0-")
                    .body(Body::empty())
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(res_rep.status(), StatusCode::PARTIAL_CONTENT);
        assert!(srv.retention_stream_hold());
        let mut rep_body = res_rep.into_body();
        let rep_frame1 = next_body_frame(&mut rep_body)
            .await
            .expect("expected first frame for replacement test")
            .expect("first frame should succeed");
        assert_eq!(rep_frame1.len(), 64 * 1024);
        assert!(rep_frame1.iter().all(|&b| b == b'1'));
        assert!(srv.retention_stream_hold());

        let rep_tmp = dir.path().join("rep-same-path.tmp");
        let rep_v2_bytes = vec![b'2'; 128 * 1024 + 17];
        std::fs::write(&rep_tmp, &rep_v2_bytes).unwrap();
        std::fs::rename(&rep_tmp, &rep_path).unwrap();

        let v2_meta = std::fs::metadata(&rep_path).unwrap();
        let v2_entry = MediaFileEntry::discovered("c_rep", rep_path.clone(), &v2_meta);
        let v2_rev = Database::capture_media_revision(&v2_entry).await.unwrap();
        let rep_path_s = rep_path.to_string_lossy().into_owned();
        db.with_conn(move |conn| {
            let tx = conn
                .transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            tx.execute(
                "UPDATE media_files SET path = ?1, size_bytes = ?2, dev = ?3, ino = ?4 WHERE id = 'mf_rep'",
                monarr_db::rusqlite::params![
                    rep_path_s,
                    v2_entry.size_bytes as i64,
                    v2_entry.dev as i64,
                    v2_entry.ino as i64,
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            tx.execute(
                "DELETE FROM media_file_revisions WHERE media_file_id = 'mf_rep'",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            v2_rev.record(&tx, "mf_rep")?;
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        let rep_frame2 = next_body_frame(&mut rep_body)
            .await
            .expect("expected error on replaced identity second frame");
        assert!(rep_frame2.is_err());
        drop(rep_body);
        assert!(!srv.retention_stream_hold());

        // Fresh request after replacement serves the new verified revision completely.
        let fresh_res = app
            .oneshot(with_loopback(
                Request::builder()
                    .uri("/Videos/mf_rep/stream")
                    .body(Body::empty())
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(fresh_res.status(), StatusCode::OK);
        let fresh_bytes = axum::body::to_bytes(fresh_res.into_body(), 256 * 1024)
            .await
            .unwrap();
        assert_eq!(fresh_bytes.as_ref(), rep_v2_bytes.as_slice());
        assert!(!srv.retention_stream_hold());
    }

    #[test]
    fn new_with_admission_preserves_hls_manager_bounds_and_standalone_new() {
        let db = Database::open_in_memory().unwrap();
        let standalone = MediaServerEngine::new(MediaServerConfig::default(), db.clone());
        assert_eq!(
            standalone.hls_manager().max_sessions(),
            DEFAULT_MAX_HLS_SESSIONS
        );
        assert_eq!(
            standalone.hls_manager().max_session_bytes(),
            hls::DEFAULT_MAX_HLS_SESSION_BYTES
        );
        assert!(!standalone.retention_stream_hold());

        let admission = SharedAdmissionController::detect();
        let admitted =
            MediaServerEngine::new_with_admission(MediaServerConfig::default(), db, admission);
        assert_eq!(
            admitted.hls_manager().max_sessions(),
            DEFAULT_MAX_HLS_SESSIONS
        );
        assert_eq!(
            admitted.hls_manager().max_session_bytes(),
            hls::DEFAULT_MAX_HLS_SESSION_BYTES
        );
        assert!(!admitted.retention_stream_hold());
    }

    async fn seed_kind_media_item(
        db: &Database,
        cat_id: &str,
        kind: MediaKind,
        title: &str,
        mf_id: &str,
        path: PathBuf,
    ) {
        db.upsert_catalog_item(&CatalogItem {
            id: cat_id.into(),
            kind,
            title: title.into(),
            year: Some(2025),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: path.parent().unwrap().to_path_buf(),
            status: "available".into(),
            metadata_json: serde_json::json!({}),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        })
        .await
        .unwrap();
        let meta = std::fs::metadata(&path).unwrap();
        let observed = MediaFileEntry::discovered(cat_id, path, &meta);
        db.insert_media_file(&MediaFileEntry {
            id: mf_id.into(),
            catalog_item_id: cat_id.into(),
            path: observed.path,
            size_bytes: observed.size_bytes,
            dev: observed.dev,
            ino: observed.ino,
            quality_label: "1080p".into(),
            score: 1000,
            source_info_hash: None,
            imported_at: Utc::now(),
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn feed_access_policy_gates_channel_feed_stream_and_isolates_other_media() {
        let generic_dir = tempdir().unwrap();
        let feed_dir = tempdir().unwrap();

        let movie_path = generic_dir.path().join("movie.mp4");
        let movie_in_feed_path = feed_dir.path().join("movie-in-feed.mp4");
        let feed_path = feed_dir.path().join("feed.mp4");
        let feed_in_generic_path = generic_dir.path().join("feed-in-generic.mp4");
        let feed_rev_path = feed_dir.path().join("feed-rev.mp4");

        std::fs::write(&movie_path, b"movie-bytes").unwrap();
        std::fs::write(&movie_in_feed_path, b"off-kind-bytes").unwrap();
        std::fs::write(&feed_path, b"feed-bytes").unwrap();
        std::fs::write(&feed_in_generic_path, b"feed-generic-bytes").unwrap();
        let rev_bytes = vec![b'F'; 192 * 1024];
        std::fs::write(&feed_rev_path, &rev_bytes).unwrap();

        let db = Database::open_in_memory().unwrap();
        seed_kind_media_item(
            &db,
            "c_movie",
            MediaKind::Movie,
            "Movie",
            "mf_movie",
            movie_path,
        )
        .await;
        seed_kind_media_item(
            &db,
            "c_movie_feed",
            MediaKind::Movie,
            "Movie In Feed",
            "mf_movie_feed",
            movie_in_feed_path,
        )
        .await;
        seed_kind_media_item(
            &db,
            "c_feed",
            MediaKind::ChannelFeed,
            "Channel Feed",
            "mf_feed",
            feed_path,
        )
        .await;
        seed_kind_media_item(
            &db,
            "c_feed_generic",
            MediaKind::ChannelFeed,
            "Feed In Generic",
            "mf_feed_generic",
            feed_in_generic_path,
        )
        .await;
        seed_kind_media_item(
            &db,
            "c_feed_rev",
            MediaKind::ChannelFeed,
            "Revocable Feed",
            "mf_feed_rev",
            feed_rev_path,
        )
        .await;

        // Standalone (no feed access callback) preserves explicit allowed_media_roots behavior.
        let standalone = MediaServerEngine::new(MediaServerConfig::default(), db.clone())
            .with_allow_anonymous(true)
            .with_allowed_media_roots(vec![generic_dir.path().to_path_buf()])
            .router();
        let standalone_res = standalone
            .oneshot(with_loopback(
                Request::builder()
                    .uri("/Videos/mf_feed_generic/stream")
                    .body(Body::empty())
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(standalone_res.status(), StatusCode::OK);
        let standalone_bytes = axum::body::to_bytes(standalone_res.into_body(), 1024)
            .await
            .unwrap();
        assert_eq!(standalone_bytes.as_ref(), b"feed-generic-bytes");

        let policy_state: Arc<std::sync::RwLock<Option<Vec<PathBuf>>>> =
            Arc::new(std::sync::RwLock::new(None));
        let policy_ref = Arc::clone(&policy_state);
        let srv = MediaServerEngine::new(MediaServerConfig::default(), db)
            .with_allow_anonymous(true)
            .with_allowed_media_roots(vec![generic_dir.path().to_path_buf()])
            .with_feed_access(move || policy_ref.read().unwrap().clone());
        let app = srv.clone().router();

        // 1. Disabled (None) denies ChannelFeed even if under generic allowed_media_roots.
        for id in ["mf_feed", "mf_feed_generic"] {
            let res = app
                .clone()
                .oneshot(with_loopback(
                    Request::builder()
                        .uri(format!("/Videos/{id}/stream"))
                        .body(Body::empty())
                        .unwrap(),
                ))
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::FORBIDDEN);
        }
        let movie_ok = app
            .clone()
            .oneshot(with_loopback(
                Request::builder()
                    .uri("/Videos/mf_movie/stream")
                    .body(Body::empty())
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(movie_ok.status(), StatusCode::OK);
        assert!(srv.retention_stream_hold());
        let movie_bytes = axum::body::to_bytes(movie_ok.into_body(), 1024)
            .await
            .unwrap();
        assert_eq!(movie_bytes.as_ref(), b"movie-bytes");
        assert!(!srv.retention_stream_hold());

        // 2. Empty, root (/), relative, and traversal roots are rejected for ChannelFeed.
        let traversal_root = feed_dir
            .path()
            .join("..")
            .join(feed_dir.path().file_name().unwrap());
        for bad_roots in [
            vec![],
            vec![PathBuf::from("/")],
            vec![PathBuf::from("relative/feeds")],
            vec![traversal_root],
        ] {
            *policy_state.write().unwrap() = Some(bad_roots);
            let res = app
                .clone()
                .oneshot(with_loopback(
                    Request::builder()
                        .uri("/Videos/mf_feed/stream")
                        .body(Body::empty())
                        .unwrap(),
                ))
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::FORBIDDEN);
        }

        // 3. Enabled with narrow feed root allows ChannelFeed under feed root, denies off-kind and generic-only feed.
        *policy_state.write().unwrap() = Some(vec![feed_dir.path().to_path_buf()]);
        let feed_ok = app
            .clone()
            .oneshot(with_loopback(
                Request::builder()
                    .uri("/Videos/mf_feed/stream")
                    .body(Body::empty())
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(feed_ok.status(), StatusCode::OK);
        let body_bytes = axum::body::to_bytes(feed_ok.into_body(), 1024)
            .await
            .unwrap();
        assert_eq!(body_bytes.as_ref(), b"feed-bytes");

        let feed_generic_denied = app
            .clone()
            .oneshot(with_loopback(
                Request::builder()
                    .uri("/Videos/mf_feed_generic/stream")
                    .body(Body::empty())
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(feed_generic_denied.status(), StatusCode::FORBIDDEN);

        let off_kind_denied = app
            .clone()
            .oneshot(with_loopback(
                Request::builder()
                    .uri("/Videos/mf_movie_feed/stream")
                    .body(Body::empty())
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(off_kind_denied.status(), StatusCode::FORBIDDEN);

        // 4. Revoking policy mid-stream fails closed on next chunk and denies fresh playback.
        let range_res = app
            .clone()
            .oneshot(with_loopback(
                Request::builder()
                    .uri("/Videos/mf_feed_rev/stream")
                    .header(header::RANGE, "bytes=0-196607")
                    .body(Body::empty())
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(range_res.status(), StatusCode::PARTIAL_CONTENT);
        let mut body = range_res.into_body();
        let frame1 = next_body_frame(&mut body)
            .await
            .expect("expected first feed chunk")
            .expect("first feed chunk should succeed");
        assert_eq!(frame1.len(), 64 * 1024);

        *policy_state.write().unwrap() = None;
        let frame2 = next_body_frame(&mut body)
            .await
            .expect("expected error on revoked second feed chunk");
        assert!(frame2.is_err());
        drop(body);
        assert!(!srv.retention_stream_hold());

        let fresh_denied = app
            .oneshot(with_loopback(
                Request::builder()
                    .uri("/Videos/mf_feed_rev/stream")
                    .body(Body::empty())
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(fresh_denied.status(), StatusCode::FORBIDDEN);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn feed_access_policy_gates_hls_start_segment_reload_and_seek() {
        let feed_dir = tempdir().unwrap();
        let hls_base = tempdir().unwrap();

        let feed_path = feed_dir.path().join("feed-hls.mkv");
        std::fs::write(&feed_path, vec![b'H'; 64 * 1024]).unwrap();

        let db = Database::open_in_memory().unwrap();
        seed_kind_media_item(
            &db,
            "c_feed_hls",
            MediaKind::ChannelFeed,
            "Channel Feed HLS",
            "mf_feed_hls",
            feed_path,
        )
        .await;

        let script = "out=''; prev=''; input=''; \
            for arg in \"$@\"; do \
              if [ \"$prev\" = -i ]; then input=\"$arg\"; fi; \
              prev=\"$arg\"; out=\"$arg\"; \
            done; \
            [ \"$input\" = /dev/fd/0 ] || exit 4; \
            seg=\"$(dirname \"$out\")/seg_000.ts\"; \
            cat \"$input\" > \"$seg\"; \
            printf '#EXTM3U\\n#EXTINF:2.0,\\nseg_000.ts\\n' > \"$out\"; \
            exec sleep 60";
        let hls_mgr = Arc::new(HlsSessionManager::with_command_and_base_dir(
            "sh",
            vec!["-c".to_string(), script.to_string()],
            4,
            DEFAULT_HLS_IDLE_TIMEOUT,
            hls_base.path(),
        ));

        let policy_state: Arc<std::sync::RwLock<Option<Vec<PathBuf>>>> =
            Arc::new(std::sync::RwLock::new(None));
        let policy_ref = Arc::clone(&policy_state);
        let srv = MediaServerEngine::new(MediaServerConfig::default(), db)
            .with_hls_manager(hls_mgr.clone())
            .with_allow_anonymous(true)
            .with_feed_access(move || policy_ref.read().unwrap().clone());
        let app = srv.clone().router();

        // Disabled -> HLS start denied.
        let start_denied = app
            .clone()
            .oneshot(with_loopback(
                Request::builder()
                    .method("POST")
                    .uri("/Videos/mf_feed_hls/hls/start")
                    .body(Body::empty())
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(start_denied.status(), StatusCode::FORBIDDEN);

        // Enabled -> HLS start, master, segment, and seek succeed.
        *policy_state.write().unwrap() = Some(vec![feed_dir.path().to_path_buf()]);
        let start_ok = app
            .clone()
            .oneshot(with_loopback(
                Request::builder()
                    .method("POST")
                    .uri("/Videos/mf_feed_hls/hls/start")
                    .body(Body::empty())
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(start_ok.status(), StatusCode::OK);
        let start_json: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(start_ok.into_body(), 8192)
                .await
                .unwrap(),
        )
        .unwrap();
        let session_id = start_json["session_id"].as_str().unwrap().to_string();

        let master_ok = app
            .clone()
            .oneshot(with_loopback(
                Request::builder()
                    .uri("/Videos/mf_feed_hls/hls/master.m3u8")
                    .body(Body::empty())
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(master_ok.status(), StatusCode::OK);

        let seg_ok = app
            .clone()
            .oneshot(with_loopback(
                Request::builder()
                    .uri("/Videos/mf_feed_hls/hls/seg_000.ts")
                    .body(Body::empty())
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(seg_ok.status(), StatusCode::OK);

        let seek_ok = app
            .clone()
            .oneshot(with_loopback(
                Request::builder()
                    .method("POST")
                    .uri(format!("/hls/sessions/{session_id}/seek"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"position_secs": 10.0}"#))
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(seek_ok.status(), StatusCode::OK);

        // Revoked -> active segment reload fails and releases the HLS session.
        *policy_state.write().unwrap() = None;
        let seg_revoked = app
            .clone()
            .oneshot(with_loopback(
                Request::builder()
                    .uri("/Videos/mf_feed_hls/hls/seg_000.ts")
                    .body(Body::empty())
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(seg_revoked.status(), StatusCode::FORBIDDEN);
        let sessions_after_seg = app
            .clone()
            .oneshot(with_loopback(
                Request::builder()
                    .uri("/hls/sessions")
                    .body(Body::empty())
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(sessions_after_seg.status(), StatusCode::OK);
        let sessions_json: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(sessions_after_seg.into_body(), 8192)
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(sessions_json["sessions"].as_array().unwrap().is_empty());

        // Re-enable -> start new session, then revoke -> seek fails and releases session.
        *policy_state.write().unwrap() = Some(vec![feed_dir.path().to_path_buf()]);
        let start_again = app
            .clone()
            .oneshot(with_loopback(
                Request::builder()
                    .method("POST")
                    .uri("/Videos/mf_feed_hls/hls/start")
                    .body(Body::empty())
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(start_again.status(), StatusCode::OK);
        let start_again_json: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(start_again.into_body(), 8192)
                .await
                .unwrap(),
        )
        .unwrap();
        let session_id2 = start_again_json["session_id"].as_str().unwrap().to_string();

        *policy_state.write().unwrap() = None;
        let seek_revoked = app
            .oneshot(with_loopback(
                Request::builder()
                    .method("POST")
                    .uri(format!("/hls/sessions/{session_id2}/seek"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"position_secs": 5.0}"#))
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(seek_revoked.status(), StatusCode::FORBIDDEN);
        hls_mgr.shutdown_all().await;
    }

    #[tokio::test]
    async fn explicit_hls_and_jellyfin_stop_records_watch_event_and_dedups_duplicate_stop() {
        let dir = tempdir().unwrap();
        let hls_base = tempdir().unwrap();
        let video = dir.path().join("watch-history.mkv");
        std::fs::write(&video, b"video-bytes").unwrap();

        let db = Database::open_in_memory().unwrap();
        seed_media_item(&db, "c_hist", "History Film", "mf_hist", video, 11, 70).await;

        let hls_mgr = mock_hls_manager(
            "out=\"\"; for arg in \"$@\"; do out=\"$arg\"; done; printf '#EXTM3U\\n' > \"$out\"; exec sleep 60",
            4,
            hls_base.path(),
        );
        let cfg = MediaServerConfig {
            record_playback_history: true,
            ..Default::default()
        };
        let srv = MediaServerEngine::new(cfg, db.clone())
            .with_hls_manager(hls_mgr.clone())
            .with_user_token("alice", "alice-tok")
            .with_user_token("bob", "bob-tok")
            .with_allowed_media_roots(vec![dir.path().to_path_buf()]);
        let app = srv.router();

        // Alice starts an HLS session.
        let start_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/Videos/mf_hist/hls/start")
                    .header("x-emby-token", "alice-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(start_res.status(), StatusCode::OK);
        let start_json: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(start_res.into_body(), 16 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        let sid = start_json["session_id"].as_str().unwrap().to_string();

        // Wrong viewer (bob) is denied before stop and creates no watch event.
        let wrong_stop = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/Sessions/{sid}/Playing/Stopped"))
                    .header("x-emby-token", "bob-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(wrong_stop.status(), StatusCode::FORBIDDEN);
        assert!(db.list_watch_events("c_hist").await.unwrap().is_empty());

        // Alice records normal progress, seeks, then updates via Jellyfin progress.
        let prog1 = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/progress/mf_hist")
                    .header("x-emby-token", "alice-tok")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"position_secs": 42.5, "duration_secs": 120.0}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(prog1.status(), StatusCode::OK);

        let seek_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/hls/sessions/{sid}/seek"))
                    .header("x-emby-token", "alice-tok")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"position_secs": 50.0}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(seek_res.status(), StatusCode::OK);
        let seek_json: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(seek_res.into_body(), 16 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        let sought_sid = seek_json["session_id"].as_str().unwrap().to_string();

        let prog2 = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/Sessions/Playing/Progress")
                    .header("x-emby-token", "alice-tok")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"ItemId": "mf_hist", "PositionTicks": 600000000, "RunTimeTicks": 1200000000}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(prog2.status(), StatusCode::OK);

        // Explicit Jellyfin stop records one watch event; duplicate native stop returns 404 and retains one event.
        let stop1 = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/Sessions/{sought_sid}/Playing/Stopped"))
                    .header("x-emby-token", "alice-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(stop1.status(), StatusCode::OK);

        let dup_stop = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/hls/sessions/{sought_sid}/stop"))
                    .header("x-emby-token", "alice-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(dup_stop.status(), StatusCode::NOT_FOUND);

        let events = db.list_watch_events("c_hist").await.unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].media_file_id, "mf_hist");
        assert_eq!(events[0].profile_name, "alice");
        assert!((events[0].position_secs - 60.0).abs() < 1e-6);
        assert!((events[0].duration_secs - 120.0).abs() < 1e-6);
        assert!(!events[0].completed);

        let stop_ids_1: Vec<String> = db
            .with_conn(|conn| {
                let mut stmt = conn
                    .prepare("SELECT event_id FROM local_playback_stops ORDER BY event_id ASC")
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map([], |r| r.get::<_, String>(0))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut out = Vec::new();
                for r in rows {
                    out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                }
                Ok(out)
            })
            .await
            .unwrap();
        assert_eq!(stop_ids_1, vec![events[0].id.clone()]);

        // Restarting playback gets a fresh event_id and records a second distinct watch event on stop.
        let start2 = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/Videos/mf_hist/hls/start")
                    .header("x-emby-token", "alice-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(start2.status(), StatusCode::OK);
        let start2_json: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(start2.into_body(), 16 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        let sid2 = start2_json["session_id"].as_str().unwrap().to_string();

        let prog3 = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/progress/mf_hist")
                    .header("x-emby-token", "alice-tok")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"position_secs": 110.0, "duration_secs": 120.0}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(prog3.status(), StatusCode::OK);

        let stop2 = app
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri(format!("/hls/sessions/{sid2}"))
                    .header("x-emby-token", "alice-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(stop2.status(), StatusCode::OK);

        let events_after = db.list_watch_events("c_hist").await.unwrap();
        assert_eq!(events_after.len(), 2);
        assert_ne!(events_after[0].id, events_after[1].id);
        assert!(events_after
            .iter()
            .any(|e| e.completed && (e.position_secs - 110.0).abs() < 1e-6));

        let mut expected_stop_ids: Vec<String> =
            events_after.iter().map(|e| e.id.clone()).collect();
        expected_stop_ids.sort();
        let stop_ids_2: Vec<String> = db
            .with_conn(|conn| {
                let mut stmt = conn
                    .prepare("SELECT event_id FROM local_playback_stops ORDER BY event_id ASC")
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map([], |r| r.get::<_, String>(0))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut out = Vec::new();
                for r in rows {
                    out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                }
                Ok(out)
            })
            .await
            .unwrap();
        assert_eq!(stop_ids_2, expected_stop_ids);

        hls_mgr.shutdown_all().await;
    }

    #[tokio::test]
    async fn explicit_stop_skips_history_when_disabled_or_only_prior_db_progress_exists() {
        let dir = tempdir().unwrap();
        let hls_base = tempdir().unwrap();
        let video = dir.path().join("no-reuse.mkv");
        std::fs::write(&video, b"video-bytes").unwrap();

        let db = Database::open_in_memory().unwrap();
        seed_media_item(&db, "c_noreuse", "No Reuse", "mf_noreuse", video, 11, 71).await;

        let hls_mgr = mock_hls_manager(
            "out=\"\"; for arg in \"$@\"; do out=\"$arg\"; done; printf '#EXTM3U\\n' > \"$out\"; exec sleep 60",
            4,
            hls_base.path(),
        );

        // 1. Disabled (default record_playback_history = false) -> no watch_events recorded on stop.
        let disabled_app = MediaServerEngine::new(MediaServerConfig::default(), db.clone())
            .with_hls_manager(hls_mgr.clone())
            .with_user_token("alice", "alice-tok")
            .with_allowed_media_roots(vec![dir.path().to_path_buf()])
            .router();

        let start_dis = disabled_app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/Videos/mf_noreuse/hls/start")
                    .header("x-emby-token", "alice-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(start_dis.status(), StatusCode::OK);
        let sid_dis = serde_json::from_slice::<serde_json::Value>(
            &axum::body::to_bytes(start_dis.into_body(), 16 * 1024)
                .await
                .unwrap(),
        )
        .unwrap()["session_id"]
            .as_str()
            .unwrap()
            .to_string();

        let prior_prog = disabled_app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/progress/mf_noreuse")
                    .header("x-emby-token", "alice-tok")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"position_secs": 30.0, "duration_secs": 100.0}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(prior_prog.status(), StatusCode::OK);

        let stop_dis = disabled_app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/hls/sessions/{sid_dis}/stop"))
                    .header("x-emby-token", "alice-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(stop_dis.status(), StatusCode::OK);
        assert!(db.list_watch_events("c_noreuse").await.unwrap().is_empty());

        // 2. Enabled, but prior DB progress exists before session start and no progress is sent during session -> not reused.
        let enabled_app = MediaServerEngine::new(
            MediaServerConfig {
                record_playback_history: true,
                ..Default::default()
            },
            db.clone(),
        )
        .with_hls_manager(hls_mgr.clone())
        .with_user_token("alice", "alice-tok")
        .with_allowed_media_roots(vec![dir.path().to_path_buf()])
        .router();

        let start_en = enabled_app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/Videos/mf_noreuse/hls/start")
                    .header("x-emby-token", "alice-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(start_en.status(), StatusCode::OK);
        let sid_en = serde_json::from_slice::<serde_json::Value>(
            &axum::body::to_bytes(start_en.into_body(), 16 * 1024)
                .await
                .unwrap(),
        )
        .unwrap()["session_id"]
            .as_str()
            .unwrap()
            .to_string();

        let stop_en = enabled_app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/hls/sessions/{sid_en}/stop"))
                    .header("x-emby-token", "alice-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(stop_en.status(), StatusCode::OK);
        assert!(db.list_watch_events("c_noreuse").await.unwrap().is_empty());

        hls_mgr.shutdown_all().await;
    }

    #[tokio::test]
    async fn explicit_stop_records_no_stale_entry_after_file_revoke() {
        let dir = tempdir().unwrap();
        let hls_base = tempdir().unwrap();
        let video = dir.path().join("revoke.mkv");
        std::fs::write(&video, b"video-bytes").unwrap();

        let db = Database::open_in_memory().unwrap();
        seed_media_item(&db, "c_rev", "Revoke Film", "mf_rev", video, 11, 72).await;

        let hls_mgr = mock_hls_manager(
            "out=\"\"; for arg in \"$@\"; do out=\"$arg\"; done; printf '#EXTM3U\\n' > \"$out\"; exec sleep 60",
            4,
            hls_base.path(),
        );
        let app = MediaServerEngine::new(
            MediaServerConfig {
                record_playback_history: true,
                ..Default::default()
            },
            db.clone(),
        )
        .with_hls_manager(hls_mgr.clone())
        .with_user_token("alice", "alice-tok")
        .with_allowed_media_roots(vec![dir.path().to_path_buf()])
        .router();

        let start_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/Videos/mf_rev/hls/start")
                    .header("x-emby-token", "alice-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(start_res.status(), StatusCode::OK);
        let sid = serde_json::from_slice::<serde_json::Value>(
            &axum::body::to_bytes(start_res.into_body(), 16 * 1024)
                .await
                .unwrap(),
        )
        .unwrap()["session_id"]
            .as_str()
            .unwrap()
            .to_string();

        let prog = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/progress/mf_rev")
                    .header("x-emby-token", "alice-tok")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"position_secs": 25.0, "duration_secs": 100.0}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(prog.status(), StatusCode::OK);

        // Revoke access by marking catalog item restricted.
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE catalog_items SET kind = 'adult' WHERE id = 'c_rev'",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        let stop_res = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/hls/sessions/{sid}/stop"))
                    .header("x-emby-token", "alice-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(stop_res.status(), StatusCode::OK);
        assert_eq!(hls_mgr.active_count().await, 0);

        let total_events: i64 = db
            .with_conn(|conn| {
                conn.query_row("SELECT COUNT(*) FROM watch_events", [], |r| r.get(0))
                    .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .unwrap();
        assert_eq!(total_events, 0);

        hls_mgr.shutdown_all().await;
    }

    #[tokio::test]
    async fn local_playback_origin_telemetry_progress_without_stop_creates_no_stop_provenance() {
        let dir = tempdir().unwrap();
        let hls_base = tempdir().unwrap();
        let video = dir.path().join("telemetry-only.mkv");
        std::fs::write(&video, b"video-bytes").unwrap();

        let db = Database::open_in_memory().unwrap();
        seed_media_item(
            &db,
            "c_tel_ms",
            "Telemetry Film",
            "mf_tel_ms",
            video,
            11,
            73,
        )
        .await;

        let hls_mgr = mock_hls_manager(
            "out=\"\"; for arg in \"$@\"; do out=\"$arg\"; done; printf '#EXTM3U\\n' > \"$out\"; exec sleep 60",
            4,
            hls_base.path(),
        );
        let app = MediaServerEngine::new(
            MediaServerConfig {
                record_playback_history: true,
                ..Default::default()
            },
            db.clone(),
        )
        .with_hls_manager(hls_mgr.clone())
        .with_user_token("alice", "alice-tok")
        .with_allowed_media_roots(vec![dir.path().to_path_buf()])
        .router();

        let start_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/Videos/mf_tel_ms/hls/start")
                    .header("x-emby-token", "alice-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(start_res.status(), StatusCode::OK);
        let sid = serde_json::from_slice::<serde_json::Value>(
            &axum::body::to_bytes(start_res.into_body(), 16 * 1024)
                .await
                .unwrap(),
        )
        .unwrap()["session_id"]
            .as_str()
            .unwrap()
            .to_string();

        let prog = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/progress/mf_tel_ms")
                    .header("x-emby-token", "alice-tok")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"position_secs": 40.0, "duration_secs": 100.0}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(prog.status(), StatusCode::OK);

        // Progress alone must not create watch_events or local_playback_stops.
        assert!(db.list_watch_events("c_tel_ms").await.unwrap().is_empty());
        let before_stop_count: i64 = db
            .with_conn(|conn| {
                conn.query_row("SELECT COUNT(*) FROM local_playback_stops", [], |r| {
                    r.get(0)
                })
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .unwrap();
        assert_eq!(before_stop_count, 0);

        let stop_res = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/hls/sessions/{sid}/stop"))
                    .header("x-emby-token", "alice-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(stop_res.status(), StatusCode::OK);

        let events = db.list_watch_events("c_tel_ms").await.unwrap();
        assert_eq!(events.len(), 1);
        let after_stop_ids: Vec<String> = db
            .with_conn(|conn| {
                let mut stmt = conn
                    .prepare("SELECT event_id FROM local_playback_stops")
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map([], |r| r.get::<_, String>(0))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut out = Vec::new();
                for r in rows {
                    out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                }
                Ok(out)
            })
            .await
            .unwrap();
        assert_eq!(after_stop_ids, vec![events[0].id.clone()]);

        hls_mgr.shutdown_all().await;
    }

    #[tokio::test]
    async fn local_playback_origin_revoke_and_repeat_with_actual_media_files() {
        let dir = tempdir().unwrap();
        let hls_base = tempdir().unwrap();
        let rev_dir = dir.path().join("orig-rev");
        let rep_dir = dir.path().join("orig-rep");
        std::fs::create_dir_all(&rev_dir).unwrap();
        std::fs::create_dir_all(&rep_dir).unwrap();
        let revoked_video = rev_dir.join("revoked.mkv");
        let repeat_video = rep_dir.join("repeat.mkv");
        std::fs::write(&revoked_video, b"revoked-bytes").unwrap();
        std::fs::write(&repeat_video, b"repeat-bytes").unwrap();

        let db = Database::open_in_memory().unwrap();
        seed_media_item(
            &db,
            "c_orig_rev",
            "Revoked Media",
            "mf_orig_rev",
            revoked_video,
            13,
            74,
        )
        .await;
        seed_media_item(
            &db,
            "c_orig_rep",
            "Repeat Media",
            "mf_orig_rep",
            repeat_video,
            12,
            75,
        )
        .await;

        let hls_mgr = mock_hls_manager(
            "out=\"\"; for arg in \"$@\"; do out=\"$arg\"; done; printf '#EXTM3U\\n' > \"$out\"; exec sleep 60",
            4,
            hls_base.path(),
        );
        let app = MediaServerEngine::new(
            MediaServerConfig {
                record_playback_history: true,
                ..Default::default()
            },
            db.clone(),
        )
        .with_hls_manager(hls_mgr.clone())
        .with_user_token("alice", "alice-tok")
        .with_allowed_media_roots(vec![dir.path().to_path_buf()])
        .router();

        // 1. Revoked media file before stop records neither watch_events nor local_playback_stops.
        let start_rev = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/Videos/mf_orig_rev/hls/start")
                    .header("x-emby-token", "alice-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(start_rev.status(), StatusCode::OK);
        let sid_rev = serde_json::from_slice::<serde_json::Value>(
            &axum::body::to_bytes(start_rev.into_body(), 16 * 1024)
                .await
                .unwrap(),
        )
        .unwrap()["session_id"]
            .as_str()
            .unwrap()
            .to_string();

        let prog_rev = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/progress/mf_orig_rev")
                    .header("x-emby-token", "alice-tok")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"position_secs": 15.0, "duration_secs": 100.0}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(prog_rev.status(), StatusCode::OK);

        db.with_conn(|conn| {
            conn.execute(
                "UPDATE catalog_items SET kind = 'adult' WHERE id = 'c_orig_rev'",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        let stop_rev = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/hls/sessions/{sid_rev}/stop"))
                    .header("x-emby-token", "alice-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(stop_rev.status(), StatusCode::OK);
        let stop_count_after_rev: i64 = db
            .with_conn(|conn| {
                conn.query_row("SELECT COUNT(*) FROM local_playback_stops", [], |r| {
                    r.get(0)
                })
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .unwrap();
        assert_eq!(stop_count_after_rev, 0);

        // 2. Repeated playback sessions on an active media file record distinct stop provenance entries.
        for pos in [20.0, 95.0] {
            let start_rep = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/Videos/mf_orig_rep/hls/start")
                        .header("x-emby-token", "alice-tok")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(start_rep.status(), StatusCode::OK);
            let sid_rep = serde_json::from_slice::<serde_json::Value>(
                &axum::body::to_bytes(start_rep.into_body(), 16 * 1024)
                    .await
                    .unwrap(),
            )
            .unwrap()["session_id"]
                .as_str()
                .unwrap()
                .to_string();

            let prog_rep = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/progress/mf_orig_rep")
                        .header("x-emby-token", "alice-tok")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(format!(
                            r#"{{"position_secs": {pos}, "duration_secs": 100.0}}"#
                        )))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(prog_rep.status(), StatusCode::OK);

            let stop_rep = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(format!("/hls/sessions/{sid_rep}/stop"))
                        .header("x-emby-token", "alice-tok")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(stop_rep.status(), StatusCode::OK);
        }

        let rep_events = db.list_watch_events("c_orig_rep").await.unwrap();
        assert_eq!(rep_events.len(), 2);
        let mut expected_ids: Vec<String> = rep_events.iter().map(|e| e.id.clone()).collect();
        expected_ids.sort();
        let actual_stop_ids: Vec<String> = db
            .with_conn(|conn| {
                let mut stmt = conn
                    .prepare("SELECT event_id FROM local_playback_stops ORDER BY event_id ASC")
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map([], |r| r.get::<_, String>(0))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut out = Vec::new();
                for r in rows {
                    out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                }
                Ok(out)
            })
            .await
            .unwrap();
        assert_eq!(actual_stop_ids, expected_ids);

        hls_mgr.shutdown_all().await;
    }

    #[tokio::test]
    async fn build_hls_delivery_args_respects_remux_audio_and_video_modes() {
        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("test.db")).unwrap();
        let srv = MediaServerEngine::new(MediaServerConfig::default(), db);
        let input = Path::new("/dev/fd/0");
        let output = Path::new("/tmp/master.m3u8");

        let remux = srv.build_hls_delivery_args(input, output, playback_plan::Delivery::Remux);
        assert!(remux
            .windows(2)
            .any(|w| w == ["-protocol_whitelist", "file"]));
        assert!(remux.contains(&"-re".to_string()));
        assert!(remux
            .windows(4)
            .any(|w| w == ["-map", "0:v:0?", "-map", "0:a:0?"]));
        assert!(remux
            .windows(4)
            .any(|w| w == ["-c:v", "copy", "-c:a", "copy"]));
        assert!(remux
            .windows(2)
            .any(|w| w == ["-hls_flags", "delete_segments+temp_file"]));

        let audio =
            srv.build_hls_delivery_args(input, output, playback_plan::Delivery::AudioTranscode);
        assert!(audio
            .windows(2)
            .any(|w| w == ["-protocol_whitelist", "file"]));
        assert!(audio.contains(&"-re".to_string()));
        assert!(audio
            .windows(4)
            .any(|w| w == ["-map", "0:v:0?", "-map", "0:a:0?"]));
        assert!(audio.windows(2).any(|w| w == ["-c:v", "copy"]));
        assert!(audio
            .windows(6)
            .any(|w| w == ["-c:a", "aac", "-ac", "2", "-b:a", "128k"]));
        assert!(audio
            .windows(2)
            .any(|w| w == ["-hls_flags", "delete_segments+temp_file"]));

        let video =
            srv.build_hls_delivery_args(input, output, playback_plan::Delivery::VideoTranscode);
        assert_eq!(video, srv.build_hls_transcode_args(input, output));
    }

    #[tokio::test]
    async fn hls_start_supports_optional_resume_offset_reuse_and_validation() {
        let dir = tempdir().unwrap();
        let hls_base = tempdir().unwrap();
        let spawn_log = dir.path().join("spawns.log");
        let video = dir.path().join("resume.mkv");
        std::fs::write(&video, b"video-bytes").unwrap();

        let db = Database::open_in_memory().unwrap();
        seed_media_item(&db, "c_res", "Resume Film", "mf_res", video, 11, 77).await;

        let script = format!(
            "printf '%s\\n' \"$*\" >> \"{}\"; out=\"\"; for arg in \"$@\"; do out=\"$arg\"; done; printf '#EXTM3U\\n' > \"$out\"; exec sleep 60",
            spawn_log.display()
        );
        let hls_mgr = mock_hls_manager(&script, 2, hls_base.path());
        let srv = MediaServerEngine::new(MediaServerConfig::default(), db)
            .with_hls_manager(hls_mgr.clone())
            .with_user_token("alice", "alice-tok")
            .with_allowed_media_roots(vec![dir.path().to_path_buf()]);
        let app = Router::new().nest("/media", srv.router());

        let post_start = |body: Body, with_json_ct: bool| {
            let mut builder = Request::builder()
                .method("POST")
                .uri("/media/Videos/mf_res/hls/start")
                .header("x-emby-token", "alice-tok");
            if with_json_ct {
                builder = builder.header(header::CONTENT_TYPE, "application/json");
            }
            app.clone().oneshot(builder.body(body).unwrap())
        };
        let read_spawns = || {
            std::fs::read_to_string(&spawn_log)
                .unwrap_or_default()
                .lines()
                .map(str::to_string)
                .collect::<Vec<_>>()
        };
        let wait_for_spawns = |expected: usize| {
            let spawn_log = spawn_log.clone();
            async move {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                loop {
                    let raw = std::fs::read_to_string(&spawn_log).unwrap_or_default();
                    if raw.ends_with('\n') {
                        let spawns: Vec<String> = raw.lines().map(str::to_string).collect();
                        if spawns.len() >= expected {
                            return spawns;
                        }
                    }
                    assert!(
                        std::time::Instant::now() < deadline,
                        "timed out waiting for {expected} complete spawn log records; raw={raw:?}"
                    );
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            }
        };

        // 1. Bodyless POST defaults to 0.0 and uses the zero-offset path (no -ss).
        let r0 = post_start(Body::empty(), false).await.unwrap();
        assert_eq!(r0.status(), StatusCode::OK);
        let j0: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(r0.into_body(), 16 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(j0["reused"], false);
        assert_eq!(j0["position_secs"], 0.0);
        let sid0 = j0["session_id"].as_str().unwrap().to_string();
        let spawns1 = wait_for_spawns(1).await;
        assert_eq!(spawns1.len(), 1);
        assert!(!spawns1[0].contains("-ss "));

        // 2. Reusing while live with a nonzero body preserves existing 0.0 offset and spawns no child.
        let r_reuse = post_start(Body::from(r#"{"position_secs": 35.0}"#), true)
            .await
            .unwrap();
        assert_eq!(r_reuse.status(), StatusCode::OK);
        let j_reuse: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(r_reuse.into_body(), 16 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(j_reuse["reused"], true);
        assert_eq!(j_reuse["session_id"], sid0);
        assert_eq!(j_reuse["position_secs"], 0.0);
        assert_eq!(read_spawns().len(), 1);

        // 3. Seek to 95.5, then replay via /hls/start -> reports actual 95.5 offset without respawning.
        let r_seek = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/media/hls/sessions/{sid0}/seek"))
                    .header("x-emby-token", "alice-tok")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"position_secs": 95.5}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_seek.status(), StatusCode::OK);
        let j_seek: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(r_seek.into_body(), 16 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        let sid_sought = j_seek["session_id"].as_str().unwrap().to_string();
        let spawns2 = wait_for_spawns(2).await;
        assert_eq!(spawns2.len(), 2);

        let r_replay = post_start(Body::empty(), true).await.unwrap();
        assert_eq!(r_replay.status(), StatusCode::OK);
        let j_replay: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(r_replay.into_body(), 16 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(j_replay["reused"], true);
        assert_eq!(j_replay["session_id"], sid_sought);
        assert_eq!(j_replay["position_secs"], 95.5);
        assert_eq!(read_spawns().len(), 2);

        // 4. Stop session, verify invalid payloads are rejected before starting any child.
        let r_stop = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/media/hls/sessions/{sid_sought}/stop"))
                    .header("x-emby-token", "alice-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_stop.status(), StatusCode::OK);
        assert_eq!(hls_mgr.active_count().await, 0);

        for bad_body in [r#"{"position_secs": -5.0}"#, r#"{invalid-json"#] {
            let r_bad = post_start(Body::from(bad_body), true).await.unwrap();
            assert_eq!(r_bad.status(), StatusCode::BAD_REQUEST);
            assert_eq!(read_spawns().len(), 2);
            assert_eq!(hls_mgr.active_count().await, 0);
        }

        // 5. Fresh nonzero start uses accurate transcode args at 42.5 and reports 42.5.
        let r_nz = post_start(Body::from(r#"{"position_secs": 42.5}"#), true)
            .await
            .unwrap();
        assert_eq!(r_nz.status(), StatusCode::OK);
        let j_nz: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(r_nz.into_body(), 16 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(j_nz["reused"], false);
        assert_eq!(j_nz["position_secs"], 42.5);
        let spawns3 = wait_for_spawns(3).await;
        assert_eq!(spawns3.len(), 3);
        assert!(spawns3[2].contains("-ss 42.500"));
        assert!(spawns3[2].contains("-vf realtime"));

        // 6. Subsequent zero-offset start reuses the 42.5 session and preserves 42.5.
        let r_nz_reuse = post_start(Body::from(r#"{"position_secs": 0.0}"#), true)
            .await
            .unwrap();
        assert_eq!(r_nz_reuse.status(), StatusCode::OK);
        let j_nz_reuse: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(r_nz_reuse.into_body(), 16 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(j_nz_reuse["reused"], true);
        assert_eq!(j_nz_reuse["position_secs"], 42.5);
        assert_eq!(read_spawns().len(), 3);

        hls_mgr.shutdown_all().await;
    }

    #[tokio::test]
    async fn direct_play_range_edge_cases_and_zero_length_file_return_416_safely() {
        let dir = tempfile::tempdir().unwrap();
        let empty_file = dir.path().join("empty.mp4");
        std::fs::write(&empty_file, b"").unwrap();

        for bad_hdr in ["bytes=0-0", "bytes=0-", "bytes=-1", "bytes=-0"] {
            let hv = axum::http::HeaderValue::from_str(bad_hdr).unwrap();
            let resp = serve_range_file(&empty_file, Some(&hv)).await.unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::RANGE_NOT_SATISFIABLE,
                "expected 416 for empty file with Range: {bad_hdr}"
            );
            assert_eq!(
                resp.headers()
                    .get(header::CONTENT_RANGE)
                    .and_then(|v| v.to_str().ok()),
                Some("bytes */0")
            );
        }

        // Multi-range and inverted range fall back cleanly to 200 OK per RFC 9110 §14.1.2.
        let sample = dir.path().join("sample.mp4");
        std::fs::write(&sample, b"0123456789abcdef").unwrap();
        for ignore_hdr in ["bytes=0-1, 4-5", "bytes=10-5", "items=0-4"] {
            let hv = axum::http::HeaderValue::from_str(ignore_hdr).unwrap();
            let resp = serve_range_file(&sample, Some(&hv)).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            let body = axum::body::to_bytes(resp.into_body(), 1024).await.unwrap();
            assert_eq!(body.as_ref(), b"0123456789abcdef");
        }
    }

    #[tokio::test]
    async fn p15b_zero_byte_hls_segment_returns_502_no_store_and_revokes_session() {
        let dir = tempfile::tempdir().unwrap();
        let media_path = dir.path().join("sample.mkv");
        std::fs::write(&media_path, b"synthetic-media-payload-bytes").unwrap();
        let hls_dir = dir.path().join("hls-sessions");
        std::fs::create_dir_all(&hls_dir).unwrap();

        let db = Database::open_in_memory().unwrap();
        let meta = std::fs::metadata(&media_path).unwrap();
        seed_media_item(
            &db,
            "cat-zero-seg",
            "Zero Segment Film",
            "mf-zero-seg",
            media_path.clone(),
            meta.len(),
            9901,
        )
        .await;

        let hls_mgr = Arc::new(HlsSessionManager::with_base_dir(
            "/bin/sh",
            4,
            Duration::from_secs(60),
            hls_dir.clone(),
        ));
        let engine = MediaServerEngine::new(MediaServerConfig::default(), db)
            .with_allowed_media_roots(vec![dir.path().to_path_buf()])
            .with_user_token("alice", "tok-alice")
            .with_hls_manager(Arc::clone(&hls_mgr));

        // Seed an active verified session for alice with a 0-byte segment on disk.
        let (active_entry, _, handle) = open_playback_source(&engine, "mf-zero-seg").await.unwrap();
        let rev = playback_revision(&active_entry, &handle).unwrap();
        let started = hls_mgr
            .start_or_reuse_verified_for_user("alice", "mf-zero-seg", &rev, handle, |_| {
                vec!["-c".into(), "sleep 30".into()]
            })
            .await
            .unwrap();
        let zero_seg = started.session_dir.join("seg000.ts");
        std::fs::write(&zero_seg, b"").unwrap();
        assert_eq!(hls_mgr.active_count().await, 1);

        let app = engine.router();
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/Videos/mf-zero-seg/hls/seg000.ts")
                    .header("x-emby-token", "tok-alice")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);
        assert_eq!(
            resp.headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        assert!(!zero_seg.exists(), "0-byte segment must be deleted on disk");
        assert_eq!(
            hls_mgr.active_count().await,
            0,
            "broken session must be evicted immediately"
        );

        // Subsequent request must see 404 SessionNotFound (not cached 200 OK).
        let follow = app
            .oneshot(
                Request::builder()
                    .uri("/Videos/mf-zero-seg/hls/seg000.ts")
                    .header("x-emby-token", "tok-alice")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(follow.status(), StatusCode::NOT_FOUND);
        hls_mgr.shutdown_all().await;
    }

    #[tokio::test]
    async fn p15a_revision_binds_subtitles_range_headers_hls_and_progress() {
        let dir = tempfile::tempdir().unwrap();
        let media_path = dir.path().join("Movie.mkv");
        let sub_path = dir.path().join("Movie.en.srt");
        std::fs::write(&media_path, b"0123456789abcdef").unwrap();
        std::fs::write(&sub_path, "1\n00:00:01,000 --> 00:00:03,000\nLine one\n").unwrap();

        let db = Database::open_in_memory().unwrap();
        let meta = std::fs::metadata(&media_path).unwrap();
        seed_media_item(
            &db,
            "cat-rev-1",
            "Revision Film",
            "mf-rev-1",
            media_path.clone(),
            meta.len(),
            101,
        )
        .await;

        let engine = MediaServerEngine::new(MediaServerConfig::default(), db.clone())
            .with_allowed_media_roots(vec![dir.path().to_path_buf()])
            .with_user_token("alice", "tok-alice")
            .with_user_token("bob", "tok-bob");
        let app = engine.router();

        // 1. media-info returns opaque revision (no host path) + URLs, with no-store cache headers.
        let info_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/Videos/mf-rev-1/media-info")
                    .header("x-emby-token", "tok-alice")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(info_resp.status(), StatusCode::OK);
        assert_eq!(
            info_resp.headers().get(header::CACHE_CONTROL).unwrap(),
            "private, no-store"
        );
        let info_json: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(info_resp.into_body(), 16 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        let rev = info_json["revision"].as_str().unwrap().to_string();
        assert_eq!(rev.len(), 32);
        assert!(!rev.contains(&media_path.to_string_lossy().to_string()));

        // 2. Subtitle & Range 206/416 carry private, no-store and match active revision.
        let sub_ok = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/Videos/mf-rev-1/subtitles/0?rev={rev}"))
                    .header("x-emby-token", "tok-alice")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(sub_ok.status(), StatusCode::OK);
        assert_eq!(
            sub_ok.headers().get(header::CACHE_CONTROL).unwrap(),
            "private, no-store"
        );

        let range_ok = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/Videos/mf-rev-1/stream?rev={rev}"))
                    .header("x-emby-token", "tok-alice")
                    .header(header::RANGE, "bytes=0-3")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(range_ok.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            range_ok.headers().get(header::CACHE_CONTROL).unwrap(),
            "private, no-store"
        );

        // 3. Matching revision saves isolated progress; stale revision is rejected cleanly.
        let save_ok = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/progress/mf-rev-1")
                    .header("x-emby-token", "tok-alice")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::json!({
                            "position_secs": 42.0,
                            "duration_secs": 120.0,
                            "revision": rev,
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(save_ok.status(), StatusCode::OK);
        assert!(db
            .get_watch_progress("mf-rev-1", "bob")
            .await
            .unwrap()
            .is_none());

        for bad_uri in [
            "/Videos/mf-rev-1/subtitles/0?rev=deadbeef",
            "/Videos/mf-rev-1/stream?rev=deadbeef",
        ] {
            let stale = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(bad_uri)
                        .header("x-emby-token", "tok-alice")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(stale.status(), StatusCode::CONFLICT, "{bad_uri}");
        }

        let stale_prog = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/progress/mf-rev-1")
                    .header("x-emby-token", "tok-alice")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::json!({
                            "position_secs": 99.0,
                            "duration_secs": 120.0,
                            "revision": "deadbeef",
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(stale_prog.status(), StatusCode::CONFLICT);
        assert_eq!(
            db.get_watch_progress("mf-rev-1", "alice")
                .await
                .unwrap()
                .unwrap()
                .position_secs,
            42.0
        );
    }

    #[tokio::test]
    async fn p15b_media_info_negotiates_capabilities_rejects_incompatible_and_builds_fmp4_or_progressive(
    ) {
        let dir = tempfile::tempdir().unwrap();
        let media_path = dir.path().join("Compat.mkv");
        std::fs::write(&media_path, b"synthetic-bytes-for-capability-negotiation").unwrap();

        let hls_dir = dir.path().join("hls");
        std::fs::create_dir_all(&hls_dir).unwrap();
        let hls_mgr = Arc::new(HlsSessionManager::with_command_and_base_dir(
            "/bin/sh",
            vec!["-c".into()],
            4,
            Duration::from_secs(60),
            hls_dir,
        ));
        let log_file = dir.path().join("argv.log");
        let spawn_stub_mgr = Arc::new(HlsSessionManager::with_base_dir(
            "/bin/sh",
            4,
            Duration::from_secs(60),
            dir.path().join("hls-stub"),
        ));
        let _ = (hls_mgr, log_file);

        let db = Database::open_in_memory().unwrap();
        let meta = std::fs::metadata(&media_path).unwrap();
        seed_media_item(
            &db,
            "cat-cap-1",
            "Compat Film",
            "mf-cap-1",
            media_path.clone(),
            meta.len(),
            202,
        )
        .await;

        let engine = MediaServerEngine::new(MediaServerConfig::default(), db)
            .with_allowed_media_roots(vec![dir.path().to_path_buf()])
            .with_user_token("alice", "tok-alice")
            .with_hls_manager(Arc::clone(&spawn_stub_mgr));
        let app = engine.clone().router();

        // 1. Progressive fallback negotiated cleanly when client supports neither native nor MSE HLS.
        let prog_info = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/Videos/mf-cap-1/media-info?native_hls=false&mse_hls=false")
                    .header("x-emby-token", "tok-alice")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(prog_info.status(), StatusCode::OK);
        let prog_json: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(prog_info.into_body(), 16 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(prog_json["negotiation"]["supported"], true);
        assert_eq!(
            prog_json["negotiation"]["mode"],
            "progressive_mp4_transcode"
        );
        assert_eq!(
            prog_json["progressive_play_url"],
            "/media/Videos/mf-cap-1/stream?mode=transcode"
        );

        // 2. Unsupported combination fails pre-playback in media-info and returns 422 before spawning in /hls/start.
        let bad_info = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/Videos/mf-cap-1/media-info?containers=ogg&video_codecs=theora&audio_codecs=vorbis&native_hls=false&mse_hls=false&progressive_mp4=false")
                    .header("x-emby-token", "tok-alice")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_info.status(), StatusCode::OK);
        let bad_json: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(bad_info.into_body(), 16 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(bad_json["negotiation"]["supported"], false);

        let deny_start = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/Videos/mf-cap-1/hls/start")
                    .header("x-emby-token", "tok-alice")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::json!({
                            "capabilities": {
                                "containers": ["ogg"],
                                "video_codecs": ["theora"],
                                "audio_codecs": ["vorbis"],
                                "supports_native_hls": false,
                                "supports_mse_hls": false,
                                "supports_hls_fmp4": false,
                                "supports_progressive_mp4": false
                            }
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(deny_start.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(spawn_stub_mgr.active_count().await, 0);

        // 3. fMP4 & progressive command builders include init.m4s, alt audio mapping, and fragmented MP4.
        let fmp4_args = engine.build_hls_delivery_args_ext(
            Path::new("/dev/fd/0"),
            0.0,
            Path::new("/tmp/out/master.m3u8"),
            playback_plan::Delivery::AudioTranscode,
            true,
            1,
        );
        assert!(fmp4_args
            .windows(2)
            .any(|w| w == ["-hls_segment_type", "fmp4"]));
        assert!(fmp4_args
            .windows(2)
            .any(|w| w == ["-hls_fmp4_init_filename", "init.m4s"]));
        assert!(fmp4_args.windows(2).any(|w| w == ["-map", "0:a:1?"]));

        let prog_args = engine.build_progressive_mp4_args_at(
            Path::new("/dev/fd/0"),
            15.5,
            playback_plan::Delivery::VideoTranscode,
            1,
        );
        assert!(prog_args.windows(2).any(|w| w == ["-ss", "15.500"]));
        assert!(prog_args.windows(2).any(|w| w == ["-map", "0:a:1?"]));
        assert!(prog_args
            .windows(2)
            .any(|w| w == ["-movflags", "frag_keyframe+empty_moov+default_base_moof"]));

        // 4. Progressive transcode failing encoder surfaces 502 with no-store before sending 200 OK.
        let fail_prog = app
            .oneshot(
                Request::builder()
                    .uri("/Videos/mf-cap-1/stream?mode=transcode")
                    .header("x-emby-token", "tok-alice")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(fail_prog.status(), StatusCode::BAD_GATEWAY);
        assert_eq!(
            fail_prog.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-store"
        );

        spawn_stub_mgr.shutdown_all().await;
    }

    #[tokio::test]
    async fn playback_verification_capacity_errors_return_503_while_unverified_rows_stay_404() {
        use axum::body::to_bytes;
        use axum::http::Request;
        use monarr_core::{ByteVerificationAdmission, ByteVerifyPermit};
        use std::sync::Mutex;
        use tower::ServiceExt;

        enum GateMode {
            Allow,
            RateLimited(u64),
            Policy(&'static str),
        }

        struct TestByteVerifyGate(Mutex<GateMode>);

        #[async_trait]
        impl ByteVerificationAdmission for TestByteVerifyGate {
            async fn acquire_byte_verify(&self, _interactive: bool) -> Result<ByteVerifyPermit> {
                match *self.0.lock().unwrap_or_else(|e| e.into_inner()) {
                    GateMode::Allow => Ok(Box::new(())),
                    GateMode::RateLimited(retry_after_ms) => {
                        Err(MonarrError::RateLimited { retry_after_ms })
                    }
                    GateMode::Policy(msg) => Err(MonarrError::Policy(msg.to_string())),
                }
            }
        }

        let allowed_root = tempfile::tempdir().unwrap();
        let outside_root = tempfile::tempdir().unwrap();
        let allowed_file = allowed_root.path().join("verified.mp4");
        let outside_file = outside_root.path().join("outside.mp4");
        std::fs::write(&allowed_file, b"verified-playback-bytes").unwrap();
        std::fs::write(&outside_file, b"outside-playback-bytes").unwrap();

        let db = Database::open_in_memory().unwrap();
        seed_media_item(
            &db,
            "cat-503-ok",
            "Verified Film",
            "mf-503-ok",
            allowed_file.clone(),
            23,
            901,
        )
        .await;
        seed_media_item(
            &db,
            "cat-503-out",
            "Outside Film",
            "mf-503-out",
            outside_file.clone(),
            22,
            902,
        )
        .await;

        let gate = Arc::new(TestByteVerifyGate(Mutex::new(GateMode::RateLimited(2_500))));
        db.set_byte_verification_admission(Arc::clone(&gate) as Arc<dyn ByteVerificationAdmission>);

        let engine = MediaServerEngine::new(MediaServerConfig::default(), db.clone())
            .with_allowed_media_roots(vec![allowed_root.path().to_path_buf()])
            .with_user_token("alice", "tok-alice");
        let app = engine.router();

        // 1. RateLimited on byte verification returns 503 JSON with Retry-After (not 404).
        for uri in ["/Videos/mf-503-ok/stream", "/stream/mf-503-ok"] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(uri)
                        .header("x-emby-token", "tok-alice")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE, "uri={uri}");
            assert_eq!(resp.headers().get(header::RETRY_AFTER).unwrap(), "3");
            assert_eq!(
                resp.headers().get(header::CACHE_CONTROL).unwrap(),
                "private, no-store"
            );
            let body = to_bytes(resp.into_body(), 16 * 1024).await.unwrap();
            let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(json["code"], "verification_unavailable");
            assert_eq!(json["failure_kind"], "server");
        }

        // 2. Root confinement runs before byte verification and still fails closed with 403.
        let outside_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/Videos/mf-503-out/stream")
                    .header("x-emby-token", "tok-alice")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(outside_resp.status(), StatusCode::FORBIDDEN);

        // 3. Policy exhaustion returns 503 JSON with Retry-After: 1 and redacts internal detail.
        *gate.0.lock().unwrap() = GateMode::Policy("internal-capacity-detail");
        let policy_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/Videos/mf-503-ok/stream")
                    .header("x-emby-token", "tok-alice")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(policy_resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(policy_resp.headers().get(header::RETRY_AFTER).unwrap(), "1");
        let policy_body = to_bytes(policy_resp.into_body(), 16 * 1024).await.unwrap();
        let policy_text = String::from_utf8_lossy(&policy_body);
        assert!(!policy_text.contains("internal-capacity-detail"));
        let policy_json: serde_json::Value = serde_json::from_slice(&policy_body).unwrap();
        assert_eq!(policy_json["code"], "verification_unavailable");

        // 4. Unverified row without media_file_revisions still fails closed with 404.
        *gate.0.lock().unwrap() = GateMode::Allow;
        db.with_conn(|conn| {
            conn.execute(
                "DELETE FROM media_file_revisions WHERE media_file_id = 'mf-503-ok'",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();
        let missing_resp = app
            .oneshot(
                Request::builder()
                    .uri("/Videos/mf-503-ok/stream")
                    .header("x-emby-token", "tok-alice")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(missing_resp.status(), StatusCode::NOT_FOUND);
        let missing_body = to_bytes(missing_resp.into_body(), 16 * 1024).await.unwrap();
        assert_eq!(missing_body.as_ref(), b"media file not found");
    }

    #[tokio::test]
    async fn vaapi_qsv_nvenc_pipeline_args_and_hw_fallback() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let input = Path::new("/dev/fd/0");
        let output = Path::new("/tmp/out/master.m3u8");

        // VAAPI args valid at start_secs = 0.0 and > 0.0.
        let vaapi = MediaServerEngine::new(
            MediaServerConfig {
                hw_accel: HwAccelMode::Vaapi,
                ..Default::default()
            },
            db.clone(),
        )
        .with_vaapi_device("/dev/dri/renderD129");
        let v0 = vaapi.build_hls_delivery_args_ext(
            input,
            0.0,
            output,
            playback_plan::Delivery::VideoTranscode,
            true,
            0,
        );
        assert!(v0
            .windows(2)
            .any(|w| w == ["-init_hw_device", "vaapi=va:/dev/dri/renderD129"]));
        assert!(v0.windows(2).any(|w| w == ["-filter_hw_device", "va"]));
        assert!(v0.windows(2).any(|w| w == ["-vf", "format=nv12,hwupload"]));
        let v10 = vaapi.build_hls_delivery_args_ext(
            input,
            10.0,
            output,
            playback_plan::Delivery::VideoTranscode,
            true,
            0,
        );
        assert!(v10
            .windows(2)
            .any(|w| w == ["-vf", "realtime,format=nv12,hwupload"]));
        assert!(v10.windows(2).any(|w| w == ["-af", "arealtime"]));

        // QSV and NVENC use -hwaccel auto and enforce 8-bit formats.
        let qsv = MediaServerEngine::new(
            MediaServerConfig {
                hw_accel: HwAccelMode::Qsv,
                ..Default::default()
            },
            db.clone(),
        );
        let q0 = qsv.build_hls_delivery_args_ext(
            input,
            0.0,
            output,
            playback_plan::Delivery::VideoTranscode,
            false,
            0,
        );
        assert!(q0.windows(2).any(|w| w == ["-hwaccel", "auto"]));
        assert!(q0
            .windows(2)
            .any(|w| w == ["-vf", "format=nv12,hwupload=extra_hw_frames=64"]));

        let nvenc = MediaServerEngine::new(
            MediaServerConfig {
                hw_accel: HwAccelMode::Nvenc,
                ..Default::default()
            },
            db.clone(),
        );
        let n0 = nvenc.build_hls_delivery_args_ext(
            input,
            0.0,
            output,
            playback_plan::Delivery::VideoTranscode,
            false,
            0,
        );
        assert!(n0.windows(2).any(|w| w == ["-hwaccel", "auto"]));
        assert!(n0.windows(2).any(|w| w == ["-pix_fmt", "yuv420p"]));

        // HEVC copy into fMP4 emits -tag:v hvc1.
        let hevc_fmp4 = vaapi.build_hls_delivery_args_with_codec(
            input,
            0.0,
            output,
            playback_plan::Delivery::Remux,
            true,
            0,
            Some("hevc"),
        );
        assert!(hevc_fmp4.windows(2).any(|w| w == ["-tag:v", "hvc1"]));

        // HW->SW fallback retries libx264 on progressive device error when opted in.
        let video = dir.path().join("hwfb.mp4");
        std::fs::write(&video, b"dummy-video-bytes").unwrap();
        seed_media_item(&db, "c_hwfb", "HW Fallback Film", "mf_hwfb", video, 17, 701).await;
        let script = "case \"$*\" in *h264_vaapi*) echo 'vaapi device /dev/dri/renderD128 unavailable' >&2; exit 2;; *libx264*) printf 'FAKE-MP4-BYTES';; *) exit 3;; esac";
        let mgr = mock_hls_manager(script, 2, dir.path());
        let app = vaapi
            .with_allowed_media_roots(vec![dir.path().to_path_buf()])
            .with_hls_manager(mgr)
            .with_user_token("alice", "tok-a")
            .with_hw_sw_fallback(true)
            .router();
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/Videos/mf_hwfb/stream?mode=transcode")
                    .header("x-emby-token", "tok-a")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), 4096).await.unwrap();
        assert_eq!(&bytes[..], b"FAKE-MP4-BYTES");
    }

    #[tokio::test]
    async fn msv06_master_m3u8_vaapi_device_loss_returns_502_device_lost() {
        let dir = tempdir().unwrap();
        let hls_base = tempdir().unwrap();
        let video = dir.path().join("devloss.mkv");
        std::fs::write(&video, b"bytes").unwrap();
        let db = Database::open_in_memory().unwrap();
        seed_media_item(&db, "c_dl", "Dev Loss", "mf_dl", video, 5, 702).await;
        let mgr = mock_hls_manager(
            "echo 'vaapi device /dev/dri/renderD128 unavailable' >&2; exit 2",
            2,
            hls_base.path(),
        );
        let app = MediaServerEngine::new(MediaServerConfig::default(), db)
            .with_hls_manager(mgr.clone())
            .with_allowed_media_roots(vec![dir.path().to_path_buf()])
            .with_user_token("alice", "tok-a")
            .router();
        let start = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/Videos/mf_dl/hls/start")
                    .header("x-emby-token", "tok-a")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(start.status(), StatusCode::OK);

        let master = app
            .oneshot(
                Request::builder()
                    .uri("/Videos/mf_dl/hls/master.m3u8")
                    .header("x-emby-token", "tok-a")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(master.status(), StatusCode::BAD_GATEWAY);
        let body: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(master.into_body(), 16 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(body["code"], "device_lost");
        assert_eq!(body["failure_kind"], "device");
        mgr.shutdown_all().await;
    }

    #[tokio::test]
    async fn msv08_hls_start_rejects_progressive_only_client_with_422() {
        let dir = tempdir().unwrap();
        let hls_base = tempdir().unwrap();
        let video = dir.path().join("progonly.mkv");
        std::fs::write(&video, b"bytes").unwrap();
        let db = Database::open_in_memory().unwrap();
        seed_media_item(&db, "c_po", "Prog Only", "mf_po", video, 5, 703).await;
        let mgr = mock_hls_manager("exec sleep 30", 2, hls_base.path());
        let app = MediaServerEngine::new(MediaServerConfig::default(), db)
            .with_hls_manager(mgr.clone())
            .with_allowed_media_roots(vec![dir.path().to_path_buf()])
            .with_user_token("alice", "tok-a")
            .router();
        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/Videos/mf_po/hls/start")
                    .header("x-emby-token", "tok-a")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::json!({
                            "capabilities": {
                                "supports_native_hls": false,
                                "supports_mse_hls": false,
                                "supports_hls_fmp4": false,
                                "supports_progressive_mp4": true
                            }
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let json: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(resp.into_body(), 16 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(json["code"], "progressive_only");
        assert_eq!(
            json["progressive_play_url"],
            "/media/Videos/mf_po/stream?mode=transcode"
        );
        assert_eq!(mgr.active_count().await, 0);
    }

    #[tokio::test]
    async fn msv07_transient_503_does_not_destroy_active_hls_session() {
        use monarr_core::{ByteVerificationAdmission, ByteVerifyPermit};
        use std::sync::Mutex;

        let allowed = tempdir().unwrap();
        let hls_base = tempdir().unwrap();
        let media = allowed.path().join("live503.mkv");
        std::fs::write(&media, b"segment-bytes").unwrap();
        let db = Database::open_in_memory().unwrap();
        seed_media_item(&db, "c_t503", "Live 503", "mf_t503", media, 13, 704).await;

        struct ToggleGate(Mutex<bool>);
        #[async_trait]
        impl ByteVerificationAdmission for ToggleGate {
            async fn acquire_byte_verify(&self, _interactive: bool) -> Result<ByteVerifyPermit> {
                if *self.0.lock().unwrap() {
                    Err(MonarrError::RateLimited {
                        retry_after_ms: 1000,
                    })
                } else {
                    Ok(Box::new(()))
                }
            }
        }
        let gate = Arc::new(ToggleGate(Mutex::new(false)));
        db.set_byte_verification_admission(Arc::clone(&gate) as Arc<dyn ByteVerificationAdmission>);
        let script = "out=''; for a in \"$@\"; do out=\"$a\"; done; dir=$(dirname \"$out\"); printf 'tsdata' > \"$dir/seg_000.ts\"; printf '#EXTM3U\\n' > \"$out\"; exec sleep 30";
        let mgr = mock_hls_manager(script, 2, hls_base.path());
        let app = MediaServerEngine::new(MediaServerConfig::default(), db)
            .with_hls_manager(mgr.clone())
            .with_allowed_media_roots(vec![allowed.path().to_path_buf()])
            .with_user_token("alice", "tok-a")
            .router();

        let start = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/Videos/mf_t503/hls/start")
                    .header("x-emby-token", "tok-a")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(start.status(), StatusCode::OK);
        let master = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/Videos/mf_t503/hls/master.m3u8")
                    .header("x-emby-token", "tok-a")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(master.status(), StatusCode::OK);

        *gate.0.lock().unwrap() = true;
        let busy = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/Videos/mf_t503/hls/seg_000.ts")
                    .header("x-emby-token", "tok-a")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(busy.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(mgr.active_count().await, 1);

        *gate.0.lock().unwrap() = false;
        let recovered = app
            .oneshot(
                Request::builder()
                    .uri("/Videos/mf_t503/hls/seg_000.ts")
                    .header("x-emby-token", "tok-a")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(recovered.status(), StatusCode::OK);
        mgr.shutdown_all().await;
    }

    #[tokio::test]
    async fn msv10_notify_webhook_posts_redacts_and_live_config_gates_playback() {
        use axum::http::Method;
        use tokio::net::TcpListener;

        let seen_method = Arc::new(std::sync::Mutex::new(None::<Method>));
        let sm = Arc::clone(&seen_method);
        let wh_app = Router::new().route(
            "/Library/Refresh",
            axum::routing::any(move |method: Method| {
                let sm = Arc::clone(&sm);
                async move {
                    *sm.lock().unwrap() = Some(method);
                    StatusCode::NO_CONTENT
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, wh_app).await;
        });

        let dir = tempdir().unwrap();
        let video = dir.path().join("livecfg.mp4");
        std::fs::write(&video, b"0123456789").unwrap();
        let db = Database::open_in_memory().unwrap();
        seed_media_item(&db, "c_lc", "Live Cfg", "mf_lc", video, 10, 705).await;

        let cfg = MediaServerConfig {
            external_webhooks: vec![
                monarr_core::config::ExternalMediaWebhook {
                    name: "jf".into(),
                    kind: "jellyfin".into(),
                    url: format!("http://{addr}/Library/Refresh"),
                    token: Some(monarr_core::SecretString::new("tok-jf")),
                },
                monarr_core::config::ExternalMediaWebhook {
                    name: "dead".into(),
                    kind: "jellyfin".into(),
                    url: "http://127.0.0.1:1/Library/Refresh?api_key=supersecret".into(),
                    token: None,
                },
            ],
            ..Default::default()
        };
        let eng = MediaServerEngine::new(cfg.clone(), db)
            .with_allowed_media_roots(vec![dir.path().to_path_buf()])
            .with_user_token("alice", "tok-a");
        let results = eng.notify_external_refresh().await;
        assert_eq!(results[0].1, Ok(204));
        assert_eq!(*seen_method.lock().unwrap(), Some(Method::POST));
        let err_msg = results[1].1.as_ref().unwrap_err();
        assert!(!err_msg.contains("supersecret"), "secret leaked: {err_msg}");
        server_task.abort();

        // Live config disable blocks playback endpoints immediately without restart.
        let app = eng.clone().router();
        eng.update_config(MediaServerConfig {
            enable_web_player: false,
            enable_jellyfin_compat: false,
            ..cfg
        });
        let blocked = app
            .oneshot(
                Request::builder()
                    .uri("/Videos/mf_lc/stream")
                    .header("x-emby-token", "tok-a")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(blocked.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn msv12_msv13_persisted_jf_id_items_cap_head_transcode_sanitized_sub_and_dup_headers() {
        let dir = tempdir().unwrap();
        let video = dir.path().join("demo.mp4");
        std::fs::write(&video, b"0123456789").unwrap();
        let big_srt = dir.path().join("demo.eng.srt");
        // Oversized subtitle (> 4 MiB)
        std::fs::write(&big_srt, vec![b'a'; 4 * 1024 * 1024 + 10]).unwrap();

        let db = Database::open_in_memory().unwrap();
        seed_media_item(&db, "c_m12", "Demo", "mf_m12", video, 10, 706).await;

        let bad_bin = dir.path().join("must-not-run.sh");
        let marker = dir.path().join("ran");
        std::fs::write(
            &bad_bin,
            format!("#!/bin/sh\n: > \"{}\"\nexit 1\n", marker.display()),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut p = std::fs::metadata(&bad_bin).unwrap().permissions();
            p.set_mode(0o755);
            std::fs::set_permissions(&bad_bin, p).unwrap();
        }
        let mgr = Arc::new(HlsSessionManager::with_base_dir(
            bad_bin.to_string_lossy().to_string(),
            2,
            Duration::from_secs(60),
            dir.path(),
        ));
        let eng = MediaServerEngine::new(MediaServerConfig::default(), db.clone())
            .with_hls_manager(mgr)
            .with_allowed_media_roots(vec![dir.path().to_path_buf()])
            .with_user_token("admin", "tok-admin");
        let app = eng.router();

        // 1. Jellyfin public info persists a non-hardcoded UUID across calls.
        let r1: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(
                app.clone()
                    .oneshot(
                        Request::builder()
                            .uri("/System/Info/Public")
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap()
                    .into_body(),
                4096,
            )
            .await
            .unwrap(),
        )
        .unwrap();
        let id1 = r1["Id"].as_str().unwrap();
        assert_ne!(id1, "monarr-mediaserver-01");
        let persisted = db.get_kv(KV_JELLYFIN_SERVER_ID).await.unwrap().unwrap();
        assert_eq!(persisted.as_str(), Some(id1));

        // 2. HEAD transcode returns 200 without invoking FFmpeg.
        let head = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("HEAD")
                    .uri("/Videos/mf_m12/stream?mode=transcode")
                    .header("x-emby-token", "tok-admin")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(head.status(), StatusCode::OK);
        assert!(!marker.exists(), "HEAD transcode must not spawn ffmpeg");

        // 3. Oversized subtitle returns 413 without leaking host path.
        let sub_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/Videos/mf_m12/subtitles/0")
                    .header("x-emby-token", "tok-admin")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(sub_resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
        let sub_body = String::from_utf8(
            axum::body::to_bytes(sub_resp.into_body(), 4096)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(!sub_body.contains(&dir.path().to_string_lossy().to_string()));

        // 4. Duplicate X-Monarr-User headers are rejected.
        let dup_resp = app
            .oneshot(
                Request::builder()
                    .uri("/Items")
                    .header("x-emby-token", "tok-admin")
                    .header("x-monarr-user", "alice")
                    .header("x-monarr-user", "bob")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(dup_resp.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn p1_13_and_p1_18_idle_timeout_reader_and_dlna_jellyfin_honesty() {
        let (_writer, reader_half) = tokio::io::duplex(1024);
        let mut timed = IdleTimeoutReader::new(reader_half, Duration::from_millis(40));
        let mut buf = [0u8; 32];
        let err = timed
            .read(&mut buf)
            .await
            .expect_err("stalled progressive reader must time out");
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);

        let dlna_cfg = MediaServerConfig {
            enable_dlna: true,
            ..Default::default()
        };
        assert!(MediaServerEngine::validate_config(&dlna_cfg).is_err());
        assert!(MediaServerEngine::validate_config(&MediaServerConfig::default()).is_ok());

        let db = Database::open_in_memory().unwrap();
        let srv = MediaServerEngine::new(dlna_cfg, db);
        let st = srv.status().await.unwrap();
        assert_eq!(st.jellyfin_compat_scope, JELLYFIN_COMPAT_SHIM_SCOPE);
        assert!(!st.dlna_supported);
        assert_eq!(st.dlna_status_note, Some(DLNA_UNSUPPORTED_NOTE));
        assert!(srv.description().contains("playback-complete Jellyfin"));
    }
}

#[cfg(test)]
mod hls_stream_tests;
#[cfg(test)]
mod playback_plan_tests;
