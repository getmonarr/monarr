//! Core platform REST endpoints: health probe, embedded SPA assets, status, config, secrets, metrics, notifications, invites, and storage.

use crate::assets;
use crate::auth;
use crate::middleware::{
    bytes_json_response, check_auth, json_control_result, json_err, monarr_err_response,
    parse_optional_json_body, EffectiveWebConfig,
};
use crate::telemetry::WebTelemetryState;
use crate::WebAppState;
use crate::WebReadCache;
use axum::extract::ConnectInfo;
use axum::extract::Extension;
use axum::extract::Path as AxumPath;
use axum::extract::State;
use axum::http::header;
use axum::http::HeaderMap;
use axum::http::HeaderValue;
use axum::http::StatusCode;
use axum::response::Html;
use axum::response::IntoResponse;
use axum::response::Response;
use axum::Json;
use monarr_core::ModuleId;
use monarr_core::TransferInfo;
use monarr_core::TransferState;
use monarr_kernel::validate_http_url_with_policy;
use monarr_kernel::IpScopePolicy;
use serde::Deserialize;
use serde_json::json;
use serde_json::Value;
use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

#[derive(Debug, Deserialize)]
pub(crate) struct ToggleReq {
    enabled: bool,
}

pub(crate) async fn healthz(
    State(st): State<WebAppState>,
    Extension(read_cache): Extension<Arc<WebReadCache>>,
) -> Response {
    match tokio::time::timeout(Duration::from_secs(2), read_cache.get_status_json(&st)).await {
        Ok(Ok(bytes)) => {
            let db_unknown = serde_json::from_slice::<Value>(bytes.as_ref())
                .ok()
                .and_then(|v| {
                    v.get("db_journal_mode")
                        .and_then(Value::as_str)
                        .map(|m| m.eq_ignore_ascii_case("unknown"))
                })
                .unwrap_or(false);
            if db_unknown {
                read_cache.invalidate_status().await;
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(json!({
                        "status": "unhealthy",
                        "service": "monarr",
                        "error": "database unavailable",
                    })),
                )
                    .into_response();
            }
            Json(json!({ "status": "ok", "service": "monarr" })).into_response()
        }
        Ok(Err(e)) => {
            tracing::warn!(error = %e, "healthz control plane probe failed");
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({
                    "status": "unhealthy",
                    "service": "monarr",
                    "error": "control plane unavailable",
                })),
            )
                .into_response()
        }
        Err(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "status": "unhealthy",
                "service": "monarr",
                "error": "control plane health probe timed out",
            })),
        )
            .into_response(),
    }
}

pub(crate) async fn favicon_svg() -> Response {
    const SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 32 32"><rect width="32" height="32" rx="7" fill="#0ea5e9"/><path d="M7 23V9h4l5 8 5-8h4v14h-3.8v-8.2L17.3 21h-2.6L10.8 14.8V23H7z" fill="#fff"/></svg>"##;
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "image/svg+xml; charset=utf-8"),
            (header::CACHE_CONTROL, "public, max-age=86400"),
        ],
        SVG,
    )
        .into_response()
}

pub(crate) async fn manifest_webmanifest() -> Response {
    const MANIFEST_JSON: &str = r##"{"name":"Monarr","short_name":"Monarr","start_url":"/requests","scope":"/","display":"standalone","theme_color":"#0f141e","background_color":"#0f141e","icons":[{"src":"/favicon.ico","sizes":"any","type":"image/svg+xml"}]}"##;
    (
        StatusCode::OK,
        [
            (
                header::CONTENT_TYPE,
                "application/manifest+json; charset=utf-8",
            ),
            (header::CACHE_CONTROL, "public, max-age=86400"),
        ],
        MANIFEST_JSON,
    )
        .into_response()
}

pub(crate) async fn index_html(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    headers: HeaderMap,
) -> Response {
    let eff_cfg = eff_cfg_ext
        .as_ref()
        .map(|Extension(c)| c.0.as_ref())
        .unwrap_or(&st.cfg);
    if !eff_cfg.enable_ui {
        return (StatusCode::NOT_FOUND, Html("UI disabled".to_string())).into_response();
    }
    assets::serve_precompressed_asset(
        &headers,
        assets::DASHBOARD_HTML_GZ,
        "text/html; charset=utf-8",
        assets::DASHBOARD_HTML_ETAG,
        "no-cache",
    )
}

pub(crate) async fn asset_monarr_ui_css(headers: HeaderMap) -> Response {
    assets::serve_precompressed_asset(
        &headers,
        assets::MONARR_UI_CSS_GZ,
        "text/css; charset=utf-8",
        assets::MONARR_UI_CSS_ETAG,
        "public, max-age=31536000, immutable",
    )
}

pub(crate) async fn asset_monarr_ui_js(headers: HeaderMap) -> Response {
    assets::serve_precompressed_asset(
        &headers,
        assets::MONARR_UI_JS_GZ,
        "application/javascript; charset=utf-8",
        assets::MONARR_UI_JS_ETAG,
        "public, max-age=31536000, immutable",
    )
}

pub(crate) async fn asset_monarr_ui_wasm(headers: HeaderMap) -> Response {
    assets::serve_precompressed_asset(
        &headers,
        assets::MONARR_UI_WASM_GZ,
        "application/wasm",
        assets::MONARR_UI_WASM_ETAG,
        "public, max-age=31536000, immutable",
    )
}

pub(crate) async fn asset_monarr_boot_js(headers: HeaderMap) -> Response {
    assets::serve_precompressed_asset(
        &headers,
        assets::MONARR_BOOT_JS_GZ,
        "application/javascript; charset=utf-8",
        assets::MONARR_BOOT_JS_ETAG,
        "public, max-age=31536000, immutable",
    )
}

pub(crate) async fn api_status(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match cache.get_status_json(&st).await {
        Ok(bytes) => bytes_json_response((*bytes).clone()),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_cutover_readiness(
    State(st): State<WebAppState>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.cutover_readiness().await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_modules_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let list = st.control.list_modules().await;
    Json(json!({ "modules": list })).into_response()
}

pub(crate) async fn api_module_toggle(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id_str): AxumPath<String>,
    Json(body): Json<ToggleReq>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let Some(id) = ModuleId::parse(&id_str) else {
        return json_err(
            StatusCode::BAD_REQUEST,
            format!("unknown module '{id_str}'"),
        );
    };
    match st.control.toggle_module(id, body.enabled).await {
        Ok(desc) => {
            cache.invalidate_all().await;
            Json(desc).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_config_get(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.get_redacted_config().await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

fn validate_outbound_service_url(field: &str, val: &Value) -> std::result::Result<(), String> {
    if val.is_null() {
        return Ok(());
    }
    let Some(raw) = val.as_str() else {
        return Err(format!("{field} must be a URL string or null"));
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    validate_http_url_with_policy(trimmed, IpScopePolicy::AllowPrivateButBlockMetadata)
        .map(|_| ())
        .map_err(|e| format!("{field}: {e}"))
}

pub(crate) fn validate_config_patch_urls(patch: &Value) -> std::result::Result<(), String> {
    if let Some(web) = patch.get("web").and_then(Value::as_object) {
        if let Some(v) = web.get("assistant_url") {
            validate_outbound_service_url("web.assistant_url", v)?;
        }
        if let Some(v) = web.get("tv_gateway_url") {
            validate_outbound_service_url("web.tv_gateway_url", v)?;
        }
    }
    if let Some(v) = patch.get("assistant_url") {
        validate_outbound_service_url("assistant_url", v)?;
    }
    if let Some(v) = patch.get("tv_gateway_url") {
        validate_outbound_service_url("tv_gateway_url", v)?;
    }
    Ok(())
}

pub(crate) async fn api_config_patch(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Json(patch): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    if let Err(msg) = validate_config_patch_urls(&patch) {
        return json_err(StatusCode::BAD_REQUEST, msg);
    }
    let has_modules_patch = patch.get("modules").is_some();
    match st.control.patch_config(patch).await {
        Ok(v) => {
            if has_modules_patch {
                cache.invalidate_all().await;
            } else {
                cache.invalidate_status().await;
            }
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_metrics(
    State(st): State<WebAppState>,
    Extension(read_cache): Extension<Arc<WebReadCache>>,
    Extension(web_tel): Extension<Arc<WebTelemetryState>>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let transfers = read_cache.get_transfers(&st).await.ok();
    let body = render_openmetrics(transfers.as_deref().map(|v| v.as_slice()), &web_tel);
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/plain; version=0.0.4; charset=utf-8"),
        )],
        body,
    )
        .into_response()
}

fn render_openmetrics(transfers: Option<&[TransferInfo]>, web_tel: &WebTelemetryState) -> String {
    use std::fmt::Write as _;

    let mut out = String::with_capacity(4096);

    let _ = writeln!(
        out,
        "# HELP monarr_runtime_up Monarr daemon health status (1=up)."
    );
    let _ = writeln!(out, "# TYPE monarr_runtime_up gauge");
    let _ = writeln!(out, "monarr_runtime_up 1");

    let _ = writeln!(
        out,
        "# HELP monarr_web_requests_total Total HTTP requests handled by Monarr web server."
    );
    let _ = writeln!(out, "# TYPE monarr_web_requests_total counter");
    let _ = writeln!(
        out,
        "monarr_web_requests_total {}",
        web_tel.total_requests.load(Ordering::Relaxed)
    );

    let _ = writeln!(
        out,
        "# HELP monarr_web_in_flight_requests Current in-flight HTTP requests."
    );
    let _ = writeln!(out, "# TYPE monarr_web_in_flight_requests gauge");
    let _ = writeln!(
        out,
        "monarr_web_in_flight_requests {}",
        web_tel.in_flight.load(Ordering::Relaxed)
    );

    let _ = writeln!(
        out,
        "# HELP monarr_web_responses_total HTTP responses grouped by status class."
    );
    let _ = writeln!(out, "# TYPE monarr_web_responses_total counter");
    let _ = writeln!(
        out,
        "monarr_web_responses_total{{class=\"2xx\"}} {}",
        web_tel.status_2xx.load(Ordering::Relaxed)
    );
    let _ = writeln!(
        out,
        "monarr_web_responses_total{{class=\"4xx\"}} {}",
        web_tel.status_4xx.load(Ordering::Relaxed)
    );
    let _ = writeln!(
        out,
        "monarr_web_responses_total{{class=\"5xx\"}} {}",
        web_tel.status_5xx.load(Ordering::Relaxed)
    );

    let mut state_counts = [0u64; 8];
    let mut dl_rate_sum = 0u64;
    let mut ul_rate_sum = 0u64;
    if let Some(list) = transfers {
        for t in list {
            let idx = match t.state {
                TransferState::Downloading => 0,
                TransferState::Seeding => 1,
                TransferState::Completed => 2,
                TransferState::Paused => 3,
                TransferState::Queued => 4,
                TransferState::Checking => 5,
                TransferState::FetchingMetadata => 6,
                TransferState::Error => 7,
            };
            state_counts[idx] += 1;
            dl_rate_sum = dl_rate_sum.saturating_add(t.download_rate_bps);
            ul_rate_sum = ul_rate_sum.saturating_add(t.upload_rate_bps);
        }
    }
    const STATE_LABELS: [&str; 8] = [
        "downloading",
        "seeding",
        "completed",
        "paused",
        "queued",
        "checking",
        "fetching_metadata",
        "error",
    ];
    let _ = writeln!(
        out,
        "# HELP monarr_transfers_count Unified transfers grouped by bounded state."
    );
    let _ = writeln!(out, "# TYPE monarr_transfers_count gauge");
    for (label, count) in STATE_LABELS.iter().zip(state_counts.iter()) {
        let _ = writeln!(out, "monarr_transfers_count{{state=\"{label}\"}} {count}");
    }

    let _ = writeln!(
        out,
        "# HELP monarr_transfers_download_rate_bytes_per_sec Aggregate transfer download rate in bytes/sec."
    );
    let _ = writeln!(
        out,
        "# TYPE monarr_transfers_download_rate_bytes_per_sec gauge"
    );
    let _ = writeln!(
        out,
        "monarr_transfers_download_rate_bytes_per_sec {dl_rate_sum}"
    );

    let _ = writeln!(
        out,
        "# HELP monarr_transfers_upload_rate_bytes_per_sec Aggregate transfer upload rate in bytes/sec."
    );
    let _ = writeln!(
        out,
        "# TYPE monarr_transfers_upload_rate_bytes_per_sec gauge"
    );
    let _ = writeln!(
        out,
        "monarr_transfers_upload_rate_bytes_per_sec {ul_rate_sum}"
    );

    let _ = writeln!(out, "# EOF");
    out
}

pub(crate) async fn api_secrets_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.secrets_list().await)
}

pub(crate) async fn api_secrets_set(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(key): AxumPath<String>,
    Json(payload): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let res = st.control.secrets_set(&key, payload).await;
    if res.is_ok() {
        cache.invalidate_status().await;
    }
    json_control_result(res)
}

pub(crate) async fn api_secrets_delete(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(key): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let res = st.control.secrets_delete(&key).await;
    if res.is_ok() {
        cache.invalidate_status().await;
    }
    json_control_result(res)
}

pub(crate) async fn api_secrets_test(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(key): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.secrets_test(&key).await)
}

pub(crate) async fn api_secrets_visibility_set(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Json(payload): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let res = st.control.secrets_visibility_set(payload).await;
    if res.is_ok() {
        cache.invalidate_status().await;
    }
    json_control_result(res)
}

pub(crate) async fn api_secrets_extract_passkey(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(payload): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.secrets_extract_passkey(payload).await)
}

pub(crate) async fn api_mediaserver_status(
    State(st): State<WebAppState>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.mediaserver_status().await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_telemetry_summary(
    State(st): State<WebAppState>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.telemetry_summary().await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_telemetry_record(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.record_watch_event(body).await {
        Ok(v) => (StatusCode::CREATED, Json(v)).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_notifications_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let res = match st.control.notification_list_channels().await {
        Err(e) if e.is_module_unavailable() => st.control.notification_history().await,
        other => other,
    };
    json_control_result(res)
}

pub(crate) async fn api_notifications_test(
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
    match st.control.send_test_notification(payload).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_invites_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.list_invites().await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_invites_create(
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
    match st.control.create_invite(payload).await {
        Ok(v) => (StatusCode::CREATED, Json(v)).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_invites_redeem(
    State(st): State<WebAppState>,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    ip_limiter: Option<Extension<Arc<auth::AuthIpLimiter>>>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let eff_cfg = eff_cfg_ext
        .as_ref()
        .map(|Extension(c)| c.0.as_ref())
        .unwrap_or(&st.cfg);
    let raw_sa = connect_info.map(|Extension(ConnectInfo(sa))| sa);
    let peer_ip = auth::resolve_request_client_ip(raw_sa, &headers, eff_cfg.trusted_proxy_hops);
    auth::redeem_invite_with_cookie(
        &st,
        eff_cfg,
        ip_limiter.as_ref().map(|Extension(l)| l.as_ref()),
        peer_ip,
        raw_sa.map(|sa| sa.ip()),
        &headers,
        body,
    )
    .await
}

pub(crate) async fn api_storage_stats(
    State(st): State<WebAppState>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.storage_stats().await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_storage_scan(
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
    match st.control.storage_scan(payload).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}
