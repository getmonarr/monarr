use super::{
    effective_web_config, load_validated_seerr_request_entries, parse_canonical_numeric_request_id,
    reject_unexpected_query_params, require_seerr_decision_admin, resolve_global_target_entry,
    validate_request_id, RequestTargetId, SeerrRequestReadScope,
};
use crate::auth::{
    build_clear_session_cookie_header, build_session_cookie_header, check_auth_ip_rate_limit,
    extract_bearer_token, extract_session_cookie, is_request_secure_for_cfg,
    resolve_request_client_ip, AuthIpLimiter, AuthPrincipal,
};
use crate::{
    json_err, monarr_err_response, parse_optional_json_body, EffectiveWebConfig, WebAppState,
};
use axum::body::Bytes;
use axum::extract::{ConnectInfo, Extension, Path as AxumPath, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use monarr_core::MonarrError;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;

/// Scrub potentially sensitive URL parameters, bearer tokens, and host filesystem paths
/// from client-facing Seerr compatibility error text.
pub(super) fn redact_seerr_error_text(raw: &str) -> String {
    let mut tokens: Vec<String> = Vec::new();
    let mut skip_next_bearer = false;
    for part in raw.split_whitespace() {
        if skip_next_bearer {
            tokens.push("[redacted]".to_string());
            skip_next_bearer = false;
            continue;
        }
        if part.eq_ignore_ascii_case("bearer") {
            tokens.push("Bearer".to_string());
            skip_next_bearer = true;
            continue;
        }
        let trimmed = part.trim_matches(|c| matches!(c, '\'' | '"' | '(' | ')' | ',' | ';'));
        if trimmed.contains("://") {
            tokens.push(monarr_core::redact_url_secrets(trimmed));
            continue;
        }
        let lower = part.to_ascii_lowercase();
        if lower.contains("apikey=")
            || lower.contains("api_key=")
            || lower.contains("x-api-key=")
            || lower.contains("x-plex-token=")
            || lower.contains("password=")
            || lower.contains("token=")
        {
            tokens.push("[redacted]".to_string());
            continue;
        }
        let looks_like_abs_path = (trimmed.starts_with('/')
            && trimmed.len() > 2
            && trimmed[1..].contains('/')
            && !trimmed.starts_with("/api/v1")
            && !trimmed.starts_with("/seerr/"))
            || (trimmed.len() >= 3
                && trimmed.as_bytes()[0].is_ascii_alphabetic()
                && trimmed.as_bytes()[1] == b':'
                && (trimmed.as_bytes()[2] == b'\\' || trimmed.as_bytes()[2] == b'/'));
        if looks_like_abs_path {
            tokens.push("[path-redacted]".to_string());
        } else {
            tokens.push(part.to_string());
        }
    }
    let out = tokens.join(" ");
    if out.trim().is_empty() {
        "request failed".to_string()
    } else {
        out
    }
}

/// Fail-closed, redacted error responder for `/seerr/api/v1/*`.
///
/// Preserves typed headers for `ModuleUnavailable` and `RateLimited` while hiding raw
/// database, storage, IO, config, and upstream network diagnostics from API consumers.
pub(super) fn seerr_err_response(e: &MonarrError) -> Response {
    if e.module_unavailable_info().is_some() || matches!(e, MonarrError::RateLimited { .. }) {
        return monarr_err_response(e);
    }
    match e {
        MonarrError::Database(_)
        | MonarrError::Storage(_)
        | MonarrError::Internal(_)
        | MonarrError::Io(_) => {
            tracing::warn!(error = %redact_seerr_error_text(&e.to_string()), "seerr compat internal error");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({
                    "message": "internal server error",
                    "error": "internal server error",
                })),
            )
                .into_response()
        }
        MonarrError::Config(_) => (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "message": "invalid server configuration",
                "error": "invalid server configuration",
            })),
        )
            .into_response(),
        MonarrError::Network(_) | MonarrError::Indexer { .. } | MonarrError::Transfer { .. } => {
            tracing::warn!(error = %redact_seerr_error_text(&e.to_string()), "seerr compat upstream error");
            (
                StatusCode::BAD_GATEWAY,
                Json(json!({
                    "message": "upstream service unavailable",
                    "error": "upstream service unavailable",
                })),
            )
                .into_response()
        }
        MonarrError::NotFound(msg) => {
            let safe = redact_seerr_error_text(msg);
            (
                StatusCode::NOT_FOUND,
                Json(json!({ "message": safe, "error": safe })),
            )
                .into_response()
        }
        MonarrError::Policy(msg) => {
            let safe = redact_seerr_error_text(msg);
            (
                StatusCode::FORBIDDEN,
                Json(json!({ "message": safe, "error": safe })),
            )
                .into_response()
        }
        MonarrError::Parse(msg) => {
            let safe = redact_seerr_error_text(msg);
            (
                StatusCode::BAD_REQUEST,
                Json(json!({ "message": safe, "error": safe })),
            )
                .into_response()
        }
        MonarrError::InsufficientPar2Recovery => (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({
                "message": "unprocessable request",
                "error": "unprocessable request",
            })),
        )
            .into_response(),
        MonarrError::ModuleDisabled(_)
        | MonarrError::ModuleNotCompiled(_)
        | MonarrError::ModuleUnavailable(_)
        | MonarrError::RateLimited { .. } => monarr_err_response(e),
    }
}

pub(super) async fn seerr_status_appdata() -> Response {
    Json(json!({
        "appData": true,
        "appDataPath": "[redacted]",
    }))
    .into_response()
}

pub(super) async fn seerr_settings_about(State(st): State<WebAppState>) -> Response {
    let total_requests = st
        .control
        .seerr_compat_request_snapshot()
        .await
        .ok()
        .and_then(|v| match v {
            Value::Array(arr) => Some(arr.len()),
            other => other
                .get("requests")
                .or_else(|| other.get("results"))
                .or_else(|| other.get("items"))
                .and_then(Value::as_array)
                .map(Vec::len),
        })
        .unwrap_or(0);
    let total_media_items = st
        .control
        .seerr_media_list()
        .await
        .ok()
        .and_then(|v| match v {
            Value::Array(arr) => Some(arr.len()),
            other => other
                .get("items")
                .or_else(|| other.get("results"))
                .and_then(Value::as_array)
                .map(Vec::len),
        })
        .unwrap_or(0);
    Json(json!({
        "version": "0.1.0-monarr",
        "totalRequests": total_requests,
        "totalMediaItems": total_media_items,
        "tz": "UTC",
        "appDataPath": "[redacted]",
    }))
    .into_response()
}

pub(super) async fn seerr_genres_movie(State(st): State<WebAppState>) -> Response {
    super::seerr_genres(State(st), AxumPath("movie".to_string())).await
}

pub(super) async fn seerr_genres_tv(State(st): State<WebAppState>) -> Response {
    super::seerr_genres(State(st), AxumPath("tv".to_string())).await
}

pub(super) async fn seerr_regions() -> Response {
    Json(json!([
        { "iso_3166_1": "US", "english_name": "United States of America" },
        { "iso_3166_1": "GB", "english_name": "United Kingdom" },
        { "iso_3166_1": "CA", "english_name": "Canada" },
        { "iso_3166_1": "AU", "english_name": "Australia" },
        { "iso_3166_1": "DE", "english_name": "Germany" },
        { "iso_3166_1": "FR", "english_name": "France" },
        { "iso_3166_1": "JP", "english_name": "Japan" },
        { "iso_3166_1": "KR", "english_name": "South Korea" },
        { "iso_3166_1": "ES", "english_name": "Spain" },
        { "iso_3166_1": "IT", "english_name": "Italy" },
        { "iso_3166_1": "BR", "english_name": "Brazil" },
        { "iso_3166_1": "MX", "english_name": "Mexico" },
        { "iso_3166_1": "NL", "english_name": "Netherlands" },
        { "iso_3166_1": "SE", "english_name": "Sweden" },
        { "iso_3166_1": "NO", "english_name": "Norway" },
        { "iso_3166_1": "DK", "english_name": "Denmark" },
        { "iso_3166_1": "FI", "english_name": "Finland" },
        { "iso_3166_1": "PL", "english_name": "Poland" },
        { "iso_3166_1": "IN", "english_name": "India" },
        { "iso_3166_1": "NZ", "english_name": "New Zealand" },
    ]))
    .into_response()
}

pub(super) async fn seerr_languages() -> Response {
    Json(known_languages()).into_response()
}

pub(super) fn known_languages() -> Value {
    json!([
        { "iso_639_1": "en", "english_name": "English", "name": "English" },
        { "iso_639_1": "es", "english_name": "Spanish", "name": "Español" },
        { "iso_639_1": "fr", "english_name": "French", "name": "Français" },
        { "iso_639_1": "de", "english_name": "German", "name": "Deutsch" },
        { "iso_639_1": "ja", "english_name": "Japanese", "name": "日本語" },
        { "iso_639_1": "ko", "english_name": "Korean", "name": "한국어/조선말" },
        { "iso_639_1": "it", "english_name": "Italian", "name": "Italiano" },
        { "iso_639_1": "pt", "english_name": "Portuguese", "name": "Português" },
        { "iso_639_1": "nl", "english_name": "Dutch", "name": "Nederlands" },
        { "iso_639_1": "sv", "english_name": "Swedish", "name": "svenska" },
        { "iso_639_1": "no", "english_name": "Norwegian", "name": "Norsk" },
        { "iso_639_1": "da", "english_name": "Danish", "name": "Dansk" },
        { "iso_639_1": "fi", "english_name": "Finnish", "name": "suomi" },
        { "iso_639_1": "pl", "english_name": "Polish", "name": "Polski" },
        { "iso_639_1": "hi", "english_name": "Hindi", "name": "हिन्दी" },
        { "iso_639_1": "zh", "english_name": "Mandarin", "name": "普通话" },
    ])
}

pub(super) fn project_seerr_user(raw: &Value) -> Value {
    let user = raw.get("user").filter(|v| v.is_object()).unwrap_or(raw);
    let id = user.get("id").cloned().unwrap_or(Value::Null);
    let username = user
        .get("username")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let display_name = user
        .get("display_name")
        .or_else(|| user.get("displayName"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(&username)
        .to_string();
    let email = user
        .get("email")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let permissions = user.get("permissions").and_then(Value::as_u64).unwrap_or(0);
    let created_at = user
        .get("created_at")
        .or_else(|| user.get("createdAt"))
        .cloned()
        .unwrap_or(Value::Null);
    let updated_at = user
        .get("updated_at")
        .or_else(|| user.get("updatedAt"))
        .cloned()
        .unwrap_or(Value::Null);
    json!({
        "id": id,
        "email": email,
        "username": username,
        "displayName": display_name,
        "permissions": permissions,
        "movieQuotaLimit": user.get("movie_quota_limit").cloned().unwrap_or(Value::Null),
        "movieQuotaDays": user.get("movie_quota_days").cloned().unwrap_or(json!(7)),
        "tvQuotaLimit": user.get("tv_quota_limit").cloned().unwrap_or(Value::Null),
        "tvQuotaDays": user.get("tv_quota_days").cloned().unwrap_or(json!(7)),
        "createdAt": created_at,
        "updatedAt": updated_at,
    })
}

pub(super) async fn seerr_auth_local(
    State(st): State<WebAppState>,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    ip_limiter: Option<Extension<Arc<AuthIpLimiter>>>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    if !eff_cfg.enable_seerr_compat {
        return StatusCode::NOT_FOUND.into_response();
    }
    let raw_sa = connect_info.map(|Extension(ConnectInfo(sa))| sa);
    let peer_ip = resolve_request_client_ip(raw_sa, &headers, eff_cfg.trusted_proxy_hops);
    if !check_auth_ip_rate_limit(ip_limiter.as_ref().map(|Extension(l)| l.as_ref()), peer_ip) {
        return json_err(
            StatusCode::TOO_MANY_REQUESTS,
            "too many authentication attempts; try again later",
        );
    }

    let ident = body
        .get("email")
        .or_else(|| body.get("username"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let password = body.get("password").and_then(Value::as_str).unwrap_or("");
    if ident.is_empty() || password.is_empty() {
        return json_err(
            StatusCode::BAD_REQUEST,
            "email/username and password are required",
        );
    }
    if ident.starts_with("__") {
        return json_err(StatusCode::UNAUTHORIZED, "invalid credentials");
    }

    match st.control.seerr_authenticate_local(ident, password).await {
        Ok(v) => {
            let mut resp_headers = HeaderMap::new();
            let Some(tok) = v
                .get("token")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| super::v1_extended::is_safe_session_cookie_token(s))
            else {
                return json_err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "authentication session token missing or invalid",
                );
            };
            let ttl_secs = u64::from(eff_cfg.session_ttl_days.max(1)) * 86_400;
            let cookie_val = build_session_cookie_header(
                tok,
                ttl_secs,
                is_request_secure_for_cfg(&headers, eff_cfg, raw_sa.map(|sa| sa.ip())),
            );
            if let Ok(hv) = HeaderValue::from_str(&cookie_val) {
                resp_headers.insert(header::SET_COOKIE, hv);
            }
            resp_headers.insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static("private, no-store"),
            );
            (StatusCode::OK, resp_headers, Json(project_seerr_user(&v))).into_response()
        }
        Err(MonarrError::Policy(_)) => json_err(StatusCode::UNAUTHORIZED, "invalid credentials"),
        Err(e) => seerr_err_response(&e),
    }
}

pub(super) async fn seerr_auth_logout(
    State(st): State<WebAppState>,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    if !eff_cfg.enable_seerr_compat {
        return StatusCode::NOT_FOUND.into_response();
    }
    let body_json = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let raw_peer_ip = connect_info.map(|Extension(ConnectInfo(sa))| sa.ip());
    let token = extract_session_cookie(&headers)
        .or_else(|| extract_bearer_token(&headers))
        .or_else(|| {
            body_json
                .get("token")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
        });
    if let Some(tok) = token {
        let _ = st.control.seerr_logout_session(&tok).await;
    }
    let mut resp_headers = HeaderMap::new();
    let cleared = build_clear_session_cookie_header(is_request_secure_for_cfg(
        &headers,
        eff_cfg,
        raw_peer_ip,
    ));
    if let Ok(hv) = HeaderValue::from_str(&cleared) {
        resp_headers.insert(header::SET_COOKIE, hv);
    }
    resp_headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    (
        StatusCode::OK,
        resp_headers,
        Json(json!({ "status": "ok" })),
    )
        .into_response()
}

pub(super) async fn seerr_request_delete(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<AuthPrincipal>>>,
    headers: HeaderMap,
    AxumPath(request_id): AxumPath<String>,
    Query(raw_params): Query<BTreeMap<String, String>>,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    if !eff_cfg.enable_seerr_compat {
        return StatusCode::NOT_FOUND.into_response();
    }
    let principal = principal_ext.as_ref().and_then(|Extension(p)| p.as_ref());
    if let Err(resp) = require_seerr_decision_admin(eff_cfg, principal, &headers) {
        return resp;
    }
    if let Err(resp) = reject_unexpected_query_params(&raw_params, &["apikey"]) {
        return resp;
    }
    let target_id = if eff_cfg.seerr_compat_numeric_ids {
        RequestTargetId::Numeric(match parse_canonical_numeric_request_id(&request_id) {
            Ok(id) => id,
            Err(resp) => return resp,
        })
    } else {
        RequestTargetId::Native(match validate_request_id(&request_id) {
            Ok(id) => id.to_string(),
            Err(resp) => return resp,
        })
    };
    let Some((native_id, _)) = (match resolve_global_target_entry(&st, &target_id).await {
        Ok(found) => found,
        Err(resp) => return resp,
    }) else {
        return json_err(StatusCode::NOT_FOUND, "request not found");
    };
    match st.control.delete_request(&native_id).await {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => seerr_err_response(&e),
    }
}

pub(super) fn extract_users_vec(v: Value) -> Vec<Value> {
    match v {
        Value::Array(arr) => arr,
        other => other
            .get("users")
            .or_else(|| other.get("results"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
    }
}

pub(super) async fn seerr_users_list(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<AuthPrincipal>>>,
    headers: HeaderMap,
    Query(raw_params): Query<BTreeMap<String, String>>,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    if !eff_cfg.enable_seerr_compat {
        return StatusCode::NOT_FOUND.into_response();
    }
    let principal = principal_ext.as_ref().and_then(|Extension(p)| p.as_ref());
    if let Err(resp) = require_seerr_decision_admin(eff_cfg, principal, &headers) {
        return resp;
    }
    let take = raw_params
        .get("take")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(20)
        .clamp(1, 50);
    let skip = raw_params
        .get("skip")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(0);
    let raw = match st.control.seerr_list_users().await {
        Ok(v) => v,
        Err(e) => return seerr_err_response(&e),
    };
    let all = extract_users_vec(raw);
    let total = all.len();
    let pages = total.div_ceil(take).max(1);
    let page = (skip / take) + 1;
    let slice: Vec<Value> = all
        .into_iter()
        .skip(skip)
        .take(take)
        .map(|u| project_seerr_user(&u))
        .collect();
    Json(json!({
        "pageInfo": {
            "pages": pages,
            "pageSize": take,
            "results": total,
            "page": page,
        },
        "results": slice,
    }))
    .into_response()
}

pub(super) async fn seerr_users_create(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<AuthPrincipal>>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    if !eff_cfg.enable_seerr_compat {
        return StatusCode::NOT_FOUND.into_response();
    }
    let principal = principal_ext.as_ref().and_then(|Extension(p)| p.as_ref());
    if let Err(resp) = require_seerr_decision_admin(eff_cfg, principal, &headers) {
        return resp;
    }
    match st.control.seerr_create_user(body).await {
        Ok(v) => (StatusCode::CREATED, Json(project_seerr_user(&v))).into_response(),
        Err(e) => seerr_err_response(&e),
    }
}

pub(super) async fn seerr_user_detail(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<AuthPrincipal>>>,
    headers: HeaderMap,
    AxumPath(user_id): AxumPath<String>,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    if !eff_cfg.enable_seerr_compat {
        return StatusCode::NOT_FOUND.into_response();
    }
    let principal = principal_ext.as_ref().and_then(|Extension(p)| p.as_ref());
    let target = match super::v1_extended::resolve_seerr_user_id(
        &st, eff_cfg, principal, &headers, &user_id,
    )
    .await
    {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    if let Err(resp) = super::v1_extended::resolve_user_scope_actor(
        &st,
        eff_cfg,
        principal,
        &headers,
        &target,
        super::v1_extended::UserScope::Read,
    )
    .await
    {
        return resp;
    }
    let raw = match st.control.seerr_list_users().await {
        Ok(v) => v,
        Err(e) => return seerr_err_response(&e),
    };
    match extract_users_vec(raw)
        .into_iter()
        .find(|u| u.get("id").and_then(Value::as_str) == Some(target.as_str()))
    {
        Some(u) => Json(project_seerr_user(&u)).into_response(),
        None => json_err(StatusCode::NOT_FOUND, "user not found"),
    }
}

pub(super) async fn seerr_user_update(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<AuthPrincipal>>>,
    headers: HeaderMap,
    AxumPath(user_id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    if !eff_cfg.enable_seerr_compat {
        return StatusCode::NOT_FOUND.into_response();
    }
    let principal = principal_ext.as_ref().and_then(|Extension(p)| p.as_ref());
    let target = match super::v1_extended::resolve_seerr_user_id(
        &st, eff_cfg, principal, &headers, &user_id,
    )
    .await
    {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let actor = match super::v1_extended::resolve_user_scope_actor(
        &st,
        eff_cfg,
        principal,
        &headers,
        &target,
        super::v1_extended::UserScope::Manage,
    )
    .await
    {
        Ok(a) => a,
        Err(resp) => return resp,
    };
    if let Err(resp) = actor.check_grants(&body) {
        return resp;
    }
    if let Err(resp) = crate::auth::refuse_own_password_without_current(principal, &target, &body) {
        return resp;
    }
    match st.control.seerr_update_user(&target, body).await {
        Ok(v) => Json(project_seerr_user(&v)).into_response(),
        Err(e) => seerr_err_response(&e),
    }
}

pub(super) async fn seerr_user_delete(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<AuthPrincipal>>>,
    headers: HeaderMap,
    AxumPath(user_id): AxumPath<String>,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    if !eff_cfg.enable_seerr_compat {
        return StatusCode::NOT_FOUND.into_response();
    }
    let principal = principal_ext.as_ref().and_then(|Extension(p)| p.as_ref());
    let target = match super::v1_extended::resolve_seerr_user_id(
        &st, eff_cfg, principal, &headers, &user_id,
    )
    .await
    {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    if let Err(resp) = super::v1_extended::resolve_user_scope_actor(
        &st,
        eff_cfg,
        principal,
        &headers,
        &target,
        super::v1_extended::UserScope::Manage,
    )
    .await
    {
        return resp;
    }
    match st.control.seerr_delete_user(&target).await {
        Ok(_) => StatusCode::OK.into_response(),
        Err(e) => seerr_err_response(&e),
    }
}

pub(super) async fn seerr_user_requests(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<AuthPrincipal>>>,
    headers: HeaderMap,
    AxumPath(user_id): AxumPath<String>,
    Query(raw_params): Query<BTreeMap<String, String>>,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    if !eff_cfg.enable_seerr_compat {
        return StatusCode::NOT_FOUND.into_response();
    }
    let principal = principal_ext.as_ref().and_then(|Extension(p)| p.as_ref());
    let target = match super::v1_extended::resolve_seerr_user_id(
        &st, eff_cfg, principal, &headers, &user_id,
    )
    .await
    {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    if let Err(resp) = super::v1_extended::resolve_user_scope_actor(
        &st,
        eff_cfg,
        principal,
        &headers,
        &target,
        super::v1_extended::UserScope::Read,
    )
    .await
    {
        return resp;
    }
    let take = raw_params
        .get("take")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(20)
        .clamp(1, 50);
    let skip = raw_params
        .get("skip")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(0);
    let entries = match load_validated_seerr_request_entries(
        &st,
        SeerrRequestReadScope::UserSession(&target),
    )
    .await
    {
        Ok(reqs) => reqs,
        Err(resp) => return resp,
    };
    let total = entries.len();
    let pages = total.div_ceil(take).max(1);
    let page = (skip / take) + 1;
    let slice: Vec<Value> = entries
        .into_iter()
        .skip(skip)
        .take(take)
        .map(|e| e.value)
        .collect();
    Json(json!({
        "pageInfo": {
            "pages": pages,
            "pageSize": take,
            "results": total,
            "page": page,
        },
        "results": slice,
    }))
    .into_response()
}

pub(super) async fn seerr_user_quota(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<AuthPrincipal>>>,
    headers: HeaderMap,
    AxumPath(user_id): AxumPath<String>,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    if !eff_cfg.enable_seerr_compat {
        return StatusCode::NOT_FOUND.into_response();
    }
    let principal = principal_ext.as_ref().and_then(|Extension(p)| p.as_ref());
    let target = match super::v1_extended::resolve_seerr_user_id(
        &st, eff_cfg, principal, &headers, &user_id,
    )
    .await
    {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    if let Err(resp) = super::v1_extended::resolve_user_scope_actor(
        &st,
        eff_cfg,
        principal,
        &headers,
        &target,
        super::v1_extended::UserScope::Read,
    )
    .await
    {
        return resp;
    }
    match st.control.seerr_user_quota(&target).await {
        Ok(q) => {
            let movie_used = q.get("movie_used").and_then(Value::as_u64).unwrap_or(0);
            let movie_limit = q.get("movie_limit").and_then(Value::as_u64);
            let movie_days = q.get("movie_days").and_then(Value::as_u64).unwrap_or(7);
            let movie_remaining = q.get("movie_remaining").and_then(Value::as_u64);
            let tv_used = q.get("tv_used").and_then(Value::as_u64).unwrap_or(0);
            let tv_limit = q.get("tv_limit").and_then(Value::as_u64);
            let tv_days = q.get("tv_days").and_then(Value::as_u64).unwrap_or(7);
            let tv_remaining = q.get("tv_remaining").and_then(Value::as_u64);
            Json(json!({
                "movie": {
                    "days": movie_days,
                    "limit": movie_limit,
                    "used": movie_used,
                    "remaining": movie_remaining,
                    "restricted": movie_remaining == Some(0),
                },
                "tv": {
                    "days": tv_days,
                    "limit": tv_limit,
                    "used": tv_used,
                    "remaining": tv_remaining,
                    "restricted": tv_remaining == Some(0),
                },
            }))
            .into_response()
        }
        Err(e) => seerr_err_response(&e),
    }
}

fn issue_type_to_seerr_code(raw: &str) -> i64 {
    match raw.trim().to_ascii_lowercase().as_str() {
        "video" => 1,
        "audio" => 2,
        "subtitle" | "subtitles" => 3,
        _ => 4,
    }
}

fn seerr_issue_code_to_str(val: Option<&Value>) -> &'static str {
    match val {
        Some(Value::Number(n)) => match n.as_i64() {
            Some(1) => "video",
            Some(2) => "audio",
            Some(3) => "subtitles",
            _ => "other",
        },
        Some(Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
            "1" | "video" => "video",
            "2" | "audio" => "audio",
            "3" | "subtitle" | "subtitles" => "subtitles",
            _ => "other",
        },
        _ => "other",
    }
}

fn project_seerr_issue(raw: &Value) -> Value {
    let status_str = raw
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("open")
        .to_ascii_lowercase();
    let status_code = if status_str == "resolved" { 2 } else { 1 };
    let issue_type_str = raw
        .get("issue_type")
        .and_then(Value::as_str)
        .unwrap_or("other");
    json!({
        "id": raw.get("id").cloned().unwrap_or(Value::Null),
        "issueType": issue_type_to_seerr_code(issue_type_str),
        "status": status_code,
        "problemSeason": raw.get("season_number").cloned().unwrap_or(json!(0)),
        "problemEpisode": raw.get("episode_number").cloned().unwrap_or(json!(0)),
        "message": raw.get("message").cloned().unwrap_or(json!("")),
        "createdAt": raw.get("created_at").cloned().unwrap_or(Value::Null),
        "updatedAt": raw.get("updated_at").cloned().unwrap_or(Value::Null),
        "media": {
            "mediaType": raw.get("kind").cloned().unwrap_or(json!("movie")),
            "tmdbId": raw.get("tmdb_id").cloned().unwrap_or(Value::Null),
        },
    })
}

pub(super) fn extract_issues_vec(v: Value) -> Vec<Value> {
    match v {
        Value::Array(arr) => arr,
        other => other
            .get("issues")
            .or_else(|| other.get("results"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
    }
}

enum IssueCaller {
    Privileged,
    CompatApiKey,
    Owner(String),
}

fn resolve_issue_caller(
    eff_cfg: &monarr_core::config::WebConfig,
    principal: Option<&AuthPrincipal>,
    headers: &HeaderMap,
    query_apikey: Option<&str>,
) -> std::result::Result<IssueCaller, Response> {
    if let Some(p) = principal {
        if p.kind == "session" {
            if super::v1_extended::is_privileged_session(
                p,
                super::v1_extended::PERM_MANAGE_ISSUES_BIT,
            ) {
                return Ok(IssueCaller::Privileged);
            }
            let Some(uid) = p
                .user_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return Err(json_err(
                    StatusCode::UNAUTHORIZED,
                    "unauthorized: missing verified user identity",
                ));
            };
            return Ok(IssueCaller::Owner(uid.to_string()));
        }
        if p.is_admin && matches!(p.kind.as_str(), "admin_token" | "lan_bypass") {
            return Ok(IssueCaller::Privileged);
        }
        return Err(json_err(
            StatusCode::FORBIDDEN,
            "forbidden: principal cannot access issues",
        ));
    }
    if extract_session_cookie(headers).is_some() {
        return Err(super::unauth_response());
    }
    if super::check_seerr_auth(eff_cfg, headers, query_apikey) {
        return Ok(IssueCaller::CompatApiKey);
    }
    Err(super::unauth_response())
}

fn issue_owned_by(issue: &Value, uid: &str) -> bool {
    issue
        .get("reported_by_user_id")
        .or_else(|| issue.get("user_id"))
        .and_then(Value::as_str)
        .is_some_and(|owner| owner == uid)
}

pub(super) async fn seerr_issues_list(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<AuthPrincipal>>>,
    headers: HeaderMap,
    Query(raw_params): Query<BTreeMap<String, String>>,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    if !eff_cfg.enable_seerr_compat {
        return StatusCode::NOT_FOUND.into_response();
    }
    let principal = principal_ext.as_ref().and_then(|Extension(p)| p.as_ref());
    let caller = match resolve_issue_caller(
        eff_cfg,
        principal,
        &headers,
        raw_params.get("apikey").map(String::as_str),
    ) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let take = raw_params
        .get("take")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(20)
        .clamp(1, 50);
    let skip = raw_params
        .get("skip")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(0);
    let filter_status = match raw_params
        .get("filter")
        .map(|s| s.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("open") => Some("open"),
        Some("resolved") => Some("resolved"),
        _ => None,
    };
    let mut filter_payload = json!({ "status": filter_status, "limit": 200 });
    if let IssueCaller::Owner(ref uid) = caller {
        filter_payload["reported_by_user_id"] = json!(uid);
    }
    let raw = match st.control.seerr_list_issues(filter_payload).await {
        Ok(v) => v,
        Err(e) => return seerr_err_response(&e),
    };
    let mut all = extract_issues_vec(raw);
    if let IssueCaller::Owner(ref uid) = caller {
        all.retain(|i| issue_owned_by(i, uid));
    }
    let total = all.len();
    let pages = total.div_ceil(take).max(1);
    let page = (skip / take) + 1;
    let slice: Vec<Value> = all
        .into_iter()
        .skip(skip)
        .take(take)
        .map(|i| project_seerr_issue(&i))
        .collect();
    Json(json!({
        "pageInfo": {
            "pages": pages,
            "pageSize": take,
            "results": total,
            "page": page,
        },
        "results": slice,
    }))
    .into_response()
}

pub(super) async fn seerr_issues_count(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<AuthPrincipal>>>,
    headers: HeaderMap,
    Query(raw_params): Query<BTreeMap<String, String>>,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    if !eff_cfg.enable_seerr_compat {
        return StatusCode::NOT_FOUND.into_response();
    }
    let principal = principal_ext.as_ref().and_then(|Extension(p)| p.as_ref());
    let caller = match resolve_issue_caller(
        eff_cfg,
        principal,
        &headers,
        raw_params.get("apikey").map(String::as_str),
    ) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let mut filter_payload = json!({ "limit": 500 });
    if let IssueCaller::Owner(ref uid) = caller {
        filter_payload["reported_by_user_id"] = json!(uid);
    }
    let raw = match st.control.seerr_list_issues(filter_payload).await {
        Ok(v) => v,
        Err(e) => return seerr_err_response(&e),
    };
    let mut all = extract_issues_vec(raw);
    if let IssueCaller::Owner(ref uid) = caller {
        all.retain(|i| issue_owned_by(i, uid));
    }
    let mut video = 0usize;
    let mut audio = 0usize;
    let mut subtitles = 0usize;
    let mut others = 0usize;
    let mut open = 0usize;
    let mut closed = 0usize;
    for item in &all {
        match item
            .get("issue_type")
            .and_then(Value::as_str)
            .unwrap_or("other")
        {
            "video" => video += 1,
            "audio" => audio += 1,
            "subtitles" | "subtitle" => subtitles += 1,
            _ => others += 1,
        }
        if item
            .get("status")
            .and_then(Value::as_str)
            .is_some_and(|s| s.eq_ignore_ascii_case("resolved"))
        {
            closed += 1;
        } else {
            open += 1;
        }
    }
    Json(json!({
        "total": all.len(),
        "video": video,
        "audio": audio,
        "subtitles": subtitles,
        "others": others,
        "open": open,
        "closed": closed,
    }))
    .into_response()
}

pub(super) async fn seerr_issue_create(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<AuthPrincipal>>>,
    headers: HeaderMap,
    Query(raw_params): Query<BTreeMap<String, String>>,
    Json(body): Json<Value>,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    if !eff_cfg.enable_seerr_compat {
        return StatusCode::NOT_FOUND.into_response();
    }
    let principal = principal_ext.as_ref().and_then(|Extension(p)| p.as_ref());
    let caller = match resolve_issue_caller(
        eff_cfg,
        principal,
        &headers,
        raw_params.get("apikey").map(String::as_str),
    ) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let message = body
        .get("message")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if message.is_empty() {
        return json_err(StatusCode::BAD_REQUEST, "issue message is required");
    }
    let issue_type =
        seerr_issue_code_to_str(body.get("issueType").or_else(|| body.get("issue_type")));
    let kind = body
        .get("mediaType")
        .or_else(|| body.get("kind"))
        .and_then(Value::as_str)
        .unwrap_or("movie");
    let tmdb_id = body
        .get("mediaId")
        .or_else(|| body.get("tmdbId"))
        .or_else(|| body.get("tmdb_id"))
        .and_then(Value::as_u64);
    let title = body
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| {
            tmdb_id
                .map(|id| format!("tmdb:{id}"))
                .unwrap_or_else(|| "Media Issue".to_string())
        });
    let reported_by_user_id = match (&caller, principal) {
        (IssueCaller::Owner(uid), _) => Some(uid.clone()),
        (IssueCaller::Privileged, Some(p)) if p.kind == "session" => p.user_id.clone(),
        _ => None,
    };
    let reported_by_name = principal
        .map(|p| p.username.clone())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "seerr_compat".to_string());
    let payload = json!({
        "kind": kind,
        "title": title,
        "tmdb_id": tmdb_id,
        "season_number": body.get("problemSeason").or_else(|| body.get("season_number")),
        "episode_number": body.get("problemEpisode").or_else(|| body.get("episode_number")),
        "issue_type": issue_type,
        "message": message,
        "reported_by_user_id": reported_by_user_id,
        "reported_by_name": reported_by_name,
    });
    match st.control.seerr_report_issue(payload).await {
        Ok(v) => (StatusCode::CREATED, Json(project_seerr_issue(&v))).into_response(),
        Err(e) => seerr_err_response(&e),
    }
}

pub(super) async fn seerr_issue_detail(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<AuthPrincipal>>>,
    headers: HeaderMap,
    Query(raw_params): Query<BTreeMap<String, String>>,
    AxumPath(issue_id): AxumPath<String>,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    if !eff_cfg.enable_seerr_compat {
        return StatusCode::NOT_FOUND.into_response();
    }
    let principal = principal_ext.as_ref().and_then(|Extension(p)| p.as_ref());
    let caller = match resolve_issue_caller(
        eff_cfg,
        principal,
        &headers,
        raw_params.get("apikey").map(String::as_str),
    ) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let target = match validate_request_id(&issue_id) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let raw = match st.control.seerr_list_issues(json!({ "limit": 500 })).await {
        Ok(v) => v,
        Err(e) => return seerr_err_response(&e),
    };
    match extract_issues_vec(raw)
        .into_iter()
        .find(|i| i.get("id").and_then(Value::as_str) == Some(target))
    {
        Some(issue) => {
            if let IssueCaller::Owner(ref uid) = caller {
                if !issue_owned_by(&issue, uid) {
                    return json_err(
                        StatusCode::FORBIDDEN,
                        "forbidden: cannot access another user's issue",
                    );
                }
            }
            Json(project_seerr_issue(&issue)).into_response()
        }
        None => json_err(StatusCode::NOT_FOUND, "issue not found"),
    }
}

pub(super) async fn seerr_issue_comment(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<AuthPrincipal>>>,
    headers: HeaderMap,
    Query(raw_params): Query<BTreeMap<String, String>>,
    AxumPath(issue_id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    if !eff_cfg.enable_seerr_compat {
        return StatusCode::NOT_FOUND.into_response();
    }
    let principal = principal_ext.as_ref().and_then(|Extension(p)| p.as_ref());
    let caller = match resolve_issue_caller(
        eff_cfg,
        principal,
        &headers,
        raw_params.get("apikey").map(String::as_str),
    ) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let target = match validate_request_id(&issue_id) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let msg = body
        .get("message")
        .or_else(|| body.get("body"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if msg.is_empty() {
        return json_err(StatusCode::BAD_REQUEST, "comment message is required");
    }
    if let IssueCaller::Owner(ref uid) = caller {
        let raw = match st.control.seerr_list_issues(json!({ "limit": 500 })).await {
            Ok(v) => v,
            Err(e) => return seerr_err_response(&e),
        };
        let Some(issue) = extract_issues_vec(raw)
            .into_iter()
            .find(|i| i.get("id").and_then(Value::as_str) == Some(target))
        else {
            return json_err(StatusCode::NOT_FOUND, "issue not found");
        };
        if !issue_owned_by(&issue, uid) {
            return json_err(
                StatusCode::FORBIDDEN,
                "forbidden: cannot comment on another user's issue",
            );
        }
    }
    let author_uid = principal
        .filter(|p| p.kind == "session")
        .and_then(|p| p.user_id.clone());
    let author_name = principal
        .map(|p| p.username.clone())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "seerr_compat".to_string());
    let payload = json!({
        "body": msg,
        "author_name": author_name,
        "user_id": author_uid,
    });
    match st.control.seerr_add_issue_comment(target, payload).await {
        Ok(v) => (StatusCode::OK, Json(v)).into_response(),
        Err(e) => seerr_err_response(&e),
    }
}

pub(super) async fn seerr_issue_status(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<AuthPrincipal>>>,
    headers: HeaderMap,
    AxumPath((issue_id, status)): AxumPath<(String, String)>,
    body: Bytes,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    if !eff_cfg.enable_seerr_compat {
        return StatusCode::NOT_FOUND.into_response();
    }
    let principal = principal_ext.as_ref().and_then(|Extension(p)| p.as_ref());
    if !super::v1_extended::is_privileged_actor(
        eff_cfg,
        principal,
        &headers,
        super::v1_extended::PERM_MANAGE_ISSUES_BIT,
    ) {
        return json_err(
            StatusCode::FORBIDDEN,
            "forbidden: admin or issue manager role required",
        );
    }
    let target = match validate_request_id(&issue_id) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    if let Err(resp) = parse_optional_json_body(&body) {
        return resp;
    }
    let resolver = principal
        .map(|p| p.username.as_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("admin");
    match status.trim().to_ascii_lowercase().as_str() {
        "resolved" => match st.control.seerr_resolve_issue(target, resolver).await {
            Ok(v) => Json(project_seerr_issue(&v)).into_response(),
            Err(e) => seerr_err_response(&e),
        },
        "open" => match st.control.seerr_reopen_issue(target).await {
            Ok(v) => Json(project_seerr_issue(&v)).into_response(),
            Err(e) => seerr_err_response(&e),
        },
        _ => json_err(
            StatusCode::BAD_REQUEST,
            "invalid issue status; expected 'resolved' or 'open'",
        ),
    }
}
