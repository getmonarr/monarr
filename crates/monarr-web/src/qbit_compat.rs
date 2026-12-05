use crate::{check_auth, err_status, json_err, WebAppState, WebReadCache};
use async_trait::async_trait;
use axum::body::Bytes;
use axum::extract::{Extension, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use monarr_core::config::{MonarrConfig, WebConfig};
use monarr_core::{
    redact_url_secrets, AddTransferRequest, DeletePolicy, MonarrError, Result, TransferAction,
    TransferContentLayout, TransferInfo, TransferSource, TransferState,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const MAX_QBIT_SESSIONS: usize = 256;
const QBIT_SESSION_TTL: Duration = Duration::from_secs(12 * 3600);
const MAX_MAINDATA_DIFF_SESSIONS: usize = 32;
const MAINDATA_DIFF_TTL: Duration = Duration::from_secs(60);

/// Category metadata returned by `/api/v2/torrents/categories` and managed via `QbitCompatBridge`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct QbitCategoryDto {
    pub name: String,
    pub save_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub download_path: Option<String>,
}

/// Queue priority operation mapped from `/api/v2/torrents/{topPrio,bottomPrio,increasePrio,decreasePrio}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QbitQueueOp {
    Top,
    Bottom,
    Increase,
    Decrease,
}

/// Optional runtime bridge exported for Stage 3 central wiring (`crates/monarr-bt` + `0028` store).
#[async_trait]
pub trait QbitCompatBridge: Send + Sync {
    async fn export_torrent(&self, info_hash: &str) -> Result<Vec<u8>>;
    async fn reannounce_transfer(&self, info_hash: &str) -> Result<()>;
    async fn piece_states(&self, info_hash: &str) -> Result<Vec<u8>>;
    async fn list_categories(&self) -> Result<Vec<QbitCategoryDto>>;
    async fn upsert_category(&self, category: QbitCategoryDto) -> Result<()>;
    async fn remove_categories(&self, names: Vec<String>) -> Result<()>;
    async fn list_tags(&self) -> Result<Vec<String>>;
    async fn create_tags(&self, tags: Vec<String>) -> Result<()>;
    async fn delete_tags(&self, tags: Vec<String>) -> Result<()>;
    async fn set_queue_priority(&self, hashes: Vec<String>, op: QbitQueueOp) -> Result<()>;
    async fn rename_file(&self, info_hash: &str, old_path: &str, new_path: &str) -> Result<()>;
    async fn rename_folder(&self, info_hash: &str, old_path: &str, new_path: &str) -> Result<()>;
}

#[derive(Default)]
struct QbitBridgeHolder(Option<Arc<dyn QbitCompatBridge>>);

#[derive(Default)]
struct QbitCompatOverlayStore {
    categories: Mutex<BTreeMap<String, QbitCategoryDto>>,
    tags: Mutex<BTreeSet<String>>,
    preferences: Mutex<serde_json::Map<String, Value>>,
}

#[derive(Clone)]
struct MaindataSnapshot {
    rid: u64,
    last_seen: Instant,
    torrents: HashMap<String, Value>,
    categories: BTreeMap<String, Value>,
    tags: BTreeSet<String>,
    server_state: Value,
}

#[derive(Default)]
struct MaindataDiffStore {
    snapshots: Mutex<HashMap<String, MaindataSnapshot>>,
}

impl MaindataDiffStore {
    fn new() -> Self {
        Self::default()
    }

    fn compute(
        &self,
        session_key: &str,
        requested_rid: Option<u64>,
        torrents: HashMap<String, Value>,
        categories: BTreeMap<String, Value>,
        tags: BTreeSet<String>,
        server_state: Value,
    ) -> Value {
        let now = Instant::now();
        let mut guard = self.snapshots.lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|_, snap| now.duration_since(snap.last_seen) <= MAINDATA_DIFF_TTL);

        let prev = guard.get(session_key).cloned();
        let req_rid = requested_rid.unwrap_or(0);

        let (next_rid, payload) = match prev {
            Some(prev_snap) if req_rid > 0 && req_rid == prev_snap.rid => {
                let next_rid = prev_snap.rid.saturating_add(1);
                let mut diff_torrents = serde_json::Map::new();
                for (k, v) in &torrents {
                    if prev_snap.torrents.get(k) != Some(v) {
                        diff_torrents.insert(k.clone(), v.clone());
                    }
                }
                let removed_torrents: Vec<String> = prev_snap
                    .torrents
                    .keys()
                    .filter(|k| !torrents.contains_key(*k))
                    .cloned()
                    .collect();

                let mut diff_categories = serde_json::Map::new();
                for (k, v) in &categories {
                    if prev_snap.categories.get(k) != Some(v) {
                        diff_categories.insert(k.clone(), v.clone());
                    }
                }
                let removed_categories: Vec<String> = prev_snap
                    .categories
                    .keys()
                    .filter(|k| !categories.contains_key(*k))
                    .cloned()
                    .collect();

                let added_tags: Vec<String> = tags.difference(&prev_snap.tags).cloned().collect();
                let removed_tags: Vec<String> = prev_snap.tags.difference(&tags).cloned().collect();

                let mut diff_server = serde_json::Map::new();
                if let (Some(cur_obj), Some(prev_obj)) =
                    (server_state.as_object(), prev_snap.server_state.as_object())
                {
                    for (k, v) in cur_obj {
                        if prev_obj.get(k) != Some(v) {
                            diff_server.insert(k.clone(), v.clone());
                        }
                    }
                }

                let mut body = serde_json::Map::new();
                body.insert("rid".into(), json!(next_rid));
                body.insert("full_update".into(), json!(false));
                if !diff_torrents.is_empty() {
                    body.insert("torrents".into(), Value::Object(diff_torrents));
                }
                if !removed_torrents.is_empty() {
                    body.insert("torrents_removed".into(), json!(removed_torrents));
                }
                if !diff_categories.is_empty() {
                    body.insert("categories".into(), Value::Object(diff_categories));
                }
                if !removed_categories.is_empty() {
                    body.insert("categories_removed".into(), json!(removed_categories));
                }
                if !added_tags.is_empty() {
                    body.insert("tags".into(), json!(added_tags));
                }
                if !removed_tags.is_empty() {
                    body.insert("tags_removed".into(), json!(removed_tags));
                }
                if !diff_server.is_empty() {
                    body.insert("server_state".into(), Value::Object(diff_server));
                }
                (next_rid, Value::Object(body))
            }
            _ => {
                let next_rid = req_rid.saturating_add(1).max(1);
                let mut torrents_map = serde_json::Map::with_capacity(torrents.len());
                for (k, v) in &torrents {
                    torrents_map.insert(k.clone(), v.clone());
                }
                let mut cats_map = serde_json::Map::with_capacity(categories.len());
                for (k, v) in &categories {
                    cats_map.insert(k.clone(), v.clone());
                }
                let body = json!({
                    "rid": next_rid,
                    "full_update": true,
                    "torrents": torrents_map,
                    "categories": cats_map,
                    "tags": tags.iter().cloned().collect::<Vec<_>>(),
                    "server_state": server_state.clone(),
                });
                (next_rid, body)
            }
        };

        while guard.len() >= MAX_MAINDATA_DIFF_SESSIONS && !guard.contains_key(session_key) {
            if let Some(oldest) = guard
                .iter()
                .min_by_key(|(_, snap)| snap.last_seen)
                .map(|(k, _)| k.clone())
            {
                guard.remove(&oldest);
            } else {
                break;
            }
        }
        guard.insert(
            session_key.to_string(),
            MaindataSnapshot {
                rid: next_rid,
                last_seen: now,
                torrents,
                categories,
                tags,
                server_state,
            },
        );
        payload
    }
}

#[derive(Default)]
struct QbitSessionStore {
    sessions: Mutex<HashMap<String, Instant>>,
}

impl QbitSessionStore {
    fn new() -> Self {
        Self::default()
    }

    fn mint(&self) -> String {
        let now = Instant::now();
        let sid = format!("qbit-{}", uuid::Uuid::new_v4().simple());
        let mut guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|_, exp| *exp > now);
        while guard.len() >= MAX_QBIT_SESSIONS {
            if let Some(oldest) = guard
                .iter()
                .min_by_key(|(_, exp)| *exp)
                .map(|(k, _)| k.clone())
            {
                guard.remove(&oldest);
            } else {
                break;
            }
        }
        guard.insert(sid.clone(), now + QBIT_SESSION_TTL);
        sid
    }

    fn validate(&self, sid: &str) -> bool {
        let now = Instant::now();
        let mut guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(exp) = guard.get(sid).copied() {
            if exp > now {
                return true;
            }
            guard.remove(sid);
        }
        false
    }

    fn revoke(&self, sid: &str) {
        let mut guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        guard.remove(sid);
    }
}

#[derive(Debug, Deserialize)]
struct QbitInfoQuery {
    category: Option<String>,
    tag: Option<String>,
    hashes: Option<String>,
    filter: Option<String>,
    sort: Option<String>,
    reverse: Option<bool>,
    limit: Option<usize>,
    offset: Option<usize>,
}

#[derive(Debug, Deserialize)]
struct QbitHashQuery {
    hash: Option<String>,
}

#[derive(Debug, Deserialize)]
struct QbitFilesQuery {
    hash: Option<String>,
    indexes: Option<String>,
}

#[derive(Debug, Deserialize)]
struct QbitMaindataQuery {
    rid: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct QbitTorrentPeersQuery {
    hash: Option<String>,
    rid: Option<u64>,
}

pub fn router() -> Router<WebAppState> {
    router_with_bridge(None)
}

/// Build the qBittorrent WebAPI v2 router with an optional Stage 3 runtime bridge.
pub fn router_with_bridge(bridge: Option<Arc<dyn QbitCompatBridge>>) -> Router<WebAppState> {
    let sessions = Arc::new(QbitSessionStore::new());
    let maindata = Arc::new(MaindataDiffStore::new());
    let overlay = Arc::new(QbitCompatOverlayStore::default());
    let holder = Arc::new(QbitBridgeHolder(bridge));

    Router::new()
        .route("/api/v2/auth/login", post(qbit_login))
        .route("/api/v2/auth/logout", post(qbit_logout).get(qbit_logout))
        .route("/api/v2/app/version", get(qbit_app_version))
        .route("/api/v2/app/webapiVersion", get(qbit_webapi_version))
        .route("/api/v2/app/buildInfo", get(qbit_app_build_info))
        .route(
            "/api/v2/app/defaultSavePath",
            get(qbit_app_default_save_path),
        )
        .route("/api/v2/app/preferences", get(qbit_app_preferences))
        .route("/api/v2/app/setPreferences", post(qbit_app_set_preferences))
        .route("/api/v2/sync/maindata", get(qbit_sync_maindata))
        .route("/api/v2/sync/torrentPeers", get(qbit_sync_torrent_peers))
        .route("/api/v2/transfer/info", get(qbit_transfer_info))
        .route(
            "/api/v2/transfer/downloadLimit",
            get(qbit_transfer_download_limit),
        )
        .route(
            "/api/v2/transfer/uploadLimit",
            get(qbit_transfer_upload_limit),
        )
        .route(
            "/api/v2/transfer/speedLimitsMode",
            get(qbit_transfer_speed_limits_mode),
        )
        .route(
            "/api/v2/transfer/setDownloadLimit",
            post(qbit_transfer_set_download_limit),
        )
        .route(
            "/api/v2/transfer/setUploadLimit",
            post(qbit_transfer_set_upload_limit),
        )
        .route(
            "/api/v2/transfer/toggleSpeedLimitsMode",
            post(qbit_transfer_toggle_speed_limits_mode),
        )
        .route("/api/v2/transfer/banPeers", post(qbit_transfer_ban_peers))
        .route("/api/v2/torrents/info", get(qbit_torrents_info))
        .route("/api/v2/torrents/files", get(qbit_torrents_files))
        .route("/api/v2/torrents/trackers", get(qbit_torrents_trackers))
        .route("/api/v2/torrents/webseeds", get(qbit_torrents_webseeds))
        .route("/api/v2/torrents/properties", get(qbit_torrents_properties))
        .route(
            "/api/v2/torrents/pieceStates",
            get(qbit_torrents_piece_states),
        )
        .route("/api/v2/torrents/export", get(qbit_torrents_export))
        .route("/api/v2/torrents/add", post(qbit_torrents_add))
        .route("/api/v2/torrents/pause", post(qbit_torrents_pause))
        .route("/api/v2/torrents/stop", post(qbit_torrents_pause))
        .route("/api/v2/torrents/resume", post(qbit_torrents_resume))
        .route("/api/v2/torrents/start", post(qbit_torrents_resume))
        .route("/api/v2/torrents/recheck", post(qbit_torrents_recheck))
        .route(
            "/api/v2/torrents/reannounce",
            post(qbit_torrents_reannounce),
        )
        .route("/api/v2/torrents/delete", post(qbit_torrents_delete))
        .route(
            "/api/v2/torrents/setCategory",
            post(qbit_torrents_set_category),
        )
        .route("/api/v2/torrents/addTags", post(qbit_torrents_add_tags))
        .route(
            "/api/v2/torrents/removeTags",
            post(qbit_torrents_remove_tags),
        )
        .route("/api/v2/torrents/categories", get(qbit_torrents_categories))
        .route(
            "/api/v2/torrents/createCategory",
            post(qbit_torrents_create_category),
        )
        .route(
            "/api/v2/torrents/editCategory",
            post(qbit_torrents_edit_category),
        )
        .route(
            "/api/v2/torrents/removeCategories",
            post(qbit_torrents_remove_categories),
        )
        .route("/api/v2/torrents/tags", get(qbit_torrents_tags))
        .route(
            "/api/v2/torrents/createTags",
            post(qbit_torrents_create_tags),
        )
        .route(
            "/api/v2/torrents/deleteTags",
            post(qbit_torrents_delete_tags),
        )
        .route("/api/v2/torrents/filePrio", post(qbit_torrents_file_prio))
        .route(
            "/api/v2/torrents/toggleSequentialDownload",
            post(qbit_torrents_toggle_sequential),
        )
        .route(
            "/api/v2/torrents/toggleFirstLastPiecePrio",
            post(qbit_torrents_toggle_first_last),
        )
        .route(
            "/api/v2/torrents/setForceStart",
            post(qbit_torrents_set_force_start),
        )
        .route(
            "/api/v2/torrents/setSuperSeeding",
            post(qbit_torrents_set_super_seeding),
        )
        .route(
            "/api/v2/torrents/setAutoManagement",
            post(qbit_torrents_set_auto_management),
        )
        .route(
            "/api/v2/torrents/setLocation",
            post(qbit_torrents_set_location),
        )
        .route(
            "/api/v2/torrents/setShareLimits",
            post(qbit_torrents_set_share_limits),
        )
        .route(
            "/api/v2/torrents/setDownloadLimit",
            post(qbit_torrents_set_download_limit),
        )
        .route(
            "/api/v2/torrents/setUploadLimit",
            post(qbit_torrents_set_upload_limit),
        )
        .route(
            "/api/v2/torrents/addTrackers",
            post(qbit_torrents_add_trackers),
        )
        .route(
            "/api/v2/torrents/removeTrackers",
            post(qbit_torrents_remove_trackers),
        )
        .route(
            "/api/v2/torrents/editTracker",
            post(qbit_torrents_edit_tracker),
        )
        .route("/api/v2/torrents/topPrio", post(qbit_torrents_top_prio))
        .route(
            "/api/v2/torrents/bottomPrio",
            post(qbit_torrents_bottom_prio),
        )
        .route(
            "/api/v2/torrents/increasePrio",
            post(qbit_torrents_increase_prio),
        )
        .route(
            "/api/v2/torrents/decreasePrio",
            post(qbit_torrents_decrease_prio),
        )
        .route(
            "/api/v2/torrents/renameFile",
            post(qbit_torrents_rename_file),
        )
        .route(
            "/api/v2/torrents/renameFolder",
            post(qbit_torrents_rename_folder),
        )
        .layer(Extension(sessions))
        .layer(Extension(maindata))
        .layer(Extension(overlay))
        .layer(Extension(holder))
}

fn extract_sid_cookie(headers: &HeaderMap) -> Option<String> {
    let cookie_hdr = headers.get(header::COOKIE).and_then(|v| v.to_str().ok())?;
    for pair in cookie_hdr.split(';') {
        if let Some((k, v)) = pair.trim().split_once('=') {
            if k.trim() == "SID" {
                let sid = v.trim();
                if !sid.is_empty() {
                    return Some(sid.to_string());
                }
            }
        }
    }
    None
}

fn check_qbit_auth(cfg: &WebConfig, sessions: &QbitSessionStore, headers: &HeaderMap) -> bool {
    if check_auth(cfg, headers) {
        return true;
    }
    let Some(ref expected) = cfg.auth_token else {
        return true;
    };
    if expected.is_empty() {
        return true;
    }
    if let Some(sid) = extract_sid_cookie(headers) {
        return sessions.validate(&sid);
    }
    false
}

fn is_valid_qbit_username(username: &str) -> bool {
    let u = username.trim();
    u.eq_ignore_ascii_case("admin") || u.eq_ignore_ascii_case("monarr")
}

async fn qbit_login(
    State(st): State<WebAppState>,
    Extension(sessions): Extension<Arc<QbitSessionStore>>,
    body: Bytes,
) -> Response {
    let mut username = String::new();
    let mut password = String::new();
    for (k, v) in url::form_urlencoded::parse(&body) {
        if k == "username" {
            username = v.into_owned();
        } else if k == "password" {
            password = v.into_owned();
        }
    }

    if let Some(ref expected) = st.cfg.auth_token {
        if !expected.is_empty()
            && (!is_valid_qbit_username(&username)
                || monarr_core::SecretString::new(password) != *expected)
        {
            return (StatusCode::OK, "Fails.").into_response();
        }
    }

    let sid = sessions.mint();

    let mut headers = HeaderMap::new();
    if let Ok(val) = format!("SID={sid}; Path=/; HttpOnly; SameSite=Strict").parse() {
        headers.insert(header::SET_COOKIE, val);
    }
    (StatusCode::OK, headers, "Ok.").into_response()
}

async fn qbit_logout(
    Extension(sessions): Extension<Arc<QbitSessionStore>>,
    headers: HeaderMap,
) -> Response {
    if let Some(sid) = extract_sid_cookie(&headers) {
        sessions.revoke(&sid);
    }
    let mut resp_headers = HeaderMap::new();
    if let Ok(val) = "SID=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0".parse() {
        resp_headers.insert(header::SET_COOKIE, val);
    }
    (StatusCode::OK, resp_headers, "Ok.").into_response()
}

async fn qbit_app_version(
    State(st): State<WebAppState>,
    Extension(sessions): Extension<Arc<QbitSessionStore>>,
    headers: HeaderMap,
) -> Response {
    if !check_qbit_auth(&st.cfg, &sessions, &headers) {
        return (StatusCode::FORBIDDEN, "Forbidden").into_response();
    }
    (StatusCode::OK, "monarr/0.1.0").into_response()
}

async fn qbit_webapi_version(
    State(st): State<WebAppState>,
    Extension(sessions): Extension<Arc<QbitSessionStore>>,
    headers: HeaderMap,
) -> Response {
    if !check_qbit_auth(&st.cfg, &sessions, &headers) {
        return (StatusCode::FORBIDDEN, "Forbidden").into_response();
    }
    (StatusCode::OK, "2.11.2").into_response()
}

async fn qbit_app_build_info(
    State(st): State<WebAppState>,
    Extension(sessions): Extension<Arc<QbitSessionStore>>,
    headers: HeaderMap,
) -> Response {
    if !check_qbit_auth(&st.cfg, &sessions, &headers) {
        return (StatusCode::FORBIDDEN, "Forbidden").into_response();
    }
    Json(json!({
        "qt": "6.7.0",
        "libtorrent": "2.0.11.0",
        "boost": "1.86.0",
        "openssl": "3.0.15",
        "zlib": "1.3.1",
        "bitness": 64,
        "platform": std::env::consts::OS,
    }))
    .into_response()
}

fn default_save_path_from_cfg(cfg_val: &Value) -> String {
    cfg_val
        .pointer("/bt_native/download_dir")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            cfg_val
                .pointer("/storage/download_roots/0")
                .and_then(Value::as_str)
        })
        .unwrap_or("./monarr-data/downloads")
        .to_string()
}

async fn qbit_app_default_save_path(
    State(st): State<WebAppState>,
    Extension(sessions): Extension<Arc<QbitSessionStore>>,
    headers: HeaderMap,
) -> Response {
    if !check_qbit_auth(&st.cfg, &sessions, &headers) {
        return (StatusCode::FORBIDDEN, "Forbidden").into_response();
    }
    let cfg_val = st
        .control
        .get_redacted_config()
        .await
        .unwrap_or(Value::Null);
    (StatusCode::OK, default_save_path_from_cfg(&cfg_val)).into_response()
}

fn map_qbit_state(t: &TransferInfo) -> String {
    if let Some(ref raw) = t.client_state {
        if !raw.trim().is_empty() {
            return raw.clone();
        }
    }
    let s = match t.state {
        TransferState::Downloading => "downloading",
        TransferState::FetchingMetadata => "metaDL",
        TransferState::Seeding | TransferState::Completed => "uploading",
        TransferState::Paused => {
            if t.progress >= 1.0 {
                "pausedUP"
            } else {
                "pausedDL"
            }
        }
        TransferState::Checking => {
            if t.progress >= 1.0 {
                "checkingUP"
            } else {
                "checkingDL"
            }
        }
        TransferState::Queued => {
            if t.progress >= 1.0 {
                "queuedUP"
            } else {
                "queuedDL"
            }
        }
        TransferState::Error => "error",
    };
    s.to_string()
}

fn compute_content_path(t: &TransferInfo) -> String {
    if t.files.len() == 1 {
        return t.files[0].path.to_string_lossy().to_string();
    }
    t.save_path.join(&t.name).to_string_lossy().to_string()
}

fn to_qbit_torrent_json(t: TransferInfo) -> Value {
    let state = map_qbit_state(&t);
    let save_path_str = t.save_path.to_string_lossy().to_string();
    let content_path = compute_content_path(&t);
    let amount_left = t.total_bytes.saturating_sub(t.downloaded_bytes);
    let last_activity = t
        .last_activity_at
        .map(|d| d.timestamp())
        .unwrap_or_else(|| t.added_at.timestamp());
    let ratio_limit = t.ratio_limit.unwrap_or(-2.0);
    let seeding_time_limit = t.seeding_time_limit_mins.unwrap_or(-2);
    let inactive_seeding_time_limit = t.inactive_seeding_time_limit_mins.unwrap_or(-2);
    let tracker = t
        .tracker_domain
        .as_ref()
        .map(|d| format!("https://{d}/announce"))
        .unwrap_or_default();

    json!({
        "hash": t.info_hash,
        "infohash_v1": if t.info_hash.len() == 40 { t.info_hash.as_str() } else { "" },
        "infohash_v2": if t.info_hash.len() == 64 { t.info_hash.as_str() } else { "" },
        "name": t.name,
        "state": state,
        "category": t.category.unwrap_or_default(),
        "tags": t.tags.join(", "),
        "save_path": save_path_str,
        "content_path": content_path,
        "size": t.total_bytes,
        "total_size": t.total_bytes,
        "amount_left": amount_left,
        "downloaded": t.downloaded_bytes,
        "uploaded": t.uploaded_bytes,
        "dlspeed": t.download_rate_bps,
        "upspeed": t.upload_rate_bps,
        "progress": t.progress,
        "ratio": t.ratio,
        "ratio_limit": ratio_limit,
        "seeding_time": t.seed_time_secs,
        "seeding_time_limit": seeding_time_limit,
        "inactive_seeding_time_limit": inactive_seeding_time_limit,
        "added_on": t.added_at.timestamp(),
        "completion_on": t.completed_at.map(|d| d.timestamp()).unwrap_or(-1),
        "last_activity": last_activity,
        "tracker": tracker,
        "dl_limit": -1,
        "up_limit": -1,
        "priority": 0,
        "num_seeds": 0,
        "num_leechs": 0,
        "num_complete": 0,
        "num_incomplete": 0,
        "auto_tmm": false,
        "seq_dl": false,
        "f_l_piece_prio": false,
        "force_start": false,
        "super_seeding": false,
    })
}

async fn qbit_torrents_info(
    State(st): State<WebAppState>,
    Extension(sessions): Extension<Arc<QbitSessionStore>>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<QbitInfoQuery>,
) -> Response {
    if !check_qbit_auth(&st.cfg, &sessions, &headers) {
        return (StatusCode::FORBIDDEN, "Forbidden").into_response();
    }
    let cached = match cache.get_transfers(&st).await {
        Ok(v) => v,
        Err(e) => return json_err(err_status(&e), e.to_string()),
    };

    let wanted_hashes: Option<Vec<String>> = q.hashes.as_ref().and_then(|hashes| {
        if hashes.trim().eq_ignore_ascii_case("all") {
            return None;
        }
        let parsed: Vec<String> = hashes
            .split('|')
            .map(|h| h.trim().to_ascii_lowercase())
            .filter(|h| !h.is_empty())
            .collect();
        if parsed.is_empty() {
            None
        } else {
            Some(parsed)
        }
    });

    let mut filtered: Vec<TransferInfo> = cached
        .iter()
        .filter(|t| {
            if let Some(ref cat) = q.category {
                if !cat.is_empty()
                    && !t
                        .category
                        .as_deref()
                        .is_some_and(|c| c.eq_ignore_ascii_case(cat))
                {
                    return false;
                }
            }
            if let Some(ref tag) = q.tag {
                if !tag.is_empty() && !t.tags.iter().any(|tg| tg.eq_ignore_ascii_case(tag)) {
                    return false;
                }
            }
            if let Some(ref wanted) = wanted_hashes {
                if !wanted.contains(&t.info_hash.to_ascii_lowercase()) {
                    return false;
                }
            }
            if let Some(ref flt) = q.filter {
                match flt.to_ascii_lowercase().as_str() {
                    "downloading" if t.state != TransferState::Downloading => return false,
                    "seeding"
                        if !matches!(
                            t.state,
                            TransferState::Seeding | TransferState::Completed
                        ) =>
                    {
                        return false
                    }
                    "paused" | "stopped" if t.state != TransferState::Paused => return false,
                    "completed" if t.progress < 1.0 => return false,
                    "active" if t.download_rate_bps == 0 && t.upload_rate_bps == 0 => return false,
                    "inactive" if t.download_rate_bps > 0 || t.upload_rate_bps > 0 => return false,
                    "errored" if t.state != TransferState::Error => return false,
                    _ => {}
                }
            }
            true
        })
        .cloned()
        .collect();

    if let Some(ref sort_key) = q.sort {
        match sort_key.as_str() {
            "name" => filtered.sort_by(|a, b| a.name.cmp(&b.name)),
            "size" => filtered.sort_by_key(|t| t.total_bytes),
            "progress" => filtered.sort_by(|a, b| a.progress.total_cmp(&b.progress)),
            "added_on" => filtered.sort_by_key(|t| t.added_at),
            "ratio" => filtered.sort_by(|a, b| a.ratio.total_cmp(&b.ratio)),
            "dlspeed" => filtered.sort_by_key(|t| t.download_rate_bps),
            "upspeed" => filtered.sort_by_key(|t| t.upload_rate_bps),
            "seeding_time" => filtered.sort_by_key(|t| t.seed_time_secs),
            _ => {}
        }
    }
    if q.reverse.unwrap_or(false) {
        filtered.reverse();
    }

    let offset = q.offset.unwrap_or(0);
    let iter = filtered.into_iter().skip(offset);
    let out: Vec<Value> = match q.limit {
        Some(limit) => iter.take(limit).map(to_qbit_torrent_json).collect(),
        None => iter.map(to_qbit_torrent_json).collect(),
    };
    Json(Value::Array(out)).into_response()
}

#[derive(Default, Debug)]
struct ParsedAddPayload {
    torrent_files: Vec<Vec<u8>>,
    urls: Vec<String>,
    category: Option<String>,
    save_path_raw: Option<String>,
    tags: Vec<String>,
    paused: bool,
    skip_hash_check: bool,
    auto_tmm: Option<bool>,
    content_layout: Option<TransferContentLayout>,
    ratio_limit: Option<f64>,
    seeding_time_limit_mins: Option<i64>,
    inactive_seeding_time_limit_mins: Option<i64>,
    dl_limit: Option<i64>,
    up_limit: Option<i64>,
    sequential_download: Option<bool>,
    first_last_piece_prio: Option<bool>,
}

fn parse_bool_flag(raw: &str) -> Option<bool> {
    let s = raw.trim().to_ascii_lowercase();
    match s.as_str() {
        "true" | "1" => Some(true),
        "false" | "0" => Some(false),
        _ => None,
    }
}

impl ParsedAddPayload {
    fn apply_field(&mut self, key: &str, val: &str) {
        let trimmed = val.trim();
        match key {
            "urls" => {
                for u in val.lines().map(str::trim).filter(|u| !u.is_empty()) {
                    self.urls.push(u.to_string());
                }
            }
            "category" if !trimmed.is_empty() => {
                self.category = Some(trimmed.to_string());
            }
            "savepath" if !trimmed.is_empty() => {
                self.save_path_raw = Some(trimmed.to_string());
            }
            "tags" => {
                self.tags.extend(
                    val.split(',')
                        .map(|t| t.trim().to_string())
                        .filter(|t| !t.is_empty()),
                );
            }
            "paused" | "stopped" => {
                if parse_bool_flag(val) == Some(true) {
                    self.paused = true;
                }
            }
            "skip_checking" => {
                if parse_bool_flag(val) == Some(true) {
                    self.skip_hash_check = true;
                }
            }
            "autoTMM" => {
                if let Some(b) = parse_bool_flag(val) {
                    self.auto_tmm = Some(b);
                }
            }
            "contentLayout" => {
                if let Some(layout) = TransferContentLayout::parse(val) {
                    self.content_layout = Some(layout);
                }
            }
            "root_folder" if self.content_layout.is_none() => {
                if let Some(b) = parse_bool_flag(val) {
                    self.content_layout = Some(if b {
                        TransferContentLayout::Subfolder
                    } else {
                        TransferContentLayout::NoSubfolder
                    });
                }
            }
            "ratioLimit" => {
                if let Ok(r) = trimmed.parse::<f64>() {
                    self.ratio_limit = Some(r);
                }
            }
            "seedingTimeLimit" => {
                if let Ok(m) = trimmed.parse::<i64>() {
                    self.seeding_time_limit_mins = Some(m);
                }
            }
            "inactiveSeedingTimeLimit" => {
                if let Ok(m) = trimmed.parse::<i64>() {
                    self.inactive_seeding_time_limit_mins = Some(m);
                }
            }
            "dlLimit" => {
                if let Ok(v) = trimmed.parse::<i64>() {
                    self.dl_limit = Some(v);
                }
            }
            "upLimit" => {
                if let Ok(v) = trimmed.parse::<i64>() {
                    self.up_limit = Some(v);
                }
            }
            "sequentialDownload" => {
                if let Some(b) = parse_bool_flag(val) {
                    self.sequential_download = Some(b);
                }
            }
            "firstLastPiecePrio" => {
                if let Some(b) = parse_bool_flag(val) {
                    self.first_last_piece_prio = Some(b);
                }
            }
            _ => {}
        }
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn split_semicolon_params(raw: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut in_quotes = false;
    let mut escaped = false;
    let mut start = 0usize;
    for (idx, ch) in raw.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_quotes => escaped = true,
            '"' => in_quotes = !in_quotes,
            ';' if !in_quotes => {
                parts.push(&raw[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
    }
    parts.push(&raw[start..]);
    parts
}

fn unquote_param_value(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(inner) = trimmed.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                if let Some(next) = chars.next() {
                    out.push(next);
                }
            } else {
                out.push(c);
            }
        }
        out
    } else {
        trimmed.to_string()
    }
}

fn extract_boundary(content_type: &str) -> Option<String> {
    let parts = split_semicolon_params(content_type);
    let media_type = parts.first()?.trim();
    if !media_type.eq_ignore_ascii_case("multipart/form-data") {
        return None;
    }
    for param in parts.into_iter().skip(1) {
        let Some((k, v)) = param.split_once('=') else {
            continue;
        };
        if k.trim().eq_ignore_ascii_case("boundary") {
            let boundary = unquote_param_value(v);
            if !boundary.is_empty()
                && boundary.len() <= 70
                && !boundary.contains(['\r', '\n', '\0'])
            {
                return Some(boundary);
            }
            return None;
        }
    }
    None
}

fn parse_content_disposition_name(hdr_bytes: &[u8]) -> Option<String> {
    let hdr_str = std::str::from_utf8(hdr_bytes).ok()?;
    // Support folded lines minimally by inspecting each header line.
    for line in hdr_str.split(['\r', '\n']).filter(|l| !l.trim().is_empty()) {
        let Some((hdr_name, hdr_val)) = line.split_once(':') else {
            continue;
        };
        if !hdr_name.trim().eq_ignore_ascii_case("content-disposition") {
            continue;
        }
        let params = split_semicolon_params(hdr_val);
        let disp_type = params.first().map(|s| s.trim()).unwrap_or("");
        if !disp_type.eq_ignore_ascii_case("form-data") {
            continue;
        }
        for p in params.into_iter().skip(1) {
            let Some((pk, pv)) = p.split_once('=') else {
                continue;
            };
            if pk.trim().eq_ignore_ascii_case("name") {
                return Some(unquote_param_value(pv));
            }
        }
    }
    None
}

enum BoundaryKind {
    PartBodyStart(usize),
    CloseDelimiter,
}

fn classify_boundary_tail(after_marker: &[u8], base_offset: usize) -> Option<BoundaryKind> {
    if after_marker.starts_with(b"--") {
        return Some(BoundaryKind::CloseDelimiter);
    }
    let mut skip = 0usize;
    while skip < after_marker.len() && matches!(after_marker[skip], b' ' | b'\t') {
        skip += 1;
    }
    if after_marker[skip..].starts_with(b"\r\n") {
        Some(BoundaryKind::PartBodyStart(base_offset + skip + 2))
    } else if after_marker[skip..].starts_with(b"\n") {
        Some(BoundaryKind::PartBodyStart(base_offset + skip + 1))
    } else {
        None
    }
}

/// Strict RFC 7578 `multipart/form-data` parser preserving binary `.torrent` payloads byte-for-byte.
fn parse_multipart_add(
    body: &[u8],
    boundary: &str,
) -> std::result::Result<ParsedAddPayload, String> {
    if boundary.is_empty() || boundary.contains(['\r', '\n', '\0']) {
        return Err("invalid multipart boundary".into());
    }
    let marker = format!("--{boundary}");
    let marker_bytes = marker.as_bytes();

    // Locate initial boundary at offset 0 or preceded by CRLF / LF (preamble).
    let mut cursor = {
        let mut found = None;
        if body.starts_with(marker_bytes) {
            if let Some(kind) =
                classify_boundary_tail(&body[marker_bytes.len()..], marker_bytes.len())
            {
                found = Some(kind);
            }
        }
        if found.is_none() {
            let mut search_from = 0usize;
            while let Some(rel) = find_subslice(&body[search_from..], marker_bytes) {
                let abs = search_from + rel;
                let line_start_ok =
                    abs == 0 || body[..abs].ends_with(b"\r\n") || body[..abs].ends_with(b"\n");
                if line_start_ok {
                    if let Some(kind) = classify_boundary_tail(
                        &body[abs + marker_bytes.len()..],
                        abs + marker_bytes.len(),
                    ) {
                        found = Some(kind);
                        break;
                    }
                }
                search_from = abs + marker_bytes.len();
            }
        }
        match found {
            Some(BoundaryKind::PartBodyStart(off)) => off,
            Some(BoundaryKind::CloseDelimiter) => return Ok(ParsedAddPayload::default()),
            None => return Err("missing initial multipart boundary".into()),
        }
    };

    let mut parsed = ParsedAddPayload::default();
    let mut closed = false;

    while cursor < body.len() {
        let (hdr_end, data_start) = if let Some(rel) = find_subslice(&body[cursor..], b"\r\n\r\n") {
            (cursor + rel, cursor + rel + 4)
        } else if let Some(rel) = find_subslice(&body[cursor..], b"\n\n") {
            (cursor + rel, cursor + rel + 2)
        } else {
            return Err("malformed multipart headers".into());
        };
        let hdr_bytes = &body[cursor..hdr_end];
        let name = parse_content_disposition_name(hdr_bytes).ok_or_else(|| {
            "multipart part missing Content-Disposition form-data name".to_string()
        })?;

        // Find the next valid delimiter: (\r\n | \n) followed by --boundary and (LWS* CRLF | --).
        let mut search_from = data_start;
        let mut next_match: Option<(usize, BoundaryKind)> = None;
        while let Some(rel) = find_subslice(&body[search_from..], marker_bytes) {
            let marker_abs = search_from + rel;
            let pre_len =
                if marker_abs >= data_start + 2 && &body[marker_abs - 2..marker_abs] == b"\r\n" {
                    Some(2usize)
                } else if marker_abs > data_start && body[marker_abs - 1] == b'\n' {
                    Some(1usize)
                } else {
                    None
                };
            if let Some(pl) = pre_len {
                let after = marker_abs + marker_bytes.len();
                if let Some(kind) = classify_boundary_tail(&body[after..], after) {
                    next_match = Some((marker_abs - pl, kind));
                    break;
                }
            }
            search_from = marker_abs + marker_bytes.len();
        }

        let (part_end, kind) = next_match
            .ok_or_else(|| "unterminated multipart part (missing boundary)".to_string())?;
        let part_data = &body[data_start..part_end];

        match name.as_str() {
            "torrents" | "torrent" => {
                if !part_data.is_empty() {
                    parsed.torrent_files.push(part_data.to_vec());
                }
            }
            other => {
                let s = String::from_utf8_lossy(part_data);
                parsed.apply_field(other, &s);
            }
        }

        match kind {
            BoundaryKind::PartBodyStart(next_off) => {
                cursor = next_off;
            }
            BoundaryKind::CloseDelimiter => {
                closed = true;
                break;
            }
        }
    }

    if !closed {
        return Err("missing closing multipart boundary".into());
    }
    Ok(parsed)
}

fn parse_urlencoded_add(body: &[u8]) -> ParsedAddPayload {
    let mut parsed = ParsedAddPayload::default();
    for (k, v) in url::form_urlencoded::parse(body) {
        parsed.apply_field(k.as_ref(), v.as_ref());
    }
    parsed
}

fn lexical_normalize(path: &Path) -> std::result::Result<PathBuf, &'static str> {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                return Err("savepath must not contain '..' traversal segments")
            }
            Component::Normal(seg) => out.push(seg),
        }
    }
    Ok(out)
}

fn canonicalize_with_existing_ancestor(path: &Path) -> std::result::Result<PathBuf, &'static str> {
    let normalized = lexical_normalize(path)?;
    let abs = if normalized.is_absolute() {
        normalized
    } else {
        std::env::current_dir()
            .map_err(|_| "failed to resolve working directory")?
            .join(&normalized)
    };
    let mut existing = abs.as_path();
    let mut suffix: Vec<std::ffi::OsString> = Vec::new();
    while !existing.exists() {
        let Some(name) = existing.file_name() else {
            break;
        };
        suffix.push(name.to_os_string());
        let Some(parent) = existing.parent() else {
            break;
        };
        existing = parent;
    }
    let mut resolved = if existing.exists() {
        std::fs::canonicalize(existing).unwrap_or_else(|_| existing.to_path_buf())
    } else {
        existing.to_path_buf()
    };
    for seg in suffix.into_iter().rev() {
        resolved.push(seg);
    }
    Ok(resolved)
}

fn configured_download_roots_from_value(cfg_val: &Value) -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = Vec::new();
    if let Some(arr) = cfg_val
        .pointer("/storage/download_roots")
        .and_then(Value::as_array)
    {
        for r in arr {
            if let Some(s) = r.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                roots.push(PathBuf::from(s));
            }
        }
    }
    if let Some(s) = cfg_val
        .pointer("/bt_native/download_dir")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        roots.push(PathBuf::from(s));
    }
    if let Some(s) = cfg_val
        .pointer("/usenet/download_dir")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        roots.push(PathBuf::from(s));
    }
    if roots.is_empty() {
        let def = MonarrConfig::default();
        roots.extend(def.storage.download_roots);
        roots.push(def.bt_native.download_dir);
        roots.push(def.usenet.download_dir);
    }
    roots
}

fn validate_and_resolve_savepath(
    raw: &str,
    download_roots: &[PathBuf],
) -> std::result::Result<PathBuf, &'static str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("savepath must not be empty");
    }
    if trimmed.bytes().any(|b| b == 0 || b < 0x20) {
        return Err("savepath contains invalid control or null characters");
    }
    let req_path = Path::new(trimmed);
    let _ = lexical_normalize(req_path)?;

    let mut resolved_roots = Vec::with_capacity(download_roots.len());
    for root in download_roots {
        if let Ok(r) = canonicalize_with_existing_ancestor(root) {
            resolved_roots.push(r);
        }
    }
    if resolved_roots.is_empty() {
        return Err("no configured download directories available");
    }

    if req_path.is_absolute() {
        let candidate = canonicalize_with_existing_ancestor(req_path)?;
        if resolved_roots
            .iter()
            .any(|root| candidate.starts_with(root))
        {
            return Ok(candidate);
        }
        return Err("savepath is outside configured download directories");
    }

    // Relative path: allow if it already resolves under a configured root, otherwise anchor it
    // under the primary configured download root and verify containment.
    if let Ok(direct) = canonicalize_with_existing_ancestor(req_path) {
        if resolved_roots.iter().any(|root| direct.starts_with(root)) {
            return Ok(direct);
        }
    }
    let anchored = download_roots[0].join(req_path);
    let candidate = canonicalize_with_existing_ancestor(&anchored)?;
    if resolved_roots
        .iter()
        .any(|root| candidate.starts_with(root))
    {
        Ok(candidate)
    } else {
        Err("savepath is outside configured download directories")
    }
}

async fn qbit_torrents_add(
    State(st): State<WebAppState>,
    Extension(sessions): Extension<Arc<QbitSessionStore>>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    Extension(overlay): Extension<Arc<QbitCompatOverlayStore>>,
    Extension(bridge): Extension<Arc<QbitBridgeHolder>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !check_qbit_auth(&st.cfg, &sessions, &headers) {
        return (StatusCode::FORBIDDEN, "Forbidden").into_response();
    }
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");

    let parsed = if content_type
        .split(';')
        .next()
        .is_some_and(|m| m.trim().eq_ignore_ascii_case("multipart/form-data"))
    {
        let Some(boundary) = extract_boundary(content_type) else {
            return (StatusCode::BAD_REQUEST, "Invalid multipart boundary").into_response();
        };
        match parse_multipart_add(&body, &boundary) {
            Ok(p) => p,
            Err(e) => return (StatusCode::BAD_REQUEST, e).into_response(),
        }
    } else {
        parse_urlencoded_add(&body)
    };

    if parsed.torrent_files.is_empty() && parsed.urls.is_empty() {
        return (StatusCode::BAD_REQUEST, "No torrents or urls provided").into_response();
    }

    let cfg_val = st
        .control
        .get_redacted_config()
        .await
        .unwrap_or(Value::Null);
    let roots = configured_download_roots_from_value(&cfg_val);

    let mut validated_save_path = if let Some(ref raw_save) = parsed.save_path_raw {
        match validate_and_resolve_savepath(raw_save, &roots) {
            Ok(p) => Some(p),
            Err(msg) => return json_err(StatusCode::BAD_REQUEST, msg),
        }
    } else {
        None
    };

    if validated_save_path.is_none() {
        if let Some(ref cat_name) = parsed.category {
            let cat_path = if let Some(ref b) = bridge.0 {
                b.list_categories()
                    .await
                    .ok()
                    .and_then(|cats| cats.into_iter().find(|c| c.name == *cat_name))
                    .map(|c| c.save_path)
            } else {
                overlay
                    .categories
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(cat_name)
                    .map(|c| c.save_path.clone())
            };
            if let Some(raw_cat_save) = cat_path.filter(|s| !s.trim().is_empty()) {
                match validate_and_resolve_savepath(&raw_cat_save, &roots) {
                    Ok(p) => validated_save_path = Some(p),
                    Err(msg) => return json_err(StatusCode::BAD_REQUEST, msg),
                }
            }
        }
    }

    let mut post_tune = serde_json::Map::new();
    if let Some(m) = parsed.inactive_seeding_time_limit_mins {
        post_tune.insert("inactive_seeding_time_limit_mins".into(), json!(m));
    }
    if let Some(v) = parsed.dl_limit {
        post_tune.insert("download_limit_bps".into(), json!(v));
    }
    if let Some(v) = parsed.up_limit {
        post_tune.insert("upload_limit_bps".into(), json!(v));
    }
    if let Some(b) = parsed.sequential_download {
        post_tune.insert("sequential_download".into(), json!(b));
    }
    if let Some(b) = parsed.first_last_piece_prio {
        post_tune.insert("first_last_piece_prio".into(), json!(b));
    }

    let sources: Vec<TransferSource> = parsed
        .torrent_files
        .into_iter()
        .map(TransferSource::TorrentBytes)
        .chain(parsed.urls.into_iter().map(TransferSource::Magnet))
        .collect();

    for source in sources {
        let info = match st
            .control
            .add_transfer(AddTransferRequest {
                source,
                save_path: validated_save_path.clone(),
                category: parsed.category.clone(),
                tags: parsed.tags.clone(),
                paused: parsed.paused,
                skip_hash_check: parsed.skip_hash_check,
                preferred_backend: None,
                tracker_hint: None,
                auto_tmm: parsed.auto_tmm,
                content_layout: parsed.content_layout,
                preferred_backend_name: None,
                initial_file_priorities: None,
                ratio_limit: parsed.ratio_limit,
                seeding_time_limit_mins: parsed.seeding_time_limit_mins,
            })
            .await
        {
            Ok(i) => i,
            Err(e) => return json_err(err_status(&e), e.to_string()),
        };

        if !post_tune.is_empty() {
            let _ = st
                .control
                .tune_transfer(&info.info_hash, Value::Object(post_tune.clone()))
                .await;
        }
    }

    cache.invalidate_transfers().await;
    (StatusCode::OK, "Ok.").into_response()
}

fn parse_form_map(body: &[u8]) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for (k, v) in url::form_urlencoded::parse(body) {
        map.insert(k.into_owned(), v.into_owned());
    }
    map
}

async fn resolve_hashes_spec(
    st: &WebAppState,
    cache: &WebReadCache,
    raw: &str,
) -> std::result::Result<Vec<String>, Response> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(json_err(StatusCode::BAD_REQUEST, "missing 'hashes'"));
    }
    if trimmed.eq_ignore_ascii_case("all") {
        let list = cache
            .get_transfers(st)
            .await
            .map_err(|e| json_err(err_status(&e), e.to_string()))?;
        return Ok(list.iter().map(|t| t.info_hash.clone()).collect());
    }
    let hashes: Vec<String> = trimmed
        .split('|')
        .map(|h| h.trim().to_string())
        .filter(|h| !h.is_empty())
        .collect();
    if hashes.is_empty() {
        return Err(json_err(StatusCode::BAD_REQUEST, "missing 'hashes'"));
    }
    Ok(hashes)
}

fn parse_hashes_and_delete_flag(body: &[u8]) -> (String, bool) {
    let mut hashes_raw = String::new();
    let mut delete_files = false;
    for (k, v) in url::form_urlencoded::parse(body) {
        if k == "hashes" {
            hashes_raw = v.into_owned();
        } else if k == "deleteFiles" && parse_bool_flag(&v) == Some(true) {
            delete_files = true;
        }
    }
    (hashes_raw, delete_files)
}

async fn apply_qbit_control(
    st: &WebAppState,
    sessions: &QbitSessionStore,
    cache: &WebReadCache,
    headers: &HeaderMap,
    body: &[u8],
    action: TransferAction,
) -> Response {
    if !check_qbit_auth(&st.cfg, sessions, headers) {
        return (StatusCode::FORBIDDEN, "Forbidden").into_response();
    }
    let (hashes_raw, delete_files) = parse_hashes_and_delete_flag(body);
    let hashes = match resolve_hashes_spec(st, cache, &hashes_raw).await {
        Ok(h) => h,
        Err(r) => return r,
    };
    let policy = if action == TransferAction::Remove && delete_files {
        // Protect shared hardlinks even when a legacy *arr client requests deleteFiles=true.
        DeletePolicy::SafeHardlink
    } else {
        DeletePolicy::TorrentOnly
    };
    for h in hashes {
        if let Err(e) = st.control.control_transfer(&h, action, policy).await {
            return json_err(err_status(&e), e.to_string());
        }
    }
    cache.invalidate_transfers().await;
    (StatusCode::OK, "Ok.").into_response()
}

async fn qbit_torrents_pause(
    State(st): State<WebAppState>,
    Extension(sessions): Extension<Arc<QbitSessionStore>>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    apply_qbit_control(
        &st,
        &sessions,
        &cache,
        &headers,
        &body,
        TransferAction::Pause,
    )
    .await
}

async fn qbit_torrents_resume(
    State(st): State<WebAppState>,
    Extension(sessions): Extension<Arc<QbitSessionStore>>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    apply_qbit_control(
        &st,
        &sessions,
        &cache,
        &headers,
        &body,
        TransferAction::Resume,
    )
    .await
}

async fn qbit_torrents_recheck(
    State(st): State<WebAppState>,
    Extension(sessions): Extension<Arc<QbitSessionStore>>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    apply_qbit_control(
        &st,
        &sessions,
        &cache,
        &headers,
        &body,
        TransferAction::Recheck,
    )
    .await
}

async fn qbit_torrents_delete(
    State(st): State<WebAppState>,
    Extension(sessions): Extension<Arc<QbitSessionStore>>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    apply_qbit_control(
        &st,
        &sessions,
        &cache,
        &headers,
        &body,
        TransferAction::Remove,
    )
    .await
}

fn require_hash_param(q: &QbitHashQuery) -> std::result::Result<String, Response> {
    q.hash
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .ok_or_else(|| json_err(StatusCode::BAD_REQUEST, "missing 'hash' query parameter"))
}

fn map_qbit_tracker_status(raw: &str) -> i64 {
    let lower = raw.trim().to_ascii_lowercase();
    if lower.contains("working") || lower.contains("ok") || lower.contains("active") {
        2
    } else if lower.contains("updating") || lower.contains("contact") {
        3
    } else if lower.contains("error") || lower.contains("fail") || lower.contains("unregistered") {
        4
    } else if lower.contains("disabled") {
        0
    } else {
        1
    }
}

fn priority_from_json_value(v: Option<&Value>) -> u64 {
    match v {
        Some(Value::Number(n)) => n.as_u64().unwrap_or(1),
        Some(Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
            "do_not_download" | "skip" | "0" => 0,
            "high" | "6" => 6,
            "maximal" | "maximum" | "7" => 7,
            _ => 1,
        },
        _ => 1,
    }
}

async fn qbit_torrents_files(
    State(st): State<WebAppState>,
    Extension(sessions): Extension<Arc<QbitSessionStore>>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<QbitFilesQuery>,
) -> Response {
    if !check_qbit_auth(&st.cfg, &sessions, &headers) {
        return (StatusCode::FORBIDDEN, "Forbidden").into_response();
    }
    let Some(hash) = q
        .hash
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
    else {
        return json_err(StatusCode::BAD_REQUEST, "missing 'hash' query parameter");
    };
    let index_filter: Option<BTreeSet<usize>> = q.indexes.as_ref().and_then(|raw| {
        let set: BTreeSet<usize> = raw
            .split('|')
            .filter_map(|s| s.trim().parse::<usize>().ok())
            .collect();
        if set.is_empty() {
            None
        } else {
            Some(set)
        }
    });

    match st.control.inspect_transfer(&hash).await {
        Ok(detail) => {
            let save_path = detail
                .pointer("/info/save_path")
                .and_then(Value::as_str)
                .unwrap_or("");
            let files = detail
                .pointer("/info/files")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let out: Vec<Value> = files
                .into_iter()
                .enumerate()
                .filter(|(idx, _)| index_filter.as_ref().is_none_or(|f| f.contains(idx)))
                .map(|(idx, f)| {
                    let raw_path = f.get("path").and_then(Value::as_str).unwrap_or("");
                    let rel_name = if !save_path.is_empty() {
                        Path::new(raw_path)
                            .strip_prefix(save_path)
                            .map(|p| p.to_string_lossy().to_string())
                            .unwrap_or_else(|_| raw_path.to_string())
                    } else {
                        raw_path.to_string()
                    };
                    let progress = f.get("progress").and_then(Value::as_f64).unwrap_or(0.0);
                    let size = f.get("size_bytes").and_then(Value::as_u64).unwrap_or(0);
                    let prio = priority_from_json_value(f.get("priority"));
                    json!({
                        "index": idx,
                        "name": rel_name,
                        "size": size,
                        "progress": progress,
                        "priority": prio,
                        "is_seed": progress >= 1.0,
                        "piece_range": [0, 0],
                        "availability": progress,
                    })
                })
                .collect();
            Json(Value::Array(out)).into_response()
        }
        Err(MonarrError::ModuleUnavailable(_)) => {
            let list = match cache.get_transfers(&st).await {
                Ok(v) => v,
                Err(e) => return json_err(err_status(&e), e.to_string()),
            };
            let Some(t) = list
                .iter()
                .find(|t| t.info_hash.eq_ignore_ascii_case(&hash))
            else {
                return json_err(StatusCode::NOT_FOUND, format!("torrent '{hash}' not found"));
            };
            let out: Vec<Value> = t
                .files
                .iter()
                .enumerate()
                .filter(|(idx, _)| index_filter.as_ref().is_none_or(|f| f.contains(idx)))
                .map(|(idx, f)| {
                    let name = f
                        .path
                        .strip_prefix(&t.save_path)
                        .unwrap_or(&f.path)
                        .to_string_lossy()
                        .to_string();
                    json!({
                        "index": idx,
                        "name": name,
                        "size": f.size_bytes,
                        "progress": f.progress,
                        "priority": f.priority.as_u8(),
                        "is_seed": f.progress >= 1.0,
                        "piece_range": [0, 0],
                        "availability": f.progress,
                    })
                })
                .collect();
            Json(Value::Array(out)).into_response()
        }
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn qbit_torrents_webseeds(
    State(st): State<WebAppState>,
    Extension(sessions): Extension<Arc<QbitSessionStore>>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<QbitHashQuery>,
) -> Response {
    if !check_qbit_auth(&st.cfg, &sessions, &headers) {
        return (StatusCode::FORBIDDEN, "Forbidden").into_response();
    }
    let hash = match require_hash_param(&q) {
        Ok(h) => h,
        Err(r) => return r,
    };
    let list = match cache.get_transfers(&st).await {
        Ok(v) => v,
        Err(e) => return json_err(err_status(&e), e.to_string()),
    };
    if !list.iter().any(|t| t.info_hash.eq_ignore_ascii_case(&hash)) {
        return json_err(StatusCode::NOT_FOUND, format!("torrent '{hash}' not found"));
    }
    Json(Value::Array(Vec::new())).into_response()
}

async fn qbit_torrents_piece_states(
    State(st): State<WebAppState>,
    Extension(sessions): Extension<Arc<QbitSessionStore>>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    Extension(bridge): Extension<Arc<QbitBridgeHolder>>,
    headers: HeaderMap,
    Query(q): Query<QbitHashQuery>,
) -> Response {
    if !check_qbit_auth(&st.cfg, &sessions, &headers) {
        return (StatusCode::FORBIDDEN, "Forbidden").into_response();
    }
    let hash = match require_hash_param(&q) {
        Ok(h) => h,
        Err(r) => return r,
    };
    if let Some(ref b) = bridge.0 {
        match b.piece_states(&hash).await {
            Ok(states) => return Json(json!(states)).into_response(),
            Err(MonarrError::ModuleUnavailable(_)) => {}
            Err(e) => return json_err(err_status(&e), e.to_string()),
        }
    }
    let list = match cache.get_transfers(&st).await {
        Ok(v) => v,
        Err(e) => return json_err(err_status(&e), e.to_string()),
    };
    if !list.iter().any(|t| t.info_hash.eq_ignore_ascii_case(&hash)) {
        return json_err(StatusCode::NOT_FOUND, format!("torrent '{hash}' not found"));
    }
    Json(Value::Array(Vec::new())).into_response()
}

async fn qbit_torrents_export(
    State(st): State<WebAppState>,
    Extension(sessions): Extension<Arc<QbitSessionStore>>,
    Extension(bridge): Extension<Arc<QbitBridgeHolder>>,
    headers: HeaderMap,
    Query(q): Query<QbitHashQuery>,
) -> Response {
    if !check_qbit_auth(&st.cfg, &sessions, &headers) {
        return (StatusCode::FORBIDDEN, "Forbidden").into_response();
    }
    let hash = match require_hash_param(&q) {
        Ok(h) => h,
        Err(r) => return r,
    };
    let Some(ref b) = bridge.0 else {
        return json_err(
            StatusCode::SERVICE_UNAVAILABLE,
            "torrent export bridge unavailable",
        );
    };
    match b.export_torrent(&hash).await {
        Ok(bytes) => {
            let safe_name: String = hash
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
                .collect();
            let mut resp_headers = HeaderMap::new();
            if let Ok(v) = "application/x-bittorrent".parse() {
                resp_headers.insert(header::CONTENT_TYPE, v);
            }
            if let Ok(v) = format!("attachment; filename=\"{safe_name}.torrent\"").parse() {
                resp_headers.insert(header::CONTENT_DISPOSITION, v);
            }
            (StatusCode::OK, resp_headers, bytes).into_response()
        }
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn qbit_torrents_trackers(
    State(st): State<WebAppState>,
    Extension(sessions): Extension<Arc<QbitSessionStore>>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<QbitHashQuery>,
) -> Response {
    if !check_qbit_auth(&st.cfg, &sessions, &headers) {
        return (StatusCode::FORBIDDEN, "Forbidden").into_response();
    }
    let hash = match require_hash_param(&q) {
        Ok(h) => h,
        Err(r) => return r,
    };
    match st.control.inspect_transfer(&hash).await {
        Ok(detail) => {
            let trackers = detail
                .get("trackers")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let out: Vec<Value> = trackers
                .into_iter()
                .map(|tr| {
                    let raw_url = tr.get("url").and_then(Value::as_str).unwrap_or("");
                    let safe_url = if raw_url.trim().is_empty() {
                        String::new()
                    } else {
                        redact_url_secrets(raw_url.trim())
                    };
                    let status_str = tr.get("status").and_then(Value::as_str).unwrap_or("");
                    json!({
                        "url": safe_url,
                        "status": map_qbit_tracker_status(status_str),
                        "tier": tr.get("tier").and_then(Value::as_i64).unwrap_or(0),
                        "num_peers": tr.get("num_peers").and_then(Value::as_i64).unwrap_or(-1),
                        "num_seeds": tr.get("num_seeds").and_then(Value::as_i64).unwrap_or(-1),
                        "num_leeches": tr.get("num_leeches").and_then(Value::as_i64).unwrap_or(-1),
                        "num_downloaded": 0,
                        "msg": tr.get("msg").and_then(Value::as_str).unwrap_or(""),
                    })
                })
                .collect();
            Json(Value::Array(out)).into_response()
        }
        Err(MonarrError::ModuleUnavailable(_)) => {
            let list = match cache.get_transfers(&st).await {
                Ok(v) => v,
                Err(e) => return json_err(err_status(&e), e.to_string()),
            };
            let Some(t) = list
                .iter()
                .find(|t| t.info_hash.eq_ignore_ascii_case(&hash))
            else {
                return json_err(StatusCode::NOT_FOUND, format!("torrent '{hash}' not found"));
            };
            let out = if let Some(ref dom) = t.tracker_domain {
                vec![json!({
                    "url": format!("https://{dom}/announce"),
                    "status": 2,
                    "tier": 0,
                    "num_peers": -1,
                    "num_seeds": -1,
                    "num_leeches": -1,
                    "num_downloaded": 0,
                    "msg": t.tracker_status.as_deref().unwrap_or(""),
                })]
            } else {
                Vec::new()
            };
            Json(Value::Array(out)).into_response()
        }
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn qbit_torrents_properties(
    State(st): State<WebAppState>,
    Extension(sessions): Extension<Arc<QbitSessionStore>>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<QbitHashQuery>,
) -> Response {
    if !check_qbit_auth(&st.cfg, &sessions, &headers) {
        return (StatusCode::FORBIDDEN, "Forbidden").into_response();
    }
    let hash = match require_hash_param(&q) {
        Ok(h) => h,
        Err(r) => return r,
    };
    let (info_val, dl_limit, up_limit, peer_count) = match st.control.inspect_transfer(&hash).await
    {
        Ok(detail) => {
            let dl_lim = detail
                .get("download_limit_bps")
                .and_then(Value::as_i64)
                .unwrap_or(-1);
            let up_lim = detail
                .get("upload_limit_bps")
                .and_then(Value::as_i64)
                .unwrap_or(-1);
            let peers = detail
                .get("peers")
                .and_then(Value::as_array)
                .map(|a| a.len())
                .unwrap_or(0);
            let info = detail.get("info").cloned().unwrap_or(Value::Null);
            (info, dl_lim, up_lim, peers)
        }
        Err(MonarrError::ModuleUnavailable(_)) => {
            let list = match cache.get_transfers(&st).await {
                Ok(v) => v,
                Err(e) => return json_err(err_status(&e), e.to_string()),
            };
            let Some(t) = list
                .iter()
                .find(|t| t.info_hash.eq_ignore_ascii_case(&hash))
            else {
                return json_err(StatusCode::NOT_FOUND, format!("torrent '{hash}' not found"));
            };
            let info = serde_json::to_value(t).unwrap_or(Value::Null);
            (info, -1, -1, 0)
        }
        Err(e) => return json_err(err_status(&e), e.to_string()),
    };

    let save_path = info_val
        .get("save_path")
        .and_then(Value::as_str)
        .unwrap_or("");
    let total_size = info_val
        .get("total_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let total_dl = info_val
        .get("downloaded_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let total_ul = info_val
        .get("uploaded_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let dl_speed = info_val
        .get("download_rate_bps")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let up_speed = info_val
        .get("upload_rate_bps")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let ratio = info_val.get("ratio").and_then(Value::as_f64).unwrap_or(0.0);
    let seeding_time = info_val
        .get("seed_time_secs")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let is_private = info_val
        .get("is_private")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    Json(json!({
        "save_path": save_path,
        "creation_date": -1,
        "piece_size": 0,
        "comment": "",
        "total_wasted": 0,
        "total_uploaded": total_ul,
        "total_uploaded_session": total_ul,
        "total_downloaded": total_dl,
        "total_downloaded_session": total_dl,
        "up_limit": up_limit,
        "dl_limit": dl_limit,
        "time_elapsed": seeding_time,
        "seeding_time": seeding_time,
        "nb_connections": peer_count,
        "nb_connections_limit": 100,
        "share_ratio": ratio,
        "addition_date": 0,
        "completion_date": -1,
        "created_by": "",
        "dl_speed_avg": dl_speed,
        "dl_speed": dl_speed,
        "eta": 8640000,
        "last_seen": -1,
        "peers": peer_count,
        "peers_total": peer_count,
        "pieces_have": 0,
        "pieces_num": 0,
        "reannounce": 0,
        "seeds": 0,
        "seeds_total": 0,
        "total_size": total_size,
        "up_speed_avg": up_speed,
        "up_speed": up_speed,
        "is_private": is_private,
    }))
    .into_response()
}

async fn tune_hashes_with_patch(
    st: &WebAppState,
    cache: &WebReadCache,
    hashes: &[String],
    patch: Value,
) -> Response {
    for h in hashes {
        if let Err(e) = st.control.tune_transfer(h, patch.clone()).await {
            return json_err(err_status(&e), e.to_string());
        }
    }
    cache.invalidate_transfers().await;
    (StatusCode::OK, "Ok.").into_response()
}

async fn qbit_torrents_reannounce(
    State(st): State<WebAppState>,
    Extension(sessions): Extension<Arc<QbitSessionStore>>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    Extension(bridge): Extension<Arc<QbitBridgeHolder>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !check_qbit_auth(&st.cfg, &sessions, &headers) {
        return (StatusCode::FORBIDDEN, "Forbidden").into_response();
    }
    let form = parse_form_map(&body);
    let raw = form.get("hashes").map(String::as_str).unwrap_or("");
    let hashes = match resolve_hashes_spec(&st, &cache, raw).await {
        Ok(h) => h,
        Err(r) => return r,
    };
    if let Some(ref b) = bridge.0 {
        for h in &hashes {
            if let Err(e) = b.reannounce_transfer(h).await {
                if !matches!(e, MonarrError::ModuleUnavailable(_)) {
                    return json_err(err_status(&e), e.to_string());
                }
            }
        }
    } else {
        let list = match cache.get_transfers(&st).await {
            Ok(v) => v,
            Err(e) => return json_err(err_status(&e), e.to_string()),
        };
        for h in &hashes {
            if !list.iter().any(|t| t.info_hash.eq_ignore_ascii_case(h)) {
                return json_err(StatusCode::NOT_FOUND, format!("torrent '{h}' not found"));
            }
        }
    }
    (StatusCode::OK, "Ok.").into_response()
}

async fn qbit_torrents_set_category(
    State(st): State<WebAppState>,
    Extension(sessions): Extension<Arc<QbitSessionStore>>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !check_qbit_auth(&st.cfg, &sessions, &headers) {
        return (StatusCode::FORBIDDEN, "Forbidden").into_response();
    }
    let form = parse_form_map(&body);
    let raw = form.get("hashes").map(String::as_str).unwrap_or("");
    let hashes = match resolve_hashes_spec(&st, &cache, raw).await {
        Ok(h) => h,
        Err(r) => return r,
    };
    let category = form.get("category").map(|s| s.trim()).unwrap_or("");
    tune_hashes_with_patch(&st, &cache, &hashes, json!({ "category": category })).await
}

async fn qbit_torrents_add_tags(
    State(st): State<WebAppState>,
    Extension(sessions): Extension<Arc<QbitSessionStore>>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    Extension(overlay): Extension<Arc<QbitCompatOverlayStore>>,
    Extension(bridge): Extension<Arc<QbitBridgeHolder>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !check_qbit_auth(&st.cfg, &sessions, &headers) {
        return (StatusCode::FORBIDDEN, "Forbidden").into_response();
    }
    let form = parse_form_map(&body);
    let raw = form.get("hashes").map(String::as_str).unwrap_or("");
    let hashes = match resolve_hashes_spec(&st, &cache, raw).await {
        Ok(h) => h,
        Err(r) => return r,
    };
    let tags: Vec<String> = form
        .get("tags")
        .map(String::as_str)
        .unwrap_or("")
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if tags.is_empty() {
        return json_err(StatusCode::BAD_REQUEST, "missing 'tags'");
    }
    if let Some(ref b) = bridge.0 {
        let _ = b.create_tags(tags.clone()).await;
    }
    {
        let mut guard = overlay.tags.lock().unwrap_or_else(|e| e.into_inner());
        for tg in &tags {
            guard.insert(tg.clone());
        }
    }
    tune_hashes_with_patch(&st, &cache, &hashes, json!({ "add_tags": tags })).await
}

async fn qbit_torrents_remove_tags(
    State(st): State<WebAppState>,
    Extension(sessions): Extension<Arc<QbitSessionStore>>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !check_qbit_auth(&st.cfg, &sessions, &headers) {
        return (StatusCode::FORBIDDEN, "Forbidden").into_response();
    }
    let form = parse_form_map(&body);
    let raw = form.get("hashes").map(String::as_str).unwrap_or("");
    let hashes = match resolve_hashes_spec(&st, &cache, raw).await {
        Ok(h) => h,
        Err(r) => return r,
    };
    let tags: Vec<String> = form
        .get("tags")
        .map(String::as_str)
        .unwrap_or("")
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if tags.is_empty() {
        return json_err(StatusCode::BAD_REQUEST, "missing 'tags'");
    }
    tune_hashes_with_patch(&st, &cache, &hashes, json!({ "remove_tags": tags })).await
}

async fn collect_categories_map(
    transfers: &[TransferInfo],
    overlay: &QbitCompatOverlayStore,
    bridge: &QbitBridgeHolder,
) -> BTreeMap<String, Value> {
    let mut map: BTreeMap<String, Value> = BTreeMap::new();
    if let Some(ref b) = bridge.0 {
        if let Ok(cats) = b.list_categories().await {
            for c in cats {
                let mut obj = serde_json::Map::new();
                obj.insert("name".into(), json!(c.name));
                obj.insert("savePath".into(), json!(c.save_path));
                if let Some(dp) = c.download_path {
                    obj.insert("download_path".into(), json!(dp));
                }
                map.insert(c.name, Value::Object(obj));
            }
        }
    }
    {
        let guard = overlay.categories.lock().unwrap_or_else(|e| e.into_inner());
        for (name, c) in guard.iter() {
            let mut obj = serde_json::Map::new();
            obj.insert("name".into(), json!(c.name));
            obj.insert("savePath".into(), json!(c.save_path));
            if let Some(ref dp) = c.download_path {
                obj.insert("download_path".into(), json!(dp));
            }
            map.entry(name.clone())
                .or_insert_with(|| Value::Object(obj));
        }
    }
    for t in transfers {
        if let Some(ref cat) = t.category {
            if !cat.trim().is_empty() {
                map.entry(cat.clone()).or_insert_with(|| {
                    json!({
                        "name": cat,
                        "savePath": t.save_path.to_string_lossy(),
                    })
                });
            }
        }
    }
    map
}

async fn collect_tags_set(
    transfers: &[TransferInfo],
    overlay: &QbitCompatOverlayStore,
    bridge: &QbitBridgeHolder,
) -> BTreeSet<String> {
    let mut set: BTreeSet<String> = BTreeSet::new();
    if let Some(ref b) = bridge.0 {
        if let Ok(tags) = b.list_tags().await {
            set.extend(tags.into_iter().filter(|s| !s.trim().is_empty()));
        }
    }
    {
        let guard = overlay.tags.lock().unwrap_or_else(|e| e.into_inner());
        set.extend(guard.iter().cloned());
    }
    for t in transfers {
        for tg in &t.tags {
            if !tg.trim().is_empty() {
                set.insert(tg.clone());
            }
        }
    }
    set
}

async fn qbit_torrents_categories(
    State(st): State<WebAppState>,
    Extension(sessions): Extension<Arc<QbitSessionStore>>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    Extension(overlay): Extension<Arc<QbitCompatOverlayStore>>,
    Extension(bridge): Extension<Arc<QbitBridgeHolder>>,
    headers: HeaderMap,
) -> Response {
    if !check_qbit_auth(&st.cfg, &sessions, &headers) {
        return (StatusCode::FORBIDDEN, "Forbidden").into_response();
    }
    let transfers = cache.get_transfers(&st).await.unwrap_or_default();
    let cats = collect_categories_map(&transfers, &overlay, &bridge).await;
    Json(cats).into_response()
}

async fn upsert_category_common(
    st: &WebAppState,
    sessions: &QbitSessionStore,
    overlay: &QbitCompatOverlayStore,
    bridge: &QbitBridgeHolder,
    headers: &HeaderMap,
    body: &[u8],
) -> Response {
    if !check_qbit_auth(&st.cfg, sessions, headers) {
        return (StatusCode::FORBIDDEN, "Forbidden").into_response();
    }
    let form = parse_form_map(body);
    let name = form
        .get("category")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    if name.is_empty() {
        return json_err(StatusCode::BAD_REQUEST, "missing 'category'");
    }
    let raw_save = form
        .get("savePath")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let cfg_val = st
        .control
        .get_redacted_config()
        .await
        .unwrap_or(Value::Null);
    let roots = configured_download_roots_from_value(&cfg_val);
    let save_path = if raw_save.is_empty() {
        String::new()
    } else {
        match validate_and_resolve_savepath(&raw_save, &roots) {
            Ok(p) => p.to_string_lossy().to_string(),
            Err(msg) => return json_err(StatusCode::BAD_REQUEST, msg),
        }
    };
    let download_path = form
        .get("downloadPath")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    if let Some(ref dp) = download_path {
        if let Err(msg) = validate_and_resolve_savepath(dp, &roots) {
            return json_err(StatusCode::BAD_REQUEST, msg);
        }
    }

    let dto = QbitCategoryDto {
        name: name.clone(),
        save_path,
        download_path,
    };
    if let Some(ref b) = bridge.0 {
        if let Err(e) = b.upsert_category(dto.clone()).await {
            if !matches!(e, MonarrError::ModuleUnavailable(_)) {
                return json_err(err_status(&e), e.to_string());
            }
        }
    }
    overlay
        .categories
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(name, dto);
    (StatusCode::OK, "Ok.").into_response()
}

async fn qbit_torrents_create_category(
    State(st): State<WebAppState>,
    Extension(sessions): Extension<Arc<QbitSessionStore>>,
    Extension(overlay): Extension<Arc<QbitCompatOverlayStore>>,
    Extension(bridge): Extension<Arc<QbitBridgeHolder>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    upsert_category_common(&st, &sessions, &overlay, &bridge, &headers, &body).await
}

async fn qbit_torrents_edit_category(
    State(st): State<WebAppState>,
    Extension(sessions): Extension<Arc<QbitSessionStore>>,
    Extension(overlay): Extension<Arc<QbitCompatOverlayStore>>,
    Extension(bridge): Extension<Arc<QbitBridgeHolder>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    upsert_category_common(&st, &sessions, &overlay, &bridge, &headers, &body).await
}

async fn qbit_torrents_remove_categories(
    State(st): State<WebAppState>,
    Extension(sessions): Extension<Arc<QbitSessionStore>>,
    Extension(overlay): Extension<Arc<QbitCompatOverlayStore>>,
    Extension(bridge): Extension<Arc<QbitBridgeHolder>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !check_qbit_auth(&st.cfg, &sessions, &headers) {
        return (StatusCode::FORBIDDEN, "Forbidden").into_response();
    }
    let form = parse_form_map(&body);
    let names: Vec<String> = form
        .get("categories")
        .map(String::as_str)
        .unwrap_or("")
        .lines()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if names.is_empty() {
        return json_err(StatusCode::BAD_REQUEST, "missing 'categories'");
    }
    if let Some(ref b) = bridge.0 {
        if let Err(e) = b.remove_categories(names.clone()).await {
            if !matches!(e, MonarrError::ModuleUnavailable(_)) {
                return json_err(err_status(&e), e.to_string());
            }
        }
    }
    {
        let mut guard = overlay.categories.lock().unwrap_or_else(|e| e.into_inner());
        for name in &names {
            guard.remove(name);
        }
    }
    (StatusCode::OK, "Ok.").into_response()
}

async fn qbit_torrents_tags(
    State(st): State<WebAppState>,
    Extension(sessions): Extension<Arc<QbitSessionStore>>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    Extension(overlay): Extension<Arc<QbitCompatOverlayStore>>,
    Extension(bridge): Extension<Arc<QbitBridgeHolder>>,
    headers: HeaderMap,
) -> Response {
    if !check_qbit_auth(&st.cfg, &sessions, &headers) {
        return (StatusCode::FORBIDDEN, "Forbidden").into_response();
    }
    let transfers = cache.get_transfers(&st).await.unwrap_or_default();
    let tags = collect_tags_set(&transfers, &overlay, &bridge).await;
    Json(tags.into_iter().collect::<Vec<_>>()).into_response()
}

async fn qbit_torrents_create_tags(
    State(st): State<WebAppState>,
    Extension(sessions): Extension<Arc<QbitSessionStore>>,
    Extension(overlay): Extension<Arc<QbitCompatOverlayStore>>,
    Extension(bridge): Extension<Arc<QbitBridgeHolder>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !check_qbit_auth(&st.cfg, &sessions, &headers) {
        return (StatusCode::FORBIDDEN, "Forbidden").into_response();
    }
    let form = parse_form_map(&body);
    let tags: Vec<String> = form
        .get("tags")
        .map(String::as_str)
        .unwrap_or("")
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if tags.is_empty() {
        return json_err(StatusCode::BAD_REQUEST, "missing 'tags'");
    }
    if let Some(ref b) = bridge.0 {
        if let Err(e) = b.create_tags(tags.clone()).await {
            if !matches!(e, MonarrError::ModuleUnavailable(_)) {
                return json_err(err_status(&e), e.to_string());
            }
        }
    }
    {
        let mut guard = overlay.tags.lock().unwrap_or_else(|e| e.into_inner());
        for tg in tags {
            guard.insert(tg);
        }
    }
    (StatusCode::OK, "Ok.").into_response()
}

async fn qbit_torrents_delete_tags(
    State(st): State<WebAppState>,
    Extension(sessions): Extension<Arc<QbitSessionStore>>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    Extension(overlay): Extension<Arc<QbitCompatOverlayStore>>,
    Extension(bridge): Extension<Arc<QbitBridgeHolder>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !check_qbit_auth(&st.cfg, &sessions, &headers) {
        return (StatusCode::FORBIDDEN, "Forbidden").into_response();
    }
    let form = parse_form_map(&body);
    let tags: Vec<String> = form
        .get("tags")
        .map(String::as_str)
        .unwrap_or("")
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if tags.is_empty() {
        return json_err(StatusCode::BAD_REQUEST, "missing 'tags'");
    }
    if let Some(ref b) = bridge.0 {
        if let Err(e) = b.delete_tags(tags.clone()).await {
            if !matches!(e, MonarrError::ModuleUnavailable(_)) {
                return json_err(err_status(&e), e.to_string());
            }
        }
    }
    {
        let mut guard = overlay.tags.lock().unwrap_or_else(|e| e.into_inner());
        for tg in &tags {
            guard.remove(tg);
        }
    }
    if let Ok(list) = cache.get_transfers(&st).await {
        for t in list.iter() {
            if t.tags.iter().any(|existing| tags.contains(existing)) {
                let _ = st
                    .control
                    .tune_transfer(&t.info_hash, json!({ "remove_tags": tags }))
                    .await;
            }
        }
    }
    cache.invalidate_transfers().await;
    (StatusCode::OK, "Ok.").into_response()
}

async fn qbit_torrents_file_prio(
    State(st): State<WebAppState>,
    Extension(sessions): Extension<Arc<QbitSessionStore>>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !check_qbit_auth(&st.cfg, &sessions, &headers) {
        return (StatusCode::FORBIDDEN, "Forbidden").into_response();
    }
    let form = parse_form_map(&body);
    let hash = form
        .get("hash")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let Some(hash) = hash else {
        return json_err(StatusCode::BAD_REQUEST, "missing 'hash'");
    };
    let ids: Vec<usize> = form
        .get("id")
        .map(String::as_str)
        .unwrap_or("")
        .split('|')
        .filter_map(|s| s.trim().parse::<usize>().ok())
        .collect();
    if ids.is_empty() {
        return json_err(StatusCode::BAD_REQUEST, "missing or invalid 'id'");
    }
    let Some(raw_prio) = form
        .get("priority")
        .and_then(|s| s.trim().parse::<u8>().ok())
    else {
        return json_err(StatusCode::BAD_REQUEST, "missing or invalid 'priority'");
    };
    let normalized_prio = match raw_prio {
        0 => 0,
        1 => 1,
        2..=6 => 6,
        7 => 7,
        _ => return json_err(StatusCode::BAD_REQUEST, "invalid file priority"),
    };
    match st
        .control
        .set_transfer_file_priority(&hash, ids, normalized_prio)
        .await
    {
        Ok(_) => {
            cache.invalidate_transfers().await;
            (StatusCode::OK, "Ok.").into_response()
        }
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn toggle_bool_field(
    st: &WebAppState,
    sessions: &QbitSessionStore,
    cache: &WebReadCache,
    headers: &HeaderMap,
    body: &[u8],
    field_key: &str,
) -> Response {
    if !check_qbit_auth(&st.cfg, sessions, headers) {
        return (StatusCode::FORBIDDEN, "Forbidden").into_response();
    }
    let form = parse_form_map(body);
    let raw = form.get("hashes").map(String::as_str).unwrap_or("");
    let hashes = match resolve_hashes_spec(st, cache, raw).await {
        Ok(h) => h,
        Err(r) => return r,
    };
    for h in hashes {
        let cur = st
            .control
            .inspect_transfer(&h)
            .await
            .ok()
            .and_then(|v| v.get(field_key).and_then(Value::as_bool))
            .unwrap_or(false);
        let mut obj = serde_json::Map::new();
        obj.insert(field_key.to_string(), json!(!cur));
        if let Err(e) = st.control.tune_transfer(&h, Value::Object(obj)).await {
            return json_err(err_status(&e), e.to_string());
        }
    }
    cache.invalidate_transfers().await;
    (StatusCode::OK, "Ok.").into_response()
}

async fn qbit_torrents_toggle_sequential(
    State(st): State<WebAppState>,
    Extension(sessions): Extension<Arc<QbitSessionStore>>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    toggle_bool_field(
        &st,
        &sessions,
        &cache,
        &headers,
        &body,
        "sequential_download",
    )
    .await
}

async fn qbit_torrents_toggle_first_last(
    State(st): State<WebAppState>,
    Extension(sessions): Extension<Arc<QbitSessionStore>>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    toggle_bool_field(
        &st,
        &sessions,
        &cache,
        &headers,
        &body,
        "first_last_piece_prio",
    )
    .await
}

async fn set_bool_field(
    st: &WebAppState,
    sessions: &QbitSessionStore,
    cache: &WebReadCache,
    headers: &HeaderMap,
    body: &[u8],
    form_key: &str,
    patch_key: &str,
) -> Response {
    if !check_qbit_auth(&st.cfg, sessions, headers) {
        return (StatusCode::FORBIDDEN, "Forbidden").into_response();
    }
    let form = parse_form_map(body);
    let raw = form.get("hashes").map(String::as_str).unwrap_or("");
    let hashes = match resolve_hashes_spec(st, cache, raw).await {
        Ok(h) => h,
        Err(r) => return r,
    };
    let Some(val) = form.get(form_key).and_then(|v| parse_bool_flag(v)) else {
        return json_err(StatusCode::BAD_REQUEST, format!("missing '{form_key}'"));
    };
    let mut obj = serde_json::Map::new();
    obj.insert(patch_key.to_string(), json!(val));
    tune_hashes_with_patch(st, cache, &hashes, Value::Object(obj)).await
}

async fn qbit_torrents_set_force_start(
    State(st): State<WebAppState>,
    Extension(sessions): Extension<Arc<QbitSessionStore>>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    set_bool_field(
        &st,
        &sessions,
        &cache,
        &headers,
        &body,
        "value",
        "force_start",
    )
    .await
}

async fn qbit_torrents_set_super_seeding(
    State(st): State<WebAppState>,
    Extension(sessions): Extension<Arc<QbitSessionStore>>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    set_bool_field(
        &st,
        &sessions,
        &cache,
        &headers,
        &body,
        "value",
        "super_seeding",
    )
    .await
}

async fn qbit_torrents_set_auto_management(
    State(st): State<WebAppState>,
    Extension(sessions): Extension<Arc<QbitSessionStore>>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    set_bool_field(
        &st, &sessions, &cache, &headers, &body, "enable", "auto_tmm",
    )
    .await
}

async fn qbit_torrents_set_location(
    State(st): State<WebAppState>,
    Extension(sessions): Extension<Arc<QbitSessionStore>>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !check_qbit_auth(&st.cfg, &sessions, &headers) {
        return (StatusCode::FORBIDDEN, "Forbidden").into_response();
    }
    let form = parse_form_map(&body);
    let raw = form.get("hashes").map(String::as_str).unwrap_or("");
    let hashes = match resolve_hashes_spec(&st, &cache, raw).await {
        Ok(h) => h,
        Err(r) => return r,
    };
    let raw_loc = form
        .get("location")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty());
    let Some(loc) = raw_loc else {
        return json_err(StatusCode::BAD_REQUEST, "missing 'location'");
    };
    let cfg_val = st
        .control
        .get_redacted_config()
        .await
        .unwrap_or(Value::Null);
    let roots = configured_download_roots_from_value(&cfg_val);
    let resolved = match validate_and_resolve_savepath(loc, &roots) {
        Ok(p) => p.to_string_lossy().to_string(),
        Err(msg) => return json_err(StatusCode::BAD_REQUEST, msg),
    };
    for h in hashes {
        if let Err(e) = st.control.set_transfer_location(&h, &resolved).await {
            return json_err(err_status(&e), e.to_string());
        }
    }
    cache.invalidate_transfers().await;
    (StatusCode::OK, "Ok.").into_response()
}

async fn qbit_torrents_set_share_limits(
    State(st): State<WebAppState>,
    Extension(sessions): Extension<Arc<QbitSessionStore>>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !check_qbit_auth(&st.cfg, &sessions, &headers) {
        return (StatusCode::FORBIDDEN, "Forbidden").into_response();
    }
    let form = parse_form_map(&body);
    let raw = form.get("hashes").map(String::as_str).unwrap_or("");
    let hashes = match resolve_hashes_spec(&st, &cache, raw).await {
        Ok(h) => h,
        Err(r) => return r,
    };
    let mut patch = serde_json::Map::new();
    if let Some(r) = form
        .get("ratioLimit")
        .and_then(|v| v.trim().parse::<f64>().ok())
    {
        patch.insert("ratio_limit".into(), json!(r));
    }
    if let Some(m) = form
        .get("seedingTimeLimit")
        .and_then(|v| v.trim().parse::<i64>().ok())
    {
        patch.insert("seeding_time_limit_mins".into(), json!(m));
    }
    if let Some(m) = form
        .get("inactiveSeedingTimeLimit")
        .and_then(|v| v.trim().parse::<i64>().ok())
    {
        patch.insert("inactive_seeding_time_limit_mins".into(), json!(m));
    }
    if patch.is_empty() {
        return json_err(StatusCode::BAD_REQUEST, "missing share limit parameters");
    }
    tune_hashes_with_patch(&st, &cache, &hashes, Value::Object(patch)).await
}

async fn qbit_torrents_set_rate_limit(
    st: &WebAppState,
    sessions: &QbitSessionStore,
    cache: &WebReadCache,
    headers: &HeaderMap,
    body: &[u8],
    patch_key: &str,
) -> Response {
    if !check_qbit_auth(&st.cfg, sessions, headers) {
        return (StatusCode::FORBIDDEN, "Forbidden").into_response();
    }
    let form = parse_form_map(body);
    let raw = form.get("hashes").map(String::as_str).unwrap_or("");
    let hashes = match resolve_hashes_spec(st, cache, raw).await {
        Ok(h) => h,
        Err(r) => return r,
    };
    let Some(limit) = form.get("limit").and_then(|v| v.trim().parse::<i64>().ok()) else {
        return json_err(StatusCode::BAD_REQUEST, "missing or invalid 'limit'");
    };
    let mut patch = serde_json::Map::new();
    patch.insert(patch_key.to_string(), json!(limit));
    tune_hashes_with_patch(st, cache, &hashes, Value::Object(patch)).await
}

async fn qbit_torrents_set_download_limit(
    State(st): State<WebAppState>,
    Extension(sessions): Extension<Arc<QbitSessionStore>>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    qbit_torrents_set_rate_limit(
        &st,
        &sessions,
        &cache,
        &headers,
        &body,
        "download_limit_bps",
    )
    .await
}

async fn qbit_torrents_set_upload_limit(
    State(st): State<WebAppState>,
    Extension(sessions): Extension<Arc<QbitSessionStore>>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    qbit_torrents_set_rate_limit(&st, &sessions, &cache, &headers, &body, "upload_limit_bps").await
}

async fn qbit_torrents_add_trackers(
    State(st): State<WebAppState>,
    Extension(sessions): Extension<Arc<QbitSessionStore>>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !check_qbit_auth(&st.cfg, &sessions, &headers) {
        return (StatusCode::FORBIDDEN, "Forbidden").into_response();
    }
    let form = parse_form_map(&body);
    let Some(hash) = form
        .get("hash")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    else {
        return json_err(StatusCode::BAD_REQUEST, "missing 'hash'");
    };
    let urls: Vec<String> = form
        .get("urls")
        .map(String::as_str)
        .unwrap_or("")
        .lines()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if urls.is_empty() {
        return json_err(StatusCode::BAD_REQUEST, "missing 'urls'");
    }
    match st
        .control
        .edit_transfer_trackers(&hash, json!({ "add": urls }))
        .await
    {
        Ok(_) => {
            cache.invalidate_transfers().await;
            (StatusCode::OK, "Ok.").into_response()
        }
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn qbit_torrents_remove_trackers(
    State(st): State<WebAppState>,
    Extension(sessions): Extension<Arc<QbitSessionStore>>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !check_qbit_auth(&st.cfg, &sessions, &headers) {
        return (StatusCode::FORBIDDEN, "Forbidden").into_response();
    }
    let form = parse_form_map(&body);
    let Some(hash) = form
        .get("hash")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    else {
        return json_err(StatusCode::BAD_REQUEST, "missing 'hash'");
    };
    let urls: Vec<String> = form
        .get("urls")
        .map(String::as_str)
        .unwrap_or("")
        .split('|')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if urls.is_empty() {
        return json_err(StatusCode::BAD_REQUEST, "missing 'urls'");
    }
    match st
        .control
        .edit_transfer_trackers(&hash, json!({ "remove": urls }))
        .await
    {
        Ok(_) => {
            cache.invalidate_transfers().await;
            (StatusCode::OK, "Ok.").into_response()
        }
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn qbit_torrents_edit_tracker(
    State(st): State<WebAppState>,
    Extension(sessions): Extension<Arc<QbitSessionStore>>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !check_qbit_auth(&st.cfg, &sessions, &headers) {
        return (StatusCode::FORBIDDEN, "Forbidden").into_response();
    }
    let form = parse_form_map(&body);
    let Some(hash) = form
        .get("hash")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    else {
        return json_err(StatusCode::BAD_REQUEST, "missing 'hash'");
    };
    let orig = form
        .get("origUrl")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let new_u = form
        .get("newUrl")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    if orig.is_empty() || new_u.is_empty() {
        return json_err(StatusCode::BAD_REQUEST, "missing 'origUrl' or 'newUrl'");
    }
    match st
        .control
        .edit_transfer_trackers(&hash, json!({ "replace": { "orig": orig, "new": new_u } }))
        .await
    {
        Ok(_) => {
            cache.invalidate_transfers().await;
            (StatusCode::OK, "Ok.").into_response()
        }
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn apply_queue_op(
    st: &WebAppState,
    sessions: &QbitSessionStore,
    cache: &WebReadCache,
    bridge: &QbitBridgeHolder,
    headers: &HeaderMap,
    body: &[u8],
    op: QbitQueueOp,
) -> Response {
    if !check_qbit_auth(&st.cfg, sessions, headers) {
        return (StatusCode::FORBIDDEN, "Forbidden").into_response();
    }
    let form = parse_form_map(body);
    let raw = form.get("hashes").map(String::as_str).unwrap_or("");
    let hashes = match resolve_hashes_spec(st, cache, raw).await {
        Ok(h) => h,
        Err(r) => return r,
    };
    if let Some(ref b) = bridge.0 {
        if let Err(e) = b.set_queue_priority(hashes, op).await {
            if !matches!(e, MonarrError::ModuleUnavailable(_)) {
                return json_err(err_status(&e), e.to_string());
            }
        }
    }
    cache.invalidate_transfers().await;
    (StatusCode::OK, "Ok.").into_response()
}

async fn qbit_torrents_top_prio(
    State(st): State<WebAppState>,
    Extension(sessions): Extension<Arc<QbitSessionStore>>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    Extension(bridge): Extension<Arc<QbitBridgeHolder>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    apply_queue_op(
        &st,
        &sessions,
        &cache,
        &bridge,
        &headers,
        &body,
        QbitQueueOp::Top,
    )
    .await
}

async fn qbit_torrents_bottom_prio(
    State(st): State<WebAppState>,
    Extension(sessions): Extension<Arc<QbitSessionStore>>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    Extension(bridge): Extension<Arc<QbitBridgeHolder>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    apply_queue_op(
        &st,
        &sessions,
        &cache,
        &bridge,
        &headers,
        &body,
        QbitQueueOp::Bottom,
    )
    .await
}

async fn qbit_torrents_increase_prio(
    State(st): State<WebAppState>,
    Extension(sessions): Extension<Arc<QbitSessionStore>>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    Extension(bridge): Extension<Arc<QbitBridgeHolder>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    apply_queue_op(
        &st,
        &sessions,
        &cache,
        &bridge,
        &headers,
        &body,
        QbitQueueOp::Increase,
    )
    .await
}

async fn qbit_torrents_decrease_prio(
    State(st): State<WebAppState>,
    Extension(sessions): Extension<Arc<QbitSessionStore>>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    Extension(bridge): Extension<Arc<QbitBridgeHolder>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    apply_queue_op(
        &st,
        &sessions,
        &cache,
        &bridge,
        &headers,
        &body,
        QbitQueueOp::Decrease,
    )
    .await
}

fn validate_rel_rename_path(raw: &str) -> std::result::Result<String, &'static str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("rename path must not be empty");
    }
    if trimmed.bytes().any(|b| b == 0 || b < 0x20) {
        return Err("rename path contains invalid characters");
    }
    let p = Path::new(trimmed);
    if p.is_absolute() {
        return Err("rename path must be relative");
    }
    let mut normalized = PathBuf::new();
    for comp in p.components() {
        match comp {
            Component::Normal(s) => normalized.push(s),
            Component::CurDir => {}
            _ => return Err("rename path must not contain traversal segments"),
        }
    }
    if normalized.as_os_str().is_empty() {
        return Err("rename path must not be empty");
    }
    Ok(normalized.to_string_lossy().to_string())
}

async fn rename_entry_common(
    st: &WebAppState,
    sessions: &QbitSessionStore,
    cache: &WebReadCache,
    bridge: &QbitBridgeHolder,
    headers: &HeaderMap,
    body: &[u8],
    is_folder: bool,
) -> Response {
    if !check_qbit_auth(&st.cfg, sessions, headers) {
        return (StatusCode::FORBIDDEN, "Forbidden").into_response();
    }
    let form = parse_form_map(body);
    let Some(hash) = form
        .get("hash")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    else {
        return json_err(StatusCode::BAD_REQUEST, "missing 'hash'");
    };
    let old_path = match form
        .get("oldPath")
        .map(|s| validate_rel_rename_path(s))
        .transpose()
    {
        Ok(Some(p)) => p,
        Ok(None) => return json_err(StatusCode::BAD_REQUEST, "missing 'oldPath'"),
        Err(msg) => return json_err(StatusCode::BAD_REQUEST, msg),
    };
    let new_path = match form
        .get("newPath")
        .map(|s| validate_rel_rename_path(s))
        .transpose()
    {
        Ok(Some(p)) => p,
        Ok(None) => return json_err(StatusCode::BAD_REQUEST, "missing 'newPath'"),
        Err(msg) => return json_err(StatusCode::BAD_REQUEST, msg),
    };
    if let Some(ref b) = bridge.0 {
        let res = if is_folder {
            b.rename_folder(&hash, &old_path, &new_path).await
        } else {
            b.rename_file(&hash, &old_path, &new_path).await
        };
        if let Err(e) = res {
            if !matches!(e, MonarrError::ModuleUnavailable(_)) {
                return json_err(err_status(&e), e.to_string());
            }
        }
    }
    cache.invalidate_transfers().await;
    (StatusCode::OK, "Ok.").into_response()
}

async fn qbit_torrents_rename_file(
    State(st): State<WebAppState>,
    Extension(sessions): Extension<Arc<QbitSessionStore>>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    Extension(bridge): Extension<Arc<QbitBridgeHolder>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    rename_entry_common(&st, &sessions, &cache, &bridge, &headers, &body, false).await
}

async fn qbit_torrents_rename_folder(
    State(st): State<WebAppState>,
    Extension(sessions): Extension<Arc<QbitSessionStore>>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    Extension(bridge): Extension<Arc<QbitBridgeHolder>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    rename_entry_common(&st, &sessions, &cache, &bridge, &headers, &body, true).await
}

async fn qbit_sync_maindata(
    State(st): State<WebAppState>,
    Extension(sessions): Extension<Arc<QbitSessionStore>>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    // Grouped into one tuple extractor (axum extracts tuples element by element)
    // so the handler stays under clippy's argument limit.
    (Extension(maindata), Extension(overlay)): (
        Extension<Arc<MaindataDiffStore>>,
        Extension<Arc<QbitCompatOverlayStore>>,
    ),
    Extension(bridge): Extension<Arc<QbitBridgeHolder>>,
    headers: HeaderMap,
    Query(q): Query<QbitMaindataQuery>,
) -> Response {
    if !check_qbit_auth(&st.cfg, &sessions, &headers) {
        return (StatusCode::FORBIDDEN, "Forbidden").into_response();
    }
    let list = match cache.get_transfers(&st).await {
        Ok(v) => v,
        Err(e) => return json_err(err_status(&e), e.to_string()),
    };
    let limits = st
        .control
        .transfer_global_limits(None)
        .await
        .unwrap_or(Value::Null);
    let mut torrents_map: HashMap<String, Value> = HashMap::with_capacity(list.len());
    let mut dl_speed_sum: u64 = 0;
    let mut up_speed_sum: u64 = 0;

    for t in list.iter() {
        dl_speed_sum = dl_speed_sum.saturating_add(t.download_rate_bps);
        up_speed_sum = up_speed_sum.saturating_add(t.upload_rate_bps);
        torrents_map.insert(t.info_hash.clone(), to_qbit_torrent_json(t.clone()));
    }

    let categories_map = collect_categories_map(&list, &overlay, &bridge).await;
    let tags_set = collect_tags_set(&list, &overlay, &bridge).await;
    let server_state = json!({
        "dl_info_speed": limits.get("current_dl_rate_bps").and_then(Value::as_u64).unwrap_or(dl_speed_sum),
        "up_info_speed": limits.get("current_ul_rate_bps").and_then(Value::as_u64).unwrap_or(up_speed_sum),
        "dl_rate_limit": limits.get("download_limit_bps").and_then(Value::as_u64).unwrap_or(0),
        "up_rate_limit": limits.get("upload_limit_bps").and_then(Value::as_u64).unwrap_or(0),
        "use_alt_speed_limits": limits.get("alt_speed_enabled").and_then(Value::as_bool).unwrap_or(false),
        "connection_status": "connected",
        "dht_nodes": 0,
        "free_space_on_disk": 0,
    });

    let session_key = extract_sid_cookie(&headers).unwrap_or_else(|| "__default__".to_string());
    let payload = maindata.compute(
        &session_key,
        q.rid,
        torrents_map,
        categories_map,
        tags_set,
        server_state,
    );
    Json(payload).into_response()
}

async fn qbit_sync_torrent_peers(
    State(st): State<WebAppState>,
    Extension(sessions): Extension<Arc<QbitSessionStore>>,
    headers: HeaderMap,
    Query(q): Query<QbitTorrentPeersQuery>,
) -> Response {
    if !check_qbit_auth(&st.cfg, &sessions, &headers) {
        return (StatusCode::FORBIDDEN, "Forbidden").into_response();
    }
    let Some(hash) = q
        .hash
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
    else {
        return json_err(StatusCode::BAD_REQUEST, "missing 'hash'");
    };
    let mut peers_map = serde_json::Map::new();
    match st.control.inspect_transfer(&hash).await {
        Ok(detail) => {
            if let Some(arr) = detail.get("peers").and_then(Value::as_array) {
                for (idx, p) in arr.iter().enumerate() {
                    let ip = p.get("ip").and_then(Value::as_str).unwrap_or("0.0.0.0");
                    let port = p.get("port").and_then(Value::as_u64).unwrap_or(0);
                    let key = if port > 0 {
                        format!("{ip}:{port}")
                    } else {
                        format!("{ip}:{idx}")
                    };
                    peers_map.insert(key, p.clone());
                }
            }
        }
        Err(MonarrError::ModuleUnavailable(_)) => {}
        Err(e) => return json_err(err_status(&e), e.to_string()),
    }
    let rid = q.rid.unwrap_or(0).saturating_add(1);
    Json(json!({
        "full_update": true,
        "peers": peers_map,
        "rid": rid,
        "show_flags": true,
    }))
    .into_response()
}

async fn qbit_transfer_info(
    State(st): State<WebAppState>,
    Extension(sessions): Extension<Arc<QbitSessionStore>>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
) -> Response {
    if !check_qbit_auth(&st.cfg, &sessions, &headers) {
        return (StatusCode::FORBIDDEN, "Forbidden").into_response();
    }
    let limits = st
        .control
        .transfer_global_limits(None)
        .await
        .unwrap_or(Value::Null);
    let list = cache.get_transfers(&st).await.unwrap_or_default();
    let dl_sum: u64 = list.iter().map(|t| t.download_rate_bps).sum();
    let ul_sum: u64 = list.iter().map(|t| t.upload_rate_bps).sum();
    let dl_data: u64 = list.iter().map(|t| t.downloaded_bytes).sum();
    let ul_data: u64 = list.iter().map(|t| t.uploaded_bytes).sum();
    Json(json!({
        "dl_info_speed": limits.get("current_dl_rate_bps").and_then(Value::as_u64).unwrap_or(dl_sum),
        "dl_info_data": dl_data,
        "up_info_speed": limits.get("current_ul_rate_bps").and_then(Value::as_u64).unwrap_or(ul_sum),
        "up_info_data": ul_data,
        "dl_rate_limit": limits.get("download_limit_bps").and_then(Value::as_u64).unwrap_or(0),
        "up_rate_limit": limits.get("upload_limit_bps").and_then(Value::as_u64).unwrap_or(0),
        "dht_nodes": 0,
        "connection_status": "connected",
    }))
    .into_response()
}

async fn qbit_transfer_download_limit(
    State(st): State<WebAppState>,
    Extension(sessions): Extension<Arc<QbitSessionStore>>,
    headers: HeaderMap,
) -> Response {
    if !check_qbit_auth(&st.cfg, &sessions, &headers) {
        return (StatusCode::FORBIDDEN, "Forbidden").into_response();
    }
    let limits = st
        .control
        .transfer_global_limits(None)
        .await
        .unwrap_or(Value::Null);
    let v = limits
        .get("download_limit_bps")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    (StatusCode::OK, v.to_string()).into_response()
}

async fn qbit_transfer_upload_limit(
    State(st): State<WebAppState>,
    Extension(sessions): Extension<Arc<QbitSessionStore>>,
    headers: HeaderMap,
) -> Response {
    if !check_qbit_auth(&st.cfg, &sessions, &headers) {
        return (StatusCode::FORBIDDEN, "Forbidden").into_response();
    }
    let limits = st
        .control
        .transfer_global_limits(None)
        .await
        .unwrap_or(Value::Null);
    let v = limits
        .get("upload_limit_bps")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    (StatusCode::OK, v.to_string()).into_response()
}

async fn qbit_transfer_speed_limits_mode(
    State(st): State<WebAppState>,
    Extension(sessions): Extension<Arc<QbitSessionStore>>,
    headers: HeaderMap,
) -> Response {
    if !check_qbit_auth(&st.cfg, &sessions, &headers) {
        return (StatusCode::FORBIDDEN, "Forbidden").into_response();
    }
    let limits = st
        .control
        .transfer_global_limits(None)
        .await
        .unwrap_or(Value::Null);
    let alt = limits
        .get("alt_speed_enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    (StatusCode::OK, if alt { "1" } else { "0" }).into_response()
}

async fn qbit_transfer_set_download_limit(
    State(st): State<WebAppState>,
    Extension(sessions): Extension<Arc<QbitSessionStore>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !check_qbit_auth(&st.cfg, &sessions, &headers) {
        return (StatusCode::FORBIDDEN, "Forbidden").into_response();
    }
    let form = parse_form_map(&body);
    let Some(limit) = form.get("limit").and_then(|v| v.trim().parse::<u64>().ok()) else {
        return json_err(StatusCode::BAD_REQUEST, "missing or invalid 'limit'");
    };
    match st
        .control
        .transfer_global_limits(Some(json!({ "download_limit_bps": limit })))
        .await
    {
        Ok(_) | Err(MonarrError::ModuleUnavailable(_)) => (StatusCode::OK, "Ok.").into_response(),
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn qbit_transfer_set_upload_limit(
    State(st): State<WebAppState>,
    Extension(sessions): Extension<Arc<QbitSessionStore>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !check_qbit_auth(&st.cfg, &sessions, &headers) {
        return (StatusCode::FORBIDDEN, "Forbidden").into_response();
    }
    let form = parse_form_map(&body);
    let Some(limit) = form.get("limit").and_then(|v| v.trim().parse::<u64>().ok()) else {
        return json_err(StatusCode::BAD_REQUEST, "missing or invalid 'limit'");
    };
    match st
        .control
        .transfer_global_limits(Some(json!({ "upload_limit_bps": limit })))
        .await
    {
        Ok(_) | Err(MonarrError::ModuleUnavailable(_)) => (StatusCode::OK, "Ok.").into_response(),
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn qbit_transfer_toggle_speed_limits_mode(
    State(st): State<WebAppState>,
    Extension(sessions): Extension<Arc<QbitSessionStore>>,
    headers: HeaderMap,
) -> Response {
    if !check_qbit_auth(&st.cfg, &sessions, &headers) {
        return (StatusCode::FORBIDDEN, "Forbidden").into_response();
    }
    let cur = st
        .control
        .transfer_global_limits(None)
        .await
        .ok()
        .and_then(|v| v.get("alt_speed_enabled").and_then(Value::as_bool))
        .unwrap_or(false);
    match st
        .control
        .transfer_global_limits(Some(json!({ "alt_speed_enabled": !cur })))
        .await
    {
        Ok(_) | Err(MonarrError::ModuleUnavailable(_)) => (StatusCode::OK, "Ok.").into_response(),
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn qbit_transfer_ban_peers(
    State(st): State<WebAppState>,
    Extension(sessions): Extension<Arc<QbitSessionStore>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !check_qbit_auth(&st.cfg, &sessions, &headers) {
        return (StatusCode::FORBIDDEN, "Forbidden").into_response();
    }
    let form = parse_form_map(&body);
    let peers: Vec<String> = form
        .get("peers")
        .map(String::as_str)
        .unwrap_or("")
        .split('|')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if peers.is_empty() {
        return json_err(StatusCode::BAD_REQUEST, "missing 'peers'");
    }
    match st.control.ban_transfer_peers(peers).await {
        Ok(_) | Err(MonarrError::ModuleUnavailable(_)) => (StatusCode::OK, "Ok.").into_response(),
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn qbit_app_preferences(
    State(st): State<WebAppState>,
    Extension(sessions): Extension<Arc<QbitSessionStore>>,
    Extension(overlay): Extension<Arc<QbitCompatOverlayStore>>,
    headers: HeaderMap,
) -> Response {
    if !check_qbit_auth(&st.cfg, &sessions, &headers) {
        return (StatusCode::FORBIDDEN, "Forbidden").into_response();
    }
    let cfg_val = st
        .control
        .get_redacted_config()
        .await
        .unwrap_or(Value::Null);
    let limits = st
        .control
        .transfer_global_limits(None)
        .await
        .unwrap_or(Value::Null);
    let save_path = default_save_path_from_cfg(&cfg_val);
    let listen_port = cfg_val
        .pointer("/bt_native/listen_addr")
        .and_then(Value::as_str)
        .and_then(|a| a.rsplit_once(':'))
        .and_then(|(_, p)| p.parse::<u16>().ok())
        .unwrap_or(6881);
    let max_connec_per_torrent = cfg_val
        .pointer("/bt_native/max_peers_per_torrent")
        .and_then(Value::as_u64)
        .unwrap_or(50);

    let mut prefs = json!({
        "save_path": save_path,
        "temp_path_enabled": false,
        "listen_port": listen_port,
        "dht": cfg_val.pointer("/bt_native/enable_dht_public").and_then(Value::as_bool).unwrap_or(false),
        "pex": cfg_val.pointer("/bt_native/enable_pex_public").and_then(Value::as_bool).unwrap_or(false),
        "lsd": cfg_val.pointer("/bt_native/enable_lsd_public").and_then(Value::as_bool).unwrap_or(false),
        "dl_limit": limits.get("download_limit_bps").and_then(Value::as_u64).unwrap_or(0),
        "up_limit": limits.get("upload_limit_bps").and_then(Value::as_u64).unwrap_or(0),
        "max_connec": 200,
        "max_connec_per_torrent": max_connec_per_torrent,
        "create_subfolder_enabled": true,
        "torrent_content_layout": "Original",
        "auto_tmm_enabled": false,
        "category_changed_tmm_enabled": false,
        "save_path_changed_tmm_enabled": true,
        "preallocate_all": false,
        "incomplete_files_ext": false,
        "autorun_enabled": false,
        "max_ratio_enabled": false,
        "max_ratio": -1.0,
        "max_seeding_time_enabled": false,
        "max_seeding_time": -1,
        "max_inactive_seeding_time_enabled": false,
        "max_inactive_seeding_time": -1,
        "queueing_enabled": true,
        "max_active_downloads": 3,
        "max_active_uploads": 3,
        "max_active_torrents": 5,
    });

    if let Some(obj) = prefs.as_object_mut() {
        let ov = overlay
            .preferences
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for (k, v) in ov.iter() {
            obj.insert(k.clone(), v.clone());
        }
    }

    Json(prefs).into_response()
}

async fn qbit_app_set_preferences(
    State(st): State<WebAppState>,
    Extension(sessions): Extension<Arc<QbitSessionStore>>,
    Extension(overlay): Extension<Arc<QbitCompatOverlayStore>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !check_qbit_auth(&st.cfg, &sessions, &headers) {
        return (StatusCode::FORBIDDEN, "Forbidden").into_response();
    }
    let parsed_json: Value = if let Ok(v) = serde_json::from_slice::<Value>(&body) {
        v
    } else {
        let form = parse_form_map(&body);
        let Some(raw) = form.get("json") else {
            return json_err(StatusCode::BAD_REQUEST, "missing 'json' payload");
        };
        match serde_json::from_str::<Value>(raw) {
            Ok(v) => v,
            Err(_) => return json_err(StatusCode::BAD_REQUEST, "invalid JSON preferences"),
        }
    };
    let Some(obj) = parsed_json.as_object() else {
        return json_err(StatusCode::BAD_REQUEST, "preferences must be a JSON object");
    };

    let cfg_val = st
        .control
        .get_redacted_config()
        .await
        .unwrap_or(Value::Null);
    let roots = configured_download_roots_from_value(&cfg_val);
    let mut cfg_patch = serde_json::Map::new();
    let mut bt_patch = serde_json::Map::new();
    let mut limit_patch = serde_json::Map::new();

    if let Some(sp) = obj.get("save_path").and_then(Value::as_str) {
        match validate_and_resolve_savepath(sp, &roots) {
            Ok(p) => {
                bt_patch.insert("download_dir".into(), json!(p.to_string_lossy()));
            }
            Err(msg) => return json_err(StatusCode::BAD_REQUEST, msg),
        }
    }
    if let Some(b) = obj.get("dht").and_then(Value::as_bool) {
        bt_patch.insert("enable_dht_public".into(), json!(b));
    }
    if let Some(b) = obj.get("pex").and_then(Value::as_bool) {
        bt_patch.insert("enable_pex_public".into(), json!(b));
    }
    if let Some(b) = obj.get("lsd").and_then(Value::as_bool) {
        bt_patch.insert("enable_lsd_public".into(), json!(b));
    }
    if let Some(n) = obj.get("max_connec_per_torrent").and_then(Value::as_u64) {
        bt_patch.insert("max_peers_per_torrent".into(), json!(n));
    }
    if !bt_patch.is_empty() {
        cfg_patch.insert("bt_native".into(), Value::Object(bt_patch));
        let _ = st.control.patch_config(Value::Object(cfg_patch)).await;
    }

    if let Some(dl) = obj.get("dl_limit").and_then(Value::as_u64) {
        limit_patch.insert("download_limit_bps".into(), json!(dl));
    }
    if let Some(ul) = obj.get("up_limit").and_then(Value::as_u64) {
        limit_patch.insert("upload_limit_bps".into(), json!(ul));
    }
    if !limit_patch.is_empty() {
        let _ = st
            .control
            .transfer_global_limits(Some(Value::Object(limit_patch)))
            .await;
    }

    {
        let mut guard = overlay
            .preferences
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for (k, v) in obj {
            guard.insert(k.clone(), v.clone());
        }
    }
    (StatusCode::OK, "Ok.").into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::EventBus;
    use axum::body::Body;
    use axum::http::Request;
    use chrono::Utc;
    use monarr_core::{
        ModuleDescriptor, ModuleId, SecretString, TransferBackendKind, TransferFile,
        TransferFilePriority,
    };
    use monarr_kernel::control::ControlPlane;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tower::ServiceExt;

    #[test]
    fn rfc7578_extract_boundary_and_parse_binary_and_quoted_filenames() {
        assert_eq!(
            extract_boundary("multipart/form-data; charset=utf-8; boundary=\"----B\\\"123\""),
            Some("----B\"123".to_string())
        );
        assert!(extract_boundary("application/x-www-form-urlencoded; boundary=abc").is_none());

        let boundary = "----MonarrStrictBoundary";
        let mut binary_payload = vec![0x00, 0xff, b'\r', b'\n'];
        // Embedded marker without CRLF boundary suffix must NOT split the binary torrent.
        binary_payload.extend_from_slice(format!("--{boundary}not-a-delimiter\r\n").as_bytes());
        binary_payload.extend_from_slice(b"d4:infod4:name4:teste4:testi1eee\r\n");

        let mut body = Vec::new();
        body.extend_from_slice(b"preamble ignored\r\n");
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(
            b"Content-Disposition: form-data; filename=\"My \\\"Movie\\\"; name=\\\"fake\\\".torrent\"; name=\"torrents\"\r\n",
        );
        body.extend_from_slice(b"Content-Type: application/x-bittorrent\r\n\r\n");
        body.extend_from_slice(&binary_payload);
        body.extend_from_slice(format!("\r\n--{boundary}\r\n").as_bytes());
        body.extend_from_slice(b"content-disposition: form-data; name=category\r\n\r\nmovies\r\n");
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(
            b"Content-Disposition: form-data; name=\"savepath\"\r\n\r\n/data/downloads/movies\r\n",
        );
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(b"Content-Disposition: form-data; name=\"autoTMM\"\r\n\r\ntrue\r\n");
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(
            b"Content-Disposition: form-data; name=\"contentLayout\"\r\n\r\nNoSubfolder\r\n",
        );
        body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());

        let parsed = parse_multipart_add(&body, boundary).expect("valid multipart");
        assert_eq!(parsed.torrent_files.len(), 1);
        assert_eq!(parsed.torrent_files[0], binary_payload);
        assert_eq!(parsed.category.as_deref(), Some("movies"));
        assert_eq!(
            parsed.save_path_raw.as_deref(),
            Some("/data/downloads/movies")
        );
        assert_eq!(parsed.auto_tmm, Some(true));
        assert_eq!(
            parsed.content_layout,
            Some(TransferContentLayout::NoSubfolder)
        );
    }

    #[test]
    fn rfc7578_rejects_malformed_multipart() {
        let boundary = "abc";
        let truncated = b"--abc\r\nContent-Disposition: form-data; name=\"torrents\"\r\n\r\ndata";
        assert!(parse_multipart_add(truncated, boundary).is_err());

        let missing_disp = b"--abc\r\nContent-Type: text/plain\r\n\r\ndata\r\n--abc--\r\n";
        assert!(parse_multipart_add(missing_disp, boundary).is_err());
    }

    #[test]
    fn savepath_containment_blocks_traversal_null_and_outside_roots() {
        let base = std::env::temp_dir().join(format!("monarr-qbit-test-{}", uuid::Uuid::new_v4()));
        let allowed = base.join("downloads");
        std::fs::create_dir_all(&allowed).unwrap();
        let outside = base.join("etc");
        std::fs::create_dir_all(&outside).unwrap();
        let roots = vec![allowed.clone()];

        assert!(validate_and_resolve_savepath("../etc", &roots).is_err());
        assert!(validate_and_resolve_savepath("/tmp/foo\0bar", &roots).is_err());
        assert!(validate_and_resolve_savepath(outside.to_str().unwrap(), &roots).is_err());

        let sub = allowed.join("tv");
        let ok_abs = validate_and_resolve_savepath(sub.to_str().unwrap(), &roots).unwrap();
        assert!(ok_abs.starts_with(std::fs::canonicalize(&allowed).unwrap()));

        let ok_rel = validate_and_resolve_savepath("movies/hd", &roots).unwrap();
        assert!(ok_rel.starts_with(std::fs::canonicalize(&allowed).unwrap()));

        #[cfg(unix)]
        {
            let link = allowed.join("escape_link");
            std::os::unix::fs::symlink(&outside, &link).unwrap();
            assert!(validate_and_resolve_savepath(link.to_str().unwrap(), &roots).is_err());
        }

        let _ = std::fs::remove_dir_all(&base);
    }

    struct MockQbitControl {
        root_dir: PathBuf,
        transfers: Mutex<Vec<TransferInfo>>,
        last_add: Mutex<Option<AddTransferRequest>>,
        last_delete: Mutex<Option<(String, DeletePolicy)>>,
        last_location: Mutex<Option<(String, String)>>,
        last_file_prio: Mutex<Option<(String, Vec<usize>, u8)>>,
        tunes: Mutex<Vec<(String, Value)>>,
        global_limits: Mutex<Value>,
        seq_dl: AtomicBool,
    }

    impl MockQbitControl {
        fn new(root_dir: PathBuf) -> Self {
            let hash = "0123456789abcdef0123456789abcdef01234567".to_string();
            Self {
                transfers: Mutex::new(vec![TransferInfo {
                    id: hash.clone(),
                    info_hash: hash,
                    name: "Show.S01E01".to_string(),
                    backend: TransferBackendKind::NativeBt,
                    state: TransferState::Seeding,
                    is_private: true,
                    tracker_domain: Some("tracker.example.org".to_string()),
                    tracker_status: Some("working".to_string()),
                    category: Some("tv".to_string()),
                    tags: vec!["hd".to_string()],
                    save_path: root_dir.join("tv"),
                    total_bytes: 1_000_000,
                    downloaded_bytes: 1_000_000,
                    uploaded_bytes: 2_500_000,
                    download_rate_bps: 0,
                    upload_rate_bps: 50_000,
                    progress: 1.0,
                    ratio: 2.5,
                    seed_time_secs: 3600,
                    added_at: Utc::now(),
                    completed_at: Some(Utc::now()),
                    files: vec![TransferFile {
                        path: root_dir.join("tv/Show.S01E01.mkv"),
                        size_bytes: 1_000_000,
                        progress: 1.0,
                        priority: TransferFilePriority::Normal,
                        ..Default::default()
                    }],
                    last_activity_at: Some(Utc::now()),
                    ratio_limit: Some(2.0),
                    seeding_time_limit_mins: Some(1440),
                    inactive_seeding_time_limit_mins: Some(-1),
                    client_state: Some("uploading".to_string()),
                }]),
                root_dir,
                last_add: Mutex::new(None),
                last_delete: Mutex::new(None),
                last_location: Mutex::new(None),
                last_file_prio: Mutex::new(None),
                tunes: Mutex::new(Vec::new()),
                global_limits: Mutex::new(json!({
                    "download_limit_bps": 102400,
                    "upload_limit_bps": 51200,
                    "alt_speed_enabled": false,
                })),
                seq_dl: AtomicBool::new(false),
            }
        }
    }

    #[async_trait]
    impl ControlPlane for MockQbitControl {
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({ "ok": true }))
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            vec![]
        }
        async fn toggle_module(&self, _id: ModuleId, _enabled: bool) -> Result<ModuleDescriptor> {
            Err(MonarrError::Policy("unused".into()))
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(json!({
                "storage": { "download_roots": [self.root_dir] },
                "bt_native": { "download_dir": self.root_dir, "enable_dht_public": false },
            }))
        }
        async fn patch_config(&self, _patch: Value) -> Result<Value> {
            Ok(json!({ "ok": true }))
        }
        async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
            Ok(self.transfers.lock().unwrap().clone())
        }
        async fn add_transfer(&self, req: AddTransferRequest) -> Result<TransferInfo> {
            *self.last_add.lock().unwrap() = Some(req);
            Ok(self.transfers.lock().unwrap()[0].clone())
        }
        async fn control_transfer(
            &self,
            info_hash: &str,
            action: TransferAction,
            policy: DeletePolicy,
        ) -> Result<()> {
            if action == TransferAction::Remove {
                *self.last_delete.lock().unwrap() = Some((info_hash.to_string(), policy));
                self.transfers
                    .lock()
                    .unwrap()
                    .retain(|t| t.info_hash != info_hash);
            }
            Ok(())
        }
        async fn inspect_transfer(&self, info_hash: &str) -> Result<Value> {
            let list = self.transfers.lock().unwrap();
            let t = list
                .iter()
                .find(|t| t.info_hash.eq_ignore_ascii_case(info_hash))
                .ok_or_else(|| MonarrError::NotFound("not found".into()))?;
            Ok(json!({
                "info": t,
                "trackers": [{ "url": "https://tracker.example.org/announce?passkey=secret", "status": "working" }],
                "peers": [{ "ip": "10.0.0.2", "port": 51413, "client": "qBittorrent/5.0" }],
                "download_limit_bps": -1,
                "upload_limit_bps": -1,
                "sequential_download": self.seq_dl.load(Ordering::SeqCst),
                "first_last_piece_prio": false,
            }))
        }
        async fn tune_transfer(&self, info_hash: &str, patch: Value) -> Result<Value> {
            if let Some(b) = patch.get("sequential_download").and_then(Value::as_bool) {
                self.seq_dl.store(b, Ordering::SeqCst);
            }
            self.tunes
                .lock()
                .unwrap()
                .push((info_hash.to_string(), patch));
            Ok(json!({ "ok": true }))
        }
        async fn set_transfer_location(&self, info_hash: &str, path: &str) -> Result<Value> {
            *self.last_location.lock().unwrap() = Some((info_hash.to_string(), path.to_string()));
            Ok(json!({ "ok": true }))
        }
        async fn set_transfer_file_priority(
            &self,
            info_hash: &str,
            file_ids: Vec<usize>,
            priority: u8,
        ) -> Result<Value> {
            *self.last_file_prio.lock().unwrap() =
                Some((info_hash.to_string(), file_ids, priority));
            Ok(json!({ "ok": true }))
        }
        async fn transfer_global_limits(&self, update: Option<Value>) -> Result<Value> {
            if let Some(u) = update {
                let mut g = self.global_limits.lock().unwrap();
                if let Some(dl) = u.get("download_limit_bps") {
                    g["download_limit_bps"] = dl.clone();
                }
                if let Some(ul) = u.get("upload_limit_bps") {
                    g["upload_limit_bps"] = ul.clone();
                }
                if let Some(alt) = u.get("alt_speed_enabled") {
                    g["alt_speed_enabled"] = alt.clone();
                }
            }
            Ok(self.global_limits.lock().unwrap().clone())
        }
    }

    /// `(hash, old_path, new_path, is_folder)` rename calls recorded by the mock.
    type RenameLog = Arc<Mutex<Vec<(String, String, String, bool)>>>;

    struct MockQbitBridge {
        reannounced: Arc<Mutex<Vec<String>>>,
        renamed: RenameLog,
        cats: Mutex<Vec<QbitCategoryDto>>,
        tags: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl QbitCompatBridge for MockQbitBridge {
        async fn export_torrent(&self, _info_hash: &str) -> Result<Vec<u8>> {
            Ok(b"d4:infod4:name4:teste4:testi1ee".to_vec())
        }
        async fn reannounce_transfer(&self, info_hash: &str) -> Result<()> {
            self.reannounced.lock().unwrap().push(info_hash.to_string());
            Ok(())
        }
        async fn piece_states(&self, _info_hash: &str) -> Result<Vec<u8>> {
            Ok(vec![2, 1, 0])
        }
        async fn list_categories(&self) -> Result<Vec<QbitCategoryDto>> {
            Ok(self.cats.lock().unwrap().clone())
        }
        async fn upsert_category(&self, category: QbitCategoryDto) -> Result<()> {
            let mut guard = self.cats.lock().unwrap();
            guard.retain(|c| c.name != category.name);
            guard.push(category);
            Ok(())
        }
        async fn remove_categories(&self, names: Vec<String>) -> Result<()> {
            self.cats
                .lock()
                .unwrap()
                .retain(|c| !names.contains(&c.name));
            Ok(())
        }
        async fn list_tags(&self) -> Result<Vec<String>> {
            Ok(self.tags.lock().unwrap().clone())
        }
        async fn create_tags(&self, tags: Vec<String>) -> Result<()> {
            let mut guard = self.tags.lock().unwrap();
            for t in tags {
                if !guard.contains(&t) {
                    guard.push(t);
                }
            }
            Ok(())
        }
        async fn delete_tags(&self, tags: Vec<String>) -> Result<()> {
            self.tags.lock().unwrap().retain(|t| !tags.contains(t));
            Ok(())
        }
        async fn set_queue_priority(&self, _hashes: Vec<String>, _op: QbitQueueOp) -> Result<()> {
            Ok(())
        }
        async fn rename_file(&self, info_hash: &str, old_path: &str, new_path: &str) -> Result<()> {
            self.renamed.lock().unwrap().push((
                info_hash.to_string(),
                old_path.to_string(),
                new_path.to_string(),
                false,
            ));
            Ok(())
        }
        async fn rename_folder(
            &self,
            info_hash: &str,
            old_path: &str,
            new_path: &str,
        ) -> Result<()> {
            self.renamed.lock().unwrap().push((
                info_hash.to_string(),
                old_path.to_string(),
                new_path.to_string(),
                true,
            ));
            Ok(())
        }
    }

    fn build_test_app(
        ctrl: Arc<MockQbitControl>,
        bridge: Option<Arc<dyn QbitCompatBridge>>,
    ) -> Router {
        let state = WebAppState {
            cfg: WebConfig {
                auth_token: Some(SecretString::new("secret-pw")),
                enable_qbit_compat: true,
                ..Default::default()
            },
            control: ctrl,
            mcp: None,
            events: EventBus::default(),
        };
        router_with_bridge(bridge)
            .layer(Extension(Arc::new(WebReadCache::new())))
            .with_state(state)
    }

    #[tokio::test]
    async fn qbit_compat_full_v5_api_and_delta_sync_and_safety_gates() {
        let base = std::env::temp_dir().join(format!("monarr-qbit-api-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&base).unwrap();
        let ctrl = Arc::new(MockQbitControl::new(base.clone()));
        let reannounced = Arc::new(Mutex::new(Vec::new()));
        let renamed = Arc::new(Mutex::new(Vec::new()));
        let bridge = Arc::new(MockQbitBridge {
            reannounced: Arc::clone(&reannounced),
            renamed: Arc::clone(&renamed),
            cats: Mutex::new(Vec::new()),
            tags: Mutex::new(Vec::new()),
        });
        let app = build_test_app(Arc::clone(&ctrl), Some(bridge));

        // 1. Login -> SID cookie works; logout revokes SID.
        let login_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v2/auth/login")
                    .body(Body::from("username=admin&password=secret-pw"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(login_res.status(), StatusCode::OK);
        let set_cookie = login_res
            .headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        let sid_cookie = set_cookie.split(';').next().unwrap().to_string();

        let webapi = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v2/app/webapiVersion")
                    .header(header::COOKIE, &sid_cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(webapi.status(), StatusCode::OK);
        let webapi_bytes = axum::body::to_bytes(webapi.into_body(), 1024)
            .await
            .unwrap();
        assert_eq!(&webapi_bytes[..], b"2.11.2");

        // 2. Delta sync maindata: rid=0 gives full_update=true, subsequent rid=1 gives diff, and removal yields torrents_removed.
        let md0 = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v2/sync/maindata?rid=0")
                    .header(header::COOKIE, &sid_cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let md0_json: Value =
            serde_json::from_slice(&axum::body::to_bytes(md0.into_body(), 64_000).await.unwrap())
                .unwrap();
        assert_eq!(md0_json["full_update"], true);
        let rid1 = md0_json["rid"].as_u64().unwrap();
        assert!(md0_json["torrents"]["0123456789abcdef0123456789abcdef01234567"].is_object());

        let md1 = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/api/v2/sync/maindata?rid={rid1}"))
                    .header(header::COOKIE, &sid_cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let md1_json: Value =
            serde_json::from_slice(&axum::body::to_bytes(md1.into_body(), 64_000).await.unwrap())
                .unwrap();
        assert_eq!(md1_json["full_update"], false);
        assert!(md1_json.get("torrents").is_none());

        // 3. Add with autoTMM, contentLayout, stopped, ratioLimit, seedingTimeLimit, sequentialDownload.
        let add_body = url::form_urlencoded::Serializer::new(String::new())
            .append_pair(
                "urls",
                "magnet:?xt=urn:btih:abcdef0123456789abcdef0123456789abcdef01",
            )
            .append_pair("stopped", "true")
            .append_pair("autoTMM", "true")
            .append_pair("contentLayout", "Subfolder")
            .append_pair("ratioLimit", "1.5")
            .append_pair("seedingTimeLimit", "720")
            .append_pair("sequentialDownload", "true")
            .finish();
        let add_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v2/torrents/add")
                    .header(header::COOKIE, &sid_cookie)
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(add_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(add_res.status(), StatusCode::OK);
        let added = ctrl.last_add.lock().unwrap().take().unwrap();
        assert!(added.paused);
        assert_eq!(added.auto_tmm, Some(true));
        assert_eq!(added.content_layout, Some(TransferContentLayout::Subfolder));
        assert_eq!(added.ratio_limit, Some(1.5));
        assert_eq!(added.seeding_time_limit_mins, Some(720));
        assert!(ctrl.seq_dl.load(Ordering::SeqCst));

        // 4. filePrio, pieceStates, export, reannounce, renameFile, setShareLimits, categories & tags CRUD.
        let prio_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v2/torrents/filePrio")
                    .header(header::COOKIE, &sid_cookie)
                    .body(Body::from(
                        "hash=0123456789abcdef0123456789abcdef01234567&id=0|1&priority=0",
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(prio_res.status(), StatusCode::OK);
        assert_eq!(ctrl.last_file_prio.lock().unwrap().as_ref().unwrap().2, 0);

        let states_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v2/torrents/pieceStates?hash=0123456789abcdef0123456789abcdef01234567")
                    .header(header::COOKIE, &sid_cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(states_res.status(), StatusCode::OK);
        let states_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(states_res.into_body(), 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(states_json, json!([2, 1, 0]));

        let export_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v2/torrents/export?hash=0123456789abcdef0123456789abcdef01234567")
                    .header(header::COOKIE, &sid_cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(export_res.status(), StatusCode::OK);
        assert_eq!(
            axum::body::to_bytes(export_res.into_body(), 1024)
                .await
                .unwrap(),
            &b"d4:infod4:name4:teste4:testi1ee"[..]
        );

        let reann_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v2/torrents/reannounce")
                    .header(header::COOKIE, &sid_cookie)
                    .body(Body::from(
                        "hashes=0123456789abcdef0123456789abcdef01234567",
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(reann_res.status(), StatusCode::OK);
        assert_eq!(reannounced.lock().unwrap().len(), 1);

        let ren_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v2/torrents/renameFile")
                    .header(header::COOKIE, &sid_cookie)
                    .body(Body::from(
                        "hash=0123456789abcdef0123456789abcdef01234567&oldPath=a.mkv&newPath=b.mkv",
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ren_res.status(), StatusCode::OK);
        assert_eq!(renamed.lock().unwrap().len(), 1);

        let seq_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v2/torrents/toggleSequentialDownload")
                    .header(header::COOKIE, &sid_cookie)
                    .body(Body::from("hashes=all"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(seq_res.status(), StatusCode::OK);
        assert!(!ctrl.seq_dl.load(Ordering::SeqCst));

        let share_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v2/torrents/setShareLimits")
                    .header(header::COOKIE, &sid_cookie)
                    .body(Body::from(
                        "hashes=all&ratioLimit=2.5&seedingTimeLimit=1440&inactiveSeedingTimeLimit=60",
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(share_res.status(), StatusCode::OK);

        // setLocation rejects traversal / outside root and accepts contained subdir.
        let bad_loc = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v2/torrents/setLocation")
                    .header(header::COOKIE, &sid_cookie)
                    .body(Body::from("hashes=all&location=/etc/escape"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_loc.status(), StatusCode::BAD_REQUEST);

        let good_loc = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v2/torrents/setLocation")
                    .header(header::COOKIE, &sid_cookie)
                    .body(Body::from("hashes=all&location=moved"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(good_loc.status(), StatusCode::OK);
        assert!(ctrl.last_location.lock().unwrap().is_some());

        // Category create + list.
        let cat_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v2/torrents/createCategory")
                    .header(header::COOKIE, &sid_cookie)
                    .body(Body::from("category=anime&savePath=anime"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cat_res.status(), StatusCode::OK);
        let cats_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v2/torrents/categories")
                    .header(header::COOKIE, &sid_cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let cats_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(cats_res.into_body(), 4096)
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(cats_json["anime"]["savePath"].is_string());

        // Delete with deleteFiles=true maps strictly to SafeHardlink & updates maindata delta.
        let del_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v2/torrents/delete")
                    .header(header::COOKIE, &sid_cookie)
                    .body(Body::from("hashes=all&deleteFiles=true"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(del_res.status(), StatusCode::OK);
        assert_eq!(
            ctrl.last_delete.lock().unwrap().as_ref().unwrap().1,
            DeletePolicy::SafeHardlink
        );

        let rid2 = md1_json["rid"].as_u64().unwrap();
        let md2 = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/api/v2/sync/maindata?rid={rid2}"))
                    .header(header::COOKIE, &sid_cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let md2_json: Value =
            serde_json::from_slice(&axum::body::to_bytes(md2.into_body(), 64_000).await.unwrap())
                .unwrap();
        assert_eq!(
            md2_json["torrents_removed"],
            json!(["0123456789abcdef0123456789abcdef01234567"])
        );

        // Logout invalidates SID.
        let logout_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v2/auth/logout")
                    .header(header::COOKIE, &sid_cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(logout_res.status(), StatusCode::OK);
        let post_logout = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v2/app/version")
                    .header(header::COOKIE, &sid_cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(post_logout.status(), StatusCode::FORBIDDEN);

        let _ = std::fs::remove_dir_all(&base);
    }
}
