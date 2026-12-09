pub mod hls;

use async_trait::async_trait;
use axum::body::Body;
use axum::extract::{ConnectInfo, Extension, Path as AxumPath, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::Utc;
use hls::{HlsError, HlsSessionManager, DEFAULT_HLS_IDLE_TIMEOUT, DEFAULT_MAX_HLS_SESSIONS};
use monarr_core::config::{HwAccelMode, MediaServerConfig};
use monarr_core::net::canonicalize_ip;
use monarr_core::{CatalogItem, Module, ModuleId, MonarrError, Result};
use monarr_db::{Database, MediaFileEntry, WatchProgressRow};
use monarr_kernel::{validate_http_url_with_policy, HttpClientPool, IpScopePolicy};
use monarr_postprocess::subtitles::{
    discover_subtitles, load_subtitle_as_vtt, SubtitleTrack, SubtitleTrackInfo,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::SeekFrom;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::io::ReaderStream;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

const JELLYFIN_TICKS_PER_SEC: f64 = 10_000_000.0;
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

#[derive(Clone)]
pub struct MediaServerEngine {
    cfg: MediaServerConfig,
    db: Database,
    http: reqwest::Client,
    hls: Arc<HlsSessionManager>,
    auth_tokens: Arc<HashMap<String, Option<String>>>,
    allow_anonymous: bool,
    allowed_media_roots: Arc<Vec<PathBuf>>,
    trusted_internal_headers: Arc<Vec<(String, String)>>,
    vaapi_device: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct MediaServerStatus {
    pub server_name: String,
    pub web_player_enabled: bool,
    pub jellyfin_compat_enabled: bool,
    pub dlna_enabled: bool,
    pub dlna_supported: bool,
    pub hw_accel: HwAccelMode,
    pub indexed_media_files: usize,
}

#[derive(Debug, Deserialize)]
pub struct ProgressUpdate {
    pub profile_name: Option<String>,
    pub position_secs: f64,
    pub duration_secs: f64,
    pub completed: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub struct ProfileQuery {
    pub profile: Option<String>,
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
}

#[derive(Debug, Deserialize)]
pub struct ItemsQuery {
    pub kind: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct SeekRequest {
    pub position_secs: f64,
}

impl MediaServerEngine {
    pub fn new(cfg: MediaServerConfig, db: Database) -> Self {
        let hls = Arc::new(HlsSessionManager::new(
            cfg.ffmpeg_bin.clone(),
            DEFAULT_MAX_HLS_SESSIONS,
            DEFAULT_HLS_IDLE_TIMEOUT,
        ));
        let http = HttpClientPool::shared().no_redirect_lan_safe().clone();
        Self {
            cfg,
            db,
            http,
            hls,
            auth_tokens: Arc::new(HashMap::new()),
            allow_anonymous: false,
            allowed_media_roots: Arc::new(Vec::new()),
            trusted_internal_headers: Arc::new(Vec::new()),
            vaapi_device: default_vaapi_device_from_env(),
        }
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
    pub fn with_allowed_media_roots(mut self, roots: Vec<PathBuf>) -> Self {
        self.allowed_media_roots = Arc::new(
            roots
                .into_iter()
                .filter(|p| !p.as_os_str().is_empty())
                .collect(),
        );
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

    fn has_auth_tokens(&self) -> bool {
        !self.auth_tokens.is_empty()
    }

    /// Override the HLS session manager (primarily for custom `ffmpeg` paths or limits in tests).
    pub fn with_hls_manager(mut self, hls: Arc<HlsSessionManager>) -> Self {
        self.hls = hls;
        self
    }

    pub fn hls_manager(&self) -> &Arc<HlsSessionManager> {
        &self.hls
    }

    pub async fn status(&self) -> Result<MediaServerStatus> {
        let files = self.db.list_media_files(None).await?;
        Ok(MediaServerStatus {
            server_name: self.cfg.server_name.clone(),
            web_player_enabled: self.cfg.enable_web_player,
            jellyfin_compat_enabled: self.cfg.enable_jellyfin_compat,
            dlna_enabled: self.cfg.enable_dlna,
            dlna_supported: false,
            hw_accel: self.cfg.hw_accel,
            indexed_media_files: files.len(),
        })
    }

    /// Build an `ffmpeg` HLS transcode command respecting configured HW acceleration.
    pub fn build_hls_transcode_args(&self, input: &Path, output_m3u8: &Path) -> Vec<String> {
        self.build_hls_transcode_args_at(input, 0.0, output_m3u8)
    }

    /// Build an `ffmpeg` HLS transcode command starting at `start_secs` (when > 0).
    pub fn build_hls_transcode_args_at(
        &self,
        input: &Path,
        start_secs: f64,
        output_m3u8: &Path,
    ) -> Vec<String> {
        let mut args = vec!["-hide_banner".into(), "-y".into()];
        match self.cfg.hw_accel {
            HwAccelMode::Vaapi => {
                args.extend([
                    "-hwaccel".into(),
                    "vaapi".into(),
                    "-vaapi_device".into(),
                    self.vaapi_device.clone(),
                ]);
            }
            HwAccelMode::Qsv => {
                args.extend(["-hwaccel".into(), "qsv".into()]);
            }
            HwAccelMode::Nvenc => {
                args.extend(["-hwaccel".into(), "cuda".into()]);
            }
            HwAccelMode::VideoToolbox => {
                args.extend(["-hwaccel".into(), "videotoolbox".into()]);
            }
            HwAccelMode::None => {}
        }
        if start_secs.is_finite() && start_secs > 0.0 {
            args.extend(["-ss".into(), format!("{start_secs:.3}")]);
        }
        args.extend([
            "-i".into(),
            input.to_string_lossy().to_string(),
            "-c:v".into(),
            match self.cfg.hw_accel {
                HwAccelMode::VideoToolbox => "h264_videotoolbox".into(),
                HwAccelMode::Nvenc => "h264_nvenc".into(),
                HwAccelMode::Qsv => "h264_qsv".into(),
                HwAccelMode::Vaapi => "h264_vaapi".into(),
                HwAccelMode::None => "libx264".into(),
            },
            "-c:a".into(),
            "aac".into(),
            "-f".into(),
            "hls".into(),
            "-hls_time".into(),
            "6".into(),
            "-hls_list_size".into(),
            "30".into(),
            "-hls_flags".into(),
            "delete_segments+append_list".into(),
            output_m3u8.to_string_lossy().to_string(),
        ]);
        args
    }

    /// Notify configured external Plex/Jellyfin servers to refresh their libraries during migration.
    pub async fn notify_external_refresh(&self) -> Vec<(String, std::result::Result<u16, String>)> {
        let mut results = Vec::new();
        for wh in &self.cfg.external_webhooks {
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
            let mut req = self.http.get(parsed_url).timeout(Duration::from_secs(15));
            if let Some(tok) = &wh.token {
                if wh.kind.eq_ignore_ascii_case("plex") {
                    req = req.header("X-Plex-Token", tok.expose_secret());
                } else {
                    req = req.header("X-Emby-Token", tok.expose_secret());
                }
            }
            let outcome = match req.send().await {
                Ok(r) => Ok(r.status().as_u16()),
                Err(e) => Err(e.to_string()),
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
            );

        if self.cfg.enable_jellyfin_compat {
            router = router
                .route("/System/Info/Public", get(jellyfin_public_info))
                .route("/Items", get(jellyfin_list_items))
                .route("/Items/Resume", get(resume_items_handler))
                .route("/Users/{uid}/Items/Resume", get(user_resume_items_handler))
                .route(
                    "/Sessions/Playing/Progress",
                    post(jellyfin_playing_progress_handler),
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

fn jellyfin_type_for_parent(parent: Option<&CatalogItem>) -> &'static str {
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

fn item_name_for_file(f: &MediaFileEntry, parent: Option<&CatalogItem>) -> String {
    parent.map(|p| p.title.clone()).unwrap_or_else(|| {
        f.path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default()
    })
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn validate_uid(raw: &str) -> std::result::Result<String, Response> {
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

fn parse_mediabrowser_field(header_val: &str, field_name: &str) -> Option<String> {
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
        if let Some(val) = headers.get(hname) {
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
        if let Some(val) = headers.get(hname).and_then(|v| v.to_str().ok()) {
            if let Some(raw_uid) = parse_mediabrowser_field(val, "userid") {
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

fn verify_token<'a>(srv: &'a MediaServerEngine, presented: &str) -> Option<&'a Option<String>> {
    let mut matched = None;
    for (tok, bound_uid) in srv.auth_tokens.iter() {
        if ct_eq(tok.as_bytes(), presented.as_bytes()) {
            matched = Some(bound_uid);
        }
    }
    matched
}

fn has_proxy_forwarding_header(headers: &HeaderMap) -> bool {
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

fn extract_peer_ip(peer: Option<Extension<ConnectInfo<SocketAddr>>>) -> Option<IpAddr> {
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

fn extract_authenticated_uid(
    srv: &MediaServerEngine,
    headers: &HeaderMap,
    peer_ip: Option<IpAddr>,
) -> std::result::Result<Option<String>, Response> {
    let asserted_uid = extract_asserted_uid_headers(headers)?;
    let presented_tok = extract_presented_token(headers)?;

    if has_trusted_internal_header(srv, headers) {
        return Ok(asserted_uid);
    }

    if srv.has_auth_tokens() {
        let Some(tok) = presented_tok else {
            return Err((
                StatusCode::UNAUTHORIZED,
                Json(serde_json::json!({ "error": "authentication token required" })),
            )
                .into_response());
        };
        let Some(bound_uid) = verify_token(srv, &tok) else {
            return Err((
                StatusCode::UNAUTHORIZED,
                Json(serde_json::json!({ "error": "invalid authentication token" })),
            )
                .into_response());
        };
        if let Some(expected_uid) = bound_uid {
            if let Some(ref claimed) = asserted_uid {
                if claimed != expected_uid {
                    return Err((
                        StatusCode::FORBIDDEN,
                        Json(serde_json::json!({ "error": "asserted user id does not match authenticated token" })),
                    )
                        .into_response());
                }
            }
            return Ok(Some(expected_uid.clone()));
        }
        return Ok(asserted_uid);
    }

    // No tokens configured: fail closed unless explicitly opted in for direct loopback / tests.
    // Even with allow_anonymous=true, refuse non-loopback peers, proxy-forwarded requests,
    // and unverified user-identity or token assertions.
    if asserted_uid.is_some() || presented_tok.is_some() {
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

fn require_authenticated_request(
    srv: &MediaServerEngine,
    headers: &HeaderMap,
    peer_ip: Option<IpAddr>,
) -> std::result::Result<(), Response> {
    extract_authenticated_uid(srv, headers, peer_ip).map(|_| ())
}

fn resolve_effective_uid(
    srv: &MediaServerEngine,
    headers: &HeaderMap,
    peer_ip: Option<IpAddr>,
) -> std::result::Result<String, Response> {
    Ok(extract_authenticated_uid(srv, headers, peer_ip)?.unwrap_or_else(|| "default".to_string()))
}

fn resolve_profile_for_uid(
    srv: &MediaServerEngine,
    headers: &HeaderMap,
    peer_ip: Option<IpAddr>,
    requested_profile: Option<String>,
) -> std::result::Result<String, Response> {
    match extract_authenticated_uid(srv, headers, peer_ip)? {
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

async fn resolve_allowed_media_path(
    srv: &MediaServerEngine,
    raw_path: &Path,
) -> std::result::Result<PathBuf, Response> {
    if srv.allowed_media_roots.is_empty() {
        return Err((
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({
                "error": "media access denied: allowed_media_roots is not configured (fail-closed)"
            })),
        )
            .into_response());
    }
    let roots = Arc::clone(&srv.allowed_media_roots);
    let path = raw_path.to_path_buf();
    tokio::task::spawn_blocking(move || {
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
        let allowed = roots.iter().any(|root| {
            std::fs::canonicalize(root)
                .ok()
                .is_some_and(|canon_root| canon_file.starts_with(&canon_root))
        });
        if !allowed {
            return Err((
                StatusCode::FORBIDDEN,
                Json(serde_json::json!({
                    "error": "media file path is outside configured allowed_media_roots"
                })),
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

fn jellyfin_disabled_response() -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(serde_json::json!({ "error": "Jellyfin compatibility API is disabled" })),
    )
        .into_response()
}

fn hls_err_response(err: HlsError) -> Response {
    match err {
        HlsError::Forbidden => (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({ "error": "access denied: session belongs to another user" })),
        )
            .into_response(),
        HlsError::SessionNotFound => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "no active HLS session" })),
        )
            .into_response(),
        HlsError::InvalidSegment(seg) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": format!("invalid HLS segment: {seg}") })),
        )
            .into_response(),
        HlsError::InvalidSeek(msg) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": msg })),
        )
            .into_response(),
        HlsError::CapacityExceeded { max } => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({
                "error": format!("HLS transcode capacity exceeded (max {max} concurrent sessions)")
            })),
        )
            .into_response(),
        e => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

async fn jellyfin_public_info(State(srv): State<MediaServerEngine>) -> Response {
    if !srv.cfg.enable_jellyfin_compat {
        return jellyfin_disabled_response();
    }
    Json(serde_json::json!({
        "ServerName": srv.cfg.server_name,
        "Version": "10.9.0-monarr",
        "ProductName": "Monarr MediaServer",
        "Id": "monarr-mediaserver-01",
        "StartupWizardCompleted": true
    }))
    .into_response()
}

async fn jellyfin_list_items(
    State(srv): State<MediaServerEngine>,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    Query(q): Query<ItemsQuery>,
) -> Response {
    if !srv.cfg.enable_jellyfin_compat {
        return jellyfin_disabled_response();
    }
    if let Err(resp) = require_authenticated_request(&srv, &headers, extract_peer_ip(peer)) {
        return resp;
    }
    let files = srv.db.list_media_files(None).await.unwrap_or_default();
    let catalog = srv.db.list_catalog_items(None).await.unwrap_or_default();
    let catalog_by_id: HashMap<&str, &CatalogItem> =
        catalog.iter().map(|c| (c.id.as_str(), c)).collect();
    let items: Vec<serde_json::Value> = files
        .into_iter()
        .filter_map(|f| {
            let parent = catalog_by_id.get(f.catalog_item_id.as_str()).copied();
            if let Some(ref k) = q.kind {
                if parent.map(|p| p.kind.as_str()) != Some(k.as_str()) {
                    return None;
                }
            }
            Some(serde_json::json!({
                "Id": f.id,
                "Name": item_name_for_file(&f, parent),
                "Type": jellyfin_type_for_parent(parent),
                "ProductionYear": parent.and_then(|p| p.year),
                "Size": f.size_bytes,
                "Quality": f.quality_label,
                "StreamUrl": format!("/media/stream/{}", f.id),
            }))
        })
        .collect();
    Json(serde_json::json!({
        "TotalRecordCount": items.len(),
        "Items": items
    }))
    .into_response()
}

async fn build_resume_items_response(
    srv: &MediaServerEngine,
    profile: String,
    limit: Option<usize>,
) -> Response {
    let files = srv.db.list_media_files(None).await.unwrap_or_default();
    let catalog = srv.db.list_catalog_items(None).await.unwrap_or_default();
    let catalog_by_id: HashMap<&str, &CatalogItem> =
        catalog.iter().map(|c| (c.id.as_str(), c)).collect();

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

    let mut pairs: Vec<(MediaFileEntry, WatchProgressRow)> = Vec::new();
    for f in files {
        if let Some(progress) = progress_by_file.remove(&f.id) {
            pairs.push((f, progress));
        }
    }

    pairs.sort_by(|a, b| {
        b.1.updated_at
            .cmp(&a.1.updated_at)
            .then_with(|| a.0.id.cmp(&b.0.id))
    });

    if let Some(limit) = limit {
        pairs.truncate(limit);
    }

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

async fn resume_items_handler(
    State(srv): State<MediaServerEngine>,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    Query(q): Query<ResumeQuery>,
) -> Response {
    if !srv.cfg.enable_jellyfin_compat {
        return jellyfin_disabled_response();
    }
    let profile = match resolve_profile_for_uid(&srv, &headers, extract_peer_ip(peer), q.profile) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    build_resume_items_response(&srv, profile, q.limit).await
}

async fn user_resume_items_handler(
    State(srv): State<MediaServerEngine>,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    AxumPath(uid): AxumPath<String>,
    Query(q): Query<ResumeQuery>,
) -> Response {
    if !srv.cfg.enable_jellyfin_compat {
        return jellyfin_disabled_response();
    }
    let auth_uid = match extract_authenticated_uid(&srv, &headers, extract_peer_ip(peer)) {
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
    Query(q): Query<ProfileQuery>,
) -> Response {
    let profile = match resolve_profile_for_uid(&srv, &headers, extract_peer_ip(peer), q.profile) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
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
        Ok(()) => (StatusCode::OK, Json(serde_json::json!({ "ok": true }))).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

async fn jellyfin_playing_progress_handler(
    State(srv): State<MediaServerEngine>,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    Json(body): Json<JellyfinPlayingProgress>,
) -> Response {
    if !srv.cfg.enable_jellyfin_compat {
        return jellyfin_disabled_response();
    }
    let profile_name =
        match resolve_profile_for_uid(&srv, &headers, extract_peer_ip(peer), body.profile_name) {
            Ok(p) => p,
            Err(resp) => return resp,
        };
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
        Ok(()) => (
            StatusCode::OK,
            Json(serde_json::json!({
                "ok": true,
                "position_secs": position_secs,
                "duration_secs": duration_secs,
                "completed": completed
            })),
        )
            .into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

fn subtitle_track_infos(id: &str, tracks: &[SubtitleTrack]) -> Vec<SubtitleTrackInfo> {
    tracks
        .iter()
        .map(|t| SubtitleTrackInfo {
            index: t.index,
            language: t.language.clone(),
            format: t.format,
            url: format!("/Videos/{id}/subtitles/{}", t.index),
        })
        .collect()
}

fn build_response(builder: axum::http::response::Builder, body: Body) -> Response {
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
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if let Err(resp) = require_authenticated_request(&srv, &headers, extract_peer_ip(peer)) {
        return resp;
    }
    let Ok(Some(file_entry)) = srv.db.get_media_file(&id).await else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "media file not found" })),
        )
            .into_response();
    };
    let path = match resolve_allowed_media_path(&srv, &file_entry.path).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let tracks = tokio::task::spawn_blocking(move || discover_subtitles(&path))
        .await
        .unwrap_or_default();
    let infos = subtitle_track_infos(&id, &tracks);
    (
        StatusCode::OK,
        Json(serde_json::json!({
            "media_file_id": id,
            "tracks": infos
        })),
    )
        .into_response()
}

async fn serve_subtitle_handler(
    State(srv): State<MediaServerEngine>,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    AxumPath((id, index)): AxumPath<(String, usize)>,
) -> Response {
    if let Err(resp) = require_authenticated_request(&srv, &headers, extract_peer_ip(peer)) {
        return resp;
    }
    let Ok(Some(file_entry)) = srv.db.get_media_file(&id).await else {
        return (StatusCode::NOT_FOUND, "media file not found").into_response();
    };
    let path = match resolve_allowed_media_path(&srv, &file_entry.path).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let tracks = tokio::task::spawn_blocking(move || discover_subtitles(&path))
        .await
        .unwrap_or_default();
    let Some(track) = tracks.into_iter().nth(index) else {
        return (StatusCode::NOT_FOUND, "subtitle track not found").into_response();
    };
    let loaded = tokio::task::spawn_blocking(move || load_subtitle_as_vtt(&track)).await;
    match loaded {
        Ok(Ok(vtt)) => build_response(
            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "text/vtt; charset=utf-8"),
            Body::from(vtt),
        ),
        Ok(Err(MonarrError::NotFound(_))) => {
            (StatusCode::NOT_FOUND, "subtitle file not found").into_response()
        }
        Ok(Err(MonarrError::Policy(m))) => (StatusCode::PAYLOAD_TOO_LARGE, m).into_response(),
        Ok(Err(e)) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

async fn media_info_handler(
    State(srv): State<MediaServerEngine>,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    AxumPath(id): AxumPath<String>,
    Query(q): Query<ProfileQuery>,
) -> Response {
    let profile = match resolve_profile_for_uid(&srv, &headers, extract_peer_ip(peer), q.profile) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let Ok(Some(file_entry)) = srv.db.get_media_file(&id).await else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "media file not found" })),
        )
            .into_response();
    };
    let path = match resolve_allowed_media_path(&srv, &file_entry.path).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let progress = srv
        .db
        .get_watch_progress(&id, &profile)
        .await
        .ok()
        .flatten();
    let tracks = tokio::task::spawn_blocking(move || discover_subtitles(&path))
        .await
        .unwrap_or_default();
    let subtitles = subtitle_track_infos(&id, &tracks);
    let container = file_entry
        .path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    let mime = mime_for_path(&file_entry.path);

    (
        StatusCode::OK,
        Json(serde_json::json!({
            "id": file_entry.id,
            "catalog_item_id": file_entry.catalog_item_id,
            "container": container,
            "mime_type": mime,
            "size_bytes": file_entry.size_bytes,
            "quality_label": file_entry.quality_label,
            "direct_play_url": format!("/Videos/{id}/stream"),
            "hls_start_url": format!("/Videos/{id}/hls/start"),
            "subtitles": subtitles,
            "progress": progress,
        })),
    )
        .into_response()
}

async fn hls_start_handler(
    State(srv): State<MediaServerEngine>,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    let uid = match resolve_effective_uid(&srv, &headers, extract_peer_ip(peer)) {
        Ok(u) => u,
        Err(resp) => return resp,
    };
    let Ok(Some(file_entry)) = srv.db.get_media_file(&id).await else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "media file not found" })),
        )
            .into_response();
    };
    let media_path = match resolve_allowed_media_path(&srv, &file_entry.path).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    if !matches!(tokio::fs::try_exists(&media_path).await, Ok(true)) {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "media file missing on disk" })),
        )
            .into_response();
    }

    match srv
        .hls
        .start_or_reuse_for_user(&uid, &id, |out_m3u8| {
            srv.build_hls_transcode_args(&media_path, out_m3u8)
        })
        .await
    {
        Ok(outcome) => (
            StatusCode::OK,
            Json(serde_json::json!({
                "session_id": outcome.session_id,
                "owner_uid": uid,
                "media_file_id": id,
                "master_url": format!("/Videos/{id}/hls/master.m3u8"),
                "reused": outcome.reused,
            })),
        )
            .into_response(),
        Err(e) => hls_err_response(e),
    }
}

async fn hls_master_handler(
    State(srv): State<MediaServerEngine>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
) -> Response {
    serve_hls_segment(&srv, &headers, extract_peer_ip(peer), &id, "master.m3u8").await
}

async fn hls_segment_handler(
    State(srv): State<MediaServerEngine>,
    AxumPath((id, segment)): AxumPath<(String, String)>,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
) -> Response {
    serve_hls_segment(&srv, &headers, extract_peer_ip(peer), &id, &segment).await
}

async fn serve_hls_segment(
    srv: &MediaServerEngine,
    headers: &HeaderMap,
    peer_ip: Option<IpAddr>,
    id: &str,
    segment: &str,
) -> Response {
    let uid = match resolve_effective_uid(srv, headers, peer_ip) {
        Ok(u) => u,
        Err(resp) => return resp,
    };
    let (seg_path, still_running) = match srv.hls.resolve_segment_for_user(&uid, id, segment).await
    {
        Ok(res) => res,
        Err(e) => return hls_err_response(e),
    };

    if segment == "master.m3u8"
        && !matches!(tokio::fs::try_exists(&seg_path).await, Ok(true))
        && still_running
    {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            tokio::time::sleep(Duration::from_millis(20)).await;
            if matches!(tokio::fs::try_exists(&seg_path).await, Ok(true)) {
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                break;
            }
            match srv.hls.resolve_segment_for_user(&uid, id, segment).await {
                Ok((_, true)) => {}
                Ok((_, false)) | Err(_) => break,
            }
        }
    }

    match serve_range_file(&seg_path, headers.get(header::RANGE)).await {
        Ok(resp) => resp,
        Err(MonarrError::NotFound(_)) => {
            (StatusCode::NOT_FOUND, "HLS segment not found").into_response()
        }
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

async fn list_hls_sessions_handler(
    State(srv): State<MediaServerEngine>,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
) -> Response {
    let uid = match resolve_effective_uid(&srv, &headers, extract_peer_ip(peer)) {
        Ok(u) => u,
        Err(resp) => return resp,
    };
    let sessions = srv.hls.list_sessions_for_user(&uid).await;
    (
        StatusCode::OK,
        Json(serde_json::json!({ "owner_uid": uid, "sessions": sessions })),
    )
        .into_response()
}

async fn inspect_hls_session_handler(
    State(srv): State<MediaServerEngine>,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    AxumPath(session_id): AxumPath<String>,
) -> Response {
    let uid = match resolve_effective_uid(&srv, &headers, extract_peer_ip(peer)) {
        Ok(u) => u,
        Err(resp) => return resp,
    };
    match srv.hls.inspect_session_for_user(&uid, &session_id).await {
        Ok(info) => (StatusCode::OK, Json(info)).into_response(),
        Err(e) => hls_err_response(e),
    }
}

async fn seek_hls_session_handler(
    State(srv): State<MediaServerEngine>,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    AxumPath(session_id): AxumPath<String>,
    Json(body): Json<SeekRequest>,
) -> Response {
    let uid = match resolve_effective_uid(&srv, &headers, extract_peer_ip(peer)) {
        Ok(u) => u,
        Err(resp) => return resp,
    };
    let info = match srv.hls.inspect_session_for_user(&uid, &session_id).await {
        Ok(i) => i,
        Err(e) => return hls_err_response(e),
    };
    let Ok(Some(file_entry)) = srv.db.get_media_file(&info.media_file_id).await else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "media file not found" })),
        )
            .into_response();
    };
    let media_path = match resolve_allowed_media_path(&srv, &file_entry.path).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    match srv
        .hls
        .seek_session_for_user(&uid, &session_id, body.position_secs, |_mf, pos, out| {
            srv.build_hls_transcode_args_at(&media_path, pos, out)
        })
        .await
    {
        Ok(updated) => (StatusCode::OK, Json(updated)).into_response(),
        Err(e) => hls_err_response(e),
    }
}

async fn terminate_hls_session_handler(
    State(srv): State<MediaServerEngine>,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    AxumPath(session_id): AxumPath<String>,
) -> Response {
    let uid = match resolve_effective_uid(&srv, &headers, extract_peer_ip(peer)) {
        Ok(u) => u,
        Err(resp) => return resp,
    };
    match srv.hls.terminate_session_for_user(&uid, &session_id).await {
        Ok(()) => (
            StatusCode::OK,
            Json(serde_json::json!({ "ok": true, "terminated": session_id })),
        )
            .into_response(),
        Err(e) => hls_err_response(e),
    }
}

async fn jellyfin_list_sessions_handler(
    State(srv): State<MediaServerEngine>,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
) -> Response {
    if !srv.cfg.enable_jellyfin_compat {
        return jellyfin_disabled_response();
    }
    list_hls_sessions_handler(State(srv), headers, peer).await
}

async fn jellyfin_inspect_session_handler(
    State(srv): State<MediaServerEngine>,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    path: AxumPath<String>,
) -> Response {
    if !srv.cfg.enable_jellyfin_compat {
        return jellyfin_disabled_response();
    }
    inspect_hls_session_handler(State(srv), headers, peer, path).await
}

async fn jellyfin_seek_session_handler(
    State(srv): State<MediaServerEngine>,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    path: AxumPath<String>,
    body: Json<SeekRequest>,
) -> Response {
    if !srv.cfg.enable_jellyfin_compat {
        return jellyfin_disabled_response();
    }
    seek_hls_session_handler(State(srv), headers, peer, path, body).await
}

async fn jellyfin_terminate_session_handler(
    State(srv): State<MediaServerEngine>,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    path: AxumPath<String>,
) -> Response {
    if !srv.cfg.enable_jellyfin_compat {
        return jellyfin_disabled_response();
    }
    terminate_hls_session_handler(State(srv), headers, peer, path).await
}

async fn stream_media_handler(
    State(srv): State<MediaServerEngine>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
) -> Response {
    if let Err(resp) = require_authenticated_request(&srv, &headers, extract_peer_ip(peer)) {
        return resp;
    }
    let Ok(Some(file_entry)) = srv.db.get_media_file(&id).await else {
        return (StatusCode::NOT_FOUND, "media file not found").into_response();
    };
    let media_path = match resolve_allowed_media_path(&srv, &file_entry.path).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    match serve_range_file(&media_path, headers.get(header::RANGE)).await {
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
        "vtt" => "text/vtt",
        "srt" => "application/x-subrip",
        "epub" => "application/epub+zip",
        _ => "application/octet-stream",
    }
}

fn stream_file_region(file: tokio::fs::File, limit: u64) -> Body {
    Body::from_stream(ReaderStream::with_capacity(file.take(limit), 64 * 1024))
}

async fn serve_range_file(
    path: &Path,
    range_hdr: Option<&axum::http::HeaderValue>,
) -> Result<Response> {
    let mut f = match tokio::fs::File::open(path).await {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(MonarrError::NotFound("media file missing on disk".into()));
        }
        Err(e) => return Err(e.into()),
    };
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
                        ),
                    stream_file_region(f, chunk_len),
                ));
            }
            ParsedByteRange::Unsatisfiable => {
                return Ok(build_response(
                    Response::builder()
                        .status(StatusCode::RANGE_NOT_SATISFIABLE)
                        .header(header::CONTENT_RANGE, format!("bytes */{total_len}")),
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
            .header(header::CONTENT_LENGTH, total_len.to_string()),
        stream_file_region(f, total_len),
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
        "Zero-rescan HTTP Range direct-play streamer, Jellyfin-compat API, Web Player, optional ffmpeg HW transcode, and Plex refresh hooks"
    }

    async fn run(&self, cancel: CancellationToken) -> Result<()> {
        debug!(server = %self.cfg.server_name, "media server module active");
        let orphans = self.hls.cleanup_orphan_dirs().await;
        if orphans > 0 {
            debug!(orphans, "cleaned up orphan HLS transcode directories");
        }
        if self.cfg.enable_dlna {
            warn!(
                server = %self.cfg.server_name,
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
        db.insert_media_file(&MediaFileEntry {
            id: mf_id.into(),
            catalog_item_id: cat_id.into(),
            path,
            size_bytes,
            dev: 1,
            ino,
            quality_label: "1080p".into(),
            score: 1000,
            source_info_hash: None,
            imported_at: Utc::now(),
        })
        .await
        .unwrap();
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
        assert_eq!(
            res_stream.headers().get(header::CONTENT_RANGE).unwrap(),
            "bytes 5-9/20"
        );
        let bytes = axum::body::to_bytes(res_stream.into_body(), 1024)
            .await
            .unwrap();
        assert_eq!(&bytes[..], b"56789");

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
        assert!(args.contains(&"delete_segments+append_list".to_string()));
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

        let srv =
            MediaServerEngine::new(MediaServerConfig::default(), db).with_allow_anonymous(true);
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

        let srv =
            MediaServerEngine::new(MediaServerConfig::default(), db).with_allow_anonymous(true);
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

        let db = Database::open_in_memory().unwrap();
        seed_media_item(&db, "c_sub", "Film 2025", "mf_sub", video, 11, 30).await;

        let srv = MediaServerEngine::new(MediaServerConfig::default(), db)
            .with_allow_anonymous(true)
            .with_allowed_media_roots(vec![dir.path().to_path_buf()]);
        let app = srv.clone().router();

        // GET /Videos/mf_sub/subtitles
        let list_res = app
            .clone()
            .oneshot(with_loopback(
                Request::builder()
                    .uri("/Videos/mf_sub/subtitles")
                    .body(Body::empty())
                    .unwrap(),
            ))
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
        assert_eq!(tracks.len(), 2);
        assert_eq!(tracks[0]["language"], "en");
        assert_eq!(tracks[0]["format"], "srt");
        assert_eq!(tracks[0]["url"], "/Videos/mf_sub/subtitles/0");
        assert_eq!(tracks[1]["language"], "fr");
        assert_eq!(tracks[1]["format"], "vtt");

        // GET /Videos/mf_sub/subtitles/0 -> converted to WebVTT
        let sub_res = app
            .clone()
            .oneshot(with_loopback(
                Request::builder()
                    .uri("/Videos/mf_sub/subtitles/0")
                    .body(Body::empty())
                    .unwrap(),
            ))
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

        // GET /Videos/mf_sub/media-info
        let info_res = app
            .oneshot(with_loopback(
                Request::builder()
                    .uri("/Videos/mf_sub/media-info")
                    .body(Body::empty())
                    .unwrap(),
            ))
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
        assert_eq!(info_json["direct_play_url"], "/Videos/mf_sub/stream");
        assert_eq!(info_json["hls_start_url"], "/Videos/mf_sub/hls/start");
        assert_eq!(info_json["subtitles"].as_array().unwrap().len(), 2);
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
        let app = srv.router();

        // Start session 1
        let r1 = app
            .clone()
            .oneshot(with_loopback(
                Request::builder()
                    .method("POST")
                    .uri("/Videos/mf_h1/hls/start")
                    .body(Body::empty())
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(r1.status(), StatusCode::OK);

        // Fetch master.m3u8 and seg_000.ts for session 1
        let m1 = app
            .clone()
            .oneshot(with_loopback(
                Request::builder()
                    .uri("/Videos/mf_h1/hls/master.m3u8")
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
                    .uri("/Videos/mf_h1/hls/seg_000.ts")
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
            "/Videos/mf_h1/hls/..",
            "/Videos/mf_h1/hls/..%2Fsecret.ts",
            "/Videos/mf_h1/hls/sub%2Fseg.ts",
            "/Videos/mf_h1/hls/evil.mkv",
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
                    .uri("/Videos/mf_h2/hls/start")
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
                    .uri("/Videos/mf_h3/hls/start")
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
                    .uri("/Videos/mf_h1/hls/start")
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
        assert_eq!(master_crash.status(), StatusCode::NOT_FOUND);
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "expected fast 404 on exited ffmpeg child, took {:?}",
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
        assert!(args.contains(&"/dev/dri/renderD129".to_string()));
        assert!(!args.contains(&"/etc/passwd".to_string()));
    }
}
