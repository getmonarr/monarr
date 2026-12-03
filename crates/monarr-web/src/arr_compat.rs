//! Shared helpers and DB-backed endpoints for Sonarr/Radarr v3 REST shims.

use crate::{check_auth, err_status, json_err, WebAppState};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use monarr_core::config::WebConfig;
use monarr_core::MediaKind;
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

pub fn check_arr_auth(
    cfg: &WebConfig,
    domain: ArrCompatDomain,
    headers: &HeaderMap,
    query_apikey: Option<&str>,
) -> bool {
    if check_auth(cfg, headers) {
        return true;
    }
    let compat_key = match domain {
        ArrCompatDomain::Sonarr => &cfg.sonarr_compat_api_key,
        ArrCompatDomain::Radarr => &cfg.radarr_compat_api_key,
    };
    let expected = compat_key
        .as_ref()
        .filter(|s| !s.is_empty())
        .or_else(|| cfg.auth_token.as_ref().filter(|s| !s.is_empty()));
    let Some(expected) = expected else {
        return true;
    };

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
    false
}

pub fn unauth_response() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({ "error": "unauthorized" })),
    )
        .into_response()
}

pub fn parse_csv_u64(raw: Option<&str>) -> Option<Vec<u64>> {
    let raw = raw?.trim();
    if raw.is_empty() {
        return None;
    }
    let vals: Vec<u64> = raw
        .split(',')
        .filter_map(|p| p.trim().parse::<u64>().ok())
        .collect();
    if vals.is_empty() {
        None
    } else {
        Some(vals)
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
        Ok(v) => Json(v).into_response(),
        Err(e) => json_err(err_status(&e), e.to_string()),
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

pub async fn health_list(
    st: WebAppState,
    domain: ArrCompatDomain,
    headers: HeaderMap,
    q: ApiKeyQuery,
) -> Response {
    if !check_arr_auth(&st.cfg, domain, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    Json(json!([])).into_response()
}
