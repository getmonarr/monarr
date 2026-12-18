//! Shared helpers and DB-backed endpoints for Sonarr/Radarr v3 REST shims.

pub(crate) mod video_history;

use crate::{check_auth, json_err, monarr_err_response, WebAppState, WebReadCache};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use monarr_core::config::WebConfig;
use monarr_core::{
    redact_url_secrets, secret::redact_json_secrets, DeletePolicy, MediaKind, TransferAction,
    TransferState,
};
use monarr_scoring::{
    ArrQualityProfile, ColonReplacementFormat, CustomFormat, MultiEpisodeStyle, RadarrNamingConfig,
    SonarrNamingConfig,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};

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
    if std::fs::symlink_metadata(&normalized).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            format!("'{field}' must not be a symlink"),
        ));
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

pub fn normalize_custom_format_v3(val: &Value, fallback_id: u64, kind: MediaKind) -> Value {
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
    let parsed_cfs: Vec<(u64, CustomFormat)> = st
        .control
        .arr_compat_custom_formats(kind)
        .await
        .ok()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default()
        .iter()
        .enumerate()
        .filter_map(|(idx, v)| {
            let cid = v
                .get("id")
                .and_then(Value::as_u64)
                .unwrap_or(idx as u64 + 1);
            CustomFormat::from_canonical_or_arr_json(v, kind)
                .ok()
                .map(|ccf| (cid, ccf.format))
        })
        .collect();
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
                        let name = idx
                            .get("name")
                            .or_else(|| idx.get("id"))
                            .and_then(Value::as_str)
                            .unwrap_or("unknown");
                        let detail = last_err.unwrap_or("circuit breaker open");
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
                "message": format!("Failed to query indexers: {e}"),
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
                "message": format!("System status check failed: {e}"),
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
    if !body.is_object() {
        return json_err(
            StatusCode::BAD_REQUEST,
            "naming config body must be a JSON object",
        );
    }
    let (normalized_store, arr_resp) = match domain {
        ArrCompatDomain::Sonarr => {
            let cfg = serde_json::from_value::<SonarrNamingConfig>(body.clone())
                .ok()
                .or_else(|| SonarrNamingConfig::from_arr_v3_json(&body))
                .unwrap_or_default();
            let store = serde_json::to_value(&cfg).unwrap_or_else(|_| body.clone());
            let resp = sonarr_naming_to_arr_v3(&cfg);
            (store, resp)
        }
        ArrCompatDomain::Radarr => {
            let cfg = serde_json::from_value::<RadarrNamingConfig>(body.clone())
                .ok()
                .or_else(|| RadarrNamingConfig::from_arr_v3_json(&body))
                .unwrap_or_default();
            let store = serde_json::to_value(&cfg).unwrap_or_else(|_| body.clone());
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
    if !check_arr_auth(&st.cfg, domain, &headers, q.apikey.as_deref()) {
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
    let (bind_addr, port) = st
        .cfg
        .bind_addr
        .rsplit_once(':')
        .map(|(h, p)| {
            (
                if h.is_empty() { "*" } else { h },
                p.parse::<u16>().unwrap_or(8787),
            )
        })
        .unwrap_or(("*", 8787));
    let auth_method = derive_authentication_mode(&st.cfg, domain);
    let auth_required = if auth_method == "none" || st.cfg.auth_bypass_local_lan {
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
    let copy_using_hardlinks = cfg_val
        .pointer("/storage/preserve_hardlinks_default")
        .and_then(Value::as_bool)
        .unwrap_or(true);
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
    if let Ok(status_val) = cache.get_status_value(&st).await {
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
        let v3_cf = normalize_custom_format_v3(&raw_cf, 17, MediaKind::Movie);
        assert_eq!(v3_cf["id"], 17);
        assert_eq!(v3_cf["name"], "DV HDR10");
        assert_eq!(v3_cf["includeCustomFormatWhenRenaming"], true);
        assert!(v3_cf["specifications"].is_array());

        let ccf = CustomFormat::from_canonical_or_arr_json(&v3_cf, MediaKind::Movie).unwrap();
        let mut qp = ArrQualityProfile::preset("uhd-remux", MediaKind::Movie);
        qp.format_scores.insert("DV HDR10".to_string(), 1500);
        let qp_val = serde_json::to_value(&qp).unwrap();

        let v3_qp =
            normalize_quality_profile_v3(&qp_val, 6, MediaKind::Movie, &[(17, &ccf.format)]);
        assert_eq!(v3_qp["id"], 6);
        let format_items = v3_qp["formatItems"].as_array().unwrap();
        assert_eq!(format_items.len(), 1);
        assert_eq!(format_items[0]["format"], 17);
        assert_eq!(format_items[0]["name"], "DV HDR10");
        assert_eq!(format_items[0]["score"], 1500);
    }
}
