use crate::{check_auth, err_status, json_err, WebAppState};
use axum::body::Bytes;
use axum::extract::{Extension, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use monarr_core::config::WebConfig;
use monarr_core::{
    AddTransferRequest, DeletePolicy, TransferAction, TransferInfo, TransferSource, TransferState,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const MAX_QBIT_SESSIONS: usize = 256;
const QBIT_SESSION_TTL: Duration = Duration::from_secs(12 * 3600);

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
}

#[derive(Debug, Deserialize)]
struct QbitInfoQuery {
    category: Option<String>,
    tag: Option<String>,
    hashes: Option<String>,
    filter: Option<String>,
}

pub fn router() -> Router<WebAppState> {
    let sessions = Arc::new(QbitSessionStore::new());
    Router::new()
        .route("/api/v2/auth/login", post(qbit_login))
        .route("/api/v2/app/version", get(qbit_app_version))
        .route("/api/v2/app/webapiVersion", get(qbit_webapi_version))
        .route("/api/v2/torrents/info", get(qbit_torrents_info))
        .route("/api/v2/torrents/add", post(qbit_torrents_add))
        .route("/api/v2/torrents/pause", post(qbit_torrents_pause))
        .route("/api/v2/torrents/stop", post(qbit_torrents_pause))
        .route("/api/v2/torrents/resume", post(qbit_torrents_resume))
        .route("/api/v2/torrents/start", post(qbit_torrents_resume))
        .route("/api/v2/torrents/recheck", post(qbit_torrents_recheck))
        .route("/api/v2/torrents/delete", post(qbit_torrents_delete))
        .layer(Extension(sessions))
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
    let Some(cookie_hdr) = headers.get(header::COOKIE).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    for pair in cookie_hdr.split(';') {
        if let Some((k, v)) = pair.trim().split_once('=') {
            if k.trim() == "SID" && sessions.validate(v.trim()) {
                return true;
            }
        }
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
    (StatusCode::OK, "2.9.3").into_response()
}

fn map_qbit_state(state: TransferState) -> &'static str {
    match state {
        TransferState::Downloading => "downloading",
        TransferState::Seeding | TransferState::Completed => "uploading",
        TransferState::Paused => "pausedUP",
        TransferState::Checking => "checkingDL",
        TransferState::Queued => "queuedDL",
        TransferState::Error => "error",
    }
}

fn to_qbit_torrent_json(t: TransferInfo) -> Value {
    json!({
        "hash": t.info_hash,
        "name": t.name,
        "state": map_qbit_state(t.state),
        "category": t.category.unwrap_or_default(),
        "tags": t.tags.join(", "),
        "save_path": t.save_path.to_string_lossy().to_string(),
        "size": t.total_bytes,
        "downloaded": t.downloaded_bytes,
        "uploaded": t.uploaded_bytes,
        "dlspeed": t.download_rate_bps,
        "upspeed": t.upload_rate_bps,
        "progress": t.progress,
        "ratio": t.ratio,
        "seeding_time": t.seed_time_secs,
        "added_on": t.added_at.timestamp(),
        "completion_on": t.completed_at.map(|d| d.timestamp()).unwrap_or(-1),
        "tracker": t.tracker_domain.map(|d| format!("https://{d}/announce")).unwrap_or_default(),
    })
}

async fn qbit_torrents_info(
    State(st): State<WebAppState>,
    Extension(sessions): Extension<Arc<QbitSessionStore>>,
    headers: HeaderMap,
    Query(q): Query<QbitInfoQuery>,
) -> Response {
    if !check_qbit_auth(&st.cfg, &sessions, &headers) {
        return (StatusCode::FORBIDDEN, "Forbidden").into_response();
    }
    let mut list = match st.control.list_transfers().await {
        Ok(v) => v,
        Err(e) => return json_err(err_status(&e), e.to_string()),
    };

    if let Some(ref cat) = q.category {
        if !cat.is_empty() {
            list.retain(|t| {
                t.category
                    .as_deref()
                    .map(|c| c.eq_ignore_ascii_case(cat))
                    .unwrap_or(false)
            });
        }
    }
    if let Some(ref tag) = q.tag {
        if !tag.is_empty() {
            list.retain(|t| t.tags.iter().any(|tg| tg.eq_ignore_ascii_case(tag)));
        }
    }
    if let Some(ref hashes) = q.hashes {
        let wanted: Vec<String> = hashes
            .split('|')
            .map(|h| h.trim().to_ascii_lowercase())
            .filter(|h| !h.is_empty())
            .collect();
        if !wanted.is_empty() {
            list.retain(|t| wanted.contains(&t.info_hash.to_ascii_lowercase()));
        }
    }
    if let Some(ref flt) = q.filter {
        match flt.to_ascii_lowercase().as_str() {
            "downloading" => list.retain(|t| t.state == TransferState::Downloading),
            "seeding" => list.retain(|t| t.state == TransferState::Seeding),
            "paused" | "stopped" => list.retain(|t| t.state == TransferState::Paused),
            "completed" => list.retain(|t| t.progress >= 1.0),
            "errored" => list.retain(|t| t.state == TransferState::Error),
            _ => {}
        }
    }

    let out: Vec<Value> = list.into_iter().map(to_qbit_torrent_json).collect();
    Json(Value::Array(out)).into_response()
}

#[derive(Default)]
struct ParsedAddPayload {
    torrent_files: Vec<Vec<u8>>,
    urls: Vec<String>,
    category: Option<String>,
    save_path: Option<PathBuf>,
    tags: Vec<String>,
    paused: bool,
    skip_hash_check: bool,
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn extract_boundary(content_type: &str) -> Option<String> {
    for part in content_type.split(';') {
        let trimmed = part.trim();
        if let Some(val) = trimmed.strip_prefix("boundary=") {
            return Some(val.trim_matches('"').to_string());
        }
    }
    None
}

fn parse_multipart_add(body: &[u8], boundary: &str) -> ParsedAddPayload {
    let mut parsed = ParsedAddPayload::default();
    let delim = format!("--{boundary}");
    let delim_bytes = delim.as_bytes();
    let mut pos = 0usize;

    while let Some(rel) = find_subslice(&body[pos..], delim_bytes) {
        let part_start = pos + rel + delim_bytes.len();
        if part_start >= body.len() {
            break;
        }
        if body[part_start..].starts_with(b"--") {
            break;
        }
        let body_start = if body[part_start..].starts_with(b"\r\n") {
            part_start + 2
        } else if body[part_start..].starts_with(b"\n") {
            part_start + 1
        } else {
            part_start
        };
        let next_rel = find_subslice(&body[body_start..], delim_bytes);
        let raw_end = match next_rel {
            Some(n) => body_start + n,
            None => body.len(),
        };
        let part = &body[body_start..raw_end];
        let (hdr_bytes, data_bytes) = if let Some(idx) = find_subslice(part, b"\r\n\r\n") {
            (&part[..idx], &part[idx + 4..])
        } else if let Some(idx) = find_subslice(part, b"\n\n") {
            (&part[..idx], &part[idx + 2..])
        } else {
            pos = raw_end;
            continue;
        };

        let trimmed_data = data_bytes
            .strip_suffix(b"\r\n")
            .or_else(|| data_bytes.strip_suffix(b"\n"))
            .unwrap_or(data_bytes);
        let hdr_str = String::from_utf8_lossy(hdr_bytes);
        let name = hdr_str
            .split("name=\"")
            .nth(1)
            .and_then(|s| s.split('"').next())
            .unwrap_or("");

        match name {
            "torrents" => {
                if !trimmed_data.is_empty() {
                    parsed.torrent_files.push(trimmed_data.to_vec());
                }
            }
            "urls" => {
                let s = String::from_utf8_lossy(trimmed_data);
                for u in s.lines().map(str::trim).filter(|u| !u.is_empty()) {
                    parsed.urls.push(u.to_string());
                }
            }
            "category" => {
                let s = String::from_utf8_lossy(trimmed_data).trim().to_string();
                if !s.is_empty() {
                    parsed.category = Some(s);
                }
            }
            "savepath" => {
                let s = String::from_utf8_lossy(trimmed_data).trim().to_string();
                if !s.is_empty() {
                    parsed.save_path = Some(PathBuf::from(s));
                }
            }
            "tags" => {
                let s = String::from_utf8_lossy(trimmed_data);
                parsed.tags.extend(
                    s.split(',')
                        .map(|t| t.trim().to_string())
                        .filter(|t| !t.is_empty()),
                );
            }
            "paused" | "stopped" => {
                let s = String::from_utf8_lossy(trimmed_data)
                    .trim()
                    .to_ascii_lowercase();
                if s == "true" || s == "1" {
                    parsed.paused = true;
                }
            }
            "skip_checking" => {
                let s = String::from_utf8_lossy(trimmed_data)
                    .trim()
                    .to_ascii_lowercase();
                if s == "true" || s == "1" {
                    parsed.skip_hash_check = true;
                }
            }
            _ => {}
        }

        pos = raw_end;
    }

    parsed
}

fn parse_urlencoded_add(body: &[u8]) -> ParsedAddPayload {
    let mut parsed = ParsedAddPayload::default();
    for (k, v) in url::form_urlencoded::parse(body) {
        match k.as_ref() {
            "urls" => {
                for u in v.lines().map(str::trim).filter(|u| !u.is_empty()) {
                    parsed.urls.push(u.to_string());
                }
            }
            "category" if !v.trim().is_empty() => {
                parsed.category = Some(v.trim().to_string());
            }
            "savepath" if !v.trim().is_empty() => {
                parsed.save_path = Some(PathBuf::from(v.trim()));
            }
            "tags" => {
                parsed.tags.extend(
                    v.split(',')
                        .map(|t| t.trim().to_string())
                        .filter(|t| !t.is_empty()),
                );
            }
            "paused" | "stopped" if v.eq_ignore_ascii_case("true") || v == "1" => {
                parsed.paused = true;
            }
            "skip_checking" if v.eq_ignore_ascii_case("true") || v == "1" => {
                parsed.skip_hash_check = true;
            }
            _ => {}
        }
    }
    parsed
}

async fn qbit_torrents_add(
    State(st): State<WebAppState>,
    Extension(sessions): Extension<Arc<QbitSessionStore>>,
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

    let parsed = if let Some(boundary) = extract_boundary(content_type) {
        parse_multipart_add(&body, &boundary)
    } else {
        parse_urlencoded_add(&body)
    };

    if parsed.torrent_files.is_empty() && parsed.urls.is_empty() {
        return (StatusCode::BAD_REQUEST, "No torrents or urls provided").into_response();
    }

    for raw in parsed.torrent_files {
        if let Err(e) = st
            .control
            .add_transfer(AddTransferRequest {
                source: TransferSource::TorrentBytes(raw),
                save_path: parsed.save_path.clone(),
                category: parsed.category.clone(),
                tags: parsed.tags.clone(),
                paused: parsed.paused,
                skip_hash_check: parsed.skip_hash_check,
                preferred_backend: None,
                tracker_hint: None,
            })
            .await
        {
            return json_err(err_status(&e), e.to_string());
        }
    }

    for url in parsed.urls {
        if let Err(e) = st
            .control
            .add_transfer(AddTransferRequest {
                source: TransferSource::Magnet(url),
                save_path: parsed.save_path.clone(),
                category: parsed.category.clone(),
                tags: parsed.tags.clone(),
                paused: parsed.paused,
                skip_hash_check: parsed.skip_hash_check,
                preferred_backend: None,
                tracker_hint: None,
            })
            .await
        {
            return json_err(err_status(&e), e.to_string());
        }
    }

    (StatusCode::OK, "Ok.").into_response()
}

fn parse_hashes_and_delete_flag(body: &[u8]) -> (Vec<String>, bool) {
    let mut hashes = Vec::new();
    let mut delete_files = false;
    for (k, v) in url::form_urlencoded::parse(body) {
        if k == "hashes" {
            hashes.extend(
                v.split('|')
                    .map(|h| h.trim().to_string())
                    .filter(|h| !h.is_empty()),
            );
        } else if k == "deleteFiles" && (v.eq_ignore_ascii_case("true") || v == "1") {
            delete_files = true;
        }
    }
    (hashes, delete_files)
}

async fn apply_qbit_control(
    st: &WebAppState,
    sessions: &QbitSessionStore,
    headers: &HeaderMap,
    body: &[u8],
    action: TransferAction,
) -> Response {
    if !check_qbit_auth(&st.cfg, sessions, headers) {
        return (StatusCode::FORBIDDEN, "Forbidden").into_response();
    }
    let (hashes, delete_files) = parse_hashes_and_delete_flag(body);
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
    (StatusCode::OK, "Ok.").into_response()
}

async fn qbit_torrents_pause(
    State(st): State<WebAppState>,
    Extension(sessions): Extension<Arc<QbitSessionStore>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    apply_qbit_control(&st, &sessions, &headers, &body, TransferAction::Pause).await
}

async fn qbit_torrents_resume(
    State(st): State<WebAppState>,
    Extension(sessions): Extension<Arc<QbitSessionStore>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    apply_qbit_control(&st, &sessions, &headers, &body, TransferAction::Resume).await
}

async fn qbit_torrents_recheck(
    State(st): State<WebAppState>,
    Extension(sessions): Extension<Arc<QbitSessionStore>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    apply_qbit_control(&st, &sessions, &headers, &body, TransferAction::Recheck).await
}

async fn qbit_torrents_delete(
    State(st): State<WebAppState>,
    Extension(sessions): Extension<Arc<QbitSessionStore>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    apply_qbit_control(&st, &sessions, &headers, &body, TransferAction::Remove).await
}
