//! Shared helpers and DB-backed endpoints for Sonarr/Radarr v3 REST shims.

use crate::{check_auth, err_status, json_err, WebAppState, WebReadCache};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use monarr_core::config::WebConfig;
use monarr_core::{MediaKind, MonarrError, TransferState};
use serde::Deserialize;
use serde_json::{json, Value};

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
    #[serde(rename = "pageSize")]
    pub page_size: Option<usize>,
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
    if let Some(expected) = compat_key.as_ref().filter(|s| !s.is_empty()) {
        // Dedicated compat API keys must not be bypassed by LAN bypass or main auth_token.
        return header_or_query_key_matches(headers, query_apikey, expected, true);
    }

    if check_auth(cfg, headers) {
        return true;
    }
    let Some(expected) = cfg.auth_token.as_ref().filter(|s| !s.is_empty()) else {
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
    if let Some(base) = orig_path.strip_suffix("/api/v3/system/status") {
        return base.trim_end_matches('/').to_string();
    }
    default_base.to_string()
}

pub(crate) fn derive_authentication_mode(cfg: &WebConfig, domain: ArrCompatDomain) -> &'static str {
    let compat_key = match domain {
        ArrCompatDomain::Sonarr => &cfg.sonarr_compat_api_key,
        ArrCompatDomain::Radarr => &cfg.radarr_compat_api_key,
    };
    let has_compat = compat_key.as_ref().is_some_and(|s| !s.is_empty());
    let has_main = cfg.auth_token.as_ref().is_some_and(|s| !s.is_empty());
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
    match st.control.sonarr_compat_tags().await {
        Ok(v) => Json(v).into_response(),
        Err(e) => json_err(err_status(&e), e.to_string()),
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
    match st.control.arr_compat_tag_create(domain.as_str(), &label).await {
        Ok(v) => (StatusCode::CREATED, Json(v)).into_response(),
        Err(e) => json_err(err_status(&e), e.to_string()),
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
    let tags = match st.control.sonarr_compat_tags().await {
        Ok(v) => v,
        Err(e) => return json_err(err_status(&e), e.to_string()),
    };
    let Some(existing) = tags
        .as_array()
        .and_then(|arr| arr.iter().find(|t| t.get("id").and_then(Value::as_u64) == Some(id)))
    else {
        return json_err(StatusCode::NOT_FOUND, format!("tag {id} not found"));
    };
    let existing_label = existing
        .get("label")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if existing_label.eq_ignore_ascii_case(label) {
        return Json(existing.clone()).into_response();
    }
    json_err(
        StatusCode::NOT_IMPLEMENTED,
        "tag rename is not supported without ControlPlane tag update",
    )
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
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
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
    match st
        .control
        .arr_compat_custom_formats(domain.media_kind())
        .await
    {
        Ok(v) => Json(v).into_response(),
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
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
        Err(e) => json_err(err_status(&e), e.to_string()),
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
    match st
        .control
        .arr_compat_command_get(domain.as_str(), id)
        .await
    {
        Ok(v) => Json(v).into_response(),
        Err(e) => json_err(err_status(&e), e.to_string()),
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
        Err(e) => json_err(err_status(&e), e.to_string()),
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
        Err(e) => json_err(err_status(&e), e.to_string()),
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
        Err(e) => json_err(err_status(&e), e.to_string()),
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
                || matches!(
                    t.state,
                    TransferState::Seeding | TransferState::Completed
                )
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

pub async fn health_list(
    st: WebAppState,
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
                    let circuit_open = idx
                        .get("circuit_open_until")
                        .is_some_and(|v| !v.is_null());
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
        Err(MonarrError::ModuleUnavailable(_)) => {}
        Err(e) => {
            warnings.push(json!({
                "source": "IndexerStatusCheck",
                "type": "error",
                "message": format!("Failed to query indexers: {e}"),
                "wikiUrl": "",
            }));
        }
    }

    match st.control.status_json().await {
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
