use crate::{check_auth, err_status, json_err, WebAppState, WebReadCache};
use axum::body::Bytes;
use axum::extract::{Extension, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use monarr_core::config::{MonarrConfig, WebConfig};
use monarr_core::{
    redact_url_secrets, AddTransferRequest, DeletePolicy, MonarrError, TransferAction,
    TransferInfo, TransferSource, TransferState,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Component, Path, PathBuf};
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

#[derive(Debug, Deserialize)]
struct QbitHashQuery {
    hash: Option<String>,
}

#[derive(Debug, Deserialize)]
struct QbitMaindataQuery {
    rid: Option<u64>,
}

pub fn router() -> Router<WebAppState> {
    let sessions = Arc::new(QbitSessionStore::new());
    Router::new()
        .route("/api/v2/auth/login", post(qbit_login))
        .route("/api/v2/app/version", get(qbit_app_version))
        .route("/api/v2/app/webapiVersion", get(qbit_webapi_version))
        .route("/api/v2/app/preferences", get(qbit_app_preferences))
        .route("/api/v2/sync/maindata", get(qbit_sync_maindata))
        .route("/api/v2/torrents/info", get(qbit_torrents_info))
        .route("/api/v2/torrents/files", get(qbit_torrents_files))
        .route("/api/v2/torrents/trackers", get(qbit_torrents_trackers))
        .route("/api/v2/torrents/properties", get(qbit_torrents_properties))
        .route("/api/v2/torrents/add", post(qbit_torrents_add))
        .route("/api/v2/torrents/pause", post(qbit_torrents_pause))
        .route("/api/v2/torrents/stop", post(qbit_torrents_pause))
        .route("/api/v2/torrents/resume", post(qbit_torrents_resume))
        .route("/api/v2/torrents/start", post(qbit_torrents_resume))
        .route("/api/v2/torrents/recheck", post(qbit_torrents_recheck))
        .route("/api/v2/torrents/delete", post(qbit_torrents_delete))
        .route("/api/v2/torrents/setCategory", post(qbit_torrents_set_category))
        .route("/api/v2/torrents/addTags", post(qbit_torrents_add_tags))
        .route("/api/v2/torrents/removeTags", post(qbit_torrents_remove_tags))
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
        TransferState::FetchingMetadata => "metaDL",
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

    let out: Vec<Value> = cached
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
                    "seeding" if t.state != TransferState::Seeding => return false,
                    "paused" | "stopped" if t.state != TransferState::Paused => return false,
                    "completed" if t.progress < 1.0 => return false,
                    "errored" if t.state != TransferState::Error => return false,
                    _ => {}
                }
            }
            true
        })
        .cloned()
        .map(to_qbit_torrent_json)
        .collect();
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
fn parse_multipart_add(body: &[u8], boundary: &str) -> std::result::Result<ParsedAddPayload, String> {
    if boundary.is_empty() || boundary.contains(['\r', '\n', '\0']) {
        return Err("invalid multipart boundary".into());
    }
    let marker = format!("--{boundary}");
    let marker_bytes = marker.as_bytes();

    // Locate initial boundary at offset 0 or preceded by CRLF / LF (preamble).
    let mut cursor = {
        let mut found = None;
        if body.starts_with(marker_bytes) {
            if let Some(kind) = classify_boundary_tail(&body[marker_bytes.len()..], marker_bytes.len()) {
                found = Some(kind);
            }
        }
        if found.is_none() {
            let mut search_from = 0usize;
            while let Some(rel) = find_subslice(&body[search_from..], marker_bytes) {
                let abs = search_from + rel;
                let line_start_ok = abs == 0
                    || body[..abs].ends_with(b"\r\n")
                    || body[..abs].ends_with(b"\n");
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
        let name = parse_content_disposition_name(hdr_bytes)
            .ok_or_else(|| "multipart part missing Content-Disposition form-data name".to_string())?;

        // Find the next valid delimiter: (\r\n | \n) followed by --boundary and (LWS* CRLF | --).
        let mut search_from = data_start;
        let mut next_match: Option<(usize, BoundaryKind)> = None;
        while let Some(rel) = find_subslice(&body[search_from..], marker_bytes) {
            let marker_abs = search_from + rel;
            let pre_len = if marker_abs >= data_start + 2 && &body[marker_abs - 2..marker_abs] == b"\r\n" {
                Some(2usize)
            } else if marker_abs >= data_start + 1 && body[marker_abs - 1] == b'\n' {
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

        let (part_end, kind) =
            next_match.ok_or_else(|| "unterminated multipart part (missing boundary)".to_string())?;
        let part_data = &body[data_start..part_end];

        match name.as_str() {
            "torrents" | "torrent" => {
                if !part_data.is_empty() {
                    parsed.torrent_files.push(part_data.to_vec());
                }
            }
            "urls" => {
                let s = String::from_utf8_lossy(part_data);
                for u in s.lines().map(str::trim).filter(|u| !u.is_empty()) {
                    parsed.urls.push(u.to_string());
                }
            }
            "category" => {
                let s = String::from_utf8_lossy(part_data).trim().to_string();
                if !s.is_empty() {
                    parsed.category = Some(s);
                }
            }
            "savepath" => {
                let s = String::from_utf8_lossy(part_data).trim().to_string();
                if !s.is_empty() {
                    parsed.save_path_raw = Some(s);
                }
            }
            "tags" => {
                let s = String::from_utf8_lossy(part_data);
                parsed.tags.extend(
                    s.split(',')
                        .map(|t| t.trim().to_string())
                        .filter(|t| !t.is_empty()),
                );
            }
            "paused" | "stopped" => {
                let s = String::from_utf8_lossy(part_data).trim().to_ascii_lowercase();
                if s == "true" || s == "1" {
                    parsed.paused = true;
                }
            }
            "skip_checking" => {
                let s = String::from_utf8_lossy(part_data).trim().to_ascii_lowercase();
                if s == "true" || s == "1" {
                    parsed.skip_hash_check = true;
                }
            }
            _ => {}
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
                parsed.save_path_raw = Some(v.trim().to_string());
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

fn lexical_normalize(path: &Path) -> std::result::Result<PathBuf, &'static str> {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => return Err("savepath must not contain '..' traversal segments"),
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
        if resolved_roots.iter().any(|root| candidate.starts_with(root)) {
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
    if resolved_roots.iter().any(|root| candidate.starts_with(root)) {
        Ok(candidate)
    } else {
        Err("savepath is outside configured download directories")
    }
}

async fn qbit_torrents_add(
    State(st): State<WebAppState>,
    Extension(sessions): Extension<Arc<QbitSessionStore>>,
    Extension(cache): Extension<Arc<WebReadCache>>,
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

    let validated_save_path = if let Some(ref raw_save) = parsed.save_path_raw {
        let cfg_val = st.control.get_redacted_config().await.unwrap_or(Value::Null);
        let roots = configured_download_roots_from_value(&cfg_val);
        match validate_and_resolve_savepath(raw_save, &roots) {
            Ok(p) => Some(p),
            Err(msg) => return json_err(StatusCode::BAD_REQUEST, msg),
        }
    } else {
        None
    };

    for raw in parsed.torrent_files {
        if let Err(e) = st
            .control
            .add_transfer(AddTransferRequest {
                source: TransferSource::TorrentBytes(raw),
                save_path: validated_save_path.clone(),
                category: parsed.category.clone(),
                tags: parsed.tags.clone(),
                paused: parsed.paused,
                skip_hash_check: parsed.skip_hash_check,
                preferred_backend: None,
                tracker_hint: None,
                auto_tmm: None,
                content_layout: None,
                preferred_backend_name: None,
                initial_file_priorities: None,
                ratio_limit: None,
                seeding_time_limit_mins: None,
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
                save_path: validated_save_path.clone(),
                category: parsed.category.clone(),
                tags: parsed.tags.clone(),
                paused: parsed.paused,
                skip_hash_check: parsed.skip_hash_check,
                preferred_backend: None,
                tracker_hint: None,
                auto_tmm: None,
                content_layout: None,
                preferred_backend_name: None,
                initial_file_priorities: None,
                ratio_limit: None,
                seeding_time_limit_mins: None,
            })
            .await
        {
            return json_err(err_status(&e), e.to_string());
        }
    }

    cache.invalidate_transfers().await;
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
    cache: &WebReadCache,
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
    apply_qbit_control(&st, &sessions, &cache, &headers, &body, TransferAction::Pause).await
}

async fn qbit_torrents_resume(
    State(st): State<WebAppState>,
    Extension(sessions): Extension<Arc<QbitSessionStore>>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    apply_qbit_control(&st, &sessions, &cache, &headers, &body, TransferAction::Resume).await
}

async fn qbit_torrents_recheck(
    State(st): State<WebAppState>,
    Extension(sessions): Extension<Arc<QbitSessionStore>>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    apply_qbit_control(&st, &sessions, &cache, &headers, &body, TransferAction::Recheck).await
}

async fn qbit_torrents_delete(
    State(st): State<WebAppState>,
    Extension(sessions): Extension<Arc<QbitSessionStore>>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    apply_qbit_control(&st, &sessions, &cache, &headers, &body, TransferAction::Remove).await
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

async fn qbit_torrents_files(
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
                    json!({
                        "index": idx,
                        "name": rel_name,
                        "size": size,
                        "progress": progress,
                        "priority": 1,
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
            let Some(t) = list.iter().find(|t| t.info_hash.eq_ignore_ascii_case(&hash)) else {
                return json_err(StatusCode::NOT_FOUND, format!("torrent '{hash}' not found"));
            };
            let out: Vec<Value> = t
                .files
                .iter()
                .enumerate()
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
                        "priority": 1,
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
            let Some(t) = list.iter().find(|t| t.info_hash.eq_ignore_ascii_case(&hash)) else {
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
    let (info_val, dl_limit, up_limit, peer_count) = match st.control.inspect_transfer(&hash).await {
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
            let Some(t) = list.iter().find(|t| t.info_hash.eq_ignore_ascii_case(&hash)) else {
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
    let ratio = info_val
        .get("ratio")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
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

fn parse_hashes_form_field(body: &[u8], extra_key: &str) -> (Vec<String>, String) {
    let mut hashes = Vec::new();
    let mut extra = String::new();
    for (k, v) in url::form_urlencoded::parse(body) {
        if k == "hashes" {
            hashes.extend(
                v.split('|')
                    .map(|h| h.trim().to_string())
                    .filter(|h| !h.is_empty()),
            );
        } else if k == extra_key {
            extra = v.into_owned();
        }
    }
    (hashes, extra)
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
    let (hashes, category) = parse_hashes_form_field(&body, "category");
    if hashes.is_empty() {
        return json_err(StatusCode::BAD_REQUEST, "missing 'hashes'");
    }
    for h in hashes {
        if let Err(e) = st
            .control
            .tune_transfer(&h, json!({ "category": category.trim() }))
            .await
        {
            return json_err(err_status(&e), e.to_string());
        }
    }
    cache.invalidate_transfers().await;
    (StatusCode::OK, "Ok.").into_response()
}

async fn qbit_torrents_add_tags(
    State(st): State<WebAppState>,
    Extension(sessions): Extension<Arc<QbitSessionStore>>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !check_qbit_auth(&st.cfg, &sessions, &headers) {
        return (StatusCode::FORBIDDEN, "Forbidden").into_response();
    }
    let (hashes, tags_raw) = parse_hashes_form_field(&body, "tags");
    if hashes.is_empty() {
        return json_err(StatusCode::BAD_REQUEST, "missing 'hashes'");
    }
    let tags: Vec<String> = tags_raw
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if tags.is_empty() {
        return json_err(StatusCode::BAD_REQUEST, "missing 'tags'");
    }
    for h in hashes {
        if let Err(e) = st
            .control
            .tune_transfer(&h, json!({ "add_tags": tags }))
            .await
        {
            return json_err(err_status(&e), e.to_string());
        }
    }
    cache.invalidate_transfers().await;
    (StatusCode::OK, "Ok.").into_response()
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
    let (hashes, tags_raw) = parse_hashes_form_field(&body, "tags");
    if hashes.is_empty() {
        return json_err(StatusCode::BAD_REQUEST, "missing 'hashes'");
    }
    let tags: Vec<String> = tags_raw
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if tags.is_empty() {
        return json_err(StatusCode::BAD_REQUEST, "missing 'tags'");
    }
    for h in hashes {
        if let Err(e) = st
            .control
            .tune_transfer(&h, json!({ "remove_tags": tags }))
            .await
        {
            return json_err(err_status(&e), e.to_string());
        }
    }
    cache.invalidate_transfers().await;
    (StatusCode::OK, "Ok.").into_response()
}

async fn qbit_sync_maindata(
    State(st): State<WebAppState>,
    Extension(sessions): Extension<Arc<QbitSessionStore>>,
    Extension(cache): Extension<Arc<WebReadCache>>,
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
    let limits = st.control.transfer_global_limits(None).await.unwrap_or(Value::Null);
    let mut torrents_map = serde_json::Map::with_capacity(list.len());
    let mut categories_map: BTreeMap<String, Value> = BTreeMap::new();
    let mut tags_set: BTreeSet<String> = BTreeSet::new();
    let mut dl_speed_sum: u64 = 0;
    let mut up_speed_sum: u64 = 0;

    for t in list.iter() {
        dl_speed_sum = dl_speed_sum.saturating_add(t.download_rate_bps);
        up_speed_sum = up_speed_sum.saturating_add(t.upload_rate_bps);
        if let Some(ref cat) = t.category {
            if !cat.trim().is_empty() {
                categories_map
                    .entry(cat.clone())
                    .or_insert_with(|| json!({ "name": cat, "savePath": t.save_path.to_string_lossy() }));
            }
        }
        for tg in &t.tags {
            if !tg.trim().is_empty() {
                tags_set.insert(tg.clone());
            }
        }
        torrents_map.insert(t.info_hash.clone(), to_qbit_torrent_json(t.clone()));
    }

    let rid = q.rid.unwrap_or(0).saturating_add(1);
    Json(json!({
        "rid": rid,
        "full_update": true,
        "torrents": torrents_map,
        "categories": categories_map,
        "tags": tags_set.into_iter().collect::<Vec<_>>(),
        "server_state": {
            "dl_info_speed": limits.get("current_dl_rate_bps").and_then(Value::as_u64).unwrap_or(dl_speed_sum),
            "up_info_speed": limits.get("current_ul_rate_bps").and_then(Value::as_u64).unwrap_or(up_speed_sum),
            "dl_rate_limit": limits.get("download_limit_bps").and_then(Value::as_u64).unwrap_or(0),
            "up_rate_limit": limits.get("upload_limit_bps").and_then(Value::as_u64).unwrap_or(0),
            "use_alt_speed_limits": limits.get("alt_speed_enabled").and_then(Value::as_bool).unwrap_or(false),
            "connection_status": "connected",
            "dht_nodes": 0,
            "free_space_on_disk": 0,
        },
    }))
    .into_response()
}

async fn qbit_app_preferences(
    State(st): State<WebAppState>,
    Extension(sessions): Extension<Arc<QbitSessionStore>>,
    headers: HeaderMap,
) -> Response {
    if !check_qbit_auth(&st.cfg, &sessions, &headers) {
        return (StatusCode::FORBIDDEN, "Forbidden").into_response();
    }
    let cfg_val = st.control.get_redacted_config().await.unwrap_or(Value::Null);
    let limits = st.control.transfer_global_limits(None).await.unwrap_or(Value::Null);
    let save_path = cfg_val
        .pointer("/bt_native/download_dir")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            cfg_val
                .pointer("/storage/download_roots/0")
                .and_then(Value::as_str)
        })
        .unwrap_or("./monarr-data/downloads");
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

    Json(json!({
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
        "preallocate_all": false,
        "incomplete_files_ext": false,
        "autorun_enabled": false,
    }))
    .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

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
        body.extend_from_slice(b"Content-Disposition: form-data; name=\"savepath\"\r\n\r\n/data/downloads/movies\r\n");
        body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());

        let parsed = parse_multipart_add(&body, boundary).expect("valid multipart");
        assert_eq!(parsed.torrent_files.len(), 1);
        assert_eq!(parsed.torrent_files[0], binary_payload);
        assert_eq!(parsed.category.as_deref(), Some("movies"));
        assert_eq!(
            parsed.save_path_raw.as_deref(),
            Some("/data/downloads/movies")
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
}
