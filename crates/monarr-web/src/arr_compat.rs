//! Shared helpers and DB-backed endpoints for Sonarr/Radarr v3 REST shims.

mod settings;
pub(crate) mod video_history;

pub(crate) use settings::{
    import_list_fields, import_list_request, import_list_rows, import_list_tags, listed_items,
    notification_request, set_notification_flags, take_by_compat_id,
};

use crate::{check_auth, json_err, monarr_err_response, WebAppState, WebReadCache};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use monarr_core::config::WebConfig;
use monarr_core::{
    redact_url_secrets,
    secret::{redact_audit_detail, redact_embedded_urls, redact_json_secrets},
    DeletePolicy, MediaKind, TransferAction, TransferState,
};
use monarr_scoring::{
    ArrQualityProfile, ColonReplacementFormat, CustomFormat, MultiEpisodeStyle, RadarrNamingConfig,
    SonarrNamingConfig,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Maximum entries retained in the process-wide candidate handle cache (`MP-P0-05`).
const MAX_CANDIDATE_HANDLES: usize = 2048;
/// TTL for opaque interactive-search candidate handles (`MP-P0-05`).
const CANDIDATE_HANDLE_TTL: Duration = Duration::from_secs(3600);
/// Prefix identifying opaque server-side candidate handles.
pub(crate) const CANDIDATE_HANDLE_PREFIX: &str = "monarr_cand_";

struct StoredCandidate {
    domain: ArrCompatDomain,
    item_id: String,
    candidate: Value,
    expires_at: Instant,
    last_used_seq: u64,
}

#[derive(Default)]
struct CandidateHandleCache {
    next_seq: u64,
    entries: HashMap<String, StoredCandidate>,
}

fn candidate_handle_cache() -> &'static Mutex<CandidateHandleCache> {
    static CACHE: OnceLock<Mutex<CandidateHandleCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(CandidateHandleCache::default()))
}

fn lock_candidate_cache() -> std::sync::MutexGuard<'static, CandidateHandleCache> {
    match candidate_handle_cache().lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// Store an unredacted release candidate server-side and return an opaque handle.
pub(crate) fn store_candidate_handle(
    domain: ArrCompatDomain,
    item_id: &str,
    candidate: Value,
) -> String {
    let now = Instant::now();
    let handle = format!("{CANDIDATE_HANDLE_PREFIX}{}", uuid::Uuid::new_v4().simple());
    let mut cache = lock_candidate_cache();
    if cache.entries.len() >= MAX_CANDIDATE_HANDLES {
        cache.entries.retain(|_, v| v.expires_at > now);
    }
    while cache.entries.len() >= MAX_CANDIDATE_HANDLES {
        let Some(oldest_key) = cache
            .entries
            .iter()
            .min_by_key(|(_, v)| v.last_used_seq)
            .map(|(k, _)| k.clone())
        else {
            break;
        };
        cache.entries.remove(&oldest_key);
    }
    cache.next_seq = cache.next_seq.wrapping_add(1);
    let seq = cache.next_seq;
    cache.entries.insert(
        handle.clone(),
        StoredCandidate {
            domain,
            item_id: item_id.to_string(),
            candidate,
            expires_at: now + CANDIDATE_HANDLE_TTL,
            last_used_seq: seq,
        },
    );
    handle
}

/// Resolve an opaque candidate handle, verifying domain and item ownership and TTL.
pub(crate) fn resolve_candidate_handle(
    handle: &str,
    expected_domain: ArrCompatDomain,
    expected_item_id: &str,
) -> Option<Value> {
    let key = handle.trim();
    if !key.starts_with(CANDIDATE_HANDLE_PREFIX) {
        return None;
    }
    let now = Instant::now();
    let mut cache = lock_candidate_cache();
    let is_expired = cache
        .entries
        .get(key)
        .is_some_and(|entry| entry.expires_at <= now);
    if is_expired {
        cache.entries.remove(key);
        return None;
    }
    cache.next_seq = cache.next_seq.wrapping_add(1);
    let seq = cache.next_seq;
    let entry = cache.entries.get_mut(key)?;
    if entry.domain != expected_domain || entry.item_id != expected_item_id {
        return None;
    }
    entry.last_used_seq = seq;
    Some(entry.candidate.clone())
}

/// Redact secret-bearing URLs and fields from a candidate JSON object before sending to clients.
pub(crate) fn redact_candidate_for_response(cand: &Value, handle: &str) -> Value {
    let mut out = cand.clone();
    if let Some(obj) = out.as_object_mut() {
        for key in [
            "download_url",
            "downloadUrl",
            "magnet_url",
            "magnetUrl",
            "torrent_url",
            "nzb_url",
            "link",
            "info_url",
            "guid_url",
        ] {
            if let Some(v) = obj.get_mut(key) {
                if !v.is_null() {
                    *v = Value::String("[REDACTED]".to_string());
                }
            }
        }
        obj.insert(
            "candidate_handle".to_string(),
            Value::String(handle.to_string()),
        );
    }
    redact_json_secrets(&mut out);
    out
}

/// Extract an opaque candidate handle from a `POST /release` grab body if present.
pub(crate) fn extract_candidate_handle(body: &Value) -> Option<String> {
    let direct = body
        .get("candidateHandle")
        .or_else(|| body.get("candidate_handle"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| s.starts_with(CANDIDATE_HANDLE_PREFIX));
    if let Some(h) = direct {
        return Some(h.to_string());
    }
    if let Some(h) = body
        .get("candidate")
        .and_then(|c| {
            c.get("candidate_handle")
                .or_else(|| c.get("candidateHandle"))
        })
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| s.starts_with(CANDIDATE_HANDLE_PREFIX))
    {
        return Some(h.to_string());
    }
    body.get("downloadUrl")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| s.starts_with(CANDIDATE_HANDLE_PREFIX))
        .map(ToOwned::to_owned)
}

/// Read at most `max_bytes` from the tail of a regular log file off the async runtime.
pub(crate) async fn read_log_tail_bounded(
    path: PathBuf,
    max_bytes: usize,
) -> std::io::Result<Vec<u8>> {
    tokio::task::spawn_blocking(move || -> std::io::Result<Vec<u8>> {
        use std::io::{Read, Seek, SeekFrom};
        let mut file = std::fs::File::open(&path)?;
        let meta = file.metadata()?;
        if !meta.file_type().is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "log path is not a regular file",
            ));
        }
        if max_bytes == 0 {
            return Ok(Vec::new());
        }
        let len = meta.len();
        let to_read = (max_bytes as u64).min(len);
        if len > max_bytes as u64 {
            file.seek(SeekFrom::Start(len - max_bytes as u64))?;
        }
        let mut buf = Vec::with_capacity(to_read as usize);
        file.take(max_bytes as u64).read_to_end(&mut buf)?;
        Ok(buf)
    })
    .await
    .map_err(|e| std::io::Error::other(format!("log read worker failed: {e}")))?
}

/// Redact secrets in multiline log/diagnostic text while preserving non-secret prose.
pub(crate) fn redact_multiline_log_text(raw: &str) -> String {
    redact_audit_detail(&redact_embedded_urls(raw))
}

/// Validate download client `host` and `urlBase` segments against URL authority/query injection.
pub(crate) fn validate_download_client_host_and_base(
    host: &str,
    url_base: &str,
) -> std::result::Result<String, Response> {
    let trimmed_host = host.trim();
    if trimmed_host.is_empty() || trimmed_host.len() > 255 {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "downloadclient 'host' must be non-empty and <= 255 bytes",
        ));
    }
    if trimmed_host.starts_with('[') && trimmed_host.ends_with(']') {
        let inner = &trimmed_host[1..trimmed_host.len() - 1];
        if inner.parse::<std::net::Ipv6Addr>().is_err() {
            return Err(json_err(
                StatusCode::BAD_REQUEST,
                "downloadclient 'host' contains invalid IPv6 literal",
            ));
        }
    } else if trimmed_host.bytes().any(|b| {
        b <= 0x20
            || b == 0x7f
            || matches!(b, b'/' | b'\\' | b'@' | b'?' | b'#' | b':' | b'[' | b']')
    }) {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "downloadclient 'host' contains invalid characters",
        ));
    }

    let trimmed_base = url_base.trim();
    if trimmed_base
        .bytes()
        .any(|b| b <= 0x20 || b == 0x7f || matches!(b, b'\\' | b'?' | b'#' | b'@'))
        || trimmed_base.split('/').any(|seg| seg == "..")
    {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "downloadclient 'urlBase' contains invalid characters",
        ));
    }
    let clean_base = trimmed_base.trim_matches('/');
    if clean_base.is_empty() {
        Ok(String::new())
    } else {
        Ok(format!("/{clean_base}"))
    }
}

/// Require admin `web.auth_token` on global infrastructure write endpoints when a dedicated
/// domain-scoped compat key differs from `web.auth_token` (`COMPAT-P1-17`).
pub(crate) fn check_arr_infra_write_auth(
    cfg: &WebConfig,
    domain: ArrCompatDomain,
    headers: &HeaderMap,
    query_apikey: Option<&str>,
) -> std::result::Result<(), Response> {
    let compat_key = match domain {
        ArrCompatDomain::Sonarr => has_non_empty_secret(&cfg.sonarr_compat_api_key),
        ArrCompatDomain::Radarr => has_non_empty_secret(&cfg.radarr_compat_api_key),
    };
    let main_token = has_non_empty_secret(&cfg.auth_token);
    if let (Some(ck), Some(mt)) = (compat_key, main_token) {
        if ck != mt {
            if header_or_query_key_matches(headers, query_apikey, mt, true) {
                return Ok(());
            }
            if header_or_query_key_matches(headers, query_apikey, ck, true) {
                return Err(json_err(
                    StatusCode::FORBIDDEN,
                    "dedicated compat API key cannot mutate global infrastructure; admin auth_token required",
                ));
            }
            return Err(unauth_response());
        }
    }
    if !check_arr_auth(cfg, domain, headers, query_apikey) {
        return Err(unauth_response());
    }
    Ok(())
}

/// Validate filesystem paths in `POST /manualimport` across top-level arrays, `body["items"]`,
/// `body["files"]`, and single-object bodies (`COMPAT-P1-03`).
pub(crate) fn validate_manual_import_paths(body: &Value) -> std::result::Result<(), Response> {
    let mut targets: Vec<&Value> = Vec::new();
    if let Some(arr) = body.as_array() {
        targets.extend(arr.iter());
    } else {
        let mut saw_container = false;
        if let Some(arr) = body.get("items").and_then(Value::as_array) {
            saw_container = true;
            targets.extend(arr.iter());
        }
        if let Some(arr) = body.get("files").and_then(Value::as_array) {
            saw_container = true;
            targets.extend(arr.iter());
        }
        if !saw_container {
            targets.push(body);
        }
    }
    for item in targets {
        for key in ["path", "folder", "folderName", "source_path", "sourcePath"] {
            if let Some(raw) = item
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                validate_canonical_abs_path(raw, key)?;
            }
        }
    }
    Ok(())
}

/// Validate the whole list before dispatch. Ignoring malformed entries or
/// truncating a request would give callers a misleading success response.
pub(crate) fn queue_delete_ids(body: &Value) -> Option<Vec<u64>> {
    let ids = body.get("ids")?.as_array()?;
    if ids.is_empty() || ids.len() > 200 {
        return None;
    }
    let mut seen = HashSet::new();
    ids.iter()
        .map(|id| id.as_u64().filter(|n| *n != 0 && seen.insert(*n)))
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArrCompatDomain {
    Sonarr,
    Radarr,
}

impl ArrCompatDomain {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sonarr => "sonarr",
            Self::Radarr => "radarr",
        }
    }

    pub fn media_kind(self) -> MediaKind {
        match self {
            Self::Sonarr => MediaKind::Tv,
            Self::Radarr => MediaKind::Movie,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
pub struct ApiKeyQuery {
    pub apikey: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct PagingQuery {
    pub page: Option<usize>,
    #[serde(rename = "pageSize")]
    pub page_size: Option<usize>,
    pub apikey: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct QueueDetailsQuery {
    #[serde(rename = "seriesId")]
    pub series_id: Option<u64>,
    #[serde(rename = "movieId")]
    pub movie_id: Option<u64>,
    #[serde(rename = "episodeIds")]
    pub episode_ids: Option<String>,
    pub apikey: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct ManualImportQuery {
    pub folder: Option<String>,
    pub apikey: Option<String>,
}

fn header_or_query_key_matches(
    headers: &HeaderMap,
    query_apikey: Option<&str>,
    expected: &monarr_core::SecretString,
    allow_bearer: bool,
) -> bool {
    if let Some(hdr_key) = headers.get("x-api-key").and_then(|v| v.to_str().ok()) {
        if monarr_core::SecretString::new(hdr_key.trim().to_string()) == *expected {
            return true;
        }
    }
    if let Some(q_key) = query_apikey {
        if monarr_core::SecretString::new(q_key.trim().to_string()) == *expected {
            return true;
        }
    }
    if allow_bearer {
        if let Some(auth) = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
        {
            if let Some(tok) = auth.strip_prefix("Bearer ") {
                if monarr_core::SecretString::new(tok.trim().to_string()) == *expected {
                    return true;
                }
            }
        }
    }
    false
}

fn has_non_empty_secret(
    opt: &Option<monarr_core::SecretString>,
) -> Option<&monarr_core::SecretString> {
    opt.as_ref()
        .filter(|s| !s.expose_secret().trim().is_empty())
}

/// Fail-closed *arr compatibility authentication.
///
/// When a domain's dedicated compat key (`sonarr_compat_api_key` or `radarr_compat_api_key`) is
/// configured (non-empty), authentication is strictly fail-closed via `X-Api-Key`, `?apikey=`,
/// or `Bearer <compat_key>` and is never bypassed by `auth_bypass_local_lan` or `web.auth_token`.
///
/// When the domain's compat key is unset or empty (for example `radarr_compat_api_key = ""` or
/// omitted while `sonarr_compat_api_key` is set), auth falls back symmetrically to `check_auth`
/// (honoring direct LAN bypass if `auth_bypass_local_lan = true`) and `web.auth_token` via
/// `X-Api-Key` / `?apikey=`.
pub fn check_arr_auth(
    cfg: &WebConfig,
    domain: ArrCompatDomain,
    headers: &HeaderMap,
    query_apikey: Option<&str>,
) -> bool {
    let compat_key = match domain {
        ArrCompatDomain::Sonarr => &cfg.sonarr_compat_api_key,
        ArrCompatDomain::Radarr => &cfg.radarr_compat_api_key,
    };
    if let Some(expected) = has_non_empty_secret(compat_key) {
        // Dedicated compat API keys must not be bypassed by LAN bypass or main auth_token.
        return header_or_query_key_matches(headers, query_apikey, expected, true);
    }

    if check_auth(cfg, headers) {
        return true;
    }
    let Some(expected) = has_non_empty_secret(&cfg.auth_token) else {
        return true;
    };
    header_or_query_key_matches(headers, query_apikey, expected, false)
}

pub fn unauth_response() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({ "message": "Unauthorized" })),
    )
        .into_response()
}

/// Validate an absolute, canonical POSIX filesystem path (fail-closed):
/// rejects empty strings, NUL/control bytes, backslashes, relative paths,
/// `..` traversal segments, and existing symlinks.
pub(crate) fn validate_canonical_abs_path(
    raw: &str,
    field: &str,
) -> std::result::Result<String, Response> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            format!("'{field}' must not be empty"),
        ));
    }
    if trimmed.bytes().any(|b| b == 0 || b < 0x20 || b == 0x7f) {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            format!("'{field}' contains invalid control characters"),
        ));
    }
    if trimmed.contains('\\') {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            format!("'{field}' must use canonical POSIX path separators"),
        ));
    }
    let path = Path::new(trimmed);
    if !path.is_absolute() {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            format!("'{field}' must be an absolute path"),
        ));
    }
    let mut normalized = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::ParentDir => {
                return Err(json_err(
                    StatusCode::BAD_REQUEST,
                    format!("'{field}' must not contain parent directory traversal ('..')"),
                ));
            }
            Component::CurDir => {}
            Component::RootDir => normalized.push("/"),
            Component::Normal(seg) => normalized.push(seg),
            Component::Prefix(_) => {
                return Err(json_err(
                    StatusCode::BAD_REQUEST,
                    format!("'{field}' contains unsupported path prefix"),
                ));
            }
        }
    }
    let mut prefix = PathBuf::new();
    let comps: Vec<Component<'_>> = normalized.components().collect();
    for (idx, comp) in comps.iter().enumerate() {
        prefix.push(comp);
        if matches!(comp, Component::RootDir) {
            continue;
        }
        let is_leaf = idx + 1 == comps.len();
        if !is_leaf && is_allowed_os_symlink_ancestor(&prefix) {
            continue;
        }
        if std::fs::symlink_metadata(&prefix).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err(json_err(
                StatusCode::BAD_REQUEST,
                format!("'{field}' must not traverse symlinks"),
            ));
        }
    }
    let out = normalized.to_string_lossy().into_owned();
    if out.is_empty() {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            format!("'{field}' resolved to empty path"),
        ));
    }
    Ok(out)
}

#[cfg(target_os = "macos")]
fn is_allowed_os_symlink_ancestor(path: &Path) -> bool {
    let target = match std::fs::read_link(path) {
        Ok(t) => t,
        Err(_) => return false,
    };
    (path == Path::new("/var")
        && (target == Path::new("private/var") || target == Path::new("/private/var")))
        || (path == Path::new("/tmp")
            && (target == Path::new("private/tmp") || target == Path::new("/private/tmp")))
}

#[cfg(not(target_os = "macos"))]
fn is_allowed_os_symlink_ancestor(_path: &Path) -> bool {
    false
}

pub fn parse_csv_u64(raw: Option<&str>) -> std::result::Result<Option<Vec<u64>>, Response> {
    let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let mut vals = Vec::new();
    for part in raw.split(',') {
        let tok = part.trim();
        if tok.is_empty() {
            return Err(json_err(
                StatusCode::BAD_REQUEST,
                format!("invalid numeric ID list '{raw}'"),
            ));
        }
        let id = tok.parse::<u64>().map_err(|_| {
            json_err(
                StatusCode::BAD_REQUEST,
                format!("invalid numeric ID '{tok}'"),
            )
        })?;
        vals.push(id);
    }
    Ok(Some(vals))
}

pub(crate) fn derive_url_base(headers: &HeaderMap, orig_path: &str, default_base: &str) -> String {
    if let Some(prefix) = headers
        .get("x-forwarded-prefix")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return prefix.trim_end_matches('/').to_string();
    }
    if let Some(base) = orig_path
        .strip_suffix("/api/v3/system/status")
        .or_else(|| orig_path.strip_suffix("/api/system/status"))
    {
        return base.trim_end_matches('/').to_string();
    }
    default_base.to_string()
}

pub(crate) fn derive_authentication_mode(cfg: &WebConfig, domain: ArrCompatDomain) -> &'static str {
    let compat_key = match domain {
        ArrCompatDomain::Sonarr => &cfg.sonarr_compat_api_key,
        ArrCompatDomain::Radarr => &cfg.radarr_compat_api_key,
    };
    let has_compat = has_non_empty_secret(compat_key).is_some();
    let has_main = has_non_empty_secret(&cfg.auth_token).is_some();
    if has_compat || has_main {
        "forms"
    } else {
        "none"
    }
}

pub async fn tags_list(
    st: WebAppState,
    domain: ArrCompatDomain,
    headers: HeaderMap,
    q: ApiKeyQuery,
) -> Response {
    if !check_arr_auth(&st.cfg, domain, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match st.control.arr_compat_tags(domain.as_str()).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub async fn tags_create(
    st: WebAppState,
    domain: ArrCompatDomain,
    headers: HeaderMap,
    q: ApiKeyQuery,
    body: Value,
) -> Response {
    if !check_arr_auth(&st.cfg, domain, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let label = body
        .get("label")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    match st
        .control
        .arr_compat_tag_create(domain.as_str(), &label)
        .await
    {
        Ok(v) => (StatusCode::CREATED, Json(v)).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub async fn tags_update(
    st: WebAppState,
    domain: ArrCompatDomain,
    headers: HeaderMap,
    id: u64,
    q: ApiKeyQuery,
    body: Value,
) -> Response {
    if !check_arr_auth(&st.cfg, domain, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let label = body
        .get("label")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default();
    if label.is_empty() {
        return json_err(StatusCode::BAD_REQUEST, "empty tag label");
    }
    match st
        .control
        .arr_compat_tag_update(domain.as_str(), id, label)
        .await
    {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub async fn tags_delete(
    st: WebAppState,
    domain: ArrCompatDomain,
    headers: HeaderMap,
    id: u64,
    q: ApiKeyQuery,
) -> Response {
    if !check_arr_auth(&st.cfg, domain, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match st.control.arr_compat_tag_delete(domain.as_str(), id).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub async fn quality_definitions_list(
    st: WebAppState,
    domain: ArrCompatDomain,
    headers: HeaderMap,
    q: ApiKeyQuery,
) -> Response {
    if !check_arr_auth(&st.cfg, domain, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match st
        .control
        .arr_compat_quality_definitions(domain.media_kind())
        .await
    {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

/// Compat id of a control-plane row, or of a DTO that already carries a numeric one.
pub(crate) fn row_compat_id(row: &Value) -> Option<u64> {
    let id = row.get("id")?;
    id.as_u64().or_else(|| {
        id.as_str()
            .filter(|s| !s.is_empty())
            .map(monarr_scoring::compat_row_id)
    })
}

/// The one row a client's numeric id stands for: 404 when none matches, 409 when several do.
pub(crate) fn find_row_by_compat_id<'a>(
    rows: &'a [Value],
    id: u64,
    resource: &str,
) -> std::result::Result<&'a Value, Response> {
    let mut hits = rows.iter().filter(|r| row_compat_id(r) == Some(id));
    match (hits.next(), hits.next()) {
        (Some(row), None) => Ok(row),
        (None, _) => Err(json_err(
            StatusCode::NOT_FOUND,
            format!("{resource} {id} not found"),
        )),
        (Some(_), Some(_)) => Err(json_err(
            StatusCode::CONFLICT,
            format!("{resource} {id} is ambiguous: more than one entry has this id"),
        )),
    }
}

/// Like [`find_row_by_compat_id`], but returns the stored id to write to or delete.
pub(crate) fn find_row_id_by_compat_id(
    rows: &[Value],
    id: u64,
    resource: &str,
) -> std::result::Result<String, Response> {
    let row = find_row_by_compat_id(rows, id, resource)?;
    Ok(row
        .get("id")
        .and_then(Value::as_str)
        .map_or_else(|| id.to_string(), ToOwned::to_owned))
}

/// Tag labels by the numeric id clients of this domain use.
pub(crate) async fn tag_labels_by_id(
    st: &WebAppState,
    domain: ArrCompatDomain,
) -> std::result::Result<HashMap<u64, String>, Response> {
    match st.control.arr_compat_tags(domain.as_str()).await {
        Ok(tags) => Ok(labels_by_id(tags.as_array().map_or(&[], Vec::as_slice))),
        Err(e) if e.is_module_unavailable() => Ok(HashMap::new()),
        Err(e) => Err(monarr_err_response(&e)),
    }
}

/// Labels of `[{"id":7,"label":"4k"}]` by id.
pub(crate) fn labels_by_id(tags: &[Value]) -> HashMap<u64, String> {
    tags.iter()
        .filter_map(|t| {
            Some((
                t.get("id").and_then(Value::as_u64)?,
                t.get("label").and_then(Value::as_str)?.to_string(),
            ))
        })
        .collect()
}

/// Numeric ids for stored tag labels. A label without a tag has no id a client could use.
fn tag_ids_for_labels(labels: &[String], labels_by_id: &HashMap<u64, String>) -> Vec<u64> {
    let mut ids: Vec<u64> = labels
        .iter()
        .filter_map(|label| {
            labels_by_id
                .iter()
                .find(|(_, l)| l.eq_ignore_ascii_case(label))
                .map(|(id, _)| *id)
        })
        .collect();
    ids.sort_unstable();
    ids.dedup();
    ids
}

/// Tags for a profile write: `sent` when the client sent any, else the stored ones. Stored labels
/// the client could not see are kept.
fn merged_tags(
    sent: Option<&Value>,
    stored: &[String],
    labels_by_id: &HashMap<u64, String>,
) -> std::result::Result<Value, String> {
    let Some(sent) = sent.filter(|v| !v.is_null()) else {
        return Ok(json!(stored));
    };
    let sent = sent
        .as_array()
        .ok_or_else(|| "'tags' must be a list".to_string())?;
    if let Some(unknown) = sent
        .iter()
        .filter_map(Value::as_u64)
        .find(|id| !labels_by_id.contains_key(id))
    {
        return Err(format!("tag {unknown} does not exist"));
    }
    let mut tags = sent.clone();
    tags.extend(
        stored
            .iter()
            .filter(|label| {
                tag_ids_for_labels(std::slice::from_ref(label), labels_by_id).is_empty()
            })
            .map(|label| json!(label)),
    );
    Ok(Value::Array(tags))
}

fn row_text<'a>(row: Option<&'a Value>, key: &str) -> &'a str {
    row.and_then(|r| r.get(key))
        .and_then(Value::as_str)
        .unwrap_or_default()
}

/// Copies the fields a client sent, under either name, over `base`.
fn overlay_fields(base: &mut Value, body: &Value, fields: &[(&str, &str)]) {
    for (name, arr_name) in fields {
        let sent = body
            .get(arr_name)
            .or_else(|| body.get(name))
            .filter(|v| !v.is_null());
        if let Some(v) = sent {
            base[*name] = v.clone();
        }
    }
}

const DELAY_PROFILE_FIELDS: [(&str, &str); 8] = [
    ("enable_usenet", "enableUsenet"),
    ("enable_torrent", "enableTorrent"),
    ("preferred_protocol", "preferredProtocol"),
    ("usenet_delay_mins", "usenetDelay"),
    ("torrent_delay_mins", "torrentDelay"),
    ("bypass_if_highest_quality", "bypassIfHighestQuality"),
    (
        "bypass_if_above_custom_format_score",
        "bypassIfAboveCustomFormatScore",
    ),
    ("minimum_custom_format_score", "minimumCustomFormatScore"),
];

const RELEASE_PROFILE_FIELDS: [(&str, &str); 5] = [
    ("required", "required"),
    ("ignored", "ignored"),
    ("air_date_restriction", "airDateRestriction"),
    ("air_date_grace_period_hours", "airDateGracePeriod"),
    (
        "allow_season_pack_without_all_episodes_aired",
        "allowSeasonPackWithoutAllEpisodesAired",
    ),
];

pub(crate) fn delay_profile_from_row(
    row: &Value,
    kind: MediaKind,
    labels_by_id: &HashMap<u64, String>,
) -> std::result::Result<monarr_scoring::DelayProfile, String> {
    let order = row
        .get("order_index")
        .or_else(|| row.get("order"))
        .and_then(Value::as_i64)
        .and_then(|n| i32::try_from(n).ok())
        .unwrap_or(0);
    monarr_scoring::DelayProfile::from_row_json(
        row.get("profile_json").unwrap_or(row),
        row_text(Some(row), "id"),
        row.get("name")
            .and_then(Value::as_str)
            .unwrap_or("Delay Profile"),
        kind,
        order,
        labels_by_id,
    )
}

pub(crate) fn release_profile_from_row(
    row: &Value,
    kind: MediaKind,
    labels_by_id: &HashMap<u64, String>,
) -> std::result::Result<monarr_scoring::ReleaseProfile, String> {
    let inner = row.get("profile_json").unwrap_or(row);
    monarr_scoring::ReleaseProfile::from_row_json(
        inner,
        row_text(Some(row), "id"),
        row.get("name")
            .or_else(|| inner.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("Release Profile"),
        kind,
        row.get("enabled").and_then(Value::as_bool).unwrap_or(true),
        labels_by_id,
    )
}

fn unreadable_profile(row: &Value, what: &str, error: &str) {
    tracing::warn!(
        id = row_text(Some(row), "id"),
        error,
        "stored {what} cannot be read"
    );
}

/// `/api/v3/delayprofile` fields of a stored row. A row that cannot be read shows as defaults.
pub(crate) fn delay_profile_dto(
    row: &Value,
    kind: MediaKind,
    labels_by_id: &HashMap<u64, String>,
) -> Value {
    let dp = delay_profile_from_row(row, kind, labels_by_id).unwrap_or_else(|e| {
        unreadable_profile(row, "delay profile", &e);
        monarr_scoring::DelayProfile {
            order: 0,
            ..Default::default()
        }
    });
    json!({
        "id": row_compat_id(row).unwrap_or(0),
        "enableUsenet": dp.enable_usenet,
        "enableTorrent": dp.enable_torrent,
        "preferredProtocol": dp.preferred_protocol,
        "usenetDelay": dp.usenet_delay_mins,
        "torrentDelay": dp.torrent_delay_mins,
        "bypassIfHighestQuality": dp.bypass_if_highest_quality,
        "bypassIfAboveCustomFormatScore": dp.bypass_if_above_custom_format_score,
        "minimumCustomFormatScore": dp.minimum_custom_format_score,
        "order": dp.order,
        "tags": tag_ids_for_labels(&dp.tags, labels_by_id),
    })
}

/// `/api/v3/releaseprofile` fields of a stored row. A row that cannot be read shows as empty.
pub(crate) fn release_profile_dto(
    row: &Value,
    kind: MediaKind,
    labels_by_id: &HashMap<u64, String>,
) -> Value {
    let rp = release_profile_from_row(row, kind, labels_by_id).unwrap_or_else(|e| {
        unreadable_profile(row, "release profile", &e);
        monarr_scoring::ReleaseProfile {
            name: row_text(Some(row), "name").to_string(),
            ..Default::default()
        }
    });
    json!({
        "id": row_compat_id(row).unwrap_or(0),
        "name": rp.name,
        "enabled": rp.enabled,
        "required": rp.required,
        "ignored": rp.ignored,
        "indexerId": rp.indexer_ids.first().map_or(0, |id| monarr_scoring::compat_row_id(id)),
        "tags": tag_ids_for_labels(&rp.tags, labels_by_id),
    })
}

/// Control-plane request for a delay profile write. Fields the client left out keep the value of
/// `existing`; a value that cannot be read is an error.
pub(crate) fn delay_profile_request(
    body: &Value,
    existing: Option<&Value>,
    kind: MediaKind,
    default_order: i64,
    labels_by_id: &HashMap<u64, String>,
) -> std::result::Result<Value, String> {
    if !body.is_object() {
        return Err("delayprofile expects a JSON object".into());
    }
    let stored = existing.and_then(|row| {
        delay_profile_from_row(row, kind, labels_by_id)
            .map_err(|e| unreadable_profile(row, "delay profile", &e))
            .ok()
    });
    let order = match body.get("order").or_else(|| body.get("order_index")) {
        Some(v) if !v.is_null() => v
            .as_i64()
            .and_then(|n| i32::try_from(n).ok())
            .ok_or_else(|| "'order' must be a whole number in range".to_string())?,
        _ => stored
            .as_ref()
            .map_or(i32::try_from(default_order).unwrap_or(0), |dp| dp.order),
    };
    let mut merged = stored.as_ref().map_or_else(|| json!({}), |dp| json!(dp));
    overlay_fields(&mut merged, body, &DELAY_PROFILE_FIELDS);
    merged["tags"] = merged_tags(
        body.get("tags"),
        stored.as_ref().map_or(&[], |dp| dp.tags.as_slice()),
        labels_by_id,
    )?;
    let name = [row_text(Some(body), "name"), row_text(existing, "name")]
        .into_iter()
        .map(str::trim)
        .find(|n| !n.is_empty())
        .unwrap_or("Delay Profile");
    let id = row_text(existing, "id");
    let profile =
        monarr_scoring::DelayProfile::from_row_json(&merged, id, name, kind, order, labels_by_id)?;
    let mut req = json!({
        "kind": kind.as_str(),
        "name": name,
        "order_index": order,
        "profile_json": profile,
    });
    if !id.is_empty() {
        req["id"] = json!(id);
    }
    Ok(req)
}

/// Control-plane request for a release profile write, by the rules of [`delay_profile_request`].
/// `indexer_id` is the stored id behind the `indexerId` the client sent, if it sent one.
pub(crate) fn release_profile_request(
    body: &Value,
    existing: Option<&Value>,
    kind: MediaKind,
    indexer_ids: Option<Vec<String>>,
    labels_by_id: &HashMap<u64, String>,
) -> std::result::Result<Value, String> {
    if !body.is_object() {
        return Err("releaseprofile expects a JSON object".into());
    }
    let stored = existing.and_then(|row| {
        release_profile_from_row(row, kind, labels_by_id)
            .map_err(|e| unreadable_profile(row, "release profile", &e))
            .ok()
    });
    let enabled = match body.get("enabled") {
        Some(v) if !v.is_null() => v
            .as_bool()
            .ok_or_else(|| "'enabled' must be true or false".to_string())?,
        _ => stored.as_ref().is_none_or(|rp| rp.enabled),
    };
    let mut merged = stored.as_ref().map_or_else(|| json!({}), |rp| json!(rp));
    overlay_fields(&mut merged, body, &RELEASE_PROFILE_FIELDS);
    if let Some(ids) = indexer_ids {
        merged["indexer_ids"] = json!(ids);
    }
    merged["tags"] = merged_tags(
        body.get("tags"),
        stored.as_ref().map_or(&[], |rp| rp.tags.as_slice()),
        labels_by_id,
    )?;
    let name = [row_text(Some(body), "name"), row_text(existing, "name")]
        .into_iter()
        .map(str::trim)
        .find(|n| !n.is_empty())
        .unwrap_or("Release Profile");
    let id = row_text(existing, "id");
    let profile = monarr_scoring::ReleaseProfile::from_row_json(
        &merged,
        id,
        name,
        kind,
        enabled,
        labels_by_id,
    )?;
    let mut req = json!({
        "kind": kind.as_str(),
        "name": name,
        "enabled": enabled,
        "profile_json": profile,
    });
    if !id.is_empty() {
        req["id"] = json!(id);
    }
    Ok(req)
}

/// Moves a delay profile behind `after` (first when that is missing or 0) and stores the new order
/// of every profile, in the row and in its JSON.
pub(crate) async fn reorder_delay_profiles(
    st: &WebAppState,
    domain: ArrCompatDomain,
    id: u64,
    after: Option<u64>,
) -> std::result::Result<(Vec<Value>, HashMap<u64, String>), Response> {
    let kind = domain.media_kind();
    let mut rows = match st.control.delay_profiles_list(Some(kind)).await {
        Ok(Value::Array(rows)) => rows,
        Ok(_) => Vec::new(),
        Err(e) => return Err(monarr_err_response(&e)),
    };
    let labels = tag_labels_by_id(st, domain).await?;
    rows.sort_by_key(|r| {
        r.get("order_index")
            .and_then(Value::as_i64)
            .unwrap_or(i64::MAX)
    });
    let position = |rows: &[Value], id: u64| {
        let row = find_row_by_compat_id(rows, id, "delayprofile")?;
        Ok::<_, Response>(rows.iter().position(|r| std::ptr::eq(r, row)).unwrap_or(0))
    };
    let from = position(&rows, id)?;
    let moved = rows.remove(from);
    let to = match after.filter(|&n| n > 0) {
        Some(after) => position(&rows, after)? + 1,
        None => 0,
    };
    rows.insert(to, moved);

    let mut saved = Vec::with_capacity(rows.len());
    for (idx, row) in rows.iter().enumerate() {
        let order = idx + 1;
        let mut profile_json = row
            .get("profile_json")
            .cloned()
            .unwrap_or_else(|| json!({}));
        if let Some(obj) = profile_json.as_object_mut() {
            obj.insert("order".to_string(), json!(order));
        }
        let req = json!({
            "id": row.get("id"),
            "kind": kind.as_str(),
            "name": row.get("name").and_then(Value::as_str).unwrap_or("Delay Profile"),
            "order_index": order,
            "profile_json": profile_json,
        });
        match st.control.upsert_delay_profile(req).await {
            Ok(v) => saved.push(v),
            Err(e) => return Err(monarr_err_response(&e)),
        }
    }
    Ok((saved, labels))
}

/// Stored indexer for the `indexerId` of a release profile body: `None` when the client left it
/// out, an empty list for 0 (all indexers).
pub(crate) async fn release_profile_indexers(
    st: &WebAppState,
    body: &Value,
    existing: Option<&Value>,
) -> std::result::Result<Option<Vec<String>>, Response> {
    let Some(raw) = body.get("indexerId").filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let Some(id) = raw.as_u64() else {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "'indexerId' must be a whole number",
        ));
    };
    if id == 0 {
        return Ok(Some(Vec::new()));
    }
    // A client sends back what it was shown, even when that indexer is gone by now.
    let shown = existing.and_then(|row| {
        let ids = release_profile_from_row(row, MediaKind::Tv, &HashMap::new())
            .ok()?
            .indexer_ids;
        (monarr_scoring::compat_row_id(ids.first()?) == id).then_some(ids)
    });
    if shown.is_some() {
        return Ok(shown);
    }
    let rows = crate::radarr_compat::load_native_indexers(st).await?;
    match find_row_id_by_compat_id(&rows, id, "indexer") {
        Ok(rid) => Ok(Some(vec![rid])),
        Err(resp) if resp.status() == StatusCode::NOT_FOUND => Err(json_err(
            StatusCode::BAD_REQUEST,
            format!("indexer {id} does not exist"),
        )),
        Err(resp) => Err(resp),
    }
}

pub fn normalize_custom_format_v3(val: &Value, fallback_id: u64, kind: MediaKind) -> Value {
    let compat_id = row_compat_id(val).unwrap_or(fallback_id);
    if let Ok(ccf) = CustomFormat::from_canonical_or_arr_json(val, kind) {
        return ccf.format.to_arr_v3_json_for_kind(compat_id, kind);
    }
    val.clone()
}

pub fn normalize_quality_profile_v3(
    val: &Value,
    fallback_id: u64,
    kind: MediaKind,
    cfs: &[(u64, &CustomFormat)],
) -> Value {
    let compat_id = val
        .get("id")
        .and_then(Value::as_u64)
        .or_else(|| {
            val.get("id")
                .and_then(Value::as_str)
                .and_then(|s| s.rsplit(':').next())
                .and_then(|s| s.parse::<u64>().ok())
        })
        .unwrap_or(fallback_id);
    let raw_id = val
        .get("id")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| compat_id.to_string());
    let name = val.get("name").and_then(Value::as_str).unwrap_or("Default");
    let mut out = if let Ok(qp) =
        ArrQualityProfile::from_canonical_or_legacy_json(val, &raw_id, name, kind)
    {
        qp.to_arr_v3_json(compat_id, cfs)
    } else {
        val.clone()
    };
    // Preserve already-hydrated formatItems if caller provided no CFs to hydrate against.
    if cfs.is_empty() {
        if let Some(existing_fi) = val.get("formatItems").and_then(Value::as_array) {
            if !existing_fi.is_empty() {
                if let Some(obj) = out.as_object_mut() {
                    obj.insert("formatItems".to_string(), Value::Array(existing_fi.clone()));
                }
            }
        }
    }
    out
}

pub async fn custom_formats_list(
    st: WebAppState,
    domain: ArrCompatDomain,
    headers: HeaderMap,
    q: ApiKeyQuery,
) -> Response {
    if !check_arr_auth(&st.cfg, domain, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let kind = domain.media_kind();
    match st.control.arr_compat_custom_formats(kind).await {
        Ok(Value::Array(arr)) => {
            let normalized: Vec<Value> = arr
                .iter()
                .enumerate()
                .map(|(idx, v)| normalize_custom_format_v3(v, idx as u64 + 1, kind))
                .collect();
            let mut seen = HashSet::new();
            for id in normalized.iter().filter_map(row_compat_id) {
                if !seen.insert(id) {
                    tracing::warn!(
                        id,
                        kind = kind.as_str(),
                        "custom formats share a compat id; reads and writes by this id are refused"
                    );
                }
            }
            Json(Value::Array(normalized)).into_response()
        }
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub async fn quality_profiles_list(
    st: WebAppState,
    domain: ArrCompatDomain,
    headers: HeaderMap,
    q: ApiKeyQuery,
) -> Response {
    if !check_arr_auth(&st.cfg, domain, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let kind = domain.media_kind();
    let profiles_res = match domain {
        ArrCompatDomain::Sonarr => st.control.sonarr_compat_quality_profiles().await,
        ArrCompatDomain::Radarr => st.control.radarr_compat_quality_profiles().await,
    };
    let profiles_val = match profiles_res {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    let Some(arr) = profiles_val.as_array() else {
        return Json(profiles_val).into_response();
    };
    let parsed_cfs = crate::sonarr_compat::load_parsed_cfs(&st, kind).await;
    let cf_refs: Vec<(u64, &CustomFormat)> = parsed_cfs.iter().map(|(id, cf)| (*id, cf)).collect();
    let normalized: Vec<Value> = arr
        .iter()
        .enumerate()
        .map(|(idx, v)| normalize_quality_profile_v3(v, idx as u64 + 1, kind, &cf_refs))
        .collect();
    Json(Value::Array(normalized)).into_response()
}

pub async fn command_list(
    st: WebAppState,
    domain: ArrCompatDomain,
    headers: HeaderMap,
    q: ApiKeyQuery,
) -> Response {
    if !check_arr_auth(&st.cfg, domain, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match st.control.arr_compat_commands_list(domain.as_str()).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub async fn command_get(
    st: WebAppState,
    domain: ArrCompatDomain,
    headers: HeaderMap,
    id: u64,
    q: ApiKeyQuery,
) -> Response {
    if !check_arr_auth(&st.cfg, domain, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match st.control.arr_compat_command_get(domain.as_str(), id).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub async fn command_post(
    st: WebAppState,
    domain: ArrCompatDomain,
    headers: HeaderMap,
    q: ApiKeyQuery,
    body: Value,
) -> Response {
    if !check_arr_auth(&st.cfg, domain, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match st
        .control
        .arr_compat_command_execute(domain.as_str(), body)
        .await
    {
        Ok(v) => (StatusCode::CREATED, Json(v)).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub async fn manual_import_get(
    st: WebAppState,
    domain: ArrCompatDomain,
    headers: HeaderMap,
    q: ManualImportQuery,
) -> Response {
    if !check_arr_auth(&st.cfg, domain, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let Some(folder) = q.folder.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
        return Json(json!([])).into_response();
    };
    match st
        .control
        .manual_import_preview(folder, Some(domain.media_kind()))
        .await
    {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub async fn manual_import_post(
    st: WebAppState,
    domain: ArrCompatDomain,
    headers: HeaderMap,
    q: ApiKeyQuery,
    body: Value,
) -> Response {
    if !check_arr_auth(&st.cfg, domain, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if let Err(resp) = validate_manual_import_paths(&body) {
        return resp;
    }
    let exec_items = if let Some(arr) = body.as_array() {
        Some(arr.as_slice())
    } else {
        body.get("items")
            .or_else(|| body.get("files"))
            .and_then(Value::as_array)
            .map(Vec::as_slice)
    };
    if let Some(items) = exec_items {
        let mut requested_ids: HashSet<&str> = HashSet::new();
        for item in items {
            if let Some(cid) = item
                .get("catalog_item_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                requested_ids.insert(cid);
            }
        }
        if !requested_ids.is_empty() {
            match st.control.list_library(None).await {
                Ok(library) => {
                    let expected_kind = domain.media_kind();
                    for cat in library {
                        if requested_ids.contains(cat.id.as_str()) && cat.kind != expected_kind {
                            return json_err(
                                StatusCode::FORBIDDEN,
                                format!(
                                    "catalog item '{}' belongs to {:?}, not {:?}",
                                    cat.id, cat.kind, expected_kind
                                ),
                            );
                        }
                    }
                }
                Err(e) if e.is_module_unavailable() => {}
                Err(e) => return monarr_err_response(&e),
            }
        }
    }
    match st.control.manual_import_execute(body).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn queue_status_for_domain(
    st: &WebAppState,
    cache: &WebReadCache,
    domain: ArrCompatDomain,
    headers: &HeaderMap,
    q: &ApiKeyQuery,
) -> Response {
    if !check_arr_auth(&st.cfg, domain, headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let mut total: u64 = 0;
    let mut has_errors = false;
    if let Ok(transfers) = cache.get_transfers(st).await {
        for t in transfers.iter() {
            let cat_matches = t.category.as_deref().is_some_and(|cat| match domain {
                ArrCompatDomain::Sonarr => {
                    cat.eq_ignore_ascii_case("tv")
                        || cat.eq_ignore_ascii_case("tv-sonarr")
                        || cat.eq_ignore_ascii_case("sonarr")
                }
                ArrCompatDomain::Radarr => {
                    cat.eq_ignore_ascii_case("movies")
                        || cat.eq_ignore_ascii_case("movie")
                        || cat.eq_ignore_ascii_case("radarr")
                        || cat.eq_ignore_ascii_case("movies-radarr")
                }
            });
            if !cat_matches {
                continue;
            }
            if t.progress >= 1.0
                || matches!(t.state, TransferState::Seeding | TransferState::Completed)
            {
                continue;
            }
            total += 1;
            if t.state == TransferState::Error {
                has_errors = true;
            }
        }
    }
    Json(json!({
        "id": 1,
        "totalCount": total,
        "count": total,
        "unknownCount": 0,
        "errors": has_errors,
        "warnings": false,
        "unknownErrors": false,
        "unknownWarnings": false,
    }))
    .into_response()
}

pub(crate) async fn health_list(
    st: WebAppState,
    cache: &WebReadCache,
    domain: ArrCompatDomain,
    headers: HeaderMap,
    q: ApiKeyQuery,
) -> Response {
    if !check_arr_auth(&st.cfg, domain, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let mut warnings: Vec<Value> = Vec::new();

    match st.control.list_indexers().await {
        Ok(val) => {
            if let Some(arr) = val.get("indexers").and_then(Value::as_array) {
                for idx in arr {
                    let enabled = idx.get("enabled").and_then(Value::as_bool).unwrap_or(true);
                    if !enabled {
                        continue;
                    }
                    let circuit_open = idx.get("circuit_open_until").is_some_and(|v| !v.is_null());
                    let last_err = idx
                        .get("last_error")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    let failures = idx
                        .get("consecutive_failures")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    if circuit_open || last_err.is_some() || failures > 0 {
                        let name = redact_multiline_log_text(
                            idx.get("name")
                                .or_else(|| idx.get("id"))
                                .and_then(Value::as_str)
                                .unwrap_or("unknown"),
                        );
                        let detail =
                            redact_multiline_log_text(last_err.unwrap_or("circuit breaker open"));
                        warnings.push(json!({
                            "source": "IndexerStatusCheck",
                            "type": if circuit_open { "error" } else { "warning" },
                            "message": format!("Indexer '{name}' is unhealthy: {detail}"),
                            "wikiUrl": "",
                        }));
                    }
                }
            }
        }
        Err(e) if e.is_module_unavailable() => {}
        Err(e) => {
            warnings.push(json!({
                "source": "IndexerStatusCheck",
                "type": "error",
                "message": redact_multiline_log_text(&format!("Failed to query indexers: {e}")),
                "wikiUrl": "",
            }));
        }
    }

    match cache.get_status_value(&st).await {
        Ok(status) => {
            if status
                .get("runtime_mutations_locked")
                .and_then(Value::as_bool)
                == Some(true)
            {
                warnings.push(json!({
                    "source": "RuntimePolicyCheck",
                    "type": "warning",
                    "message": "Runtime mutations are currently locked",
                    "wikiUrl": "",
                }));
            }
            if let Some(clients) = status.get("clients").and_then(Value::as_array) {
                for c in clients {
                    if c.get("reachable").and_then(Value::as_bool) == Some(false) {
                        let label = c
                            .get("kind")
                            .or_else(|| c.get("name"))
                            .and_then(Value::as_str)
                            .unwrap_or("download client");
                        warnings.push(json!({
                            "source": "DownloadClientCheck",
                            "type": "error",
                            "message": format!("Download client '{label}' is unreachable"),
                            "wikiUrl": "",
                        }));
                    }
                }
            }
        }
        Err(e) => {
            warnings.push(json!({
                "source": "SystemHealthCheck",
                "type": "error",
                "message": redact_multiline_log_text(&format!("System status check failed: {e}")),
                "wikiUrl": "",
            }));
        }
    }

    Json(Value::Array(warnings)).into_response()
}

pub(crate) fn normalize_paging(q: &PagingQuery, default_page_size: usize) -> (usize, usize) {
    let page = q.page.unwrap_or(1).max(1);
    let page_size = q.page_size.unwrap_or(default_page_size).clamp(1, 500);
    (page, page_size)
}

pub(crate) fn paginate_arr_response(mut val: Value, page: usize, page_size: usize) -> Value {
    let page = page.max(1);
    let page_size = page_size.clamp(1, 500);
    let offset = (page - 1).saturating_mul(page_size);
    if let Some(map) = val.as_object_mut() {
        if let Some(records) = map.get("records").and_then(Value::as_array) {
            let total = map
                .get("totalRecords")
                .and_then(Value::as_u64)
                .map(|n| n as usize)
                .unwrap_or(records.len())
                .max(records.len());
            let sliced: Vec<Value> = records
                .iter()
                .skip(offset)
                .take(page_size)
                .cloned()
                .collect();
            map.insert("records".to_string(), Value::Array(sliced));
            map.insert("page".to_string(), json!(page));
            map.insert("pageSize".to_string(), json!(page_size));
            map.insert("totalRecords".to_string(), json!(total));
        }
    }
    val
}

pub(crate) fn parse_episode_monitor_request(
    body: &Value,
) -> std::result::Result<(Vec<u64>, bool), Response> {
    let Some(monitored) = body.get("monitored").and_then(Value::as_bool) else {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "'monitored' boolean is required",
        ));
    };
    let Some(arr) = body.get("episodeIds").and_then(Value::as_array) else {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "'episodeIds' array is required",
        ));
    };
    if arr.is_empty() {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "'episodeIds' must not be empty",
        ));
    }
    let mut seen = HashSet::with_capacity(arr.len());
    let mut ids = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(id) = item.as_u64().filter(|&id| id > 0) else {
            return Err(json_err(
                StatusCode::BAD_REQUEST,
                "'episodeIds' entries must be positive integers",
            ));
        };
        if seen.insert(id) {
            ids.push(id);
        }
    }
    Ok((ids, monitored))
}

fn colon_format_to_arr_str(fmt: ColonReplacementFormat) -> &'static str {
    match fmt {
        ColonReplacementFormat::Delete => "delete",
        ColonReplacementFormat::Dash => "dash",
        ColonReplacementFormat::SpaceDash => "spaceDash",
        ColonReplacementFormat::SpaceDashSpace => "spaceDashSpace",
        ColonReplacementFormat::Smart => "smart",
        ColonReplacementFormat::Custom => "custom",
    }
}

fn multi_episode_style_to_arr_str(style: MultiEpisodeStyle) -> &'static str {
    match style {
        MultiEpisodeStyle::Extend => "extend",
        MultiEpisodeStyle::Duplicate => "duplicate",
        MultiEpisodeStyle::Repeat => "repeat",
        MultiEpisodeStyle::Scene => "scene",
        MultiEpisodeStyle::Range => "range",
        MultiEpisodeStyle::PrefixedRange => "prefixedRange",
    }
}

fn sonarr_naming_to_arr_v3(cfg: &SonarrNamingConfig) -> Value {
    json!({
        "id": 1,
        "renameEpisodes": cfg.rename_episodes,
        "replaceIllegalCharacters": cfg.replace_illegal_characters,
        "colonReplacementFormat": colon_format_to_arr_str(cfg.colon_replacement_format),
        "customColonReplacementFormat": cfg.custom_colon_replacement_format,
        "multiEpisodeStyle": multi_episode_style_to_arr_str(cfg.multi_episode_style),
        "standardEpisodeFormat": cfg.standard_episode_format,
        "dailyEpisodeFormat": cfg.daily_episode_format,
        "animeEpisodeFormat": cfg.anime_episode_format,
        "seriesFolderFormat": cfg.series_folder_format,
        "seasonFolderFormat": cfg.season_folder_format,
        "specialsFolderFormat": cfg.specials_folder_format,
        "includeSeriesTitle": true,
        "includeEpisodeTitle": true,
        "includeQuality": false,
        "numberStyle": 0,
    })
}

fn radarr_naming_to_arr_v3(cfg: &RadarrNamingConfig) -> Value {
    json!({
        "id": 1,
        "renameMovies": cfg.rename_movies,
        "replaceIllegalCharacters": cfg.replace_illegal_characters,
        "colonReplacementFormat": colon_format_to_arr_str(cfg.colon_replacement_format),
        "customColonReplacementFormat": cfg.custom_colon_replacement_format,
        "standardMovieFormat": cfg.standard_movie_format,
        "movieFolderFormat": cfg.movie_folder_format,
        "includeQuality": false,
    })
}

fn value_to_sonarr_naming(val: &Value) -> SonarrNamingConfig {
    if let Ok(cfg) = serde_json::from_value::<SonarrNamingConfig>(val.clone()) {
        return cfg;
    }
    SonarrNamingConfig::from_arr_v3_json(val).unwrap_or_default()
}

fn value_to_radarr_naming(val: &Value) -> RadarrNamingConfig {
    if let Ok(cfg) = serde_json::from_value::<RadarrNamingConfig>(val.clone()) {
        return cfg;
    }
    RadarrNamingConfig::from_arr_v3_json(val).unwrap_or_default()
}

pub async fn config_naming_get(
    st: WebAppState,
    domain: ArrCompatDomain,
    headers: HeaderMap,
    q: ApiKeyQuery,
) -> Response {
    if !check_arr_auth(&st.cfg, domain, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let val = match st.control.naming_config_get(domain.media_kind()).await {
        Ok(v) => v,
        Err(e) if e.is_module_unavailable() => Value::Null,
        Err(e) => return monarr_err_response(&e),
    };
    let out = match domain {
        ArrCompatDomain::Sonarr => {
            let cfg = if val.is_null() {
                SonarrNamingConfig::default()
            } else {
                value_to_sonarr_naming(&val)
            };
            sonarr_naming_to_arr_v3(&cfg)
        }
        ArrCompatDomain::Radarr => {
            let cfg = if val.is_null() {
                RadarrNamingConfig::default()
            } else {
                value_to_radarr_naming(&val)
            };
            radarr_naming_to_arr_v3(&cfg)
        }
    };
    Json(out).into_response()
}

fn validate_naming_object_fields(
    obj: &serde_json::Map<String, Value>,
    bool_keys: &[&str],
    str_keys: &[&str],
    enum_keys: &[&str],
) -> std::result::Result<(), Response> {
    let mut matched = 0usize;
    for (k, v) in obj {
        if bool_keys.contains(&k.as_str()) {
            matched += 1;
            if !v.is_boolean() {
                return Err(json_err(
                    StatusCode::BAD_REQUEST,
                    format!("naming config field '{k}' must be a boolean"),
                ));
            }
        } else if str_keys.contains(&k.as_str()) {
            matched += 1;
            if !v.is_string() {
                return Err(json_err(
                    StatusCode::BAD_REQUEST,
                    format!("naming config field '{k}' must be a string"),
                ));
            }
        } else if enum_keys.contains(&k.as_str()) {
            matched += 1;
            if !(v.is_string() || v.is_u64()) {
                return Err(json_err(
                    StatusCode::BAD_REQUEST,
                    format!("naming config field '{k}' must be a string or integer"),
                ));
            }
        }
    }
    if matched == 0 {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "naming config payload contains no recognized naming fields",
        ));
    }
    Ok(())
}

pub async fn config_naming_put(
    st: WebAppState,
    domain: ArrCompatDomain,
    headers: HeaderMap,
    q: ApiKeyQuery,
    body: Value,
) -> Response {
    if !check_arr_auth(&st.cfg, domain, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let Some(obj) = body.as_object() else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "naming config body must be a JSON object",
        );
    };
    let (normalized_store, arr_resp) = match domain {
        ArrCompatDomain::Sonarr => {
            if let Err(resp) = validate_naming_object_fields(
                obj,
                &[
                    "renameEpisodes",
                    "rename_episodes",
                    "replaceIllegalCharacters",
                    "replace_illegal_characters",
                ],
                &[
                    "customColonReplacementFormat",
                    "custom_colon_replacement_format",
                    "standardEpisodeFormat",
                    "standard_episode_format",
                    "dailyEpisodeFormat",
                    "daily_episode_format",
                    "animeEpisodeFormat",
                    "anime_episode_format",
                    "seriesFolderFormat",
                    "series_folder_format",
                    "seasonFolderFormat",
                    "season_folder_format",
                    "specialsFolderFormat",
                    "specials_folder_format",
                ],
                &[
                    "colonReplacementFormat",
                    "colon_replacement_format",
                    "multiEpisodeStyle",
                    "multi_episode_style",
                ],
            ) {
                return resp;
            }
            let Some(cfg) = serde_json::from_value::<SonarrNamingConfig>(body.clone())
                .ok()
                .or_else(|| SonarrNamingConfig::from_arr_v3_json(&body))
            else {
                return json_err(
                    StatusCode::BAD_REQUEST,
                    "invalid Sonarr naming config payload",
                );
            };
            let store = match serde_json::to_value(&cfg) {
                Ok(v) => v,
                Err(_) => {
                    return json_err(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "failed to serialize naming config",
                    );
                }
            };
            let resp = sonarr_naming_to_arr_v3(&cfg);
            (store, resp)
        }
        ArrCompatDomain::Radarr => {
            if let Err(resp) = validate_naming_object_fields(
                obj,
                &[
                    "renameMovies",
                    "rename_movies",
                    "replaceIllegalCharacters",
                    "replace_illegal_characters",
                ],
                &[
                    "customColonReplacementFormat",
                    "custom_colon_replacement_format",
                    "standardMovieFormat",
                    "standard_movie_format",
                    "movieFolderFormat",
                    "movie_folder_format",
                ],
                &["colonReplacementFormat", "colon_replacement_format"],
            ) {
                return resp;
            }
            let Some(cfg) = serde_json::from_value::<RadarrNamingConfig>(body.clone())
                .ok()
                .or_else(|| RadarrNamingConfig::from_arr_v3_json(&body))
            else {
                return json_err(
                    StatusCode::BAD_REQUEST,
                    "invalid Radarr naming config payload",
                );
            };
            let store = match serde_json::to_value(&cfg) {
                Ok(v) => v,
                Err(_) => {
                    return json_err(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "failed to serialize naming config",
                    );
                }
            };
            let resp = radarr_naming_to_arr_v3(&cfg);
            (store, resp)
        }
    };
    match st
        .control
        .naming_config_set(domain.media_kind(), normalized_store)
        .await
    {
        Ok(_) => Json(arr_resp).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub async fn config_host_get(
    st: WebAppState,
    domain: ArrCompatDomain,
    headers: HeaderMap,
    q: ApiKeyQuery,
) -> Response {
    config_host_get_with_cfg(&st, &st.cfg, domain, headers, q).await
}

pub(crate) async fn config_host_get_with_cfg(
    st: &WebAppState,
    cfg: &WebConfig,
    domain: ArrCompatDomain,
    headers: HeaderMap,
    q: ApiKeyQuery,
) -> Response {
    if !check_arr_auth(cfg, domain, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let cfg_val = st
        .control
        .get_redacted_config()
        .await
        .unwrap_or(Value::Null);
    let instance_name = cfg_val
        .pointer("/general/instance_name")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(|s| match domain {
            ArrCompatDomain::Sonarr => format!("{s} (Sonarr Compat)"),
            ArrCompatDomain::Radarr => format!("{s} (Radarr Compat)"),
        })
        .unwrap_or_else(|| match domain {
            ArrCompatDomain::Sonarr => "Monarr (Sonarr Compat)".to_string(),
            ArrCompatDomain::Radarr => "Monarr (Radarr Compat)".to_string(),
        });
    let (bind_addr, port) = cfg
        .bind_addr
        .rsplit_once(':')
        .map(|(h, p)| {
            (
                if h.is_empty() { "*" } else { h },
                p.parse::<u16>().unwrap_or(8787),
            )
        })
        .unwrap_or(("*", 8787));
    let auth_method = derive_authentication_mode(cfg, domain);
    let auth_required = if auth_method == "none" || cfg.auth_bypass_local_lan {
        "disabledForLocalAddresses"
    } else {
        "enabled"
    };
    let url_base = match domain {
        ArrCompatDomain::Sonarr => "/sonarr",
        ArrCompatDomain::Radarr => "/radarr",
    };
    let branch = match domain {
        ArrCompatDomain::Sonarr => "main",
        ArrCompatDomain::Radarr => "master",
    };
    Json(json!({
        "id": 1,
        "bindAddress": bind_addr,
        "port": port,
        "sslPort": 9898,
        "enableSsl": false,
        "launchBrowser": false,
        "authenticationMethod": auth_method,
        "authenticationRequired": auth_required,
        "analyticsEnabled": false,
        "username": "",
        "password": "",
        "passwordConfirmation": "",
        "logLevel": cfg_val.pointer("/general/log_level").and_then(Value::as_str).unwrap_or("info"),
        "consoleLogLevel": "",
        "branch": branch,
        "apiKey": "[REDACTED]",
        "sslCertPath": "",
        "sslCertPassword": "",
        "urlBase": url_base,
        "instanceName": instance_name,
        "applicationUrl": "",
        "updateAutomatically": false,
        "updateMechanism": "docker",
        "updateScriptPath": "",
        "proxyEnabled": false,
        "proxyType": "http",
        "proxyHostname": "",
        "proxyPort": 8080,
        "proxyUsername": "",
        "proxyPassword": "",
        "proxyBypassFilter": "",
        "proxyBypassLocalAddresses": true,
        "certificateValidation": "enabled",
        "backupFolder": "Backups",
        "backupInterval": 7,
        "backupRetention": 28,
    }))
    .into_response()
}

/// Sonarr/Radarr "Use Hardlinks instead of Copy", derived from the import mode in effect.
pub(crate) fn imports_use_hardlinks(cfg: &Value) -> bool {
    matches!(
        cfg.pointer("/storage/import_mode").and_then(Value::as_str),
        None | Some("hardlink" | "hardlink_or_copy")
    )
}

/// Config patch for a `config/mediamanagement` PUT. Clients send the whole object back, so
/// `copyUsingHardlinks` only changes the import mode when it differs from the current value;
/// an echo must not turn `move` or `reflink` into `copy`.
pub(crate) async fn mediamanagement_patch(
    st: &WebAppState,
    body: &Value,
) -> std::result::Result<serde_json::Map<String, Value>, Response> {
    let mut patch = serde_json::Map::new();
    if let Some(wanted) = body.get("copyUsingHardlinks").and_then(Value::as_bool) {
        let cfg = st
            .control
            .get_redacted_config()
            .await
            .map_err(|e| monarr_err_response(&e))?;
        if wanted != imports_use_hardlinks(&cfg) {
            let mode = if wanted { "hardlink_or_copy" } else { "copy" };
            patch.insert("storage".to_string(), json!({ "import_mode": mode }));
        }
    }
    if let Some(extra) = body.get("importExtraFiles").and_then(Value::as_bool) {
        patch.insert(
            "media".to_string(),
            json!({ "artwork_sidecar_read": extra }),
        );
    }
    Ok(patch)
}

pub async fn config_mediamanagement_get(
    st: WebAppState,
    domain: ArrCompatDomain,
    headers: HeaderMap,
    q: ApiKeyQuery,
) -> Response {
    if !check_arr_auth(&st.cfg, domain, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let cfg_val = st
        .control
        .get_redacted_config()
        .await
        .unwrap_or(Value::Null);
    let copy_using_hardlinks = imports_use_hardlinks(&cfg_val);
    let import_extra_files = cfg_val
        .pointer("/media/artwork_sidecar_read")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut out = json!({
        "id": 1,
        "recycleBin": "",
        "recycleBinCleanupDays": 7,
        "downloadPropersAndRepacks": "preferAndUpgrade",
        "deleteEmptyFolders": false,
        "fileDate": "none",
        "rescanAfterRefresh": "always",
        "setPermissionsLinux": false,
        "chmodFolder": "755",
        "chownGroup": "",
        "skipFreeSpaceCheckWhenImporting": false,
        "minimumFreeSpaceWhenImporting": 100,
        "copyUsingHardlinks": copy_using_hardlinks,
        "enableMediaInfo": true,
        "importExtraFiles": import_extra_files,
        "extraFileExtensions": "srt",
    });
    if let Some(obj) = out.as_object_mut() {
        match domain {
            ArrCompatDomain::Sonarr => {
                obj.insert(
                    "autoUnmonitorPreviouslyDownloadedEpisodes".into(),
                    json!(false),
                );
                obj.insert("createEmptySeriesFolders".into(), json!(false));
                obj.insert("episodeTitleRequired".into(), json!("always"));
            }
            ArrCompatDomain::Radarr => {
                obj.insert(
                    "autoUnmonitorPreviouslyDownloadedMovies".into(),
                    json!(false),
                );
                obj.insert("createEmptyMovieFolders".into(), json!(false));
            }
        }
    }
    Json(out).into_response()
}

fn parse_host_port_ssl(raw_url: &str, default_port: u16) -> (String, u16, bool, String) {
    if let Ok(parsed) = url::Url::parse(raw_url.trim()) {
        let use_ssl = parsed.scheme().eq_ignore_ascii_case("https");
        let host = parsed.host_str().unwrap_or("127.0.0.1").to_string();
        let port = parsed
            .port()
            .unwrap_or(if use_ssl { 443 } else { default_port });
        let base_path = parsed.path().trim_matches('/').to_string();
        return (host, port, use_ssl, base_path);
    }
    ("127.0.0.1".to_string(), default_port, false, String::new())
}

pub(crate) async fn download_clients_list(
    st: WebAppState,
    cache: &WebReadCache,
    domain: ArrCompatDomain,
    headers: HeaderMap,
    q: ApiKeyQuery,
) -> Response {
    if !check_arr_auth(&st.cfg, domain, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let cfg_val = st
        .control
        .get_redacted_config()
        .await
        .unwrap_or(Value::Null);
    let status_val = cache.get_status_value(&st).await.unwrap_or(Value::Null);
    let category_field = match domain {
        ArrCompatDomain::Sonarr => "tvCategory",
        ArrCompatDomain::Radarr => "movieCategory",
    };
    let default_category = match domain {
        ArrCompatDomain::Sonarr => cfg_val
            .pointer("/media/tv_download_category")
            .and_then(Value::as_str)
            .unwrap_or("tv-sonarr"),
        ArrCompatDomain::Radarr => cfg_val
            .pointer("/media/movie_download_category")
            .and_then(Value::as_str)
            .unwrap_or("radarr"),
    };

    let mut clients_out: Vec<Value> = Vec::new();
    let mut next_id: u64 = 1;

    let mut push_qbit = |qb: &Value, fallback_name: &str| {
        let Some(url_str) = qb
            .get("url")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        else {
            return;
        };
        let (host, port, use_ssl, url_base) = parse_host_port_ssl(url_str, 8080);
        let name = qb
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(fallback_name);
        let username = qb.get("username").and_then(Value::as_str).unwrap_or("");
        let cat = qb
            .get("default_category")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(default_category);
        clients_out.push(json!({
            "id": next_id,
            "enable": true,
            "protocol": "torrent",
            "priority": 1,
            "removeCompletedDownloads": false,
            "removeFailedDownloads": true,
            "name": name,
            "fields": [
                { "name": "host", "value": host },
                { "name": "port", "value": port },
                { "name": "useSsl", "value": use_ssl },
                { "name": "urlBase", "value": url_base },
                { "name": "username", "value": username },
                { "name": "password", "value": "[REDACTED]" },
                { "name": category_field, "value": cat },
            ],
            "implementationName": "qBittorrent",
            "implementation": "QBittorrent",
            "configContract": "QBittorrentSettings",
            "tags": [],
        }));
        next_id += 1;
    };

    if let Some(qb) = cfg_val.pointer("/clients/qbittorrent") {
        if !qb.is_null() {
            push_qbit(qb, "qBittorrent");
        }
    }
    if let Some(instances) = cfg_val
        .pointer("/clients/qbittorrent_instances")
        .and_then(Value::as_array)
    {
        for (idx, inst) in instances.iter().enumerate() {
            let fallback = format!("qBittorrent {}", idx + 2);
            push_qbit(inst, &fallback);
        }
    }

    let usenet_servers = cfg_val
        .pointer("/usenet/servers")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if !usenet_servers.is_empty() {
        for srv in usenet_servers {
            let name = srv
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("Monarr Usenet");
            let host = srv.get("host").and_then(Value::as_str).unwrap_or("");
            let port = srv.get("port").and_then(Value::as_u64).unwrap_or(563);
            let use_ssl = srv.get("use_tls").and_then(Value::as_bool).unwrap_or(true);
            let username = srv.get("username").and_then(Value::as_str).unwrap_or("");
            clients_out.push(json!({
                "id": next_id,
                "enable": true,
                "protocol": "usenet",
                "priority": 1,
                "removeCompletedDownloads": false,
                "removeFailedDownloads": true,
                "name": name,
                "fields": [
                    { "name": "host", "value": host },
                    { "name": "port", "value": port },
                    { "name": "useSsl", "value": use_ssl },
                    { "name": "username", "value": username },
                    { "name": "password", "value": "[REDACTED]" },
                    { "name": category_field, "value": default_category },
                ],
                "implementationName": "Monarr Usenet",
                "implementation": "MonarrUsenet",
                "configContract": "MonarrUsenetSettings",
                "tags": [],
            }));
            next_id += 1;
        }
    } else if status_val
        .get("clients")
        .and_then(Value::as_array)
        .is_some_and(|arr| {
            arr.iter().any(|c| {
                c.get("kind")
                    .and_then(Value::as_str)
                    .is_some_and(|k| k.eq_ignore_ascii_case("usenet"))
            })
        })
    {
        clients_out.push(json!({
            "id": next_id,
            "enable": true,
            "protocol": "usenet",
            "priority": 1,
            "removeCompletedDownloads": false,
            "removeFailedDownloads": true,
            "name": "Monarr Usenet",
            "fields": [
                { "name": category_field, "value": default_category },
            ],
            "implementationName": "Monarr Usenet",
            "implementation": "MonarrUsenet",
            "configContract": "MonarrUsenetSettings",
            "tags": [],
        }));
    }

    // Fallback: if get_redacted_config() was minimal (e.g. test mock) and status_json reported qbit.
    if clients_out.is_empty() {
        if let Some(status_clients) = status_val.get("clients").and_then(Value::as_array) {
            for (idx, c) in status_clients.iter().enumerate() {
                let kind = c.get("kind").and_then(Value::as_str).unwrap_or("torrent");
                let protocol = if kind.eq_ignore_ascii_case("usenet") {
                    "usenet"
                } else {
                    "torrent"
                };
                let name = c.get("name").and_then(Value::as_str).unwrap_or(kind);
                clients_out.push(json!({
                    "id": idx + 1,
                    "enable": true,
                    "protocol": protocol,
                    "priority": 1,
                    "removeCompletedDownloads": false,
                    "removeFailedDownloads": true,
                    "name": name,
                    "fields": [{ "name": category_field, "value": default_category }],
                    "implementationName": name,
                    "implementation": if kind.eq_ignore_ascii_case("qbittorrent") { "QBittorrent" } else { name },
                    "configContract": "DownloadClientSettings",
                    "tags": [],
                }));
            }
        }
    }

    let mut out = Value::Array(clients_out);
    redact_json_secrets(&mut out);
    Json(out).into_response()
}

pub async fn notifications_list(
    st: WebAppState,
    domain: ArrCompatDomain,
    headers: HeaderMap,
    q: ApiKeyQuery,
) -> Response {
    if !check_arr_auth(&st.cfg, domain, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let cfg_val = st
        .control
        .get_redacted_config()
        .await
        .unwrap_or(Value::Null);
    let channels = cfg_val
        .pointer("/arr/notifications/channels")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut out = Vec::with_capacity(channels.len());
    for (idx, ch) in channels.iter().enumerate() {
        let name = ch
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("Notification");
        let kind = ch.get("kind").and_then(Value::as_str).unwrap_or("webhook");
        let enabled = ch.get("enabled").and_then(Value::as_bool).unwrap_or(false);
        let raw_target = ch.get("target").and_then(Value::as_str).unwrap_or("");
        let safe_target = if raw_target.trim().starts_with("http://")
            || raw_target.trim().starts_with("https://")
        {
            redact_url_secrets(raw_target.trim())
        } else {
            raw_target.trim().to_string()
        };
        let mut fields = vec![
            json!({ "name": "url", "value": safe_target }),
            json!({ "name": "channelType", "value": kind }),
        ];
        if ch
            .get("webhook_secret")
            .is_some_and(|v| !v.is_null() && v.as_str() != Some(""))
        {
            fields.push(json!({ "name": "webhookSecret", "value": "[REDACTED]" }));
        }
        let mut item = json!({
            "id": idx + 1,
            "name": name,
            "fields": fields,
            "implementationName": kind,
            "implementation": if kind.eq_ignore_ascii_case("webhook") { "Webhook" } else { kind },
            "configContract": "WebhookSettings",
            "onGrab": enabled,
            "onDownload": enabled,
            "onUpgrade": enabled,
            "onRename": false,
            "onHealthIssue": enabled,
            "supportsOnGrab": true,
            "supportsOnDownload": true,
            "supportsOnUpgrade": true,
            "tags": [],
        });
        if let Some(obj) = item.as_object_mut() {
            match domain {
                ArrCompatDomain::Sonarr => {
                    obj.insert("onSeriesDelete".into(), json!(enabled));
                    obj.insert("onEpisodeFileDelete".into(), json!(enabled));
                }
                ArrCompatDomain::Radarr => {
                    obj.insert("onMovieDelete".into(), json!(enabled));
                    obj.insert("onMovieFileDelete".into(), json!(enabled));
                }
            }
        }
        out.push(item);
    }

    let mut val = Value::Array(out);
    redact_json_secrets(&mut val);
    Json(val).into_response()
}

pub async fn system_backup_list(
    st: WebAppState,
    domain: ArrCompatDomain,
    headers: HeaderMap,
    q: ApiKeyQuery,
) -> Response {
    if !check_arr_auth(&st.cfg, domain, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match st.control.arr_compat_backups_list(domain.as_str()).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn queue_details_list(
    st: WebAppState,
    cache: &WebReadCache,
    domain: ArrCompatDomain,
    headers: HeaderMap,
    q: QueueDetailsQuery,
) -> Response {
    if !check_arr_auth(&st.cfg, domain, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let episode_ids = match parse_csv_u64(q.episode_ids.as_deref()) {
        Ok(ids) => ids,
        Err(resp) => return resp,
    };
    let queue_val = match domain {
        ArrCompatDomain::Sonarr => cache.get_sonarr_queue(&st).await,
        ArrCompatDomain::Radarr => cache.get_radarr_queue(&st).await,
    };
    let queue_val = match queue_val {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    let records = queue_val
        .get("records")
        .and_then(Value::as_array)
        .or_else(|| queue_val.as_array())
        .cloned()
        .unwrap_or_default();

    let filtered: Vec<Value> = records
        .into_iter()
        .filter(|rec| {
            if let Some(sid) = q.series_id {
                if rec.get("seriesId").and_then(Value::as_u64) != Some(sid) {
                    return false;
                }
            }
            if let Some(mid) = q.movie_id {
                if rec.get("movieId").and_then(Value::as_u64) != Some(mid) {
                    return false;
                }
            }
            if let Some(ref ep_ids) = episode_ids {
                let rec_ep = rec.get("episodeId").and_then(Value::as_u64);
                if !rec_ep.is_some_and(|id| ep_ids.contains(&id)) {
                    return false;
                }
            }
            true
        })
        .collect();

    Json(Value::Array(filtered)).into_response()
}

pub(crate) async fn queue_grab_by_id(
    st: WebAppState,
    cache: &WebReadCache,
    domain: ArrCompatDomain,
    headers: HeaderMap,
    id: u64,
    q: ApiKeyQuery,
) -> Response {
    if !check_arr_auth(&st.cfg, domain, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if id == 0 {
        return json_err(StatusCode::BAD_REQUEST, "invalid queue item id");
    }
    if let Ok(status_val) = st.control.status_json().await {
        if status_val
            .get("runtime_mutations_locked")
            .and_then(Value::as_bool)
            == Some(true)
        {
            return json_err(
                StatusCode::FORBIDDEN,
                "runtime mutations are currently locked",
            );
        }
    }

    // A UI cache is suitable for display only. A row may have been
    // removed or reassigned since the last details request.
    let queue = match domain {
        ArrCompatDomain::Sonarr => st.control.sonarr_compat_queue().await,
        ArrCompatDomain::Radarr => st.control.radarr_compat_queue().await,
    };
    let queue = match queue {
        Ok(value) => value,
        Err(error) => return monarr_err_response(&error),
    };
    let mut records = queue
        .get("records")
        .unwrap_or(&queue)
        .as_array()
        .into_iter()
        .flatten()
        .filter(|row| row.get("id").and_then(Value::as_u64) == Some(id));
    let Some(matched) = records.next() else {
        return json_err(StatusCode::NOT_FOUND, format!("queue item {id} not found"));
    };
    if records.next().is_some() {
        return json_err(StatusCode::CONFLICT, "queue ID is ambiguous");
    }

    if let Some(hash) = matched
        .get("downloadId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        match st
            .control
            .control_transfer(hash, TransferAction::Resume, DeletePolicy::TorrentOnly)
            .await
        {
            Ok(()) => {
                cache.invalidate_transfers().await;
                return Json(json!({ "id": id, "downloadId": hash, "grabbed": true }))
                    .into_response();
            }
            Err(e) if e.is_module_unavailable() => {}
            Err(e) => return monarr_err_response(&e),
        }
    }

    match st
        .control
        .arr_compat_command_execute(
            domain.as_str(),
            json!({
                "name": "QueueGrab",
                "queueId": id,
                "downloadId": matched.get("downloadId").cloned().unwrap_or(Value::Null),
            }),
        )
        .await
    {
        Ok(cmd) => {
            cache.invalidate_transfers().await;
            Json(cmd).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct ImportModeControl(&'static str);

    #[async_trait::async_trait]
    impl monarr_kernel::ControlPlane for ImportModeControl {
        async fn status_json(&self) -> monarr_core::Result<Value> {
            Ok(json!({}))
        }
        async fn list_modules(&self) -> Vec<monarr_core::ModuleDescriptor> {
            Vec::new()
        }
        async fn toggle_module(
            &self,
            _id: monarr_core::ModuleId,
            _enabled: bool,
        ) -> monarr_core::Result<monarr_core::ModuleDescriptor> {
            Err(monarr_core::MonarrError::ModuleUnavailable("test".into()))
        }
        async fn get_redacted_config(&self) -> monarr_core::Result<Value> {
            Ok(json!({ "storage": { "import_mode": self.0 } }))
        }
        async fn patch_config(&self, patch: Value) -> monarr_core::Result<Value> {
            Ok(patch)
        }
    }

    #[tokio::test]
    async fn copy_using_hardlinks_follows_and_changes_the_real_import_mode() {
        for (mode, shown, flipped) in [
            ("hardlink", true, "copy"),
            ("hardlink_or_copy", true, "copy"),
            ("copy", false, "hardlink_or_copy"),
            ("move", false, "hardlink_or_copy"),
            ("reflink", false, "hardlink_or_copy"),
        ] {
            let st = WebAppState {
                cfg: crate::WebConfig::default(),
                control: std::sync::Arc::new(ImportModeControl(mode)),
                mcp: None,
                events: monarr_core::EventBus::default(),
            };
            let cfg = st.control.get_redacted_config().await.unwrap();
            assert_eq!(imports_use_hardlinks(&cfg), shown, "{mode}");

            // Sending back what GET showed must not touch the mode.
            let echo = mediamanagement_patch(&st, &json!({ "copyUsingHardlinks": shown }))
                .await
                .unwrap();
            assert!(echo.is_empty(), "{mode}: {echo:?}");

            let patch = mediamanagement_patch(&st, &json!({ "copyUsingHardlinks": !shown }))
                .await
                .unwrap();
            assert_eq!(patch["storage"]["import_mode"], flipped, "{mode}");
        }
    }

    #[test]
    fn normalizes_custom_format_and_hydrates_quality_profile_format_items_v3() {
        let raw_cf = json!({
            "id": "trash:movie:dv-hdr10",
            "name": "DV HDR10",
            "include_when_renaming": true,
            "specifications": [
                {
                    "name": "Dolby Vision",
                    "implementation": "ReleaseTitleSpecification",
                    "negate": false,
                    "required": true,
                    "fields": { "value": "\\bDV\\b" }
                }
            ]
        });
        // The id comes from the stored id alone, never from the position given as a fallback.
        let cf_id = monarr_scoring::compat_row_id("trash:movie:dv-hdr10");
        let v3_cf = normalize_custom_format_v3(&raw_cf, 17, MediaKind::Movie);
        assert_eq!(v3_cf["id"], cf_id);
        assert_eq!(v3_cf["name"], "DV HDR10");
        assert_eq!(v3_cf["includeCustomFormatWhenRenaming"], true);
        assert!(v3_cf["specifications"].is_array());

        let ccf = CustomFormat::from_canonical_or_arr_json(&v3_cf, MediaKind::Movie).unwrap();
        let mut qp = ArrQualityProfile::preset("uhd-remux", MediaKind::Movie);
        qp.format_scores.insert("DV HDR10".to_string(), 1500);
        let qp_val = serde_json::to_value(&qp).unwrap();

        let v3_qp =
            normalize_quality_profile_v3(&qp_val, 6, MediaKind::Movie, &[(cf_id, &ccf.format)]);
        assert_eq!(v3_qp["id"], 6);
        let format_items = v3_qp["formatItems"].as_array().unwrap();
        assert_eq!(format_items.len(), 1);
        assert_eq!(format_items[0]["format"], cf_id);
        assert_eq!(format_items[0]["name"], "DV HDR10");
        assert_eq!(format_items[0]["score"], 1500);
    }

    #[tokio::test]
    async fn read_log_tail_bounded_reads_only_trailing_bytes() {
        let path = std::env::temp_dir().join(format!("monarr-tail-{}.log", uuid::Uuid::new_v4()));
        let payload = format!("{}TAIL_MARKER", "A".repeat(4096));
        std::fs::write(&path, payload.as_bytes()).unwrap();
        let tail = read_log_tail_bounded(path.clone(), 64).await.unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(tail.len(), 64);
        assert!(String::from_utf8_lossy(&tail).ends_with("TAIL_MARKER"));
        assert!(String::from_utf8_lossy(&tail).starts_with('A'));
    }

    #[test]
    fn candidate_handle_cache_redacts_secrets_and_enforces_scope() {
        let raw = json!({
            "id": "rel-1",
            "title": "Movie.2026.1080p",
            "download_url": "https://tracker.example/dl?passkey=SECRET123&apikey=KEY456"
        });
        let handle = store_candidate_handle(ArrCompatDomain::Radarr, "item-a", raw.clone());
        let redacted = redact_candidate_for_response(&raw, &handle);
        let serialized = serde_json::to_string(&redacted).unwrap();
        assert!(!serialized.contains("SECRET123"));
        assert!(!serialized.contains("KEY456"));
        assert_eq!(redacted["candidate_handle"], handle);
        assert_eq!(redacted["download_url"], "[REDACTED]");
        assert_eq!(
            resolve_candidate_handle(&handle, ArrCompatDomain::Radarr, "item-a"),
            Some(raw)
        );
        assert!(resolve_candidate_handle(&handle, ArrCompatDomain::Sonarr, "item-a").is_none());
        assert!(resolve_candidate_handle(&handle, ArrCompatDomain::Radarr, "item-b").is_none());
    }

    #[test]
    fn infra_write_auth_blocks_scoped_compat_key_when_main_token_differs() {
        let cfg = WebConfig {
            auth_token: Some(monarr_core::SecretString::new("admin-secret")),
            sonarr_compat_api_key: Some(monarr_core::SecretString::new("sonarr-scoped")),
            ..Default::default()
        };
        let mut scoped_headers = HeaderMap::new();
        scoped_headers.insert("x-api-key", "sonarr-scoped".parse().unwrap());
        let err = check_arr_infra_write_auth(&cfg, ArrCompatDomain::Sonarr, &scoped_headers, None)
            .unwrap_err();
        assert_eq!(err.status(), StatusCode::FORBIDDEN);

        let mut admin_headers = HeaderMap::new();
        admin_headers.insert("x-api-key", "admin-secret".parse().unwrap());
        assert!(
            check_arr_infra_write_auth(&cfg, ArrCompatDomain::Sonarr, &admin_headers, None).is_ok()
        );
    }

    #[test]
    fn download_client_host_and_url_base_reject_injection() {
        assert!(validate_download_client_host_and_base("user@evil.example", "").is_err());
        assert!(validate_download_client_host_and_base("host?x=1", "").is_err());
        assert!(validate_download_client_host_and_base("host#frag", "").is_err());
        assert!(validate_download_client_host_and_base("127.0.0.1", "/ok/../bad").is_err());
        assert!(validate_download_client_host_and_base("127.0.0.1", "/ok?a=1").is_err());
        assert_eq!(
            validate_download_client_host_and_base("[::1]", "qbit/").unwrap(),
            "/qbit"
        );
    }

    #[test]
    fn manual_import_path_validator_checks_items_container() {
        let bad = json!({ "items": [{ "path": "/media/../etc/passwd" }] });
        assert_eq!(
            validate_manual_import_paths(&bad).unwrap_err().status(),
            StatusCode::BAD_REQUEST
        );
    }

    #[test]
    fn naming_field_validation_rejects_empty_and_wrong_types() {
        let empty = serde_json::Map::new();
        assert_eq!(
            validate_naming_object_fields(&empty, &["renameEpisodes"], &[], &[])
                .unwrap_err()
                .status(),
            StatusCode::BAD_REQUEST
        );
        let bad_type = json!({ "renameEpisodes": "yes" })
            .as_object()
            .unwrap()
            .clone();
        assert_eq!(
            validate_naming_object_fields(&bad_type, &["renameEpisodes"], &[], &[])
                .unwrap_err()
                .status(),
            StatusCode::BAD_REQUEST
        );
        let good = json!({ "renameEpisodes": true })
            .as_object()
            .unwrap()
            .clone();
        assert!(validate_naming_object_fields(&good, &["renameEpisodes"], &[], &[]).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn validate_canonical_abs_path_rejects_ancestor_symlink() {
        let base = std::env::temp_dir().join(format!("monarr-symanc-{}", uuid::Uuid::new_v4()));
        let real_dir = base.join("real");
        let link_dir = base.join("link");
        std::fs::create_dir_all(&real_dir).unwrap();
        std::os::unix::fs::symlink(&real_dir, &link_dir).unwrap();
        let nested = link_dir.join("child.mkv");
        let res = validate_canonical_abs_path(&nested.to_string_lossy(), "path");
        let _ = std::fs::remove_dir_all(&base);
        assert_eq!(res.unwrap_err().status(), StatusCode::BAD_REQUEST);
    }
}
