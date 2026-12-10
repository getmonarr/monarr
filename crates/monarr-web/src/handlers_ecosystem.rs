//! *arr discovery/port, transition workflow, LiveTV, Horizon, email/onboarding, and YouTube OAuth/sync REST handlers.

use crate::middleware::{
    bytes_json_response, check_auth, json_control_result, json_err, monarr_err_response,
    parse_optional_json_body,
};
use crate::WebAppState;
use crate::WebReadCache;
use axum::extract::Extension;
use axum::extract::Path as AxumPath;
use axum::extract::Query;
use axum::extract::State;
use axum::http::header;
use axum::http::HeaderMap;
use axum::http::StatusCode;
use axum::response::Html;
use axum::response::IntoResponse;
use axum::response::Response;
use axum::Json;
use serde::Deserialize;
use serde_json::json;
use serde_json::Value;
use std::sync::Arc;

#[derive(Debug, Deserialize)]
pub(crate) struct HorizonNextParams {
    kind: Option<String>,
    milestone: Option<String>,
    in_library: Option<bool>,
    days: Option<u16>,
    q: Option<String>,
    limit: Option<usize>,
    offset: Option<usize>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct HorizonConflictsParams {
    status: Option<String>,
    limit: Option<usize>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct HorizonAuditParams {
    limit: Option<usize>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct HorizonRecentParams {
    kind: Option<String>,
    premiere_kind: Option<String>,
    genre: Option<String>,
    network: Option<String>,
    in_library: Option<bool>,
    hide_in_library: Option<bool>,
    include_ignored: Option<bool>,
    q: Option<String>,
    sort: Option<String>,
    limit: Option<usize>,
    offset: Option<usize>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct HorizonPremieresParams {
    month: Option<String>,
    kind: Option<String>,
    milestone: Option<String>,
    network: Option<String>,
    genre: Option<String>,
    hide_in_library: Option<bool>,
    sort: Option<String>,
    q: Option<String>,
}

pub(crate) async fn api_arr_discover(
    State(st): State<WebAppState>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.discover_local_arr().await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_arr_port(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let payload = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    match st.control.port_local_arr(payload).await {
        Ok(v) => {
            cache.invalidate_library_and_wanted().await;
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_transition_status(
    State(st): State<WebAppState>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.transition_status().await)
}

pub(crate) async fn api_transition_discover(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let payload = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    json_control_result(st.control.transition_discover(payload).await)
}

pub(crate) async fn api_transition_secrets(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let payload = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    json_control_result(st.control.transition_submit_secrets(payload).await)
}

pub(crate) async fn api_transition_shadow(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let payload = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    match st.control.transition_shadow_sync(payload).await {
        Ok(v) => {
            cache.invalidate_library_and_wanted().await;
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_transition_parity(
    State(st): State<WebAppState>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.transition_parity().await)
}

pub(crate) async fn api_transition_cutover(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let payload = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    match st.control.transition_cutover(payload).await {
        Ok(v) => {
            cache.invalidate_library_and_wanted().await;
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_transition_rollback(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let payload = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    match st.control.transition_rollback(payload).await {
        Ok(v) => {
            cache.invalidate_library_and_wanted().await;
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_transition_artifacts(
    State(st): State<WebAppState>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.transition_artifacts().await)
}

pub(crate) async fn api_ecosystem(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.ecosystem_overview().await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_livetv_import_m3u(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let Some(m3u) = body.get("m3u").and_then(|v| v.as_str()) else {
        return json_err(StatusCode::BAD_REQUEST, "missing 'm3u'");
    };
    match st.control.livetv_import_m3u(m3u).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_livetv_channels(
    State(st): State<WebAppState>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.list_live_channels().await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_livetv_channel_upsert(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.upsert_live_channel(body).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_livetv_m3u(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.livetv_m3u().await {
        Ok(body) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "audio/x-mpegurl; charset=utf-8")],
            body,
        )
            .into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_livetv_xmltv(
    State(st): State<WebAppState>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.livetv_xmltv().await {
        Ok(body) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/xml; charset=utf-8")],
            body,
        )
            .into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_horizon_status(
    State(st): State<WebAppState>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.horizon_status().await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_horizon_recent(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<HorizonRecentParams>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let query = json!({
        "kind": q.kind,
        "premiere_kind": q.premiere_kind,
        "genre": q.genre,
        "network": q.network,
        "in_library": q.in_library.unwrap_or(false),
        "hide_in_library": q.hide_in_library.unwrap_or(false),
        "include_ignored": q.include_ignored.unwrap_or(false),
        "q": q.q,
        "sort": q.sort,
        "limit": q.limit.unwrap_or(48),
        "offset": q.offset.unwrap_or(0),
    });
    json_control_result(st.control.horizon_recent(query).await)
}

pub(crate) async fn api_horizon_premieres(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<HorizonPremieresParams>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let query = json!({
        "month": q.month,
        "kind": q.kind,
        "milestone": q.milestone,
        "network": q.network,
        "genre": q.genre,
        "hide_in_library": q.hide_in_library.unwrap_or(false),
        "sort": q.sort,
        "q": q.q,
    });
    json_control_result(st.control.horizon_premieres(query).await)
}

pub(crate) async fn api_horizon_track_title(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.horizon_track_title(&id).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_horizon_set_title_state(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let state = body
        .get("curation_state")
        .and_then(Value::as_str)
        .unwrap_or("ignored");
    match st.control.horizon_set_title_state(&id, state).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_horizon_next(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<HorizonNextParams>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let query = json!({
        "kind": q.kind,
        "milestone": q.milestone,
        "in_library": q.in_library.unwrap_or(false),
        "days": q.days,
        "q": q.q,
        "limit": q.limit.unwrap_or(100),
        "offset": q.offset.unwrap_or(0),
    });
    match st.control.horizon_next(query).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_horizon_conflicts(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<HorizonConflictsParams>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let limit = q.limit.unwrap_or(50).clamp(1, 500);
    match st
        .control
        .horizon_conflicts(q.status.as_deref(), limit)
        .await
    {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_horizon_audit(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<HorizonAuditParams>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let limit = q.limit.unwrap_or(50).clamp(1, 500);
    match st.control.horizon_audit(limit).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_horizon_sync(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let payload = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let sources = payload.get("sources").and_then(Value::as_array).map(|arr| {
        arr.iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect::<Vec<_>>()
    });
    match st.control.horizon_sync(sources).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_horizon_curate(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let payload = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let dry_run = payload
        .get("dry_run")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let limit = payload
        .get("limit")
        .and_then(Value::as_u64)
        .map(|n| n as usize);
    let backend = payload
        .get("backend")
        .and_then(Value::as_str)
        .map(str::to_string);
    match st.control.horizon_curate(dry_run, limit, backend).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_horizon_resolve_conflict(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.horizon_resolve_conflict(&id, body).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_email_status(
    State(st): State<WebAppState>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.email_status().await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_email_config(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.email_configure(body).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_email_provision(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.email_provision_muddlemail(body).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_email_test(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.email_test().await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_email_send(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.email_send(body).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_onboarding_status(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match cache.get_onboarding_status_json(&st).await {
        Ok(bytes) => bytes_json_response((*bytes).clone()),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_onboarding_irc_bridge(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.onboarding_configure_irc_bridge(body).await {
        Ok(v) => {
            cache.invalidate_status().await;
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_onboarding_provision_irc_bridge(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.onboarding_provision_irc_bridge(body).await {
        Ok(v) => {
            cache.invalidate_status().await;
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_onboarding_test_summary(
    State(st): State<WebAppState>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.onboarding_test_summary().await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct YouTubeChannelsParams {
    q: Option<String>,
    download_enabled: Option<bool>,
    source: Option<String>,
    bucket_id: Option<String>,
    limit: Option<usize>,
    offset: Option<usize>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct YouTubeVideosParams {
    channel_id: Option<String>,
    status: Option<String>,
    q: Option<String>,
    limit: Option<usize>,
    offset: Option<usize>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct YouTubeOAuthCallbackParams {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
    error_description: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct YouTubePollBody {
    backfill_limit: Option<usize>,
}

fn html_escape_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

pub(crate) async fn api_youtube_status(
    State(st): State<WebAppState>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.youtube_status().await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_youtube_oauth_config(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.youtube_oauth_config_save(body).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_youtube_oauth_device_start(
    State(st): State<WebAppState>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.youtube_oauth_device_start().await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_youtube_oauth_device_poll(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let device_code = body
        .get("device_code")
        .and_then(Value::as_str)
        .unwrap_or("");
    match st.control.youtube_oauth_device_poll(device_code).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

fn parse_valid_host_header(
    headers: &HeaderMap,
) -> std::result::Result<Option<String>, &'static str> {
    let Some(raw_val) = headers.get(header::HOST) else {
        return Ok(None);
    };
    let raw = raw_val.to_str().map_err(|_| "invalid Host header")?;
    if raw.is_empty()
        || raw.chars().any(|c| {
            c.is_whitespace() || c.is_control() || matches!(c, '/' | '\\' | '@' | '?' | '#')
        })
    {
        return Err("invalid Host header");
    }
    let parsed = url::Url::parse(&format!("http://{raw}")).map_err(|_| "invalid Host header")?;
    if parsed.host_str().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.path() != "/"
    {
        return Err("invalid Host header");
    }
    Ok(Some(raw.to_string()))
}

fn derive_request_proto(headers: &HeaderMap) -> &'static str {
    if let Some(proto) = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split(',').next())
        .map(str::trim)
    {
        if proto.eq_ignore_ascii_case("https") {
            return "https";
        }
    }
    "http"
}

fn is_loopback_url(parsed: &url::Url) -> bool {
    match parsed.host() {
        Some(url::Host::Domain(d)) => d.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

fn validate_youtube_redirect_uri(
    raw: &str,
    derived_scheme: &str,
    valid_host: Option<&str>,
) -> std::result::Result<String, &'static str> {
    let parsed = url::Url::parse(raw).map_err(|_| "invalid redirect_uri")?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("redirect_uri must use http or https");
    }
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err("redirect_uri must not contain credentials, query, or fragment");
    }
    let path = parsed.path();
    if path.contains("..") || !path.ends_with("/api/v1/youtube/oauth/callback") {
        return Err("redirect_uri must end with /api/v1/youtube/oauth/callback");
    }
    if is_loopback_url(&parsed) {
        return Ok(parsed.to_string());
    }
    let Some(host_hdr) = valid_host else {
        return Err("redirect_uri must be loopback or same-origin");
    };
    let origin_ref = url::Url::parse(&format!("{derived_scheme}://{host_hdr}"))
        .map_err(|_| "invalid Host header")?;
    let same_scheme = parsed.scheme().eq_ignore_ascii_case(origin_ref.scheme());
    let same_host = parsed
        .host_str()
        .zip(origin_ref.host_str())
        .is_some_and(|(a, b)| a.eq_ignore_ascii_case(b));
    let same_port = parsed.port_or_known_default() == origin_ref.port_or_known_default();
    if same_scheme && same_host && same_port {
        Ok(parsed.to_string())
    } else {
        Err("redirect_uri must be same-origin or loopback")
    }
}

pub(crate) async fn api_youtube_oauth_web_start(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    body: Option<Json<Value>>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let valid_host = match parse_valid_host_header(&headers) {
        Ok(h) => h,
        Err(msg) => return json_err(StatusCode::BAD_REQUEST, msg),
    };
    let scheme = derive_request_proto(&headers);
    let explicit_redirect = body
        .as_ref()
        .and_then(|b| b.0.get("redirect_uri"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let derived_redirect = if let Some(raw_uri) = explicit_redirect {
        match validate_youtube_redirect_uri(raw_uri, scheme, valid_host.as_deref()) {
            Ok(validated) => Some(validated),
            Err(msg) => return json_err(StatusCode::BAD_REQUEST, msg),
        }
    } else {
        valid_host.map(|h| format!("{scheme}://{h}/api/v1/youtube/oauth/callback"))
    };
    match st
        .control
        .youtube_oauth_web_start(derived_redirect.as_deref())
        .await
    {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

const OAUTH_CALLBACK_JS: &str = r#"(function(){
  var el = document.getElementById('monarr-oauth-result');
  if (!el) return;
  var ok = el.dataset.ok === 'true';
  var payload = {
    type: 'monarr-youtube-oauth',
    ok: ok,
    label: el.dataset.label || null,
    error: ok ? null : (el.dataset.error || 'OAuth failed'),
    ts: Number(el.dataset.ts || Date.now())
  };
  try {
    if (typeof BroadcastChannel !== 'undefined') {
      var ch = new BroadcastChannel('monarr-youtube-oauth');
      ch.postMessage(payload);
      ch.close();
    }
  } catch (_) {}
  try {
    localStorage.setItem('monarr_yt_oauth_result', JSON.stringify(payload));
  } catch (_) {}
  if (window.opener) {
    try {
      window.opener.postMessage(payload, window.location.origin);
    } catch (_) {}
  }
  if (ok) {
    setTimeout(function () {
      try { window.close(); } catch (_) {}
    }, 1400);
  }
})();
"#;

pub(crate) async fn asset_oauth_callback_js() -> Response {
    (
        StatusCode::OK,
        [
            (
                header::CONTENT_TYPE,
                "application/javascript; charset=utf-8",
            ),
            (header::CACHE_CONTROL, "public, max-age=3600"),
        ],
        OAUTH_CALLBACK_JS,
    )
        .into_response()
}

pub(crate) async fn api_youtube_oauth_web_callback(
    State(st): State<WebAppState>,
    Query(q): Query<YouTubeOAuthCallbackParams>,
) -> Response {
    let html_page = |title: &str, msg: &str, ok: bool, label: Option<&str>| -> Response {
        let color = if ok { "#27ae60" } else { "#e74c3c" };
        let ts = chrono::Utc::now().timestamp_millis();
        let ok_attr = if ok { "true" } else { "false" };
        let label_attr = html_escape_text(label.unwrap_or(""));
        let err_attr = if ok {
            String::new()
        } else {
            html_escape_text(msg)
        };
        let body = format!(
            "<!doctype html><html><head><meta charset='utf-8'><title>{}</title>\
            <style>body{{font-family:system-ui,sans-serif;background:#181b20;color:#e6edf3;display:flex;align-items:center;justify-content:center;min-height:100vh;margin:0;}}\
            .card{{background:#22262e;border:1px solid #30363d;border-radius:10px;padding:28px;max-width:460px;text-align:center;}}\
            h2{{margin:0 0 10px;color:{color};}}p{{color:#9ba3b0;line-height:1.5;}}\
            a.btn{{display:inline-block;margin-top:16px;padding:9px 18px;background:#3a9efd;color:#fff;text-decoration:none;border-radius:6px;font-weight:600;}}</style></head>\
            <body><div id='monarr-oauth-result' class='card' data-ok='{ok_attr}' data-label='{label_attr}' data-error='{err_attr}' data-ts='{ts}'>\
            <h2>{}</h2><p>{}</p><a class='btn' href='/library/youtube'>Return to Monarr</a></div>\
            <script src=\"/assets/oauth-callback.js\"></script></body></html>",
            html_escape_text(title),
            html_escape_text(title),
            html_escape_text(msg),
        );
        (StatusCode::OK, Html(body)).into_response()
    };

    if let Some(err) = q.error {
        let detail = q.error_description.unwrap_or(err);
        return html_page("YouTube OAuth Cancelled", &detail, false, None);
    }
    let code = q.code.as_deref().unwrap_or("");
    let state = q.state.as_deref().unwrap_or("");
    match st.control.youtube_oauth_web_callback(code, state).await {
        Ok(v) => {
            let label = v
                .get("account")
                .and_then(|a| a.get("account_label"))
                .and_then(Value::as_str)
                .unwrap_or("YouTube Account");
            html_page(
                "YouTube Connected",
                &format!("Linked {label}. Returning to Monarr and syncing your subscriptions..."),
                true,
                Some(label),
            )
        }
        Err(e) => html_page("YouTube OAuth Failed", &e.to_string(), false, None),
    }
}

pub(crate) async fn api_youtube_oauth_disconnect(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    body: Option<Json<Value>>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let account_id = body
        .as_ref()
        .and_then(|b| b.0.get("account_id"))
        .and_then(Value::as_str);
    match st.control.youtube_oauth_disconnect(account_id).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_youtube_sync_subscriptions(
    State(st): State<WebAppState>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.youtube_sync_subscriptions().await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_youtube_channels_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<YouTubeChannelsParams>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let query = json!({
        "q": q.q,
        "download_enabled": q.download_enabled,
        "source": q.source,
        "bucket_id": q.bucket_id,
        "limit": q.limit.unwrap_or(200).clamp(1, 500),
        "offset": q.offset.unwrap_or(0),
    });
    match st.control.youtube_channels_list(query).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_youtube_channel_add(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.youtube_channel_add(body).await {
        Ok(v) => (StatusCode::CREATED, Json(v)).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_youtube_channels_bulk_select(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.youtube_channels_bulk_select(body).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_youtube_channel_update(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.youtube_channel_update(&id, body).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_youtube_channel_delete(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.youtube_channel_delete(&id).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_youtube_channel_poll_one(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    body: Option<Json<YouTubePollBody>>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let backfill = body.and_then(|b| b.0.backfill_limit);
    match st.control.youtube_channel_poll(Some(&id), backfill).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_youtube_poll_all(
    State(st): State<WebAppState>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.youtube_channel_poll(None, None).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_youtube_videos_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<YouTubeVideosParams>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let query = json!({
        "channel_id": q.channel_id,
        "status": q.status,
        "q": q.q,
        "limit": q.limit.unwrap_or(100).clamp(1, 500),
        "offset": q.offset.unwrap_or(0),
    });
    match st.control.youtube_videos_list(query).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_youtube_grab(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.youtube_video_grab(body).await {
        Ok(v) => (StatusCode::CREATED, Json(v)).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_youtube_search_wanted(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.youtube_search_wanted(body).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_youtube_grab_wanted(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.youtube_grab_wanted(body).await {
        Ok(v) => {
            cache.invalidate_library_and_wanted().await;
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_youtube_video_action(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let action = body.get("action").and_then(Value::as_str).unwrap_or("");
    match st.control.youtube_video_action(&id, action).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_youtube_queue_run(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    body: Option<Json<Value>>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let max_items = body
        .as_ref()
        .and_then(|b| b.0.get("max_items"))
        .and_then(Value::as_u64)
        .map(|n| n as usize);
    match st.control.youtube_process_queue(max_items).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}
