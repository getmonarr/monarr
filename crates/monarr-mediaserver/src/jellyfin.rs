//! Playback-complete Jellyfin-compatible API surface for native TV, mobile,
//! and desktop clients (Swiftfin, Infuse, Findroid, Finamp, Apple TV, Android TV).
//!
//! Every route gates dynamically on `MediaServerConfig::enable_jellyfin_compat`,
//! enforces constant-time token / session / loopback authentication, and strictly
//! confines media, subtitle, chapter, trickplay, and local artwork reads to
//! canonical non-symlink regular files inside `allowed_media_roots`.

use crate::{
    build_response, ct_eq, display_file_badges, extract_authenticated_uid_with_query,
    extract_peer_ip, fragmented, hls, hls_err_response, item_name_for_file,
    jellyfin_disabled_response, jellyfin_type_for_parent, media_file_visible_on_disk,
    open_playback_source, plan_and_negotiate_from_verified_handle_with_mode, playback_plan,
    playback_revision, playback_revision_token, record_stopped_playback_history,
    require_authenticated_request_with_query, resolve_allowed_media_path_for_kind,
    resolve_effective_uid_with_query, resolve_profile_for_uid_with_query, serve_open_range_file,
    text_tracks, validate_uid, verified_encoder_source, verify_hls_master_wait_grant,
    verify_hls_session_grant, verify_requested_revision, ClientCapabilities, HwAccelMode,
    JellyfinPlayingProgress, MediaServerEngine, PlaybackAuthority, PlaybackMode,
    VisibilityCacheKey, DEFAULT_JELLYFIN_ITEMS_LIMIT, JELLYFIN_TICKS_PER_SEC,
    MAX_JELLYFIN_ITEMS_LIMIT, MAX_VISIBILITY_CACHE_ENTRIES, VISIBILITY_CACHE_TTL,
};
use axum::body::{Body, Bytes};
use axum::extract::{ConnectInfo, Extension, Path as AxumPath, Query, State};
use axum::http::{header, HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::Utc;
use containr::{mkv, mp4};
use monarr_core::{
    CatalogItem, CatalogNode, CatalogNodeKind, ExternalIdRef, MediaKind, MonarrError,
};
use monarr_db::{MediaFileEntry, WatchProgressRow};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::io::Read;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

const MAX_ISSUED_JELLYFIN_SESSIONS: usize = 1024;
const MAX_ARTWORK_BYTES: u64 = 16 * 1024 * 1024;

pub(crate) const VIEW_MOVIES_ID: &str = "view-movies";
pub(crate) const VIEW_TVSHOWS_ID: &str = "view-tvshows";
pub(crate) const VIEW_MUSIC_ID: &str = "view-music";
pub(crate) const VIEW_BOOKS_ID: &str = "view-books";

#[derive(Debug, Clone)]
pub(crate) struct JellyfinIssuedSession {
    pub(crate) uid: String,
    pub(crate) issued_at: Instant,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct AuthenticateByNameRequest {
    #[serde(default, alias = "Username", alias = "username")]
    pub username: String,
    #[serde(
        default,
        alias = "Pw",
        alias = "pw",
        alias = "Password",
        alias = "password"
    )]
    pub pw: String,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct ExtendedItemsQuery {
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default, alias = "ParentId", alias = "parentId")]
    pub parent_id: Option<String>,
    #[serde(default, alias = "IncludeItemTypes", alias = "includeItemTypes")]
    pub include_item_types: Option<String>,
    #[serde(default, alias = "Recursive", alias = "recursive")]
    pub recursive: Option<bool>,
    #[serde(default, alias = "SortBy", alias = "sortBy")]
    pub sort_by: Option<String>,
    #[serde(default, alias = "SortOrder", alias = "sortOrder")]
    pub sort_order: Option<String>,
    #[serde(default, alias = "StartIndex", alias = "startIndex")]
    pub start_index: Option<usize>,
    #[serde(default, alias = "Limit")]
    pub limit: Option<usize>,
    #[serde(default, alias = "SearchTerm", alias = "searchTerm")]
    pub search_term: Option<String>,
    #[serde(default, alias = "Fields", alias = "fields")]
    pub fields: Option<String>,
    #[serde(default, alias = "UserId", alias = "userId")]
    pub user_id: Option<String>,
    #[serde(default, alias = "SeriesId", alias = "seriesId")]
    pub series_id: Option<String>,
    #[serde(default, alias = "SeasonId", alias = "seasonId")]
    pub season_id: Option<String>,
    #[serde(default, alias = "Season", alias = "season")]
    pub season: Option<i32>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct PlaybackInfoQuery {
    #[serde(default, alias = "UserId", alias = "userId")]
    pub user_id: Option<String>,
    #[serde(default, alias = "MaxStreamingBitrate", alias = "maxStreamingBitrate")]
    pub max_streaming_bitrate: Option<u64>,
    #[serde(default, alias = "StartTimeTicks", alias = "startTimeTicks")]
    pub start_time_ticks: Option<i64>,
    #[serde(default, alias = "AudioStreamIndex", alias = "audioStreamIndex")]
    pub audio_stream_index: Option<usize>,
    #[serde(default, alias = "SubtitleStreamIndex", alias = "subtitleStreamIndex")]
    pub subtitle_stream_index: Option<i32>,
    #[serde(default, alias = "MediaSourceId", alias = "mediaSourceId")]
    pub media_source_id: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct JellyfinHlsQuery {
    #[serde(default, alias = "PlaySessionId", alias = "playSessionId")]
    pub play_session_id: Option<String>,
    #[serde(default, alias = "MediaSourceId", alias = "mediaSourceId")]
    pub media_source_id: Option<String>,
    #[serde(default, alias = "AudioStreamIndex", alias = "audioStreamIndex")]
    pub audio_stream_index: Option<usize>,
    #[serde(default)]
    pub audio_ordinal: Option<usize>,
    #[serde(default, alias = "SubtitleStreamIndex", alias = "subtitleStreamIndex")]
    pub subtitle_stream_index: Option<i32>,
    #[serde(default, alias = "SegmentContainer", alias = "segmentContainer")]
    pub segment_container: Option<String>,
    #[serde(default, alias = "StartTimeTicks", alias = "startTimeTicks")]
    pub start_time_ticks: Option<i64>,
    #[serde(default)]
    pub start: Option<f64>,
    #[serde(default, alias = "MaxWidth", alias = "maxWidth")]
    pub max_width: Option<u64>,
    #[serde(default, alias = "MaxHeight", alias = "maxHeight")]
    pub max_height: Option<u64>,
    #[serde(default, alias = "MaxStreamingBitrate", alias = "maxStreamingBitrate")]
    pub max_streaming_bitrate: Option<u64>,
    #[serde(default, alias = "VideoBitrate", alias = "videoBitrate")]
    pub video_bitrate: Option<u64>,
    #[serde(default, alias = "VideoCodec", alias = "videoCodec")]
    pub video_codec: Option<String>,
    #[serde(default, alias = "AudioCodec", alias = "audioCodec")]
    pub audio_codec: Option<String>,
    #[serde(default, alias = "api_key", alias = "ApiKey")]
    pub api_key: Option<String>,
}

fn require_jellyfin_enabled(srv: &MediaServerEngine) -> std::result::Result<(), Response> {
    if srv.current_config().enable_jellyfin_compat {
        Ok(())
    } else {
        Err(jellyfin_disabled_response())
    }
}

fn parse_client_header_meta(headers: &HeaderMap) -> (String, String, String, String) {
    for hname in ["x-emby-authorization", "authorization"] {
        if let Some(raw) = headers.get(hname).and_then(|v| v.to_str().ok()) {
            let client = crate::parse_mediabrowser_field(raw, "client")
                .unwrap_or_else(|| "Jellyfin Client".into());
            let device =
                crate::parse_mediabrowser_field(raw, "device").unwrap_or_else(|| "Device".into());
            let device_id = crate::parse_mediabrowser_field(raw, "deviceid")
                .unwrap_or_else(|| "monarr-device".into());
            let version =
                crate::parse_mediabrowser_field(raw, "version").unwrap_or_else(|| "1.0".into());
            return (client, device, device_id, version);
        }
    }
    (
        "Jellyfin Client".into(),
        "Device".into(),
        "monarr-device".into(),
        "1.0".into(),
    )
}

fn build_user_dto(uid: &str, server_id: &str) -> Value {
    let configuration = json!({
        "PlayDefaultAudioTrack": true,
        "DisplayMissingEpisodes": false,
        "SubtitleMode": "Default",
        "EnableLocalPassword": false,
        "OrderedViews": [],
        "LatestItemsExcludes": [],
        "MyMediaExcludes": [],
        "HidePlayedInLatest": true,
        "RememberAudioSelections": true,
        "RememberSubtitleSelections": true,
        "EnableNextEpisodeAutoPlay": true
    });
    let mut policy = json!({
        "IsAdministrator": false,
        "IsHidden": false,
        "IsDisabled": false,
        "BlockedTags": [],
        "EnableUserPreferenceAccess": true,
        "AccessSchedules": [],
        "BlockUnratedItems": [],
        "EnableRemoteControlOfOtherUsers": false,
        "EnableSharedDeviceControl": false,
        "EnableRemoteAccess": true,
        "EnableLiveTvManagement": false,
        "EnableLiveTvAccess": true,
        "EnableMediaPlayback": true,
        "EnableAudioPlaybackTranscoding": true,
        "EnableVideoPlaybackTranscoding": true,
        "EnablePlaybackRemuxing": true,
        "ForceRemoteSourceTranscoding": false,
        "EnableContentDeletion": false
    });
    if let Some(obj) = policy.as_object_mut() {
        obj.extend([
            ("EnableContentDeletionFromFolders".into(), json!([])),
            ("EnableContentDownloading".into(), json!(true)),
            ("EnableSyncTranscoding".into(), json!(true)),
            ("EnableMediaConversion".into(), json!(false)),
            ("EnabledDevices".into(), json!([])),
            ("EnableAllDevices".into(), json!(true)),
            ("EnabledChannels".into(), json!([])),
            ("EnableAllChannels".into(), json!(true)),
            ("EnabledFolders".into(), json!([])),
            ("EnableAllFolders".into(), json!(true)),
            ("InvalidLoginAttemptCount".into(), json!(0)),
            ("LoginAttemptsBeforeLockout".into(), json!(-1)),
            ("MaxActiveSessions".into(), json!(0)),
            ("EnablePublicSharing".into(), json!(false)),
            ("BlockedMediaFolders".into(), json!([])),
            ("BlockedChannels".into(), json!([])),
            ("RemoteClientBitrateLimit".into(), json!(0)),
            (
                "AuthenticationProviderId".into(),
                json!("Jellyfin.Server.Implementations.Users.DefaultAuthenticationProvider"),
            ),
            (
                "PasswordResetProviderId".into(),
                json!("Jellyfin.Server.Implementations.Users.DefaultPasswordResetProvider"),
            ),
            ("SyncPlayAccess".into(), json!("None")),
        ]);
    }
    json!({
        "Name": uid,
        "ServerId": server_id,
        "Id": uid,
        "HasPassword": true,
        "HasConfiguredPassword": true,
        "HasConfiguredEasyPassword": false,
        "EnableAutoLogin": false,
        "Configuration": configuration,
        "Policy": policy
    })
}

fn verify_path_uid_access(
    srv: &MediaServerEngine,
    headers: &HeaderMap,
    query: Option<&str>,
    peer_ip: Option<IpAddr>,
    path_uid: &str,
) -> std::result::Result<String, Response> {
    let target_uid = validate_uid(path_uid)?;
    match extract_authenticated_uid_with_query(srv, headers, query, peer_ip)? {
        Some(auth_uid) => {
            if auth_uid != target_uid {
                return Err((
                    StatusCode::FORBIDDEN,
                    Json(json!({ "error": "cannot access another user's Jellyfin resources" })),
                )
                    .into_response());
            }
            Ok(auth_uid)
        }
        None => Ok(target_uid),
    }
}

// ---- 1. System Info & Ping ----

pub(crate) async fn system_info_handler(
    State(srv): State<MediaServerEngine>,
    uri: Uri,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
) -> Response {
    if let Err(resp) = require_jellyfin_enabled(&srv) {
        return resp;
    }
    if let Err(resp) =
        require_authenticated_request_with_query(&srv, &headers, uri.query(), extract_peer_ip(peer))
    {
        return resp;
    }
    let cfg = srv.current_config();
    let server_id = srv.jellyfin_server_id().await;
    Json(json!({
        "ServerName": cfg.server_name,
        "Version": "10.9.0-monarr",
        "ProductName": "Monarr MediaServer",
        "Id": server_id,
        "StartupWizardCompleted": true,
        "OperatingSystem": std::env::consts::OS,
        "CanSelfRestart": false,
        "CanLaunchWebBrowser": false,
        "HasPendingRestart": false,
        "IsShuttingDown": false,
        "SupportsLibraryMonitor": true,
        "WebSocketPortNumber": 8096
    }))
    .into_response()
}

pub(crate) async fn system_ping_handler(State(srv): State<MediaServerEngine>) -> Response {
    if let Err(resp) = require_jellyfin_enabled(&srv) {
        return resp;
    }
    let name = srv.current_config().server_name;
    build_response(
        Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
            .header(header::CACHE_CONTROL, "no-store"),
        Body::from(name),
    )
}

// ---- 2. Users & AuthenticateByName ----

pub(crate) async fn authenticate_by_name_handler(
    State(srv): State<MediaServerEngine>,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    Json(body): Json<AuthenticateByNameRequest>,
) -> Response {
    if let Err(resp) = require_jellyfin_enabled(&srv) {
        return resp;
    }
    let raw_user = body.username.trim();
    if raw_user.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Username is required" })),
        )
            .into_response();
    }
    let uid = match validate_uid(raw_user) {
        Ok(u) => u,
        Err(resp) => return resp,
    };
    let pw = body.pw.trim();
    let peer_ip = extract_peer_ip(peer);

    // Match against configured user-bound or shared server tokens in constant time,
    // or permit loopback-only anonymous login when explicitly configured without tokens.
    let mut authenticated_uid: Option<String> = None;
    if srv.has_auth_tokens() {
        if pw.is_empty() {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({ "error": "invalid credentials" })),
            )
                .into_response();
        }
        for (tok, bound_opt) in srv.auth_tokens.iter() {
            if ct_eq(tok.as_bytes(), pw.as_bytes()) {
                match bound_opt {
                    Some(bound_uid) if bound_uid.eq_ignore_ascii_case(&uid) => {
                        authenticated_uid = Some(bound_uid.clone());
                        break;
                    }
                    None if authenticated_uid.is_none() => {
                        authenticated_uid = Some(uid.clone());
                    }
                    _ => {}
                }
            }
        }
    } else if srv.allow_anonymous
        && !crate::has_proxy_forwarding_header(&headers)
        && peer_ip.is_some_and(|ip| ip.is_loopback())
    {
        authenticated_uid = Some(uid);
    }

    let Some(final_uid) = authenticated_uid else {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "invalid username or password" })),
        )
            .into_response();
    };

    let (client, device_name, device_id, version) = parse_client_header_meta(&headers);
    let session_id = format!("jf-sess-{}", uuid::Uuid::new_v4().simple());
    let access_token = format!(
        "jf_tok_{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );
    {
        let mut sessions = srv
            .jellyfin_sessions
            .write()
            .unwrap_or_else(|e| e.into_inner());
        if sessions.len() >= MAX_ISSUED_JELLYFIN_SESSIONS {
            if let Some(oldest_key) = sessions
                .iter()
                .min_by_key(|(_, v)| v.issued_at)
                .map(|(k, _)| k.clone())
            {
                sessions.remove(&oldest_key);
            }
        }
        sessions.insert(
            access_token.clone(),
            JellyfinIssuedSession {
                uid: final_uid.clone(),
                issued_at: Instant::now(),
            },
        );
    }

    let server_id = srv.jellyfin_server_id().await;
    let user_dto = build_user_dto(&final_uid, &server_id);
    build_response(
        Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::CACHE_CONTROL, "private, no-store"),
        Body::from(
            serde_json::to_vec(&json!({
                "User": user_dto,
                "SessionInfo": {
                    "Id": session_id,
                    "UserId": final_uid,
                    "UserName": final_uid,
                    "Client": client,
                    "DeviceName": device_name,
                    "DeviceId": device_id,
                    "ApplicationVersion": version,
                    "ServerId": server_id,
                    "IsActive": true,
                    "SupportsMediaControl": false,
                    "SupportsRemoteControl": false,
                    "PlayState": {
                        "CanSeek": true,
                        "IsPaused": false,
                        "IsMuted": false
                    }
                },
                "AccessToken": access_token,
                "ServerId": server_id
            }))
            .unwrap_or_else(|_| b"{}".to_vec()),
        ),
    )
}

pub(crate) async fn users_public_handler(State(srv): State<MediaServerEngine>) -> Response {
    if let Err(resp) = require_jellyfin_enabled(&srv) {
        return resp;
    }
    Json(json!([])).into_response()
}

pub(crate) async fn users_me_handler(
    State(srv): State<MediaServerEngine>,
    uri: Uri,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
) -> Response {
    if let Err(resp) = require_jellyfin_enabled(&srv) {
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
    let server_id = srv.jellyfin_server_id().await;
    Json(build_user_dto(&uid, &server_id)).into_response()
}

pub(crate) async fn users_by_id_handler(
    State(srv): State<MediaServerEngine>,
    uri: Uri,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    AxumPath(uid): AxumPath<String>,
) -> Response {
    if let Err(resp) = require_jellyfin_enabled(&srv) {
        return resp;
    }
    let eff_uid =
        match verify_path_uid_access(&srv, &headers, uri.query(), extract_peer_ip(peer), &uid) {
            Ok(u) => u,
            Err(resp) => return resp,
        };
    let server_id = srv.jellyfin_server_id().await;
    Json(build_user_dto(&eff_uid, &server_id)).into_response()
}

// ---- 3. Library Views & Catalog Loading ----

struct CatalogSnapshot {
    server_id: String,
    visible_files: Vec<MediaFileEntry>,
    catalog_by_id: HashMap<String, CatalogItem>,
    tv_nodes_by_item: HashMap<String, Vec<CatalogNode>>,
    music_nodes_by_item: HashMap<String, Vec<CatalogNode>>,
    external_ids_by_item: HashMap<String, Vec<ExternalIdRef>>,
    progress_by_file: HashMap<String, WatchProgressRow>,
    badges: HashMap<String, MediaFileEntry>,
}

#[derive(Clone, Debug)]
struct EpisodePlacement {
    series_id: String,
    series_name: String,
    season_number: i32,
    season_id: String,
    episode_number: i32,
    episode_title: String,
    overview: Option<String>,
    premiere_date: Option<String>,
}

fn parse_sxxexx_from_filename(path: &Path) -> Option<(i32, i32)> {
    let stem = path.file_stem()?.to_str()?;
    let bytes = stem.as_bytes();
    for i in 0..bytes.len() {
        if matches!(bytes[i], b's' | b'S') {
            let mut j = i + 1;
            let mut season: i32 = 0;
            let mut s_digits = 0;
            while j < bytes.len() && bytes[j].is_ascii_digit() && s_digits < 4 {
                season = season * 10 + i32::from(bytes[j] - b'0');
                j += 1;
                s_digits += 1;
            }
            if s_digits > 0 && j < bytes.len() && matches!(bytes[j], b'e' | b'E') {
                j += 1;
                let mut ep: i32 = 0;
                let mut e_digits = 0;
                while j < bytes.len() && bytes[j].is_ascii_digit() && e_digits < 4 {
                    ep = ep * 10 + i32::from(bytes[j] - b'0');
                    j += 1;
                    e_digits += 1;
                }
                if e_digits > 0 {
                    return Some((season, ep));
                }
            }
        }
    }
    None
}

fn season_item_id(series_id: &str, season_number: i32) -> String {
    format!("season:{series_id}:{season_number}")
}

fn album_item_id(catalog_item_id: &str) -> String {
    format!("album:{catalog_item_id}")
}

fn view_id_for_kind(kind: MediaKind) -> &'static str {
    match kind {
        MediaKind::Movie => VIEW_MOVIES_ID,
        MediaKind::Tv => VIEW_TVSHOWS_ID,
        MediaKind::Music => VIEW_MUSIC_ID,
        _ => VIEW_BOOKS_ID,
    }
}

async fn load_visible_catalog_snapshot(
    srv: &MediaServerEngine,
    profile_uid: &str,
) -> std::result::Result<CatalogSnapshot, Response> {
    let server_id = srv.jellyfin_server_id().await;
    let roots = srv.current_allowed_media_roots();
    let feed_roots_policy = srv.feed_access_policy.as_ref().map(|policy| policy());

    let files = srv.db.list_media_files(None).await.map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response()
    })?;
    let catalog = srv.db.list_catalog_items(None).await.map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response()
    })?;

    if roots.is_empty() && srv.feed_access_policy.is_none() {
        return Ok(CatalogSnapshot {
            server_id,
            visible_files: Vec::new(),
            catalog_by_id: HashMap::new(),
            tv_nodes_by_item: HashMap::new(),
            music_nodes_by_item: HashMap::new(),
            external_ids_by_item: HashMap::new(),
            progress_by_file: HashMap::new(),
            badges: HashMap::new(),
        });
    }

    let catalog_by_id: HashMap<String, CatalogItem> = catalog
        .into_iter()
        .filter(|c| !c.kind.is_restricted())
        .map(|c| (c.id.clone(), c))
        .collect();

    let mut candidates: Vec<(MediaFileEntry, bool)> = files
        .into_iter()
        .filter_map(|f| {
            let parent = catalog_by_id.get(&f.catalog_item_id)?;
            Some((f, parent.kind == MediaKind::ChannelFeed))
        })
        .collect();
    candidates.sort_by(|a, b| a.0.id.cmp(&b.0.id));

    let epoch = srv.policy_epoch();
    let vis_cache = Arc::clone(&srv.visibility_cache);
    let visible_files = tokio::task::spawn_blocking(move || {
        let now = Instant::now();
        let raw_roots_vec = (*roots).clone();
        let (canon_roots, canon_feed_roots) = {
            let mut guard = vis_cache.lock().unwrap_or_else(|e| e.into_inner());
            if guard.policy_epoch != epoch
                || guard.raw_roots != raw_roots_vec
                || guard.raw_feed_roots != feed_roots_policy
            {
                guard.policy_epoch = epoch;
                guard.raw_roots = raw_roots_vec.clone();
                guard.raw_feed_roots = feed_roots_policy.clone();
                guard.roots_cached_at = None;
                guard.entries.clear();
            }
            if let Some((at, ref cr, ref cfr)) = guard.roots_cached_at {
                if now.saturating_duration_since(at) < VISIBILITY_CACHE_TTL {
                    (Some(cr.clone()), Some(cfr.clone()))
                } else {
                    (None, None)
                }
            } else {
                (None, None)
            }
        };
        let (canon_roots, canon_feed_roots) = match (canon_roots, canon_feed_roots) {
            (Some(cr), Some(cfr)) => (cr, cfr),
            _ => {
                let cr: Vec<PathBuf> = roots
                    .iter()
                    .filter_map(|r| std::fs::canonicalize(r).ok())
                    .collect();
                let cfr: Option<Vec<PathBuf>> = feed_roots_policy.as_ref().map(|opt| {
                    opt.as_ref()
                        .map(|raw| {
                            raw.iter()
                                .filter_map(|r| crate::canonicalize_narrow_feed_root(r))
                                .collect()
                        })
                        .unwrap_or_default()
                });
                let mut guard = vis_cache.lock().unwrap_or_else(|e| e.into_inner());
                if guard.policy_epoch == epoch {
                    guard.roots_cached_at = Some((now, cr.clone(), cfr.clone()));
                }
                (cr, cfr)
            }
        };

        let mut updates = Vec::new();
        let mut out = Vec::with_capacity(candidates.len());
        {
            let guard = vis_cache.lock().unwrap_or_else(|e| e.into_inner());
            for (f, is_feed) in candidates {
                let key = VisibilityCacheKey {
                    is_feed,
                    dev: f.dev,
                    ino: f.ino,
                    size_bytes: f.size_bytes,
                    path: f.path.clone(),
                };
                let cached = guard.entries.get(&key).and_then(|(at, vis)| {
                    (now.saturating_duration_since(*at) < VISIBILITY_CACHE_TTL).then_some(*vis)
                });
                let is_vis = if let Some(vis) = cached {
                    vis
                } else {
                    let effective_roots = if is_feed {
                        canon_feed_roots.as_deref().unwrap_or(&canon_roots)
                    } else {
                        &canon_roots
                    };
                    let vis = media_file_visible_on_disk(&f, effective_roots);
                    updates.push((key, vis));
                    vis
                };
                if is_vis {
                    out.push(f);
                }
            }
        }
        if !updates.is_empty() {
            let mut guard = vis_cache.lock().unwrap_or_else(|e| e.into_inner());
            if guard.policy_epoch == epoch {
                if guard.entries.len().saturating_add(updates.len()) > MAX_VISIBILITY_CACHE_ENTRIES
                {
                    guard.entries.retain(|_, (at, _)| {
                        now.saturating_duration_since(*at) < VISIBILITY_CACHE_TTL
                    });
                    if guard.entries.len().saturating_add(updates.len())
                        > MAX_VISIBILITY_CACHE_ENTRIES
                    {
                        guard.entries.clear();
                    }
                }
                for (k, v) in updates {
                    guard.entries.insert(k, (now, v));
                }
            }
        }
        out
    })
    .await
    .map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response()
    })?;

    let has_tv = visible_files.iter().any(|f| {
        catalog_by_id
            .get(&f.catalog_item_id)
            .is_some_and(|c| c.kind == MediaKind::Tv)
    });
    let has_music = visible_files.iter().any(|f| {
        catalog_by_id
            .get(&f.catalog_item_id)
            .is_some_and(|c| c.kind == MediaKind::Music)
    });

    let mut tv_nodes_by_item: HashMap<String, Vec<CatalogNode>> = HashMap::new();
    if has_tv {
        for n in srv
            .db
            .list_catalog_nodes_for_kind(MediaKind::Tv)
            .await
            .unwrap_or_default()
        {
            tv_nodes_by_item
                .entry(n.catalog_item_id.clone())
                .or_default()
                .push(n);
        }
    }

    let mut music_nodes_by_item: HashMap<String, Vec<CatalogNode>> = HashMap::new();
    if has_music {
        for n in srv
            .db
            .list_catalog_nodes_for_kind(MediaKind::Music)
            .await
            .unwrap_or_default()
        {
            music_nodes_by_item
                .entry(n.catalog_item_id.clone())
                .or_default()
                .push(n);
        }
    }

    let mut external_ids_by_item: HashMap<String, Vec<ExternalIdRef>> = HashMap::new();
    for ext in srv.db.list_all_external_ids().await.unwrap_or_default() {
        external_ids_by_item
            .entry(ext.catalog_item_id.clone())
            .or_default()
            .push(ext);
    }

    let progress_by_file: HashMap<String, WatchProgressRow> = srv
        .db
        .list_watch_progress_for_profile(profile_uid)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|p| (p.media_file_id.clone(), p))
        .collect();

    let file_ids: Vec<String> = visible_files.iter().map(|f| f.id.clone()).collect();
    let badges = display_file_badges(&srv.db, &file_ids).await;

    Ok(CatalogSnapshot {
        server_id,
        visible_files,
        catalog_by_id,
        tv_nodes_by_item,
        music_nodes_by_item,
        external_ids_by_item,
        progress_by_file,
        badges,
    })
}

fn resolve_tv_episodes_for_series(
    snap: &CatalogSnapshot,
    series: &CatalogItem,
) -> Vec<(MediaFileEntry, EpisodePlacement)> {
    let mut series_files: Vec<MediaFileEntry> = snap
        .visible_files
        .iter()
        .filter(|f| f.catalog_item_id == series.id)
        .cloned()
        .collect();
    series_files.sort_by(|a, b| a.path.cmp(&b.path).then_with(|| a.id.cmp(&b.id)));

    let nodes = snap
        .tv_nodes_by_item
        .get(&series.id)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    // Map `episode_file_id` from `domain_meta` when present, else match by parsed SxxExx.
    let mut node_by_file_id: HashMap<&str, &CatalogNode> = HashMap::new();
    let mut node_by_se: HashMap<(i32, i32), &CatalogNode> = HashMap::new();
    for n in nodes {
        if n.node_kind == CatalogNodeKind::Episode {
            if let Some(fid) = n
                .domain_meta
                .get("episode_file_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                node_by_file_id.insert(fid, n);
            }
            let s = n.index_number.unwrap_or(1);
            if let Some(e) = n.secondary_index {
                node_by_se.entry((s, e)).or_insert(n);
            }
        }
    }

    let mut out = Vec::with_capacity(series_files.len());
    for (idx, file) in series_files.into_iter().enumerate() {
        let parsed_se = parse_sxxexx_from_filename(&file.path);
        let matched_node = node_by_file_id
            .get(file.id.as_str())
            .copied()
            .or_else(|| parsed_se.and_then(|se| node_by_se.get(&se).copied()));

        let (season_num, ep_num, ep_title, overview, premiere) = if let Some(node) = matched_node {
            let s = node.index_number.or(parsed_se.map(|p| p.0)).unwrap_or(1);
            let e = node
                .secondary_index
                .or(parsed_se.map(|p| p.1))
                .unwrap_or((idx as i32) + 1);
            let title = if node.title.trim().is_empty() {
                format!("Episode {e}")
            } else {
                node.title.clone()
            };
            let ov = node
                .domain_meta
                .get("overview")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let prem = node.air_or_release_at.map(|d| d.to_rfc3339());
            (s, e, title, ov, prem)
        } else {
            let (s, e) = parsed_se.unwrap_or((1, (idx as i32) + 1));
            let stem_title = file
                .path
                .file_stem()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| format!("Episode {e}"));
            (s, e, stem_title, None, None)
        };

        let placement = EpisodePlacement {
            series_id: series.id.clone(),
            series_name: series.title.clone(),
            season_number: season_num,
            season_id: season_item_id(&series.id, season_num),
            episode_number: ep_num,
            episode_title: ep_title,
            overview,
            premiere_date: premiere,
        };
        out.push((file, placement));
    }

    out.sort_by(|a, b| {
        a.1.season_number
            .cmp(&b.1.season_number)
            .then_with(|| a.1.episode_number.cmp(&b.1.episode_number))
            .then_with(|| a.0.id.cmp(&b.0.id))
    });
    out
}

fn build_views_list(snap: &CatalogSnapshot) -> Vec<Value> {
    let mut has_movies = false;
    let mut has_tv = false;
    let mut has_music = false;
    let mut has_books = false;
    for f in &snap.visible_files {
        if let Some(cat) = snap.catalog_by_id.get(&f.catalog_item_id) {
            match view_id_for_kind(cat.kind) {
                VIEW_MOVIES_ID => has_movies = true,
                VIEW_TVSHOWS_ID => has_tv = true,
                VIEW_MUSIC_ID => has_music = true,
                _ => has_books = true,
            }
        }
    }
    // Always advertise Movies and TV Shows views even on a freshly initialized library,
    // plus Music and Books/Feeds whenever items exist (or advertise all 4 cleanly).
    let defs = [
        (VIEW_MOVIES_ID, "Movies", "movies", true),
        (VIEW_TVSHOWS_ID, "TV Shows", "tvshows", true),
        (
            VIEW_MUSIC_ID,
            "Music",
            "music",
            has_music || snap.visible_files.is_empty(),
        ),
        (VIEW_BOOKS_ID, "Books & Feeds", "books", has_books),
    ];
    let _ = (has_movies, has_tv);
    defs.into_iter()
        .filter(|(_, _, _, show)| *show)
        .map(|(id, name, col_type, _)| {
            json!({
                "Id": id,
                "Name": name,
                "ServerId": snap.server_id,
                "Type": "CollectionFolder",
                "CollectionType": col_type,
                "IsFolder": true,
                "UserData": {
                    "PlaybackPositionTicks": 0,
                    "PlayCount": 0,
                    "IsFavorite": false,
                    "Played": false
                }
            })
        })
        .collect()
}

pub(crate) async fn user_views_handler(
    State(srv): State<MediaServerEngine>,
    uri: Uri,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
) -> Response {
    if let Err(resp) = require_jellyfin_enabled(&srv) {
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
    let snap = match load_visible_catalog_snapshot(&srv, &uid).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    let views = build_views_list(&snap);
    let count = views.len();
    Json(json!({
        "Items": views,
        "TotalRecordCount": count,
        "StartIndex": 0
    }))
    .into_response()
}

pub(crate) async fn users_uid_views_handler(
    State(srv): State<MediaServerEngine>,
    uri: Uri,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    AxumPath(uid): AxumPath<String>,
) -> Response {
    if let Err(resp) = require_jellyfin_enabled(&srv) {
        return resp;
    }
    let eff_uid =
        match verify_path_uid_access(&srv, &headers, uri.query(), extract_peer_ip(peer), &uid) {
            Ok(u) => u,
            Err(resp) => return resp,
        };
    let snap = match load_visible_catalog_snapshot(&srv, &eff_uid).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    let views = build_views_list(&snap);
    let count = views.len();
    Json(json!({
        "Items": views,
        "TotalRecordCount": count,
        "StartIndex": 0
    }))
    .into_response()
}

// ---- 4. Container Chapters, MediaStreams & Item DTO Construction ----

#[derive(Default, Clone, Copy)]
struct RequestedFields {
    media_sources: bool,
    media_streams: bool,
    chapters: bool,
    overview: bool,
    path: bool,
    provider_ids: bool,
    user_data: bool,
}

impl RequestedFields {
    fn from_csv(raw: Option<&str>, full_detail: bool) -> Self {
        let mut f = Self {
            media_sources: full_detail,
            media_streams: full_detail,
            chapters: full_detail,
            overview: full_detail,
            path: false,
            provider_ids: full_detail,
            user_data: true,
        };
        if let Some(csv) = raw {
            for tok in csv.split(',').map(|s| s.trim().to_ascii_lowercase()) {
                match tok.as_str() {
                    "mediasources" => f.media_sources = true,
                    "mediastreams" => f.media_streams = true,
                    "chapters" => f.chapters = true,
                    "overview" => f.overview = true,
                    "path" => f.path = true,
                    "providerids" => f.provider_ids = true,
                    "userdata" => f.user_data = true,
                    _ => {}
                }
            }
        }
        f
    }

    fn needs_probe(self) -> bool {
        self.media_sources || self.media_streams || self.chapters
    }
}

pub(crate) fn probe_container_chapters(file: &std::fs::File) -> Vec<Value> {
    let Ok(cloned) = file.try_clone() else {
        return Vec::new();
    };
    let mut reader = std::io::BufReader::new(monarr_probe::positioned_reader(cloned));
    let mut magic = [0u8; 8];
    if reader.read_exact(&mut magic).is_err() {
        return Vec::new();
    }
    let _ = std::io::Seek::rewind(&mut reader);
    let raw_chapters: Vec<containr::Chapter> = if &magic[..4] == b"\x1aE\xdf\xa3" {
        match mkv::Demuxer::open(reader) {
            Ok(src) if !src.truncated() => src.chapters().to_vec(),
            _ => Vec::new(),
        }
    } else if matches!(&magic[4..8], b"ftyp" | b"moov" | b"wide" | b"free") {
        match mp4::Demuxer::open(reader) {
            Ok(src) => src.chapters().to_vec(),
            Err(_) => Vec::new(),
        }
    } else {
        Vec::new()
    };

    raw_chapters
        .into_iter()
        .enumerate()
        .filter(|(_, ch)| ch.timescale > 0)
        .map(|(idx, ch)| {
            let ticks = ((u128::from(ch.start) * 10_000_000u128 + u128::from(ch.timescale / 2))
                / u128::from(ch.timescale)) as i64;
            let name = if ch.title.trim().is_empty() {
                format!("Chapter {}", idx + 1)
            } else {
                ch.title
            };
            json!({
                "StartPositionTicks": ticks,
                "Name": name,
                "ImageDateModified": "0001-01-01T00:00:00.0000000Z"
            })
        })
        .collect()
}

struct ProbedPlaybackDetails {
    run_time_ticks: Option<i64>,
    media_sources: Vec<Value>,
    media_streams: Vec<Value>,
    chapters: Vec<Value>,
    trickplay_info: Option<Value>,
}

async fn probe_item_playback_details(
    srv: &MediaServerEngine,
    file_entry: &MediaFileEntry,
    parent: Option<&CatalogItem>,
    play_session_id: &str,
    api_key_opt: Option<&str>,
) -> Option<ProbedPlaybackDetails> {
    let (active, verified_path, mut handle) =
        open_playback_source(srv, &file_entry.id).await.ok()?;
    let rev_token = playback_revision_token(&active, &handle).unwrap_or_default();
    let is_audio_item = matches!(
        parent.map(|p| p.kind),
        Some(MediaKind::Music | MediaKind::Audiobook)
    );
    let id = active.id.clone();
    let name = item_name_for_file(&active, parent);
    let size_bytes = active.size_bytes;
    let ext = verified_path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_else(|| "mp4".into());
    let psid = play_session_id.to_string();
    let api_key = api_key_opt.map(str::to_owned);

    tokio::task::spawn_blocking(move || {
        let header = monarr_probe::probe_verified_header(&mut handle).ok();
        let mut partial = header.as_ref().and_then(|h| h.partial.clone());
        if partial.is_none() {
            if let Ok(Some(audio_val)) = monarr_probe::probe(&verified_path) {
                partial = Some(audio_val);
            }
        }
        let duration_secs = partial
            .as_ref()
            .and_then(|p| p["format"]["duration"].as_str())
            .and_then(|s| s.parse::<f64>().ok())
            .filter(|d| d.is_finite() && *d > 0.0);
        let run_time_ticks = duration_secs.map(|d| (d * JELLYFIN_TICKS_PER_SEC).round() as i64);

        let embedded = text_tracks::embedded(partial.as_ref());
        let subtitles = text_tracks::infos(&id, &verified_path, embedded);
        let chapters = probe_container_chapters(&handle);

        let mut media_streams = Vec::new();
        let mut first_audio_idx: Option<i64> = None;
        let mut default_audio_idx: Option<i64> = None;
        let mut next_stream_idx: usize = 0;

        if let Some(streams) = partial.as_ref().and_then(|p| p["streams"].as_array()) {
            for s in streams {
                let ctype = s["codec_type"].as_str().unwrap_or("");
                let cname = s["codec_name"].as_str().unwrap_or("unknown");
                let idx = s["index"]
                    .as_u64()
                    .map(|v| v as usize)
                    .unwrap_or(next_stream_idx);
                next_stream_idx = next_stream_idx.max(idx + 1);
                let is_default = s["disposition"]["default"].as_u64().unwrap_or(1) != 0;
                match ctype {
                    "video" => {
                        let w = s["width"].as_u64().unwrap_or(1920);
                        let h = s["height"].as_u64().unwrap_or(1080);
                        let bit_depth = s["bits_per_raw_sample"]
                            .as_str()
                            .and_then(|b| b.parse::<u64>().ok())
                            .unwrap_or(8);
                        let transfer = s["color_transfer"].as_str();
                        let is_hdr = matches!(transfer, Some("smpte2084" | "arib-std-b67"));
                        media_streams.push(json!({
                            "Codec": cname,
                            "Type": "Video",
                            "Index": idx,
                            "Width": w,
                            "Height": h,
                            "BitDepth": bit_depth,
                            "VideoRange": if is_hdr { "HDR" } else { "SDR" },
                            "VideoRangeType": if transfer == Some("smpte2084") {
                                "HDR10"
                            } else if transfer == Some("arib-std-b67") {
                                "HLG"
                            } else {
                                "SDR"
                            },
                            "ColorPrimaries": s["color_primaries"],
                            "ColorTransfer": s["color_transfer"],
                            "ColorSpace": s["color_space"],
                            "IsDefault": is_default,
                            "IsInterlaced": false,
                            "DisplayTitle": format!("{w}x{h} {}", cname.to_ascii_uppercase())
                        }));
                    }
                    "audio" => {
                        let ch = s["channels"].as_u64().unwrap_or(2);
                        let rate = s["sample_rate"]
                            .as_str()
                            .and_then(|r| r.parse::<u64>().ok())
                            .unwrap_or(48_000);
                        let lang = s["tags"]["language"].as_str().unwrap_or("und");
                        let title = s["tags"]["title"].as_str();
                        let layout = match ch {
                            1 => "mono",
                            2 => "stereo",
                            6 => "5.1",
                            7 => "6.1",
                            8 => "7.1",
                            _ => "surround",
                        };
                        if first_audio_idx.is_none() {
                            first_audio_idx = Some(idx as i64);
                        }
                        if is_default && default_audio_idx.is_none() {
                            default_audio_idx = Some(idx as i64);
                        }
                        media_streams.push(json!({
                            "Codec": cname,
                            "Type": "Audio",
                            "Index": idx,
                            "Channels": ch,
                            "ChannelLayout": layout,
                            "SampleRate": rate,
                            "Language": lang,
                            "Title": title,
                            "IsDefault": is_default,
                            "DisplayTitle": format!("{} - {} {}", lang.to_ascii_uppercase(), cname.to_ascii_uppercase(), layout)
                        }));
                    }
                    _ => {}
                }
            }
        }

        // Expose all converted/sidecar/embedded WebVTT subtitle tracks cleanly for Jellyfin clients.
        for sub in &subtitles {
            let s_idx = next_stream_idx;
            next_stream_idx += 1;
            let lang = sub.language.as_deref().unwrap_or("und");
            let mut delivery_url = format!("/Videos/{id}/subtitles/{}", sub.index);
            if let Some(ref key) = api_key {
                delivery_url.push_str("?api_key=");
                delivery_url.push_str(&percent_encode_component(key));
            }
            media_streams.push(json!({
                "Codec": "vtt",
                "Type": "Subtitle",
                "Index": s_idx,
                "Language": lang,
                "IsDefault": false,
                "IsForced": false,
                "IsExternal": true,
                "IsTextSubtitleStream": true,
                "SupportsExternalStream": true,
                "DeliveryMethod": "External",
                "DeliveryUrl": delivery_url,
                "DisplayTitle": format!("{} (WebVTT)", lang.to_ascii_uppercase())
            }));
        }

        let key_suffix = api_key
            .as_deref()
            .map(|k| format!("?api_key={}", percent_encode_component(k)))
            .unwrap_or_default();
        let (direct_url, transcode_url, transcode_container, sub_proto) = if is_audio_item {
            (
                format!("/Audio/{id}/stream{key_suffix}"),
                format!("/Audio/{id}/universal{key_suffix}"),
                ext.clone(),
                "http",
            )
        } else {
            let mut t_url = format!(
                "/Videos/{id}/master.m3u8?MediaSourceId={}&PlaySessionId={}",
                percent_encode_component(&id),
                percent_encode_component(&psid)
            );
            if let Some(ref k) = api_key {
                t_url.push_str("&api_key=");
                t_url.push_str(&percent_encode_component(k));
            }
            (
                format!("/Videos/{id}/stream{key_suffix}"),
                t_url,
                "mp4".to_string(),
                "hls",
            )
        };

        let trickplay_info = if !is_audio_item {
            handle
                .try_clone()
                .ok()
                .and_then(|cloned| monarr_probe::trickplay::plan_trickplay(cloned, 320).ok())
                .map(|spec| {
                    json!({
                        id.clone(): {
                            "320": {
                                "Width": spec.width,
                                "Height": spec.height,
                                "TileWidth": spec.tile_cols,
                                "TileHeight": spec.tile_rows,
                                "ThumbnailCount": spec.thumbnail_count,
                                "Interval": spec.interval_ms,
                                "Bandwidth": 120000
                            }
                        }
                    })
                })
        } else {
            None
        };

        let mut source = json!({
            "Protocol": "File",
            "Id": id,
            "Path": verified_path.file_name().map(|n| n.to_string_lossy()),
            "Type": "Default",
            "Container": ext,
            "Size": size_bytes,
            "Name": name,
            "IsRemote": false,
            "ETag": rev_token,
            "RunTimeTicks": run_time_ticks,
            "ReadAtNativeFramerate": false,
            "IgnoreDts": false,
            "IgnoreIndex": false,
            "GenPtsInput": false,
            "SupportsTranscoding": !is_audio_item,
            "SupportsDirectStream": true,
            "SupportsDirectPlay": true,
            "IsInfiniteStream": false
        });
        if let Some(obj) = source.as_object_mut() {
            obj.extend([
                ("RequiresOpening".into(), json!(false)),
                ("RequiresClosing".into(), json!(false)),
                ("RequiresLooping".into(), json!(false)),
                ("SupportsProbing".into(), json!(true)),
                ("DirectStreamUrl".into(), json!(direct_url)),
                ("TranscodingUrl".into(), json!(transcode_url)),
                ("TranscodingSubProtocol".into(), json!(sub_proto)),
                ("TranscodingContainer".into(), json!(transcode_container)),
                (
                    "DefaultAudioStreamIndex".into(),
                    json!(default_audio_idx.or(first_audio_idx).unwrap_or(0)),
                ),
                ("MediaStreams".into(), json!(media_streams)),
                ("Chapters".into(), json!(chapters)),
            ]);
        }

        Some(ProbedPlaybackDetails {
            run_time_ticks,
            media_sources: vec![source],
            media_streams,
            chapters,
            trickplay_info,
        })
    })
    .await
    .ok()
    .flatten()
}

fn provider_ids_json(snap: &CatalogSnapshot, catalog_item_id: &str) -> Value {
    let mut map = serde_json::Map::new();
    if let Some(list) = snap.external_ids_by_item.get(catalog_item_id) {
        for ext in list {
            let key = match ext.scheme.as_str() {
                "tmdb" => "Tmdb",
                "imdb" => "Imdb",
                "tvdb" => "Tvdb",
                "musicbrainz" => "MusicBrainzAlbum",
                "openlibrary" => "OpenLibrary",
                other => other,
            };
            map.insert(key.to_string(), Value::String(ext.value.clone()));
        }
    }
    Value::Object(map)
}

fn user_data_for_file(snap: &CatalogSnapshot, media_file_id: &str) -> Value {
    if let Some(p) = snap.progress_by_file.get(media_file_id) {
        let ticks = if p.completed {
            0
        } else {
            (p.position_secs.max(0.0) * JELLYFIN_TICKS_PER_SEC).round() as i64
        };
        let pct = if p.duration_secs > 0.0 {
            (p.position_secs / p.duration_secs * 100.0).clamp(0.0, 100.0)
        } else {
            0.0
        };
        json!({
            "PlaybackPositionTicks": ticks,
            "PlayCount": i32::from(p.completed),
            "IsFavorite": false,
            "Played": p.completed,
            "PlayedPercentage": pct,
            "LastPlayedDate": p.updated_at.to_rfc3339(),
            "Key": media_file_id
        })
    } else {
        json!({
            "PlaybackPositionTicks": 0,
            "PlayCount": 0,
            "IsFavorite": false,
            "Played": false,
            "Key": media_file_id
        })
    }
}

fn detect_local_artwork_tags(dir: &Path, stem: Option<&str>) -> Value {
    let mut tags = serde_json::Map::new();
    for (img_type, tag_val) in [
        ("Primary", "primary-v1"),
        ("Backdrop", "backdrop-v1"),
        ("Thumb", "thumb-v1"),
    ] {
        if !find_artwork_candidates_in_dir(dir, stem, img_type).is_empty() {
            tags.insert(img_type.to_string(), Value::String(tag_val.to_string()));
        }
    }
    Value::Object(tags)
}

#[allow(clippy::too_many_arguments)]
async fn build_file_item_dto(
    srv: &MediaServerEngine,
    snap: &CatalogSnapshot,
    f: &MediaFileEntry,
    ep_opt: Option<&EpisodePlacement>,
    fields: RequestedFields,
    api_key_opt: Option<&str>,
) -> Value {
    let parent = snap.catalog_by_id.get(&f.catalog_item_id);
    let jf_type = jellyfin_type_for_parent(parent);
    let is_audio = jf_type == "Audio";
    let media_type = if is_audio { "Audio" } else { "Video" };
    let name = ep_opt
        .map(|ep| ep.episode_title.clone())
        .unwrap_or_else(|| item_name_for_file(f, parent));

    let parent_dir = f.path.parent().unwrap_or_else(|| Path::new(""));
    let stem = f.path.file_stem().and_then(|s| s.to_str());
    let image_tags = detect_local_artwork_tags(parent_dir, stem);
    let has_backdrop = image_tags.get("Backdrop").is_some();

    let mut obj = json!({
        "Id": f.id,
        "Name": name,
        "ServerId": snap.server_id,
        "Type": jf_type,
        "MediaType": media_type,
        "IsFolder": false,
        "LocationType": "FileSystem",
        "ProductionYear": parent.and_then(|p| p.year),
        "DateCreated": f.imported_at.to_rfc3339(),
        "Size": f.size_bytes,
        "Quality": f.quality_label,
        "monarrVerified": f.is_monarr_verified(&snap.badges),
        "StreamUrl": format!("/media/stream/{}", f.id),
        "ImageTags": image_tags,
        "BackdropImageTags": if has_backdrop { json!(["backdrop-v1"]) } else { json!([]) },
        "UserData": user_data_for_file(snap, &f.id),
    });

    if let Some(cat) = parent {
        obj["ParentId"] = if let Some(ep) = ep_opt {
            json!(ep.season_id)
        } else if cat.kind == MediaKind::Music {
            json!(album_item_id(&cat.id))
        } else {
            json!(view_id_for_kind(cat.kind))
        };
    }

    if let Some(ep) = ep_opt {
        obj["SeriesId"] = json!(ep.series_id);
        obj["SeriesName"] = json!(ep.series_name);
        obj["SeasonId"] = json!(ep.season_id);
        obj["SeasonName"] = json!(if ep.season_number == 0 {
            "Specials".to_string()
        } else {
            format!("Season {}", ep.season_number)
        });
        obj["ParentIndexNumber"] = json!(ep.season_number);
        obj["IndexNumber"] = json!(ep.episode_number);
        if let Some(ref prem) = ep.premiere_date {
            obj["PremiereDate"] = json!(prem);
        }
    } else if parent.is_some_and(|p| p.kind == MediaKind::Music) {
        if let Some(cat) = parent {
            obj["AlbumId"] = json!(album_item_id(&cat.id));
            obj["Album"] = json!(cat.title);
            obj["Artists"] = json!([cat.title]);
        }
    }

    if fields.overview {
        let ov = ep_opt.and_then(|e| e.overview.clone()).or_else(|| {
            parent.and_then(|p| {
                p.metadata_json
                    .get("overview")
                    .or_else(|| p.metadata_json.get("description"))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
        });
        if let Some(overview) = ov {
            obj["Overview"] = json!(overview);
        }
    }
    if fields.path {
        obj["Path"] = json!(f.path.to_string_lossy());
    }
    if fields.provider_ids {
        obj["ProviderIds"] = provider_ids_json(snap, &f.catalog_item_id);
    }

    if let Some(p_row) = snap.progress_by_file.get(&f.id) {
        if p_row.duration_secs > 0.0 {
            obj["RunTimeTicks"] =
                json!((p_row.duration_secs * JELLYFIN_TICKS_PER_SEC).round() as i64);
        }
    }

    if fields.needs_probe() {
        let psid = format!("ps-{}", f.id);
        if let Some(probed) = probe_item_playback_details(srv, f, parent, &psid, api_key_opt).await
        {
            if let Some(rt) = probed.run_time_ticks {
                obj["RunTimeTicks"] = json!(rt);
            }
            if fields.media_sources {
                obj["MediaSources"] = Value::Array(probed.media_sources);
            }
            if fields.media_streams {
                obj["MediaStreams"] = Value::Array(probed.media_streams);
            }
            if fields.chapters {
                obj["Chapters"] = Value::Array(probed.chapters);
            }
            if let Some(tp) = probed.trickplay_info {
                obj["Trickplay"] = tp;
            }
        }
    }

    obj
}

fn build_series_dto(
    snap: &CatalogSnapshot,
    series: &CatalogItem,
    fields: RequestedFields,
) -> Value {
    let episodes = resolve_tv_episodes_for_series(snap, series);
    let played_count = episodes
        .iter()
        .filter(|(f, _)| {
            snap.progress_by_file
                .get(&f.id)
                .is_some_and(|p| p.completed)
        })
        .count();
    let unplayed = episodes.len().saturating_sub(played_count);
    let sample_dir = episodes
        .first()
        .and_then(|(f, _)| f.path.parent())
        .unwrap_or(series.root_path.as_path());
    let image_tags = detect_local_artwork_tags(sample_dir, None);
    let has_backdrop = image_tags.get("Backdrop").is_some();

    let mut obj = json!({
        "Id": series.id,
        "Name": series.title,
        "ServerId": snap.server_id,
        "ParentId": VIEW_TVSHOWS_ID,
        "Type": "Series",
        "IsFolder": true,
        "LocationType": "FileSystem",
        "ProductionYear": series.year,
        "DateCreated": series.created_at.to_rfc3339(),
        "RecursiveItemCount": episodes.len(),
        "ChildCount": episodes.iter().map(|(_, e)| e.season_number).collect::<std::collections::BTreeSet<_>>().len(),
        "ImageTags": image_tags,
        "BackdropImageTags": if has_backdrop { json!(["backdrop-v1"]) } else { json!([]) },
        "UserData": {
            "PlaybackPositionTicks": 0,
            "PlayCount": played_count,
            "UnplayedItemCount": unplayed,
            "IsFavorite": false,
            "Played": !episodes.is_empty() && unplayed == 0,
            "Key": series.id
        }
    });
    if fields.overview {
        if let Some(ov) = series
            .metadata_json
            .get("overview")
            .or_else(|| series.metadata_json.get("description"))
            .and_then(Value::as_str)
        {
            obj["Overview"] = json!(ov);
        }
    }
    if fields.path {
        obj["Path"] = json!(series.root_path.to_string_lossy());
    }
    if fields.provider_ids {
        obj["ProviderIds"] = provider_ids_json(snap, &series.id);
    }
    obj
}

fn build_seasons_for_series(snap: &CatalogSnapshot, series: &CatalogItem) -> Vec<Value> {
    let episodes = resolve_tv_episodes_for_series(snap, series);
    let mut by_season: BTreeMap<i32, Vec<&MediaFileEntry>> = BTreeMap::new();
    for (f, ep) in &episodes {
        by_season.entry(ep.season_number).or_default().push(f);
    }
    by_season
        .into_iter()
        .map(|(season_num, eps)| {
            let sid = season_item_id(&series.id, season_num);
            let sname = if season_num == 0 {
                "Specials".to_string()
            } else {
                format!("Season {season_num}")
            };
            let played = eps
                .iter()
                .filter(|f| {
                    snap.progress_by_file
                        .get(&f.id)
                        .is_some_and(|p| p.completed)
                })
                .count();
            let unplayed = eps.len().saturating_sub(played);
            let dir = eps
                .first()
                .and_then(|f| f.path.parent())
                .unwrap_or(series.root_path.as_path());
            json!({
                "Id": sid,
                "Name": sname,
                "ServerId": snap.server_id,
                "Type": "Season",
                "IsFolder": true,
                "SeriesId": series.id,
                "SeriesName": series.title,
                "ParentId": series.id,
                "IndexNumber": season_num,
                "ChildCount": eps.len(),
                "ImageTags": detect_local_artwork_tags(dir, None),
                "UserData": {
                    "PlaybackPositionTicks": 0,
                    "PlayCount": played,
                    "UnplayedItemCount": unplayed,
                    "IsFavorite": false,
                    "Played": !eps.is_empty() && unplayed == 0,
                    "Key": season_item_id(&series.id, season_num)
                }
            })
        })
        .collect()
}

fn build_album_dto(
    snap: &CatalogSnapshot,
    music_item: &CatalogItem,
    fields: RequestedFields,
) -> Value {
    let tracks: Vec<&MediaFileEntry> = snap
        .visible_files
        .iter()
        .filter(|f| f.catalog_item_id == music_item.id)
        .collect();
    let aid = album_item_id(&music_item.id);
    let album_title = snap
        .music_nodes_by_item
        .get(&music_item.id)
        .and_then(|nodes| nodes.iter().find(|n| n.node_kind == CatalogNodeKind::Album))
        .map(|n| n.title.clone())
        .unwrap_or_else(|| music_item.title.clone());
    let dir = tracks
        .first()
        .and_then(|f| f.path.parent())
        .unwrap_or(music_item.root_path.as_path());
    let mut obj = json!({
        "Id": aid,
        "Name": album_title,
        "ServerId": snap.server_id,
        "ParentId": VIEW_MUSIC_ID,
        "Type": "MusicAlbum",
        "IsFolder": true,
        "ProductionYear": music_item.year,
        "Artists": [music_item.title],
        "AlbumArtist": music_item.title,
        "ChildCount": tracks.len(),
        "DateCreated": music_item.created_at.to_rfc3339(),
        "ImageTags": detect_local_artwork_tags(dir, None),
        "UserData": {
            "PlaybackPositionTicks": 0,
            "PlayCount": 0,
            "IsFavorite": false,
            "Played": false,
            "Key": album_item_id(&music_item.id)
        }
    });
    if fields.provider_ids {
        obj["ProviderIds"] = provider_ids_json(snap, &music_item.id);
    }
    if fields.path {
        obj["Path"] = json!(dir.to_string_lossy());
    }
    obj
}

fn sort_item_dtos(items: &mut [Value], sort_by: Option<&str>, sort_order: Option<&str>) {
    let Some(raw_by) = sort_by.filter(|s| !s.trim().is_empty()) else {
        return;
    };
    let primary = raw_by
        .split(',')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let desc = sort_order.is_some_and(|o| {
        o.trim().eq_ignore_ascii_case("descending") || o.trim().eq_ignore_ascii_case("desc")
    });

    items.sort_by(|a, b| {
        let ord = match primary.as_str() {
            "sortname" | "name" => a["Name"]
                .as_str()
                .unwrap_or("")
                .to_ascii_lowercase()
                .cmp(&b["Name"].as_str().unwrap_or("").to_ascii_lowercase()),
            "datecreated" | "premieredate" => a["DateCreated"]
                .as_str()
                .unwrap_or("")
                .cmp(b["DateCreated"].as_str().unwrap_or("")),
            "dateplayed" => a["UserData"]["LastPlayedDate"]
                .as_str()
                .unwrap_or("")
                .cmp(b["UserData"]["LastPlayedDate"].as_str().unwrap_or("")),
            "productionyear" => a["ProductionYear"]
                .as_i64()
                .unwrap_or(0)
                .cmp(&b["ProductionYear"].as_i64().unwrap_or(0)),
            "indexnumber" => a["ParentIndexNumber"]
                .as_i64()
                .unwrap_or(0)
                .cmp(&b["ParentIndexNumber"].as_i64().unwrap_or(0))
                .then_with(|| {
                    a["IndexNumber"]
                        .as_i64()
                        .unwrap_or(0)
                        .cmp(&b["IndexNumber"].as_i64().unwrap_or(0))
                }),
            _ => std::cmp::Ordering::Equal,
        }
        .then_with(|| {
            a["Id"]
                .as_str()
                .unwrap_or("")
                .cmp(b["Id"].as_str().unwrap_or(""))
        });
        if desc {
            ord.reverse()
        } else {
            ord
        }
    });
}

fn matches_search_term(item: &Value, term_lower: &str) -> bool {
    for key in ["Name", "SeriesName", "Album", "Overview"] {
        if item
            .get(key)
            .and_then(Value::as_str)
            .is_some_and(|s| s.to_ascii_lowercase().contains(term_lower))
        {
            return true;
        }
    }
    false
}

async fn query_items_common(
    srv: &MediaServerEngine,
    uid: &str,
    q: &ExtendedItemsQuery,
    api_key_opt: Option<&str>,
) -> std::result::Result<Vec<Value>, Response> {
    let snap = load_visible_catalog_snapshot(srv, uid).await?;
    let fields = RequestedFields::from_csv(q.fields.as_deref(), false);
    let types_filter: Option<Vec<String>> = q.include_item_types.as_deref().map(|raw| {
        raw.split(',')
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect()
    });
    let wants_type = |t: &str| -> bool {
        let lower = t.to_ascii_lowercase();
        types_filter
            .as_ref()
            .is_none_or(|list| list.is_empty() || list.iter().any(|x| x == &lower))
    };
    let explicit_type = |t: &str| -> bool {
        let lower = t.to_ascii_lowercase();
        types_filter
            .as_ref()
            .is_some_and(|list| list.iter().any(|x| x == &lower))
    };
    let recursive = q.recursive.unwrap_or(false);
    let parent_id = q
        .parent_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    // Precompute episode placements per visible TV series.
    let mut ep_placement_by_file: HashMap<String, EpisodePlacement> = HashMap::new();
    let mut visible_tv_series_ids: std::collections::BTreeSet<String> =
        std::collections::BTreeSet::new();
    let mut visible_music_item_ids: std::collections::BTreeSet<String> =
        std::collections::BTreeSet::new();
    for f in &snap.visible_files {
        if let Some(cat) = snap.catalog_by_id.get(&f.catalog_item_id) {
            if cat.kind == MediaKind::Tv {
                visible_tv_series_ids.insert(cat.id.clone());
            } else if cat.kind == MediaKind::Music {
                visible_music_item_ids.insert(cat.id.clone());
            }
        }
    }
    for sid in &visible_tv_series_ids {
        if let Some(series) = snap.catalog_by_id.get(sid) {
            for (file, pl) in resolve_tv_episodes_for_series(&snap, series) {
                ep_placement_by_file.insert(file.id, pl);
            }
        }
    }

    let mut results: Vec<Value> = Vec::new();

    // 1. Container items (Series, Season, MusicAlbum) when requested by ParentId or IncludeItemTypes.
    let include_series = explicit_type("series")
        || (parent_id == Some(VIEW_TVSHOWS_ID) && !recursive && wants_type("series"));
    if include_series && q.kind.as_deref().is_none_or(|k| k == "tv") {
        for sid in &visible_tv_series_ids {
            if let Some(parent_filter) = parent_id {
                if parent_filter != VIEW_TVSHOWS_ID && parent_filter != sid {
                    continue;
                }
            }
            if let Some(series) = snap.catalog_by_id.get(sid) {
                results.push(build_series_dto(&snap, series, fields));
            }
        }
    }

    let parent_series = parent_id.and_then(|pid| {
        snap.catalog_by_id
            .get(pid)
            .filter(|c| c.kind == MediaKind::Tv && visible_tv_series_ids.contains(&c.id))
    });
    if (explicit_type("season") || (parent_series.is_some() && !recursive)) && wants_type("season")
    {
        if let Some(series) = parent_series {
            results.extend(build_seasons_for_series(&snap, series));
        } else {
            for sid in &visible_tv_series_ids {
                if let Some(series) = snap.catalog_by_id.get(sid) {
                    results.extend(build_seasons_for_series(&snap, series));
                }
            }
        }
    }

    let include_albums = explicit_type("musicalbum")
        || (parent_id == Some(VIEW_MUSIC_ID) && !recursive && wants_type("musicalbum"));
    if include_albums && q.kind.as_deref().is_none_or(|k| k == "music") {
        for mid in &visible_music_item_ids {
            if let Some(parent_filter) = parent_id {
                if parent_filter != VIEW_MUSIC_ID && parent_filter != mid {
                    continue;
                }
            }
            if let Some(music_cat) = snap.catalog_by_id.get(mid) {
                results.push(build_album_dto(&snap, music_cat, fields));
            }
        }
    }

    // 2. Playable file items (Movie, Episode, Audio, Book) unless ParentId is a non-recursive container
    //    that only lists child folders (e.g. view-tvshows -> Series, series_id -> Seasons, view-music -> MusicAlbums).
    let folder_only_non_recursive = !recursive
        && (parent_id == Some(VIEW_TVSHOWS_ID) && !explicit_type("episode")
            || parent_series.is_some() && !explicit_type("episode")
            || parent_id == Some(VIEW_MUSIC_ID) && !explicit_type("audio"));

    if !folder_only_non_recursive {
        let mut matching_files = Vec::new();
        for f in &snap.visible_files {
            let Some(cat) = snap.catalog_by_id.get(&f.catalog_item_id) else {
                continue;
            };
            if let Some(ref k) = q.kind {
                if cat.kind.as_str() != k.as_str() {
                    continue;
                }
            }
            let jf_type = jellyfin_type_for_parent(Some(cat));
            if !wants_type(jf_type) {
                continue;
            }
            let ep_pl = ep_placement_by_file.get(&f.id);
            if let Some(pid) = parent_id {
                let matches_parent = match pid {
                    VIEW_MOVIES_ID => cat.kind == MediaKind::Movie,
                    VIEW_TVSHOWS_ID => cat.kind == MediaKind::Tv,
                    VIEW_MUSIC_ID => cat.kind == MediaKind::Music,
                    VIEW_BOOKS_ID => view_id_for_kind(cat.kind) == VIEW_BOOKS_ID,
                    other => {
                        f.catalog_item_id == other
                            || ep_pl.is_some_and(|e| e.season_id == other)
                            || (cat.kind == MediaKind::Music && album_item_id(&cat.id) == other)
                    }
                };
                if !matches_parent {
                    continue;
                }
            }
            matching_files.push((f.clone(), ep_pl.cloned()));
        }

        // Only probe full disk headers on the requested slice when expensive probe fields were requested
        // and no post-probe sort/search requires full materialization.
        let search_lower = q
            .search_term
            .as_deref()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());

        for (f, ep_pl) in &matching_files {
            let light_fields = if fields.needs_probe() {
                RequestedFields {
                    media_sources: false,
                    media_streams: false,
                    chapters: false,
                    ..fields
                }
            } else {
                fields
            };
            let dto =
                build_file_item_dto(srv, &snap, f, ep_pl.as_ref(), light_fields, api_key_opt).await;
            results.push(dto);
        }

        if let Some(ref term) = search_lower {
            results.retain(|item| matches_search_term(item, term));
        }
        sort_item_dtos(&mut results, q.sort_by.as_deref(), q.sort_order.as_deref());

        if fields.needs_probe() {
            let start = q.start_index.unwrap_or(0);
            let limit = q
                .limit
                .unwrap_or(DEFAULT_JELLYFIN_ITEMS_LIMIT)
                .min(MAX_JELLYFIN_ITEMS_LIMIT);
            let file_by_id: HashMap<&str, (&MediaFileEntry, Option<&EpisodePlacement>)> =
                matching_files
                    .iter()
                    .map(|(f, ep)| (f.id.as_str(), (f, ep.as_ref())))
                    .collect();
            for item in results.iter_mut().skip(start).take(limit) {
                if let Some(id_str) = item["Id"].as_str() {
                    if let Some((f, ep)) = file_by_id.get(id_str) {
                        *item = build_file_item_dto(srv, &snap, f, *ep, fields, api_key_opt).await;
                    }
                }
            }
        }
        return Ok(results);
    }

    if let Some(term) = q
        .search_term
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
    {
        results.retain(|item| matches_search_term(item, &term));
    }
    sort_item_dtos(&mut results, q.sort_by.as_deref(), q.sort_order.as_deref());
    Ok(results)
}

pub(crate) async fn list_items_handler(
    State(srv): State<MediaServerEngine>,
    uri: Uri,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    Query(q): Query<ExtendedItemsQuery>,
) -> Response {
    if let Err(resp) = require_jellyfin_enabled(&srv) {
        return resp;
    }
    let uid = match resolve_profile_for_uid_with_query(
        &srv,
        &headers,
        uri.query(),
        extract_peer_ip(peer),
        q.user_id.clone(),
    ) {
        Ok(u) => u,
        Err(resp) => return resp,
    };
    let api_key = crate::extract_query_api_key(uri.query());
    let all = match query_items_common(&srv, &uid, &q, api_key.as_deref()).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let total = all.len();
    let start = q.start_index.unwrap_or(0);
    let limit = q
        .limit
        .unwrap_or(DEFAULT_JELLYFIN_ITEMS_LIMIT)
        .min(MAX_JELLYFIN_ITEMS_LIMIT);
    let page: Vec<Value> = all.into_iter().skip(start).take(limit).collect();
    Json(json!({
        "TotalRecordCount": total,
        "StartIndex": start,
        "Items": page
    }))
    .into_response()
}

pub(crate) async fn user_list_items_handler(
    State(srv): State<MediaServerEngine>,
    uri: Uri,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    AxumPath(uid): AxumPath<String>,
    Query(q): Query<ExtendedItemsQuery>,
) -> Response {
    if let Err(resp) = require_jellyfin_enabled(&srv) {
        return resp;
    }
    let eff_uid =
        match verify_path_uid_access(&srv, &headers, uri.query(), extract_peer_ip(peer), &uid) {
            Ok(u) => u,
            Err(resp) => return resp,
        };
    let api_key = crate::extract_query_api_key(uri.query());
    let all = match query_items_common(&srv, &eff_uid, &q, api_key.as_deref()).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let total = all.len();
    let start = q.start_index.unwrap_or(0);
    let limit = q
        .limit
        .unwrap_or(DEFAULT_JELLYFIN_ITEMS_LIMIT)
        .min(MAX_JELLYFIN_ITEMS_LIMIT);
    let page: Vec<Value> = all.into_iter().skip(start).take(limit).collect();
    Json(json!({
        "TotalRecordCount": total,
        "StartIndex": start,
        "Items": page
    }))
    .into_response()
}

pub(crate) async fn user_latest_items_handler(
    State(srv): State<MediaServerEngine>,
    uri: Uri,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    AxumPath(uid): AxumPath<String>,
    Query(mut q): Query<ExtendedItemsQuery>,
) -> Response {
    if let Err(resp) = require_jellyfin_enabled(&srv) {
        return resp;
    }
    let eff_uid =
        match verify_path_uid_access(&srv, &headers, uri.query(), extract_peer_ip(peer), &uid) {
            Ok(u) => u,
            Err(resp) => return resp,
        };
    q.recursive = Some(true);
    if q.sort_by.is_none() {
        q.sort_by = Some("DateCreated".into());
        q.sort_order = Some("Descending".into());
    }
    let limit = q.limit.unwrap_or(16).min(MAX_JELLYFIN_ITEMS_LIMIT);
    let api_key = crate::extract_query_api_key(uri.query());
    let all = match query_items_common(&srv, &eff_uid, &q, api_key.as_deref()).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let latest: Vec<Value> = all.into_iter().take(limit).collect();
    Json(Value::Array(latest)).into_response()
}

async fn get_single_item_inner(
    srv: &MediaServerEngine,
    uid: &str,
    id: &str,
    q: &ExtendedItemsQuery,
    api_key_opt: Option<&str>,
) -> Response {
    let snap = match load_visible_catalog_snapshot(srv, uid).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    let fields = RequestedFields::from_csv(q.fields.as_deref(), true);

    // 1. CollectionFolder View ID?
    for view in build_views_list(&snap) {
        if view["Id"].as_str() == Some(id) {
            return Json(view).into_response();
        }
    }

    // 2. Playable MediaFileEntry ID?
    if let Some(file) = snap.visible_files.iter().find(|f| f.id == id) {
        let ep_opt = snap
            .catalog_by_id
            .get(&file.catalog_item_id)
            .filter(|c| c.kind == MediaKind::Tv)
            .and_then(|series| {
                resolve_tv_episodes_for_series(&snap, series)
                    .into_iter()
                    .find(|(ef, _)| ef.id == file.id)
                    .map(|(_, pl)| pl)
            });
        let dto = build_file_item_dto(srv, &snap, file, ep_opt.as_ref(), fields, api_key_opt).await;
        return Json(dto).into_response();
    }

    // 3. Series CatalogItem ID?
    if let Some(series) = snap
        .catalog_by_id
        .get(id)
        .filter(|c| c.kind == MediaKind::Tv)
    {
        if snap
            .visible_files
            .iter()
            .any(|f| f.catalog_item_id == series.id)
        {
            return Json(build_series_dto(&snap, series, fields)).into_response();
        }
    }

    // 4. Season ID (`season:<series_id>:<num>`)?
    if let Some(rest) = id.strip_prefix("season:") {
        if let Some((series_id, s_str)) = rest.rsplit_once(':') {
            if let (Some(series), Ok(s_num)) =
                (snap.catalog_by_id.get(series_id), s_str.parse::<i32>())
            {
                if series.kind == MediaKind::Tv {
                    for s_dto in build_seasons_for_series(&snap, series) {
                        if s_dto["IndexNumber"].as_i64() == Some(i64::from(s_num)) {
                            return Json(s_dto).into_response();
                        }
                    }
                }
            }
        }
    }

    // 5. MusicAlbum ID (`album:<catalog_item_id>`)?
    if let Some(cat_id) = id.strip_prefix("album:") {
        if let Some(music_cat) = snap
            .catalog_by_id
            .get(cat_id)
            .filter(|c| c.kind == MediaKind::Music)
        {
            if snap
                .visible_files
                .iter()
                .any(|f| f.catalog_item_id == music_cat.id)
            {
                return Json(build_album_dto(&snap, music_cat, fields)).into_response();
            }
        }
    }

    (
        StatusCode::NOT_FOUND,
        Json(json!({ "error": "Jellyfin item not found" })),
    )
        .into_response()
}

pub(crate) async fn get_item_handler(
    State(srv): State<MediaServerEngine>,
    uri: Uri,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    AxumPath(id): AxumPath<String>,
    Query(q): Query<ExtendedItemsQuery>,
) -> Response {
    if let Err(resp) = require_jellyfin_enabled(&srv) {
        return resp;
    }
    let uid = match resolve_profile_for_uid_with_query(
        &srv,
        &headers,
        uri.query(),
        extract_peer_ip(peer),
        q.user_id.clone(),
    ) {
        Ok(u) => u,
        Err(resp) => return resp,
    };
    let api_key = crate::extract_query_api_key(uri.query());
    get_single_item_inner(&srv, &uid, &id, &q, api_key.as_deref()).await
}

pub(crate) async fn user_get_item_handler(
    State(srv): State<MediaServerEngine>,
    uri: Uri,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    AxumPath((uid, id)): AxumPath<(String, String)>,
    Query(q): Query<ExtendedItemsQuery>,
) -> Response {
    if let Err(resp) = require_jellyfin_enabled(&srv) {
        return resp;
    }
    let eff_uid =
        match verify_path_uid_access(&srv, &headers, uri.query(), extract_peer_ip(peer), &uid) {
            Ok(u) => u,
            Err(resp) => return resp,
        };
    let api_key = crate::extract_query_api_key(uri.query());
    get_single_item_inner(&srv, &eff_uid, &id, &q, api_key.as_deref()).await
}

// ---- Shows: Seasons, Episodes, NextUp ----

pub(crate) async fn show_seasons_handler(
    State(srv): State<MediaServerEngine>,
    uri: Uri,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    AxumPath(series_id): AxumPath<String>,
    Query(q): Query<ExtendedItemsQuery>,
) -> Response {
    if let Err(resp) = require_jellyfin_enabled(&srv) {
        return resp;
    }
    let uid = match resolve_profile_for_uid_with_query(
        &srv,
        &headers,
        uri.query(),
        extract_peer_ip(peer),
        q.user_id.clone(),
    ) {
        Ok(u) => u,
        Err(resp) => return resp,
    };
    let snap = match load_visible_catalog_snapshot(&srv, &uid).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    let Some(series) = snap
        .catalog_by_id
        .get(&series_id)
        .filter(|c| c.kind == MediaKind::Tv)
    else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "series not found" })),
        )
            .into_response();
    };
    let seasons = build_seasons_for_series(&snap, series);
    if seasons.is_empty() {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "series has no visible episodes" })),
        )
            .into_response();
    }
    let total = seasons.len();
    let start = q.start_index.unwrap_or(0);
    let limit = q
        .limit
        .unwrap_or(DEFAULT_JELLYFIN_ITEMS_LIMIT)
        .min(MAX_JELLYFIN_ITEMS_LIMIT);
    let page: Vec<Value> = seasons.into_iter().skip(start).take(limit).collect();
    Json(json!({
        "Items": page,
        "TotalRecordCount": total,
        "StartIndex": start
    }))
    .into_response()
}

pub(crate) async fn show_episodes_handler(
    State(srv): State<MediaServerEngine>,
    uri: Uri,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    AxumPath(series_id): AxumPath<String>,
    Query(q): Query<ExtendedItemsQuery>,
) -> Response {
    if let Err(resp) = require_jellyfin_enabled(&srv) {
        return resp;
    }
    let uid = match resolve_profile_for_uid_with_query(
        &srv,
        &headers,
        uri.query(),
        extract_peer_ip(peer),
        q.user_id.clone(),
    ) {
        Ok(u) => u,
        Err(resp) => return resp,
    };
    let snap = match load_visible_catalog_snapshot(&srv, &uid).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    let Some(series) = snap
        .catalog_by_id
        .get(&series_id)
        .filter(|c| c.kind == MediaKind::Tv)
    else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "series not found" })),
        )
            .into_response();
    };
    let episodes = resolve_tv_episodes_for_series(&snap, series);
    if episodes.is_empty() {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "series has no visible episodes" })),
        )
            .into_response();
    }
    let fields = RequestedFields::from_csv(q.fields.as_deref(), false);
    let api_key = crate::extract_query_api_key(uri.query());
    let filtered: Vec<(MediaFileEntry, EpisodePlacement)> = episodes
        .into_iter()
        .filter(|(_, pl)| {
            q.season.is_none_or(|s| pl.season_number == s)
                && q.season_id.as_deref().is_none_or(|sid| pl.season_id == sid)
        })
        .collect();
    let total = filtered.len();
    let start = q.start_index.unwrap_or(0);
    let limit = q
        .limit
        .unwrap_or(DEFAULT_JELLYFIN_ITEMS_LIMIT)
        .min(MAX_JELLYFIN_ITEMS_LIMIT);
    let mut items = Vec::new();
    for (file, pl) in filtered.into_iter().skip(start).take(limit) {
        items.push(
            build_file_item_dto(&srv, &snap, &file, Some(&pl), fields, api_key.as_deref()).await,
        );
    }
    Json(json!({
        "Items": items,
        "TotalRecordCount": total,
        "StartIndex": start
    }))
    .into_response()
}

pub(crate) async fn shows_next_up_handler(
    State(srv): State<MediaServerEngine>,
    uri: Uri,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    Query(q): Query<ExtendedItemsQuery>,
) -> Response {
    if let Err(resp) = require_jellyfin_enabled(&srv) {
        return resp;
    }
    let uid = match resolve_profile_for_uid_with_query(
        &srv,
        &headers,
        uri.query(),
        extract_peer_ip(peer),
        q.user_id.clone(),
    ) {
        Ok(u) => u,
        Err(resp) => return resp,
    };
    let snap = match load_visible_catalog_snapshot(&srv, &uid).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    let fields = RequestedFields::from_csv(q.fields.as_deref(), false);
    let api_key = crate::extract_query_api_key(uri.query());

    // Group visible TV series and pick the first unwatched episode after the highest watched episode
    // (or the first regular episode when the user hasn't started the series yet).
    let mut tv_series: Vec<&CatalogItem> = snap
        .catalog_by_id
        .values()
        .filter(|c| {
            c.kind == MediaKind::Tv
                && q.series_id.as_deref().is_none_or(|sid| c.id == sid)
                && snap.visible_files.iter().any(|f| f.catalog_item_id == c.id)
        })
        .collect();
    tv_series.sort_by(|a, b| a.id.cmp(&b.id));

    let mut candidates: Vec<(
        Option<chrono::DateTime<Utc>>,
        MediaFileEntry,
        EpisodePlacement,
    )> = Vec::new();
    for series in tv_series {
        let eps = resolve_tv_episodes_for_series(&snap, series);
        let mut last_activity: Option<chrono::DateTime<Utc>> = None;
        let mut last_completed_idx: Option<usize> = None;
        let mut in_progress_idx: Option<usize> = None;

        for (idx, (f, _)) in eps.iter().enumerate() {
            if let Some(p) = snap.progress_by_file.get(&f.id) {
                if last_activity.is_none_or(|prev| p.updated_at > prev) {
                    last_activity = Some(p.updated_at);
                }
                if p.completed {
                    last_completed_idx = Some(idx);
                } else if p.position_secs > 0.0 && in_progress_idx.is_none() {
                    in_progress_idx = Some(idx);
                }
            }
        }

        let pick_idx = if let Some(ip) = in_progress_idx {
            Some(ip)
        } else if let Some(done_idx) = last_completed_idx {
            eps.iter()
                .enumerate()
                .skip(done_idx + 1)
                .find(|(_, (f, pl))| {
                    pl.season_number > 0
                        && !snap
                            .progress_by_file
                            .get(&f.id)
                            .is_some_and(|p| p.completed)
                })
                .map(|(i, _)| i)
        } else {
            eps.iter()
                .position(|(_, pl)| pl.season_number > 0)
                .or((!eps.is_empty()).then_some(0))
        };

        if let Some(i) = pick_idx {
            let (f, pl) = eps[i].clone();
            candidates.push((last_activity, f, pl));
        }
    }

    // Order series with active watch history first (most recent first), then by series ID.
    candidates.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| a.2.series_id.cmp(&b.2.series_id))
    });

    let total = candidates.len();
    let start = q.start_index.unwrap_or(0);
    let limit = q
        .limit
        .unwrap_or(DEFAULT_JELLYFIN_ITEMS_LIMIT)
        .min(MAX_JELLYFIN_ITEMS_LIMIT);
    let mut items = Vec::new();
    for (_, file, pl) in candidates.into_iter().skip(start).take(limit) {
        items.push(
            build_file_item_dto(&srv, &snap, &file, Some(&pl), fields, api_key.as_deref()).await,
        );
    }

    Json(json!({
        "Items": items,
        "TotalRecordCount": total,
        "StartIndex": start
    }))
    .into_response()
}

// ---- 5. PlaybackInfo ----

async fn playback_info_common(
    srv: &MediaServerEngine,
    id: &str,
    api_key_opt: Option<&str>,
) -> Response {
    let (entry, _, _) = match open_playback_source(srv, id).await {
        Ok(src) => src,
        Err(resp) => return resp,
    };
    let parent = srv
        .db
        .get_catalog_item(&entry.catalog_item_id)
        .await
        .ok()
        .flatten();
    if parent.as_ref().is_some_and(|p| p.kind.is_restricted()) {
        return (StatusCode::NOT_FOUND, "media file not found").into_response();
    }
    let play_session_id = format!("jf-ps-{}", uuid::Uuid::new_v4().simple());
    let Some(details) =
        probe_item_playback_details(srv, &entry, parent.as_ref(), &play_session_id, api_key_opt)
            .await
    else {
        return (StatusCode::NOT_FOUND, "media file not found").into_response();
    };
    build_response(
        Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::CACHE_CONTROL, "private, no-store"),
        Body::from(
            serde_json::to_vec(&json!({
                "MediaSources": details.media_sources,
                "PlaySessionId": play_session_id
            }))
            .unwrap_or_else(|_| b"{}".to_vec()),
        ),
    )
}

pub(crate) async fn playback_info_handler(
    State(srv): State<MediaServerEngine>,
    uri: Uri,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    AxumPath(id): AxumPath<String>,
    Query(q): Query<PlaybackInfoQuery>,
    _body: Bytes,
) -> Response {
    if let Err(resp) = require_jellyfin_enabled(&srv) {
        return resp;
    }
    let _uid = match resolve_profile_for_uid_with_query(
        &srv,
        &headers,
        uri.query(),
        extract_peer_ip(peer),
        q.user_id,
    ) {
        Ok(u) => u,
        Err(resp) => return resp,
    };
    let _ = (
        q.max_streaming_bitrate,
        q.start_time_ticks,
        q.audio_stream_index,
        q.subtitle_stream_index,
        q.media_source_id,
    );
    let api_key = crate::extract_query_api_key(uri.query());
    playback_info_common(&srv, &id, api_key.as_deref()).await
}

pub(crate) async fn user_playback_info_handler(
    State(srv): State<MediaServerEngine>,
    uri: Uri,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    AxumPath((uid, id)): AxumPath<(String, String)>,
    Query(_q): Query<PlaybackInfoQuery>,
    _body: Bytes,
) -> Response {
    if let Err(resp) = require_jellyfin_enabled(&srv) {
        return resp;
    }
    if let Err(resp) =
        verify_path_uid_access(&srv, &headers, uri.query(), extract_peer_ip(peer), &uid)
    {
        return resp;
    }
    let api_key = crate::extract_query_api_key(uri.query());
    playback_info_common(&srv, &id, api_key.as_deref()).await
}

// ---- 6. Local Artwork Images (Strict Path-Traversal & Symlink Containment) ----

fn find_artwork_candidates_in_dir(
    dir: &Path,
    stem: Option<&str>,
    image_type: &str,
) -> Vec<PathBuf> {
    if dir.as_os_str().is_empty() {
        return Vec::new();
    }
    let exts = ["jpg", "jpeg", "png", "webp"];
    let mut names: Vec<String> = Vec::new();
    match image_type.to_ascii_lowercase().as_str() {
        "primary" => {
            if let Some(s) = stem.filter(|s| !s.is_empty()) {
                for ext in exts {
                    names.push(format!("{s}-poster.{ext}"));
                    names.push(format!("{s}.{ext}"));
                }
            }
            for base in ["poster", "folder", "cover", "default"] {
                for ext in exts {
                    names.push(format!("{base}.{ext}"));
                }
            }
        }
        "backdrop" => {
            if let Some(s) = stem.filter(|s| !s.is_empty()) {
                for ext in exts {
                    names.push(format!("{s}-fanart.{ext}"));
                    names.push(format!("{s}-backdrop.{ext}"));
                }
            }
            for base in ["fanart", "backdrop", "background", "fanart1", "backdrop1"] {
                for ext in exts {
                    names.push(format!("{base}.{ext}"));
                }
            }
        }
        "thumb" => {
            if let Some(s) = stem.filter(|s| !s.is_empty()) {
                for ext in exts {
                    names.push(format!("{s}-thumb.{ext}"));
                    names.push(format!("{s}-landscape.{ext}"));
                }
            }
            for base in ["thumb", "landscape"] {
                for ext in exts {
                    names.push(format!("{base}.{ext}"));
                }
            }
        }
        "logo" => {
            for base in ["logo", "clearlogo"] {
                for ext in ["png", "webp"] {
                    names.push(format!("{base}.{ext}"));
                }
            }
        }
        "banner" => {
            for ext in exts {
                names.push(format!("banner.{ext}"));
            }
        }
        _ => return Vec::new(),
    }

    let mut found = Vec::new();
    for name in names {
        if name.contains('/') || name.contains('\\') || name.contains("..") || name.contains('\0') {
            continue;
        }
        let candidate = dir.join(&name);
        if let Ok(meta) = std::fs::symlink_metadata(&candidate) {
            if meta.is_file()
                && !meta.file_type().is_symlink()
                && meta.len() > 0
                && meta.len() <= MAX_ARTWORK_BYTES
            {
                found.push(candidate);
            }
        }
    }
    found
}

fn detect_artwork_mime(path: &Path, bytes: &[u8]) -> &'static str {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        "image/png"
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        "image/jpeg"
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        "image/webp"
    } else {
        match path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase()
            .as_str()
        {
            "png" => "image/png",
            "webp" => "image/webp",
            _ => "image/jpeg",
        }
    }
}

async fn resolve_verified_item_directory_and_kind(
    srv: &MediaServerEngine,
    id: &str,
) -> std::result::Result<(PathBuf, Option<String>, MediaKind), Response> {
    let not_found = || (StatusCode::NOT_FOUND, "artwork item not found").into_response();

    // 1. Direct MediaFileEntry?
    if let Ok(Some(file)) = srv.db.get_media_file(id).await {
        let Ok(Some(parent)) = srv.db.get_catalog_item(&file.catalog_item_id).await else {
            return Err(not_found());
        };
        if parent.kind.is_restricted() {
            return Err(not_found());
        }
        let canon_media = resolve_allowed_media_path_for_kind(srv, &file.path, parent.kind).await?;
        let dir = canon_media.parent().ok_or_else(not_found)?.to_path_buf();
        let stem = canon_media
            .file_stem()
            .map(|s| s.to_string_lossy().to_string());
        return Ok((dir, stem, parent.kind));
    }

    // 2. Series / Album / Season container item -> resolve from its first verified visible file!
    let target_cat_id = if let Some(rest) = id.strip_prefix("season:") {
        rest.rsplit_once(':').map(|(sid, _)| sid)
    } else if let Some(aid) = id.strip_prefix("album:") {
        Some(aid)
    } else {
        Some(id)
    };
    let Some(cat_id) = target_cat_id else {
        return Err(not_found());
    };
    let Ok(Some(cat)) = srv.db.get_catalog_item(cat_id).await else {
        return Err(not_found());
    };
    if cat.kind.is_restricted() {
        return Err(not_found());
    }
    let files = srv
        .db
        .list_media_files_for_items(std::slice::from_ref(&cat.id))
        .await
        .unwrap_or_default();
    for f in files {
        if let Ok(canon_media) = resolve_allowed_media_path_for_kind(srv, &f.path, cat.kind).await {
            if let Some(dir) = canon_media.parent() {
                return Ok((dir.to_path_buf(), None, cat.kind));
            }
        }
    }
    Err(not_found())
}

async fn serve_item_image_common(
    srv: &MediaServerEngine,
    id: &str,
    image_type: &str,
    index: usize,
) -> Response {
    if image_type.is_empty()
        || image_type.len() > 24
        || !image_type.bytes().all(|b| b.is_ascii_alphabetic())
    {
        return (StatusCode::BAD_REQUEST, "invalid image type").into_response();
    }
    if !matches!(
        image_type.to_ascii_lowercase().as_str(),
        "primary" | "backdrop" | "thumb" | "logo" | "banner"
    ) {
        return (StatusCode::NOT_FOUND, "artwork not found").into_response();
    }

    let (verified_dir, stem, kind) = match resolve_verified_item_directory_and_kind(srv, id).await {
        Ok(res) => res,
        Err(resp) => return resp,
    };

    let candidates = find_artwork_candidates_in_dir(&verified_dir, stem.as_deref(), image_type);
    let Some(chosen) = candidates.get(index).cloned() else {
        return (StatusCode::NOT_FOUND, "artwork not found").into_response();
    };

    // Enforce strict path-traversal & symlink containment under `allowed_media_roots` on the artwork path itself!
    let canon_artwork = match resolve_allowed_media_path_for_kind(srv, &chosen, kind).await {
        Ok(p) => p,
        Err(_) => return (StatusCode::NOT_FOUND, "artwork not found").into_response(),
    };

    let bytes = match tokio::task::spawn_blocking(move || -> std::io::Result<Option<Vec<u8>>> {
        let Some(mut f) = monarr_probe::regular_file_nofollow(&canon_artwork)? else {
            return Ok(None);
        };
        let len = f.metadata()?.len();
        if len == 0 || len > MAX_ARTWORK_BYTES {
            return Ok(None);
        }
        let mut buf = Vec::with_capacity(len as usize);
        f.read_to_end(&mut buf)?;
        Ok(Some(buf))
    })
    .await
    {
        Ok(Ok(Some(b))) => b,
        _ => return (StatusCode::NOT_FOUND, "artwork not found").into_response(),
    };

    let mime = detect_artwork_mime(&chosen, &bytes);
    build_response(
        Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, mime)
            .header(header::CONTENT_LENGTH, bytes.len().to_string())
            .header(header::CACHE_CONTROL, "private, max-age=3600")
            .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        Body::from(bytes),
    )
}

pub(crate) async fn item_image_handler(
    State(srv): State<MediaServerEngine>,
    uri: Uri,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    AxumPath((id, image_type)): AxumPath<(String, String)>,
) -> Response {
    if let Err(resp) = require_jellyfin_enabled(&srv) {
        return resp;
    }
    if let Err(resp) =
        require_authenticated_request_with_query(&srv, &headers, uri.query(), extract_peer_ip(peer))
    {
        return resp;
    }
    serve_item_image_common(&srv, &id, &image_type, 0).await
}

pub(crate) async fn item_image_index_handler(
    State(srv): State<MediaServerEngine>,
    uri: Uri,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    AxumPath((id, image_type, index)): AxumPath<(String, String, usize)>,
) -> Response {
    if let Err(resp) = require_jellyfin_enabled(&srv) {
        return resp;
    }
    if let Err(resp) =
        require_authenticated_request_with_query(&srv, &headers, uri.query(), extract_peer_ip(peer))
    {
        return resp;
    }
    serve_item_image_common(&srv, &id, &image_type, index).await
}

// ---- 7. Jellyfin Multivariant HLS (`master.m3u8` / `main.m3u8`) & Audio Streaming ----

fn sanitize_m3u8_quoted(raw: &str) -> String {
    raw.chars()
        .filter(|c| !c.is_control() && *c != '"')
        .take(96)
        .collect()
}

fn percent_encode_component(raw: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(raw.len());
    for b in raw.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            let _ = write!(&mut out, "%{b:02X}");
        }
    }
    out
}

fn build_query_string(pairs: &[(&str, String)]) -> String {
    if pairs.is_empty() {
        return String::new();
    }
    let mut out = String::from("?");
    for (i, (k, v)) in pairs.iter().enumerate() {
        if i > 0 {
            out.push('&');
        }
        out.push_str(k);
        out.push('=');
        out.push_str(&percent_encode_component(v));
    }
    out
}

fn forwarded_hls_params(
    q: &JellyfinHlsQuery,
    api_key_opt: Option<&str>,
    override_audio_ord: Option<usize>,
) -> Vec<(&'static str, String)> {
    let mut params = Vec::new();
    if let Some(ref psid) = q.play_session_id {
        params.push(("PlaySessionId", psid.clone()));
    }
    if let Some(ref msid) = q.media_source_id {
        params.push(("MediaSourceId", msid.clone()));
    }
    if let Some(ord) = override_audio_ord.or(q.audio_ordinal) {
        params.push(("audio_ordinal", ord.to_string()));
    } else if let Some(aidx) = q.audio_stream_index {
        params.push(("AudioStreamIndex", aidx.to_string()));
    }
    if let Some(sidx) = q.subtitle_stream_index {
        params.push(("SubtitleStreamIndex", sidx.to_string()));
    }
    if let Some(ref sc) = q.segment_container {
        params.push(("SegmentContainer", sc.clone()));
    }
    if let Some(ticks) = q.start_time_ticks.filter(|&t| t > 0) {
        params.push(("StartTimeTicks", ticks.to_string()));
    } else if let Some(st) = q.start.filter(|s| s.is_finite() && *s > 0.0) {
        params.push(("start", format!("{st:.3}")));
    }
    if let Some(mw) = q.max_width {
        params.push(("MaxWidth", mw.to_string()));
    }
    if let Some(mh) = q.max_height {
        params.push(("MaxHeight", mh.to_string()));
    }
    if let Some(mb) = q.max_streaming_bitrate.or(q.video_bitrate) {
        params.push(("MaxStreamingBitrate", mb.to_string()));
    }
    if let Some(key) = api_key_opt
        .or(q.api_key.as_deref())
        .filter(|s| !s.is_empty())
    {
        params.push(("api_key", key.to_string()));
    }
    params
}

pub(crate) async fn video_master_m3u8_handler(
    State(srv): State<MediaServerEngine>,
    uri: Uri,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    AxumPath(id): AxumPath<String>,
    Query(q): Query<JellyfinHlsQuery>,
) -> Response {
    if let Err(resp) = require_jellyfin_enabled(&srv) {
        return resp;
    }
    if let Err(resp) =
        require_authenticated_request_with_query(&srv, &headers, uri.query(), extract_peer_ip(peer))
    {
        return resp;
    }
    let (entry, path, handle) = match open_playback_source(&srv, &id).await {
        Ok(src) => src,
        Err(resp) => return resp,
    };
    let api_key = crate::extract_query_api_key(uri.query());
    let session_bytes = srv.hls.max_session_bytes();
    let mut caps = ClientCapabilities::default_browser(true);
    caps.supports_hls_fmp4 = q
        .segment_container
        .as_deref()
        .is_none_or(|sc| !sc.eq_ignore_ascii_case("ts") && !sc.eq_ignore_ascii_case("mpegts"));
    caps.preferred_audio_index = q.audio_stream_index;
    caps.preferred_audio_ordinal = q.audio_ordinal;

    let (mut handle, _, negotiated, audio_tracks, video_codec, embedded) =
        match plan_and_negotiate_from_verified_handle_with_mode(
            handle,
            entry.size_bytes,
            session_bytes,
            true,
            caps,
            q.audio_stream_index.is_some() || q.audio_ordinal.is_some(),
        )
        .await
        {
            Ok(res) => res,
            Err(resp) => return resp,
        };

    let id_for_subs = id.clone();
    let (subtitles, (width, height)) = tokio::task::spawn_blocking(move || {
        let hdr = monarr_probe::probe_verified_header(&mut handle).ok();
        let dims = hdr
            .as_ref()
            .and_then(|h| h.partial.as_ref())
            .and_then(|p| p["streams"].as_array())
            .and_then(|arr| arr.iter().find(|s| s["codec_type"] == "video"))
            .map(|v| {
                (
                    v["width"].as_u64().unwrap_or(1920),
                    v["height"].as_u64().unwrap_or(1080),
                )
            })
            .unwrap_or((1920, 1080));
        let subs = text_tracks::infos(&id_for_subs, &path, embedded);
        (subs, dims)
    })
    .await
    .unwrap_or_else(|_| (Vec::new(), (1920, 1080)));

    let selected_ord = negotiated.audio_ordinal;
    let mut m3u8 = String::from("#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-INDEPENDENT-SEGMENTS\n");

    // Advertise multivariant `#EXT-X-MEDIA:TYPE=AUDIO` renditions when audio tracks exist.
    let has_audio_group = !audio_tracks.is_empty();
    for (ord, track) in audio_tracks.iter().enumerate() {
        let is_def = if ord == selected_ord { "YES" } else { "NO" };
        let lang = sanitize_m3u8_quoted(track.language.as_deref().unwrap_or("und"));
        let raw_name = track.title.clone().unwrap_or_else(|| {
            format!(
                "{} ({} {}ch)",
                lang.to_ascii_uppercase(),
                track.codec.to_ascii_uppercase(),
                track.channels.max(1)
            )
        });
        let name = sanitize_m3u8_quoted(&raw_name);
        let qs = build_query_string(&forwarded_hls_params(&q, api_key.as_deref(), Some(ord)));
        use std::fmt::Write as _;
        let _ = writeln!(
            m3u8,
            "#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"audio\",LANGUAGE=\"{lang}\",NAME=\"{name}\",DEFAULT={is_def},AUTOSELECT=YES,URI=\"main.m3u8{qs}\""
        );
    }

    // Advertise `#EXT-X-MEDIA:TYPE=SUBTITLES` WebVTT renditions when subtitle tracks exist.
    let has_sub_group = !subtitles.is_empty();
    for sub in &subtitles {
        let lang = sanitize_m3u8_quoted(sub.language.as_deref().unwrap_or("und"));
        let name =
            sanitize_m3u8_quoted(&format!("{} #{}", lang.to_ascii_uppercase(), sub.index + 1));
        let mut sub_params = Vec::new();
        if let Some(key) = api_key
            .as_deref()
            .or(q.api_key.as_deref())
            .filter(|s| !s.is_empty())
        {
            sub_params.push(("api_key", key.to_string()));
        }
        let qs = build_query_string(&sub_params);
        use std::fmt::Write as _;
        let _ = writeln!(
            m3u8,
            "#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",LANGUAGE=\"{lang}\",NAME=\"{name}\",DEFAULT=NO,AUTOSELECT=YES,URI=\"subtitles/{}.m3u8{qs}\"",
            sub.index
        );
    }

    let codecs = match video_codec.as_deref() {
        Some("hevc") => "hvc1.1.6.L120.90,mp4a.40.2",
        _ => "avc1.640028,mp4a.40.2",
    };
    let bandwidth = q
        .max_streaming_bitrate
        .or(q.video_bitrate)
        .unwrap_or(6_000_000)
        .clamp(256_000, 80_000_000);
    let mut stream_inf = format!(
        "#EXT-X-STREAM-INF:BANDWIDTH={bandwidth},RESOLUTION={width}x{height},CODECS=\"{codecs}\""
    );
    if has_audio_group {
        stream_inf.push_str(",AUDIO=\"audio\"");
    }
    if has_sub_group {
        stream_inf.push_str(",SUBTITLES=\"subs\"");
    }
    m3u8.push_str(&stream_inf);
    m3u8.push('\n');

    let main_qs = build_query_string(&forwarded_hls_params(
        &q,
        api_key.as_deref(),
        has_audio_group.then_some(selected_ord),
    ));
    m3u8.push_str("main.m3u8");
    m3u8.push_str(&main_qs);
    m3u8.push('\n');

    build_response(
        Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")
            .header(header::CACHE_CONTROL, "private, no-store"),
        Body::from(m3u8),
    )
}

pub(crate) async fn serve_video_subtitle_m3u8(
    srv: MediaServerEngine,
    uri: Uri,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    id: String,
    index: usize,
) -> Response {
    if let Err(resp) = require_jellyfin_enabled(&srv) {
        return resp;
    }
    if let Err(resp) =
        require_authenticated_request_with_query(&srv, &headers, uri.query(), extract_peer_ip(peer))
    {
        return resp;
    }
    let (entry, path, mut handle) = match open_playback_source(&srv, &id).await {
        Ok(src) => src,
        Err(resp) => return resp,
    };
    let id_clone = id.clone();
    let (track_exists, dur_secs) = tokio::task::spawn_blocking(move || {
        let hdr = monarr_probe::probe_verified_header(&mut handle).ok();
        let partial = hdr.as_ref().and_then(|h| h.partial.as_ref());
        let dur = partial
            .and_then(|p| p["format"]["duration"].as_str())
            .and_then(|s| s.parse::<f64>().ok())
            .filter(|d| d.is_finite() && *d > 0.0)
            .unwrap_or(3600.0);
        let embedded = text_tracks::embedded(partial);
        let infos = text_tracks::infos(&id_clone, &path, embedded);
        let _ = entry;
        (index < infos.len(), dur)
    })
    .await
    .unwrap_or((false, 3600.0));

    if !track_exists {
        return (StatusCode::NOT_FOUND, "subtitle track not found").into_response();
    }
    let target = (dur_secs.ceil() as u64).max(1);
    let mut vtt_uri = index.to_string();
    if let Some(key) = crate::extract_query_api_key(uri.query()) {
        vtt_uri.push_str("?api_key=");
        vtt_uri.push_str(&percent_encode_component(&key));
    }
    let playlist = format!(
        "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:{target}\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXTINF:{dur_secs:.3},\n{vtt_uri}\n#EXT-X-ENDLIST\n"
    );
    build_response(
        Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")
            .header(header::CACHE_CONTROL, "private, no-store"),
        Body::from(playlist),
    )
}

pub(crate) async fn video_main_m3u8_handler(
    State(srv): State<MediaServerEngine>,
    uri: Uri,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    AxumPath(id): AxumPath<String>,
    Query(q): Query<JellyfinHlsQuery>,
) -> Response {
    if let Err(resp) = require_jellyfin_enabled(&srv) {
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
    let start_secs = q
        .start_time_ticks
        .filter(|&t| t > 0)
        .map(|t| (t as f64) / JELLYFIN_TICKS_PER_SEC)
        .or_else(|| q.start.filter(|s| s.is_finite() && *s >= 0.0))
        .unwrap_or(0.0);

    let _lease = srv.begin_playback();
    let (entry, _, handle) = match open_playback_source(&srv, &id).await {
        Ok(src) => src,
        Err(resp) => return resp,
    };

    let fmp4 = q
        .segment_container
        .as_deref()
        .is_none_or(|sc| !sc.eq_ignore_ascii_case("ts") && !sc.eq_ignore_ascii_case("mpegts"));
    let mut caps = ClientCapabilities::default_browser(true);
    caps.supports_hls_fmp4 = fmp4;
    if let Some(mw) = q.max_width {
        caps.max_width = Some(mw);
    }
    if let Some(mh) = q.max_height {
        caps.max_height = Some(mh);
    }
    if let Some(mb) = q.max_streaming_bitrate.or(q.video_bitrate) {
        caps.max_bitrate_bps = Some(mb);
    }
    if let Some(ref vc) = q.video_codec {
        let parsed = crate::parse_csv_tokens(Some(vc), &["h264", "hevc"]);
        if !parsed.is_empty() {
            caps.video_codecs = parsed;
        }
    }
    if let Some(ref ac) = q.audio_codec {
        let parsed = crate::parse_csv_tokens(Some(ac), &["aac"]);
        if !parsed.is_empty() {
            caps.audio_codecs = parsed;
        }
    }
    caps.preferred_audio_index = q.audio_stream_index;
    caps.preferred_audio_ordinal = q.audio_ordinal;

    let session_bytes = srv.hls.max_session_bytes();
    let (handle, plan, negotiated, _, video_codec, _) =
        match plan_and_negotiate_from_verified_handle_with_mode(
            handle,
            entry.size_bytes,
            session_bytes,
            true,
            caps.clone(),
            q.audio_stream_index.is_some() || q.audio_ordinal.is_some(),
        )
        .await
        {
            Ok(res) => res,
            Err(resp) => return resp,
        };
    if !negotiated.supported {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({ "error": negotiated.reason })),
        )
            .into_response();
    }

    let audio_ordinal = negotiated.audio_ordinal;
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
        Err(resp) => return resp,
    };
    let copy_codec_for_args = copy_hevc.then_some("hevc");

    // If the Jellyfin client changed `StartTimeTicks`/`start`, replace the prior offset session.
    if srv
        .hls
        .list_sessions_for_user(&uid)
        .await
        .into_iter()
        .any(|s| s.media_file_id == id && (s.position_secs - start_secs).abs() > 0.05)
    {
        srv.hls.release_session_for_user(&uid, &id).await;
    }

    if let Err(e) = srv
        .hls
        .start_session_with_variant(
            &uid,
            &id,
            start_secs,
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
                    start_secs,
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
        return hls_err_response(e);
    }

    // Wait up to 12s for `master.m3u8` inside the session directory to be emitted.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(12);
    let mut poll_delay = Duration::from_millis(50);
    loop {
        let verified_rev = match verify_hls_master_wait_grant(&srv, &uid, &id, None).await {
            Ok(rev) => rev,
            Err(resp) => return resp,
        };
        let (path, running) = match srv
            .hls
            .resolve_verified_segment_for_user(&uid, &id, "master.m3u8", &verified_rev)
            .await
        {
            Ok(res) => res,
            Err(e) => return hls_err_response(e),
        };
        if !running
            || tokio::fs::metadata(&path)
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

    let verified_rev = match verify_hls_session_grant(&srv, &uid, &id, None).await {
        Ok(rev) => rev,
        Err(resp) => return resp,
    };
    let playlist_path = match srv
        .hls
        .resolve_verified_segment_for_user(&uid, &id, "master.m3u8", &verified_rev)
        .await
    {
        Ok((p, _)) => p,
        Err(e) => return hls_err_response(e),
    };
    let raw_playlist = match tokio::fs::read_to_string(&playlist_path).await {
        Ok(s) if !s.trim().is_empty() => s,
        _ => return (StatusCode::NOT_FOUND, "HLS playlist not found").into_response(),
    };

    // Rewrite relative segment names (`init.m4s`, `seg_00000.m4s`) to `hls/<seg>` so
    // resolution relative to `/Videos/{id}/main.m3u8` hits `/Videos/{id}/hls/{segment}`.
    let api_key = crate::extract_query_api_key(uri.query());
    let key_qs = api_key
        .as_deref()
        .map(|k| format!("?api_key={}", percent_encode_component(k)))
        .unwrap_or_default();
    let mut rewritten = String::with_capacity(raw_playlist.len() + 256);
    for line in raw_playlist.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("#EXT-X-MAP:URI=\"") {
            if let Some(seg) = rest.strip_suffix('"') {
                if hls::validate_segment_name(seg).is_ok() {
                    rewritten.push_str("#EXT-X-MAP:URI=\"hls/");
                    rewritten.push_str(seg);
                    rewritten.push_str(&key_qs);
                    rewritten.push_str("\"\n");
                    continue;
                }
            }
        } else if !trimmed.is_empty()
            && !trimmed.starts_with('#')
            && hls::validate_segment_name(trimmed).is_ok()
        {
            rewritten.push_str("hls/");
            rewritten.push_str(trimmed);
            rewritten.push_str(&key_qs);
            rewritten.push('\n');
            continue;
        }
        rewritten.push_str(line);
        rewritten.push('\n');
    }

    build_response(
        Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")
            .header(header::CACHE_CONTROL, "private, no-store"),
        Body::from(rewritten),
    )
}

pub(crate) async fn audio_stream_handler(
    State(srv): State<MediaServerEngine>,
    uri: Uri,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if let Err(resp) = require_jellyfin_enabled(&srv) {
        return resp;
    }
    if let Err(resp) =
        require_authenticated_request_with_query(&srv, &headers, uri.query(), extract_peer_ip(peer))
    {
        return resp;
    }
    let (entry, media_path, handle) = match open_playback_source(&srv, &id).await {
        Ok(src) => src,
        Err(resp) => return resp,
    };
    let Some(expected_revision) = playback_revision(&entry, &handle) else {
        return (StatusCode::NOT_FOUND, "audio file not found").into_response();
    };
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
            (StatusCode::NOT_FOUND, "audio file missing on disk").into_response()
        }
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

// ---- 8. Trickplay (`tiles.m3u8` & `{index}.webp`) ----

async fn acquire_trickplay_permit(
    srv: &MediaServerEngine,
) -> std::result::Result<Option<monarr_kernel::admission::AdmissionPermit>, Response> {
    if let Some(ref adm) = srv.admission {
        match adm.acquire_image_decode().await {
            Ok(p) => Ok(Some(p)),
            Err(MonarrError::RateLimited { .. }) => Err((
                StatusCode::SERVICE_UNAVAILABLE,
                [(header::RETRY_AFTER, "1")],
                "trickplay worker capacity exceeded",
            )
                .into_response()),
            Err(e) => Err((StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response()),
        }
    } else {
        Ok(None)
    }
}

pub(crate) async fn trickplay_resource_handler(
    State(srv): State<MediaServerEngine>,
    uri: Uri,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    AxumPath((id, width, resource)): AxumPath<(String, u32, String)>,
) -> Response {
    if resource == "tiles.m3u8" {
        trickplay_tiles_m3u8_inner(srv, uri, headers, peer, id, width).await
    } else {
        trickplay_tile_webp_inner(srv, uri, headers, peer, id, width, resource).await
    }
}

async fn trickplay_tiles_m3u8_inner(
    srv: MediaServerEngine,
    uri: Uri,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    id: String,
    width: u32,
) -> Response {
    if let Err(resp) = require_jellyfin_enabled(&srv) {
        return resp;
    }
    if let Err(resp) =
        require_authenticated_request_with_query(&srv, &headers, uri.query(), extract_peer_ip(peer))
    {
        return resp;
    }
    if !(64..=640).contains(&width) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "trickplay width must be between 64 and 640" })),
        )
            .into_response();
    }
    let (_, _, handle) = match open_playback_source(&srv, &id).await {
        Ok(src) => src,
        Err(resp) => return resp,
    };
    let spec = match tokio::task::spawn_blocking(move || {
        monarr_probe::trickplay::plan_trickplay(handle, width)
    })
    .await
    {
        Ok(Ok(s)) => s,
        _ => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": "trickplay unavailable for media item" })),
            )
                .into_response()
        }
    };

    let per_sheet = spec.tiles_per_sheet();
    let interval_s = spec.interval_secs();
    let sheet_dur_ceil = ((f64::from(per_sheet) * interval_s).ceil() as u64).max(1);
    let key_qs = crate::extract_query_api_key(uri.query())
        .map(|k| format!("?api_key={}", percent_encode_component(&k)))
        .unwrap_or_default();

    let mut m3u8 = format!(
        "#EXTM3U\n#EXT-X-TARGETDURATION:{sheet_dur_ceil}\n#EXT-X-VERSION:7\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXT-X-IMAGES-ONLY\n"
    );
    for sheet_idx in 0..spec.tile_count {
        let start_thumb = sheet_idx * per_sheet;
        let count_in_sheet = (spec.thumbnail_count - start_thumb).min(per_sheet).max(1);
        let sheet_dur = f64::from(count_in_sheet) * interval_s;
        use std::fmt::Write as _;
        let _ = writeln!(
            m3u8,
            "#EXTINF:{sheet_dur:.3},\n#EXT-X-TILES:RESOLUTION={}x{},LAYOUT={}x{},DURATION={interval_s:.3}\n{sheet_idx}.webp{key_qs}",
            spec.width, spec.height, spec.tile_cols, spec.tile_rows
        );
    }
    m3u8.push_str("#EXT-X-ENDLIST\n");

    build_response(
        Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")
            .header(header::CACHE_CONTROL, "private, max-age=3600"),
        Body::from(m3u8),
    )
}

async fn trickplay_tile_webp_inner(
    srv: MediaServerEngine,
    uri: Uri,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    id: String,
    width: u32,
    tile: String,
) -> Response {
    if let Err(resp) = require_jellyfin_enabled(&srv) {
        return resp;
    }
    if let Err(resp) =
        require_authenticated_request_with_query(&srv, &headers, uri.query(), extract_peer_ip(peer))
    {
        return resp;
    }
    if !(64..=640).contains(&width) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "trickplay width must be between 64 and 640" })),
        )
            .into_response();
    }
    let Some(idx_str) = tile.strip_suffix(".webp") else {
        return (StatusCode::NOT_FOUND, "trickplay tile not found").into_response();
    };
    let Ok(tile_index) = idx_str.parse::<u32>() else {
        return (StatusCode::BAD_REQUEST, "invalid trickplay tile index").into_response();
    };

    let _permit = match acquire_trickplay_permit(&srv).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let (_, _, handle) = match open_playback_source(&srv, &id).await {
        Ok(src) => src,
        Err(resp) => return resp,
    };

    let rendered = tokio::task::spawn_blocking(move || {
        monarr_probe::trickplay::render_trickplay_tile_webp(handle, width, tile_index, || false)
    })
    .await;

    match rendered {
        Ok(Ok(Some(webp))) => build_response(
            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "image/webp")
                .header(header::CONTENT_LENGTH, webp.len().to_string())
                .header(header::CACHE_CONTROL, "private, max-age=3600")
                .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            Body::from(webp),
        ),
        Ok(Ok(None)) => (StatusCode::NOT_FOUND, "trickplay tile out of range").into_response(),
        _ => (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({ "error": "failed to decode trickplay keyframe" })),
        )
            .into_response(),
    }
}

// ---- 9. Sessions/Playing, Playing/Stopped & PlayedItems ----

pub(crate) async fn sessions_playing_start_handler(
    State(srv): State<MediaServerEngine>,
    uri: Uri,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    Json(body): Json<JellyfinPlayingProgress>,
) -> Response {
    if let Err(resp) = require_jellyfin_enabled(&srv) {
        return resp;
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
        Ok(src) => src,
        Err(resp) => return resp,
    };
    if let Err(resp) = verify_requested_revision(body.revision.as_deref(), &entry, &handle) {
        return resp;
    }
    let existing = srv
        .db
        .get_watch_progress(&body.item_id, &profile_name)
        .await
        .ok()
        .flatten();
    let position_secs = if body.position_ticks > 0 {
        (body.position_ticks as f64) / JELLYFIN_TICKS_PER_SEC
    } else {
        existing.as_ref().map(|r| r.position_secs).unwrap_or(0.0)
    };
    let duration_secs = body
        .run_time_ticks
        .map(|rt| (rt.max(0) as f64) / JELLYFIN_TICKS_PER_SEC)
        .or_else(|| existing.as_ref().map(|r| r.duration_secs))
        .unwrap_or(0.0);
    let completed = body.is_completed.unwrap_or_else(|| {
        existing
            .as_ref()
            .is_some_and(|r| r.completed && position_secs == 0.0)
    });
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
                Json(json!({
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
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

pub(crate) async fn sessions_playing_stopped_handler(
    State(srv): State<MediaServerEngine>,
    uri: Uri,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    Json(body): Json<JellyfinPlayingProgress>,
) -> Response {
    if let Err(resp) = require_jellyfin_enabled(&srv) {
        return resp;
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
        Ok(src) => src,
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
        media_file_id: body.item_id.clone(),
        profile_name: profile_name.clone(),
        position_secs,
        duration_secs,
        completed,
        updated_at: Utc::now(),
    };
    if let Err(e) = srv.db.upsert_watch_progress(&row).await {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response();
    }
    if srv.current_config().record_playback_history {
        srv.hls.note_progress(&row.profile_name, &row);
    }

    // If an active HLS session exists for `(profile_name, item_id)`, release it and record stop telemetry.
    if let Some(active_sid) = srv
        .hls
        .list_sessions_for_user(&profile_name)
        .await
        .into_iter()
        .find(|s| s.media_file_id == body.item_id)
        .map(|s| s.session_id)
    {
        if let Ok(stopped) = srv
            .hls
            .take_playback_for_stop(&profile_name, &active_sid)
            .await
        {
            let _ = record_stopped_playback_history(&srv, &profile_name, stopped).await;
        }
    }

    (
        StatusCode::OK,
        Json(json!({
            "ok": true,
            "position_secs": position_secs,
            "duration_secs": duration_secs,
            "completed": completed
        })),
    )
        .into_response()
}

async fn set_played_state_common(
    srv: &MediaServerEngine,
    uid: &str,
    id: &str,
    played: bool,
) -> Response {
    let (_, _, _) = match open_playback_source(srv, id).await {
        Ok(src) => src,
        Err(resp) => return resp,
    };
    let prev_duration = srv
        .db
        .get_watch_progress(id, uid)
        .await
        .ok()
        .flatten()
        .map(|r| r.duration_secs)
        .unwrap_or(0.0);
    let row = WatchProgressRow {
        media_file_id: id.to_string(),
        profile_name: uid.to_string(),
        position_secs: 0.0,
        duration_secs: prev_duration,
        completed: played,
        updated_at: Utc::now(),
    };
    if let Err(e) = srv.db.upsert_watch_progress(&row).await {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response();
    }
    Json(json!({
        "PlaybackPositionTicks": 0,
        "PlayCount": i32::from(played),
        "IsFavorite": false,
        "Played": played,
        "LastPlayedDate": row.updated_at.to_rfc3339(),
        "Key": id
    }))
    .into_response()
}

pub(crate) async fn mark_item_played_handler(
    State(srv): State<MediaServerEngine>,
    uri: Uri,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    AxumPath((uid, id)): AxumPath<(String, String)>,
) -> Response {
    if let Err(resp) = require_jellyfin_enabled(&srv) {
        return resp;
    }
    let eff_uid =
        match verify_path_uid_access(&srv, &headers, uri.query(), extract_peer_ip(peer), &uid) {
            Ok(u) => u,
            Err(resp) => return resp,
        };
    set_played_state_common(&srv, &eff_uid, &id, true).await
}

pub(crate) async fn unmark_item_played_handler(
    State(srv): State<MediaServerEngine>,
    uri: Uri,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    AxumPath((uid, id)): AxumPath<(String, String)>,
) -> Response {
    if let Err(resp) = require_jellyfin_enabled(&srv) {
        return resp;
    }
    let eff_uid =
        match verify_path_uid_access(&srv, &headers, uri.query(), extract_peer_ip(peer), &uid) {
            Ok(u) => u,
            Err(resp) => return resp,
        };
    set_played_state_common(&srv, &eff_uid, &id, false).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hls::HlsSessionManager;
    use axum::http::Request;
    use axum::Router;
    use monarr_core::config::MediaServerConfig;
    use monarr_db::Database;
    use monarr_kernel::{
        admission::SharedAdmissionController,
        memory::{ContainerMemoryBudget, MIB},
    };
    use tempfile::tempdir;
    use tower::ServiceExt;

    #[allow(clippy::too_many_arguments)]
    async fn seed_verified_item(
        db: &Database,
        kind: MediaKind,
        cat_id: &str,
        title: &str,
        year: Option<u16>,
        overview: &str,
        mf_id: &str,
        path: PathBuf,
    ) {
        db.upsert_catalog_item(&CatalogItem {
            id: cat_id.into(),
            kind,
            title: title.into(),
            year,
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: path.parent().unwrap().to_path_buf(),
            status: "available".into(),
            metadata_json: json!({ "overview": overview }),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        })
        .await
        .unwrap();
        let meta = std::fs::metadata(&path).unwrap();
        let entry = MediaFileEntry::discovered(cat_id, path, &meta);
        db.insert_media_file(&MediaFileEntry {
            id: mf_id.into(),
            catalog_item_id: cat_id.into(),
            path: entry.path.clone(),
            size_bytes: entry.size_bytes,
            dev: entry.dev,
            ino: entry.ino,
            quality_label: "1080p".into(),
            score: 1000,
            source_info_hash: None,
            imported_at: Utc::now(),
        })
        .await
        .unwrap();
        let rev = Database::capture_media_revision(&entry).await.unwrap();
        let owned_id = mf_id.to_string();
        db.with_conn(move |conn| rev.record(conn, &owned_id))
            .await
            .unwrap();
    }

    fn write_chaptered_surround_mkv(dst: &Path) {
        let m4b_bytes = include_bytes!("../../monarr-probe/tests/fixtures/chapters.m4b");
        let m4b = mp4::Demuxer::open(std::io::Cursor::new(m4b_bytes.as_slice())).unwrap();
        let chapters: Vec<containr::Chapter> = m4b.chapters().iter().take(2).cloned().collect();
        assert_eq!(chapters.len(), 2);

        let mkv_bytes = include_bytes!("../tests/fixtures/surround.mkv");
        let mut src = mkv::Demuxer::open(std::io::Cursor::new(mkv_bytes.as_slice())).unwrap();
        let scale = 1_000_000u64;
        let mut out = std::fs::File::create(dst).unwrap();
        let mut mux = mkv::Muxer::new(
            &mut out,
            mkv::MkvOptions {
                timestamp_scale: scale,
                ..Default::default()
            },
        )
        .unwrap();
        mux.set_chapters(chapters).unwrap();
        let tracks = src.tracks().to_vec();
        let mut plans = HashMap::new();
        for t in &tracks {
            let packets: Vec<containr::Packet> = src
                .track_packets(t.id)
                .unwrap()
                .collect::<std::result::Result<Vec<_>, _>>()
                .unwrap();
            let plan = mkv::StreamCopy::plan(t, &packets).unwrap();
            let id = mux.add_track(plan.spec.clone()).unwrap();
            plans.insert(t.id, (id, plan));
        }
        let all_packets: Vec<containr::Packet> = src
            .packets()
            .collect::<std::result::Result<Vec<_>, _>>()
            .unwrap();
        for pkt in all_packets {
            if let Some((id, plan)) = plans.get(&pkt.track_id) {
                let data = src.read_packet(&pkt).unwrap();
                if let Some(block) = plan.packet(&pkt, &data).unwrap() {
                    mux.write_packet(*id, &block).unwrap();
                }
            }
        }
        mux.finish().unwrap();
    }

    async fn call(app: &Router, req: Request<Body>) -> (StatusCode, HeaderMap, Vec<u8>) {
        let resp = app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let headers = resp.headers().clone();
        let bytes = axum::body::to_bytes(resp.into_body(), 8 * 1024 * 1024)
            .await
            .unwrap()
            .to_vec();
        (status, headers, bytes)
    }

    #[tokio::test]
    async fn concurrent_native_packet_copy_hls_bypasses_ffmpeg_slot_and_reports_actual_start_secs()
    {
        let dir = tempdir().unwrap();
        let hls_base = tempdir().unwrap();
        let ep1_path = dir.path().join("Show.S01E01.mkv");
        let ep2_path = dir.path().join("Show.S01E02.mkv");
        std::fs::write(&ep1_path, include_bytes!("../tests/fixtures/surround.mkv")).unwrap();
        std::fs::write(&ep2_path, include_bytes!("../tests/fixtures/surround.mkv")).unwrap();

        let db = Database::open_in_memory().unwrap();
        seed_verified_item(
            &db,
            MediaKind::Tv,
            "series-remux",
            "Concurrent Family Show",
            Some(2026),
            "Family concurrency proof",
            "ep1",
            ep1_path,
        )
        .await;
        seed_verified_item(
            &db,
            MediaKind::Tv,
            "series-remux",
            "Concurrent Family Show",
            Some(2026),
            "Family concurrency proof",
            "ep2",
            ep2_path,
        )
        .await;

        let ctrl = SharedAdmissionController::new(&ContainerMemoryBudget::from_cgroup_limit(Some(
            1024 * MIB,
        )));
        // Saturate the global 1-permit heavy `Ffmpeg` video-transcode slot!
        let _held_ffmpeg = ctrl.acquire_ffmpeg().await.unwrap();
        assert_eq!(ctrl.snapshot().ffmpeg_available, 0);
        assert!(ctrl.snapshot().hls_remux_available >= 2);

        let manager = Arc::new(
            HlsSessionManager::with_base_dir(
                "/missing/ffmpeg",
                4,
                Duration::from_secs(120),
                hls_base.path(),
            )
            .with_admission(ctrl.clone()),
        );
        let srv = MediaServerEngine::new(
            MediaServerConfig {
                hw_accel: HwAccelMode::None,
                ..Default::default()
            },
            db,
        )
        .with_hls_manager(manager)
        .with_user_token("alice", "alice-tok")
        .with_user_token("bob", "bob-tok")
        .with_allowed_media_roots(vec![dir.path().to_path_buf()]);
        let app = srv.router();

        // 1. Alice starts HLS at non-keyframe 0.55s while the 1-permit Ffmpeg lock is held.
        let (st_a, _, body_a) = call(
            &app,
            Request::builder()
                .method("POST")
                .uri("/Videos/ep1/hls/start")
                .header("x-emby-token", "alice-tok")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"position_secs":0.55,"capabilities":{"supports_hls_fmp4":true}}"#,
                ))
                .unwrap(),
        )
        .await;
        assert_eq!(st_a, StatusCode::OK, "{}", String::from_utf8_lossy(&body_a));
        let start_a: Value = serde_json::from_slice(&body_a).unwrap();
        assert!((start_a["position_secs"].as_f64().unwrap() - 0.55).abs() < 1e-6);
        assert!(
            (start_a["actual_start_secs"].as_f64().unwrap() - 0.4).abs() < 1e-6,
            "expected preceding keyframe snap 0.55 -> 0.4, got {start_a}"
        );
        let alice_sid = start_a["session_id"].as_str().unwrap().to_string();

        // 2. Bob starts a second concurrent HLS stream at non-keyframe 0.25s while BOTH
        //    the global 1-permit Ffmpeg slot is held AND Alice's session is active!
        let (st_b, _, body_b) = call(
            &app,
            Request::builder()
                .method("POST")
                .uri("/Videos/ep2/hls/start")
                .header("x-emby-token", "bob-tok")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"position_secs":0.25,"capabilities":{"supports_hls_fmp4":true}}"#,
                ))
                .unwrap(),
        )
        .await;
        assert_eq!(st_b, StatusCode::OK, "{}", String::from_utf8_lossy(&body_b));
        let start_b: Value = serde_json::from_slice(&body_b).unwrap();
        assert!((start_b["position_secs"].as_f64().unwrap() - 0.25).abs() < 1e-6);
        assert!(
            (start_b["actual_start_secs"].as_f64().unwrap() - 0.0).abs() < 1e-6,
            "expected preceding keyframe snap 0.25 -> 0.0, got {start_b}"
        );

        // 3. Alice scrub-seeks to another non-keyframe (0.62s -> snaps to 0.4s) via `/seek`.
        let (st_seek, _, body_seek) = call(
            &app,
            Request::builder()
                .method("POST")
                .uri(format!("/hls/sessions/{alice_sid}/seek"))
                .header("x-emby-token", "alice-tok")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"position_secs":0.62}"#))
                .unwrap(),
        )
        .await;
        assert_eq!(st_seek, StatusCode::OK);
        let seek_json: Value = serde_json::from_slice(&body_seek).unwrap();
        assert!((seek_json["position_secs"].as_f64().unwrap() - 0.62).abs() < 1e-6);
        assert!((seek_json["actual_start_secs"].as_f64().unwrap() - 0.4).abs() < 1e-6);

        // Verify demuxed fMP4 fragments from Alice's sought stream are valid and A/V-aligned.
        let (st_m, _, m_bytes) = call(
            &app,
            Request::builder()
                .uri("/Videos/ep1/hls/master.m3u8")
                .header("x-emby-token", "alice-tok")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_m, StatusCode::OK);
        let m_text = std::str::from_utf8(&m_bytes).unwrap();
        let (_, _, mut fmp4_bytes) = call(
            &app,
            Request::builder()
                .uri("/Videos/ep1/hls/init.m4s")
                .header("x-emby-token", "alice-tok")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        for seg in m_text.lines().filter(|l| l.ends_with(".m4s")) {
            let (st_s, _, s_bytes) = call(
                &app,
                Request::builder()
                    .uri(format!("/Videos/ep1/hls/{seg}"))
                    .header("x-emby-token", "alice-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
            assert_eq!(st_s, StatusCode::OK);
            fmp4_bytes.extend(s_bytes);
        }
        let demux = mp4::Demuxer::open(std::io::Cursor::new(fmp4_bytes)).unwrap();
        assert_eq!(demux.tracks().len(), 2);
        assert_eq!(demux.tracks()[0].sample_count, 4);
        assert_eq!(demux.tracks()[1].sample_count, 19);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn end_to_end_jellyfin_playback_complete_surface_and_security() {
        let dir = tempdir().unwrap();
        let outside_dir = tempdir().unwrap();
        let hls_base = tempdir().unwrap();

        let movie_dir = dir.path().join("movies").join("Dune_2025");
        let tv_dir = dir.path().join("tv").join("Severance");
        let music_dir = dir.path().join("music").join("Discovery");
        std::fs::create_dir_all(&movie_dir).unwrap();
        std::fs::create_dir_all(&tv_dir).unwrap();
        std::fs::create_dir_all(&music_dir).unwrap();

        // Write chaptered multi-audio MKV movie + sidecar SRT + Primary/Backdrop/Thumb artwork.
        let movie_path = movie_dir.join("Dune.2025.mkv");
        write_chaptered_surround_mkv(&movie_path);
        std::fs::write(
            movie_dir.join("Dune.2025.en.srt"),
            "1\n00:00:00,100 --> 00:00:00,700\nFear is the mind-killer.\n",
        )
        .unwrap();
        std::fs::write(
            movie_dir.join("poster.png"),
            b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR-mock-png",
        )
        .unwrap();
        std::fs::write(
            movie_dir.join("fanart.jpg"),
            b"\xff\xd8\xff\xe0mock-jpeg-backdrop",
        )
        .unwrap();
        let tiny_webp = monarr_probe::trickplay::encode_webp_rgb(
            2,
            2,
            &[10, 20, 30, 40, 50, 60, 70, 80, 90, 100, 110, 120],
        )
        .unwrap();
        std::fs::write(movie_dir.join("thumb.webp"), &tiny_webp).unwrap();

        // Write 2 TV episodes + a malicious symlink poster pointing outside `allowed_media_roots`.
        let ep1_path = tv_dir.join("Severance.S01E01.mp4");
        let ep2_path = tv_dir.join("Severance.S01E02.mp4");
        let mp4_fixture = include_bytes!("../../monarr-probe/tests/fixtures/gray-silence.mp4");
        std::fs::write(&ep1_path, mp4_fixture).unwrap();
        std::fs::write(&ep2_path, mp4_fixture).unwrap();
        let outside_secret = outside_dir.path().join("secret.jpg");
        std::fs::write(&outside_secret, b"\xff\xd8\xffSECRET_OUTSIDE_ROOT").unwrap();
        std::os::unix::fs::symlink(&outside_secret, tv_dir.join("Severance.S01E02-poster.jpg"))
            .unwrap();

        // Write an audio track (`chapters.m4b` / `.m4a`).
        let track_path = music_dir.join("01 - One More Time.m4a");
        let m4b_fixture = include_bytes!("../../monarr-probe/tests/fixtures/chapters.m4b");
        std::fs::write(&track_path, m4b_fixture).unwrap();

        let db = Database::open_in_memory().unwrap();
        seed_verified_item(
            &db,
            MediaKind::Movie,
            "cat-movie-1",
            "Dune",
            Some(2025),
            "Arrakis epic",
            "mf-movie-1",
            movie_path,
        )
        .await;
        seed_verified_item(
            &db,
            MediaKind::Tv,
            "series-1",
            "Severance",
            Some(2022),
            "Lumon Industries mystery",
            "ep-1",
            ep1_path,
        )
        .await;
        // Second episode under the same `series-1` catalog item.
        {
            let meta = std::fs::metadata(&ep2_path).unwrap();
            let entry = MediaFileEntry::discovered("series-1", ep2_path, &meta);
            db.insert_media_file(&MediaFileEntry {
                id: "ep-2".into(),
                catalog_item_id: "series-1".into(),
                path: entry.path.clone(),
                size_bytes: entry.size_bytes,
                dev: entry.dev,
                ino: entry.ino,
                quality_label: "1080p".into(),
                score: 1000,
                source_info_hash: None,
                imported_at: Utc::now(),
            })
            .await
            .unwrap();
            let rev = Database::capture_media_revision(&entry).await.unwrap();
            db.with_conn(move |conn| rev.record(conn, "ep-2"))
                .await
                .unwrap();
        }
        for node in [
            CatalogNode {
                id: "node-s1e1".into(),
                catalog_item_id: "series-1".into(),
                parent_node_id: None,
                node_kind: CatalogNodeKind::Episode,
                index_number: Some(1),
                secondary_index: Some(1),
                title: "Good News About Hell".into(),
                air_or_release_at: None,
                monitored: true,
                status: monarr_core::NodeStatus::Available,
                cutoff_met: true,
                domain_meta: json!({
                    "episode_file_id": "ep-1",
                    "overview": "Mark leads the MDR team."
                }),
                created_at: Utc::now(),
                updated_at: Utc::now(),
            },
            CatalogNode {
                id: "node-s1e2".into(),
                catalog_item_id: "series-1".into(),
                parent_node_id: None,
                node_kind: CatalogNodeKind::Episode,
                index_number: Some(1),
                secondary_index: Some(2),
                title: "Half Loop".into(),
                air_or_release_at: None,
                monitored: true,
                status: monarr_core::NodeStatus::Available,
                cutoff_met: true,
                domain_meta: json!({
                    "episode_file_id": "ep-2",
                    "overview": "Helly begins orientation."
                }),
                created_at: Utc::now(),
                updated_at: Utc::now(),
            },
        ] {
            db.upsert_catalog_node(&node).await.unwrap();
        }
        db.upsert_external_id(&ExternalIdRef {
            catalog_item_id: "cat-movie-1".into(),
            scheme: monarr_core::ExternalIdScheme::Tmdb,
            value: "693134".into(),
        })
        .await
        .unwrap();
        db.upsert_external_id(&ExternalIdRef {
            catalog_item_id: "series-1".into(),
            scheme: monarr_core::ExternalIdScheme::Tvdb,
            value: "371980".into(),
        })
        .await
        .unwrap();

        seed_verified_item(
            &db,
            MediaKind::Music,
            "music-1",
            "Discovery",
            Some(2001),
            "Daft Punk album",
            "track-1",
            track_path,
        )
        .await;

        let manager = Arc::new(HlsSessionManager::with_base_dir(
            "/missing/ffmpeg",
            4,
            Duration::from_secs(120),
            hls_base.path(),
        ));
        let srv = MediaServerEngine::new(
            MediaServerConfig {
                server_name: "Monarr Living Room".into(),
                enable_jellyfin_compat: false,
                hw_accel: HwAccelMode::None,
                ..Default::default()
            },
            db,
        )
        .with_hls_manager(manager)
        .with_user_token("alice", "alice-secret")
        .with_user_token("bob", "bob-secret")
        .with_allowed_media_roots(vec![dir.path().to_path_buf()]);
        let app = srv.clone().router();

        // 0. When `enable_jellyfin_compat` is false, all Jellyfin routes fail closed with 404.
        for gated_uri in [
            "/System/Info/Public",
            "/System/Info",
            "/System/Ping",
            "/Users/Public",
            "/Users/Me",
            "/UserViews",
            "/Users/alice/Views",
            "/Items/mf-movie-1",
            "/Shows/series-1/Seasons",
            "/Shows/series-1/Episodes",
            "/Shows/NextUp",
            "/Items/mf-movie-1/PlaybackInfo",
            "/Items/mf-movie-1/Images/Primary",
            "/Videos/mf-movie-1/master.m3u8",
            "/Videos/mf-movie-1/main.m3u8",
            "/Audio/track-1/stream",
            "/Videos/mf-movie-1/Trickplay/160/tiles.m3u8",
            "/Videos/mf-movie-1/Trickplay/160/0.webp",
        ] {
            let (st, _, _) = call(
                &app,
                Request::builder()
                    .uri(gated_uri)
                    .header("x-emby-token", "alice-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
            assert_eq!(
                st,
                StatusCode::NOT_FOUND,
                "expected 404 when disabled: {gated_uri}"
            );
        }

        // Enable `enable_jellyfin_compat` dynamically at runtime.
        srv.update_config(MediaServerConfig {
            server_name: "Monarr Living Room".into(),
            enable_jellyfin_compat: true,
            hw_accel: HwAccelMode::None,
            ..Default::default()
        });

        // 1. System/Info/Public, System/Ping (GET & POST), System/Info
        let (st, _, pub_body) = call(
            &app,
            Request::builder()
                .uri("/System/Info/Public")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let pub_info: Value = serde_json::from_slice(&pub_body).unwrap();
        assert_eq!(pub_info["ServerName"], "Monarr Living Room");

        for method in ["GET", "POST"] {
            let (st, _, ping_body) = call(
                &app,
                Request::builder()
                    .method(method)
                    .uri("/System/Ping")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
            assert_eq!(st, StatusCode::OK);
            assert_eq!(&ping_body, b"Monarr Living Room");
        }

        let (st_unauth_info, _, _) = call(
            &app,
            Request::builder()
                .uri("/System/Info")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_unauth_info, StatusCode::UNAUTHORIZED);

        // 2. AuthenticateByName -> AccessToken -> test all 4 auth mechanisms & cross-user isolation
        let (st_bad_pw, _, _) = call(
            &app,
            Request::builder()
                .method("POST")
                .uri("/Users/AuthenticateByName")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"Username":"alice","Pw":"wrong"}"#))
                .unwrap(),
        )
        .await;
        assert_eq!(st_bad_pw, StatusCode::UNAUTHORIZED);

        let (st_auth, _, auth_body) = call(
            &app,
            Request::builder()
                .method("POST")
                .uri("/Users/AuthenticateByName")
                .header(
                    "authorization",
                    r#"MediaBrowser Client="Swiftfin", Device="Apple TV", DeviceId="atv-1", Version="1.2""#,
                )
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"Username":"alice","Pw":"alice-secret"}"#))
                .unwrap(),
        )
        .await;
        assert_eq!(st_auth, StatusCode::OK);
        let auth_json: Value = serde_json::from_slice(&auth_body).unwrap();
        let token = auth_json["AccessToken"].as_str().unwrap().to_string();
        assert_eq!(auth_json["User"]["Id"], "alice");
        assert_eq!(auth_json["SessionInfo"]["Client"], "Swiftfin");
        assert_eq!(auth_json["SessionInfo"]["DeviceName"], "Apple TV");

        // Verify all 4 token transports on `/System/Info` and `/Users/Me`:
        // (a) Authorization: MediaBrowser ... Token="..."
        let mb_hdr = format!(
            r#"MediaBrowser Client="Swiftfin", Device="Apple TV", DeviceId="atv-1", Version="1.2", Token="{token}""#
        );
        let (st_mb, _, _) = call(
            &app,
            Request::builder()
                .uri("/System/Info")
                .header("authorization", &mb_hdr)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_mb, StatusCode::OK);
        // (b) X-Emby-Token
        let (st_emby, _, me_body) = call(
            &app,
            Request::builder()
                .uri("/Users/Me")
                .header("x-emby-token", &token)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_emby, StatusCode::OK);
        let me_json: Value = serde_json::from_slice(&me_body).unwrap();
        assert_eq!(me_json["Id"], "alice");
        // (c) X-MediaBrowser-Token
        let (st_xmb, _, _) = call(
            &app,
            Request::builder()
                .uri("/Users/alice")
                .header("x-mediabrowser-token", &token)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_xmb, StatusCode::OK);
        // (d) `?api_key=` query parameter
        let (st_qk, _, _) = call(
            &app,
            Request::builder()
                .uri(format!("/Users/alice?api_key={token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_qk, StatusCode::OK);
        // Conflicting header token vs query api_key must fail closed (401).
        let (st_conflict, _, _) = call(
            &app,
            Request::builder()
                .uri("/Users/Me?api_key=bob-secret")
                .header("x-emby-token", &token)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_conflict, StatusCode::UNAUTHORIZED);
        // Cross-user `/Users/bob` with Alice's token must return 403 Forbidden.
        let (st_cross, _, _) = call(
            &app,
            Request::builder()
                .uri("/Users/bob")
                .header("x-emby-token", &token)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_cross, StatusCode::FORBIDDEN);
        // `/Users/Public` returns `[]`
        let (st_upub, _, upub_body) = call(
            &app,
            Request::builder()
                .uri("/Users/Public")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_upub, StatusCode::OK);
        assert_eq!(
            serde_json::from_slice::<Value>(&upub_body).unwrap(),
            json!([])
        );

        // 3. Views (`/Users/alice/Views` & `/UserViews`)
        for views_uri in ["/Users/alice/Views", "/UserViews"] {
            let (st_v, _, v_body) = call(
                &app,
                Request::builder()
                    .uri(views_uri)
                    .header("authorization", &mb_hdr)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
            assert_eq!(st_v, StatusCode::OK);
            let v_json: Value = serde_json::from_slice(&v_body).unwrap();
            let col_types: Vec<&str> = v_json["Items"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|i| i["CollectionType"].as_str())
                .collect();
            assert!(col_types.contains(&"movies"));
            assert!(col_types.contains(&"tvshows"));
            assert!(col_types.contains(&"music"));
        }

        // 4. Items browsing, Shows/Seasons/Episodes, NextUp, Latest, Search, Sort, Fields
        let (st_tv_view, _, tv_view_body) = call(
            &app,
            Request::builder()
                .uri("/Users/alice/Items?ParentId=view-tvshows&Fields=Overview,ProviderIds")
                .header("authorization", &mb_hdr)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_tv_view, StatusCode::OK);
        let tv_view: Value = serde_json::from_slice(&tv_view_body).unwrap();
        assert_eq!(tv_view["TotalRecordCount"], 1);
        assert_eq!(tv_view["Items"][0]["Id"], "series-1");
        assert_eq!(tv_view["Items"][0]["Type"], "Series");
        assert_eq!(tv_view["Items"][0]["ProviderIds"]["Tvdb"], "371980");

        let (st_albums, _, albums_body) = call(
            &app,
            Request::builder()
                .uri("/Items?IncludeItemTypes=MusicAlbum")
                .header("authorization", &mb_hdr)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_albums, StatusCode::OK);
        let albums: Value = serde_json::from_slice(&albums_body).unwrap();
        assert_eq!(albums["Items"][0]["Id"], "album:music-1");
        assert_eq!(albums["Items"][0]["Type"], "MusicAlbum");

        let (st_seasons, _, seasons_body) = call(
            &app,
            Request::builder()
                .uri("/Shows/series-1/Seasons")
                .header("authorization", &mb_hdr)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_seasons, StatusCode::OK);
        let seasons: Value = serde_json::from_slice(&seasons_body).unwrap();
        assert_eq!(seasons["TotalRecordCount"], 1);
        assert_eq!(seasons["Items"][0]["Id"], "season:series-1:1");
        assert_eq!(seasons["Items"][0]["Type"], "Season");

        let (st_eps, _, eps_body) = call(
            &app,
            Request::builder()
                .uri("/Shows/series-1/Episodes?SeasonId=season:series-1:1&Fields=Overview")
                .header("authorization", &mb_hdr)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_eps, StatusCode::OK);
        let eps: Value = serde_json::from_slice(&eps_body).unwrap();
        assert_eq!(eps["TotalRecordCount"], 2);
        assert_eq!(eps["Items"][0]["Id"], "ep-1");
        assert_eq!(eps["Items"][0]["Name"], "Good News About Hell");
        assert_eq!(eps["Items"][1]["Id"], "ep-2");
        assert_eq!(eps["Items"][1]["Name"], "Half Loop");

        let (st_search, _, search_body) = call(
            &app,
            Request::builder()
                .uri("/Users/alice/Items?Recursive=true&IncludeItemTypes=Episode&SearchTerm=Half%20Loop&SortBy=SortName&SortOrder=Ascending")
                .header("authorization", &mb_hdr)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_search, StatusCode::OK);
        let search_json: Value = serde_json::from_slice(&search_body).unwrap();
        assert_eq!(search_json["TotalRecordCount"], 1);
        assert_eq!(search_json["Items"][0]["Id"], "ep-2");

        let (st_latest, _, latest_body) = call(
            &app,
            Request::builder()
                .uri("/Users/alice/Items/Latest?Limit=2")
                .header("authorization", &mb_hdr)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_latest, StatusCode::OK);
        let latest_arr: Value = serde_json::from_slice(&latest_body).unwrap();
        assert_eq!(latest_arr.as_array().unwrap().len(), 2);

        // Detailed `GET /Items/{id}` & `/Users/alice/Items/{id}` with probed Chapters, MediaSources, MediaStreams
        let (st_item, _, item_body) = call(
            &app,
            Request::builder()
                .uri("/Users/alice/Items/mf-movie-1?Fields=MediaSources,MediaStreams,Chapters,Overview,Path,ProviderIds,UserData")
                .header("authorization", &mb_hdr)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_item, StatusCode::OK);
        let item_dto: Value = serde_json::from_slice(&item_body).unwrap();
        assert_eq!(item_dto["Overview"], "Arrakis epic");
        assert_eq!(item_dto["ProviderIds"]["Tmdb"], "693134");
        assert!(item_dto["Path"]
            .as_str()
            .unwrap()
            .ends_with("Dune.2025.mkv"));
        assert_eq!(item_dto["Chapters"].as_array().unwrap().len(), 2);
        assert!(item_dto["MediaStreams"].as_array().unwrap().len() >= 4); // 1 Video + 2 Audio + 1 Subtitle

        // 5. PlaybackInfo (GET & POST on `/Items/{id}/PlaybackInfo` & `/Users/{uid}/Items/{id}/PlaybackInfo`)
        let (st_pbi, _, pbi_body) = call(
            &app,
            Request::builder()
                .method("POST")
                .uri(format!(
                    "/Users/alice/Items/mf-movie-1/PlaybackInfo?api_key={token}"
                ))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await;
        assert_eq!(st_pbi, StatusCode::OK);
        let pbi: Value = serde_json::from_slice(&pbi_body).unwrap();
        assert!(pbi["PlaySessionId"].as_str().is_some_and(|s| !s.is_empty()));
        let ms0 = &pbi["MediaSources"][0];
        assert!(ms0["DirectStreamUrl"]
            .as_str()
            .unwrap()
            .starts_with("/Videos/mf-movie-1/stream"));
        let transcode_url = ms0["TranscodingUrl"].as_str().unwrap().to_string();
        assert!(transcode_url.starts_with("/Videos/mf-movie-1/master.m3u8"));
        assert_eq!(ms0["Chapters"].as_array().unwrap().len(), 2);
        let stream_types: Vec<&str> = ms0["MediaStreams"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|s| s["Type"].as_str())
            .collect();
        assert_eq!(stream_types.iter().filter(|&&t| t == "Video").count(), 1);
        assert_eq!(stream_types.iter().filter(|&&t| t == "Audio").count(), 2);
        assert_eq!(stream_types.iter().filter(|&&t| t == "Subtitle").count(), 1);

        // 6. Local Artwork Images (`Primary`, `Backdrop/0`, `Thumb`, 404 when absent, symlink traversal blocked!)
        let (st_img_p, hdr_img_p, bytes_img_p) = call(
            &app,
            Request::builder()
                .uri(format!("/Items/mf-movie-1/Images/Primary?api_key={token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_img_p, StatusCode::OK);
        assert_eq!(hdr_img_p[header::CONTENT_TYPE], "image/png");
        assert!(hdr_img_p[header::CACHE_CONTROL]
            .to_str()
            .unwrap()
            .contains("max-age="));
        assert!(bytes_img_p.starts_with(b"\x89PNG"));

        let (st_img_b, hdr_img_b, _) = call(
            &app,
            Request::builder()
                .uri("/Items/mf-movie-1/Images/Backdrop/0")
                .header("authorization", &mb_hdr)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_img_b, StatusCode::OK);
        assert_eq!(hdr_img_b[header::CONTENT_TYPE], "image/jpeg");

        let (st_img_t, hdr_img_t, _) = call(
            &app,
            Request::builder()
                .uri("/Items/mf-movie-1/Images/Thumb")
                .header("authorization", &mb_hdr)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_img_t, StatusCode::OK);
        assert_eq!(hdr_img_t[header::CONTENT_TYPE], "image/webp");

        let (st_img_miss, _, _) = call(
            &app,
            Request::builder()
                .uri("/Items/mf-movie-1/Images/Backdrop/1")
                .header("authorization", &mb_hdr)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_img_miss, StatusCode::NOT_FOUND);

        // Symlink inside TV directory pointing outside `allowed_media_roots` MUST return 404 and leak zero bytes!
        let (st_symlink, _, body_symlink) = call(
            &app,
            Request::builder()
                .uri("/Items/ep-2/Images/Primary")
                .header("authorization", &mb_hdr)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_symlink, StatusCode::NOT_FOUND);
        assert!(!String::from_utf8_lossy(&body_symlink).contains("SECRET_OUTSIDE_ROOT"));

        // 7. Multivariant `master.m3u8` -> `main.m3u8` (audio_ordinal=1) -> HLS fMP4 segments -> WebVTT sub playlist -> Audio 206 Range!
        let (st_master, _, master_bytes) = call(
            &app,
            Request::builder()
                .uri(&transcode_url)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_master, StatusCode::OK);
        let master_m3u8 = std::str::from_utf8(&master_bytes).unwrap();
        assert_eq!(
            master_m3u8
                .lines()
                .filter(|l| l.starts_with("#EXT-X-MEDIA:TYPE=AUDIO"))
                .count(),
            2,
            "expected 2 multivariant audio renditions:\n{master_m3u8}"
        );
        assert_eq!(
            master_m3u8
                .lines()
                .filter(|l| l.starts_with("#EXT-X-MEDIA:TYPE=SUBTITLES"))
                .count(),
            1,
            "expected WebVTT subtitle rendition:\n{master_m3u8}"
        );

        // Follow alternate audio rendition (`audio_ordinal=1`) via `?api_key=`!
        let (st_main, _, main_bytes) = call(
            &app,
            Request::builder()
                .uri(format!(
                    "/Videos/mf-movie-1/main.m3u8?audio_ordinal=1&api_key={token}"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_main, StatusCode::OK);
        let main_m3u8 = std::str::from_utf8(&main_bytes).unwrap();
        assert!(
            main_m3u8.contains("#EXT-X-MAP:URI=\"hls/init.m4s"),
            "{main_m3u8}"
        );
        let (_, _, mut muxed_fmp4) = call(
            &app,
            Request::builder()
                .uri(format!("/Videos/mf-movie-1/hls/init.m4s?api_key={token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        for line in main_m3u8.lines().filter(|l| l.starts_with("hls/seg_")) {
            let (st_seg, _, seg_b) = call(
                &app,
                Request::builder()
                    .uri(format!("/Videos/mf-movie-1/{line}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
            assert_eq!(st_seg, StatusCode::OK);
            muxed_fmp4.extend(seg_b);
        }
        let parsed_fmp4 = mp4::Demuxer::open(std::io::Cursor::new(muxed_fmp4)).unwrap();
        assert_eq!(parsed_fmp4.tracks().len(), 2);
        assert_eq!(parsed_fmp4.tracks()[1].audio().unwrap().sample_rate, 44_100);

        // Follow subtitle HLS playlist `/Videos/mf-movie-1/subtitles/0.m3u8?api_key=...` -> WebVTT `/Videos/mf-movie-1/subtitles/0?api_key=...`
        let (st_sub_m3u8, _, sub_m3u8_b) = call(
            &app,
            Request::builder()
                .uri(format!(
                    "/Videos/mf-movie-1/subtitles/0.m3u8?api_key={token}"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_sub_m3u8, StatusCode::OK);
        let sub_m3u8 = std::str::from_utf8(&sub_m3u8_b).unwrap();
        assert!(sub_m3u8.contains("#EXT-X-PLAYLIST-TYPE:VOD"));

        let (st_vtt, _, vtt_b) = call(
            &app,
            Request::builder()
                .uri(format!("/Videos/mf-movie-1/subtitles/0?api_key={token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_vtt, StatusCode::OK);
        assert!(std::str::from_utf8(&vtt_b)
            .unwrap()
            .contains("Fear is the mind-killer."));

        // Range-capable direct audio streaming (`/Audio/{id}/stream` & `/Audio/{id}/universal`)
        for audio_uri in [
            format!("/Audio/track-1/stream?api_key={token}"),
            format!("/Audio/track-1/universal?api_key={token}"),
        ] {
            let (st_aud, hdr_aud, aud_bytes) = call(
                &app,
                Request::builder()
                    .uri(&audio_uri)
                    .header(header::RANGE, "bytes=0-15")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
            assert_eq!(st_aud, StatusCode::PARTIAL_CONTENT);
            assert_eq!(aud_bytes.len(), 16);
            assert_eq!(&aud_bytes[..], &m4b_fixture[..16]);
            assert!(hdr_aud[header::CONTENT_RANGE]
                .to_str()
                .unwrap()
                .starts_with("bytes 0-15/"));
        }

        // 8. Trickplay (`tiles.m3u8` & `0.webp`)
        let (st_tp_m3u8, _, tp_m3u8_b) = call(
            &app,
            Request::builder()
                .uri(format!(
                    "/Videos/mf-movie-1/Trickplay/160/tiles.m3u8?api_key={token}"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_tp_m3u8, StatusCode::OK);
        let tp_m3u8 = std::str::from_utf8(&tp_m3u8_b).unwrap();
        assert!(tp_m3u8.contains("#EXT-X-IMAGES-ONLY"), "{tp_m3u8}");
        assert!(
            tp_m3u8.contains("#EXT-X-TILES:RESOLUTION=160x"),
            "{tp_m3u8}"
        );
        assert!(tp_m3u8.contains("0.webp"), "{tp_m3u8}");

        let (st_tp_webp, hdr_tp_webp, tp_webp_b) = call(
            &app,
            Request::builder()
                .uri(format!(
                    "/Videos/mf-movie-1/Trickplay/160/0.webp?api_key={token}"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_tp_webp, StatusCode::OK);
        assert_eq!(hdr_tp_webp[header::CONTENT_TYPE], "image/webp");
        assert_eq!(&tp_webp_b[0..4], b"RIFF");
        assert_eq!(&tp_webp_b[8..16], b"WEBPVP8L");

        // 9. NextUp + Sessions/Playing, Progress, Stopped + PlayedItems (POST & DELETE)
        let (st_nu1, _, nu1_b) = call(
            &app,
            Request::builder()
                .uri("/Shows/NextUp")
                .header("authorization", &mb_hdr)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_nu1, StatusCode::OK);
        let nu1: Value = serde_json::from_slice(&nu1_b).unwrap();
        assert_eq!(nu1["Items"][0]["Id"], "ep-1");

        let (st_play, _, _) = call(
            &app,
            Request::builder()
                .method("POST")
                .uri("/Sessions/Playing")
                .header("authorization", &mb_hdr)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"ItemId":"ep-1","PositionTicks":100000000,"RunTimeTicks":1000000000}"#,
                ))
                .unwrap(),
        )
        .await;
        assert_eq!(st_play, StatusCode::OK);

        let (st_prog, _, _) = call(
            &app,
            Request::builder()
                .method("POST")
                .uri("/Sessions/Playing/Progress")
                .header("authorization", &mb_hdr)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"ItemId":"ep-1","PositionTicks":350000000,"RunTimeTicks":1000000000}"#,
                ))
                .unwrap(),
        )
        .await;
        assert_eq!(st_prog, StatusCode::OK);

        let (st_res, _, res_b) = call(
            &app,
            Request::builder()
                .uri("/Users/alice/Items/Resume")
                .header("authorization", &mb_hdr)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_res, StatusCode::OK);
        let res_json: Value = serde_json::from_slice(&res_b).unwrap();
        assert_eq!(res_json["Items"][0]["Id"], "ep-1");
        assert_eq!(
            res_json["Items"][0]["UserData"]["PlaybackPositionTicks"],
            350_000_000
        );

        let (st_stop, _, _) = call(
            &app,
            Request::builder()
                .method("POST")
                .uri("/Sessions/Playing/Stopped")
                .header("authorization", &mb_hdr)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"ItemId":"ep-1","PositionTicks":400000000,"RunTimeTicks":1000000000}"#,
                ))
                .unwrap(),
        )
        .await;
        assert_eq!(st_stop, StatusCode::OK);

        // Mark `ep-1` played -> `NextUp` advances to `ep-2`!
        let (st_played, _, played_b) = call(
            &app,
            Request::builder()
                .method("POST")
                .uri("/Users/alice/PlayedItems/ep-1")
                .header("authorization", &mb_hdr)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_played, StatusCode::OK);
        let played_json: Value = serde_json::from_slice(&played_b).unwrap();
        assert_eq!(played_json["Played"], true);

        let (st_nu2, _, nu2_b) = call(
            &app,
            Request::builder()
                .uri("/Shows/NextUp")
                .header("authorization", &mb_hdr)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_nu2, StatusCode::OK);
        let nu2: Value = serde_json::from_slice(&nu2_b).unwrap();
        assert_eq!(nu2["Items"][0]["Id"], "ep-2");

        // Unmark `ep-1` played -> `NextUp` returns `ep-1` again!
        let (st_unplayed, _, unplayed_b) = call(
            &app,
            Request::builder()
                .method("DELETE")
                .uri("/Users/alice/PlayedItems/ep-1")
                .header("authorization", &mb_hdr)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_unplayed, StatusCode::OK);
        let unplayed_json: Value = serde_json::from_slice(&unplayed_b).unwrap();
        assert_eq!(unplayed_json["Played"], false);
    }
}
