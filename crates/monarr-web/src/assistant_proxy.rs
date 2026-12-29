//! Monarr assistant and TV gateway sidecar HTTP proxies and alert/incident endpoints.
pub(crate) mod diagnostics;

use crate::handlers_core::validate_config_patch_urls;
use crate::middleware::{check_auth, json_err, EffectiveWebConfig};
use crate::telemetry::WebTelemetryState;
use crate::WebAppState;
use axum::extract::Extension;
use axum::extract::Path as AxumPath;
use axum::extract::Query;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::response::Response;
use axum::Json;
use monarr_core::config::WebConfig;
use monarr_kernel::control::{IncidentCommand, ReviewedIncidentAction};
use monarr_kernel::read_bounded_json;
use monarr_kernel::validate_http_url_with_policy;
use monarr_kernel::HttpClientPool;
use monarr_kernel::IpScopePolicy;
use serde::Deserialize;
use serde_json::json;
use serde_json::Value;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

const MAX_SIDECAR_JSON_BYTES: usize = 8 * 1024 * 1024;
const DEFAULT_ASSISTANT_URL: &str = "http://127.0.0.1:8788";
const DEFAULT_TV_GATEWAY_URL: &str = "http://127.0.0.1:8765";

/// Whether the helper has answered since startup.
static ASSISTANT_SEEN: AtomicBool = AtomicBool::new(false);
static TV_GATEWAY_SEEN: AtomicBool = AtomicBool::new(false);

pub(crate) fn resolved_assistant_url(cfg: &WebConfig) -> String {
    if cfg.assistant_builtin_diagnosis {
        return String::new();
    }
    cfg.assistant_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_ASSISTANT_URL)
        .trim_end_matches('/')
        .to_string()
}

fn resolved_tv_gateway_url(cfg: &WebConfig) -> String {
    cfg.tv_gateway_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_TV_GATEWAY_URL)
        .trim_end_matches('/')
        .to_string()
}

fn assistant_auth_token() -> Option<String> {
    std::env::var("ASSISTANT_AUTH_TOKEN")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

#[cfg(test)]
async fn proxy_json_get(url: String, timeout_secs: u64) -> (StatusCode, Value) {
    proxy_json_get_with_auth_quiet(url, timeout_secs, None, false).await
}

async fn proxy_json_get_quiet(url: String, timeout_secs: u64, quiet: bool) -> (StatusCode, Value) {
    proxy_json_get_with_auth_quiet(url, timeout_secs, None, quiet).await
}

async fn assistant_json_get(url: String, timeout_secs: u64) -> (StatusCode, Value) {
    let tok = assistant_auth_token();
    proxy_json_get_with_auth_quiet(url, timeout_secs, tok.as_deref(), false).await
}

async fn assistant_json_get_quiet(
    url: String,
    timeout_secs: u64,
    quiet: bool,
) -> (StatusCode, Value) {
    let tok = assistant_auth_token();
    proxy_json_get_with_auth_quiet(url, timeout_secs, tok.as_deref(), quiet).await
}

async fn proxy_json_get_with_auth_quiet(
    url: String,
    timeout_secs: u64,
    bearer_token: Option<&str>,
    quiet_if_not_running: bool,
) -> (StatusCode, Value) {
    let parsed =
        match validate_http_url_with_policy(&url, IpScopePolicy::AllowPrivateButBlockMetadata) {
            Ok(u) => u,
            Err(e) => {
                tracing::warn!(
                    error = %monarr_kernel::http::redact_error(&e.to_string()),
                    "blocked outbound sidecar GET URL"
                );
                return (
                    StatusCode::BAD_GATEWAY,
                    json!({ "ok": false, "error": "blocked outbound sidecar URL" }),
                );
            }
        };
    let mut req = HttpClientPool::shared()
        .no_redirect_lan_safe()
        .get(parsed)
        .timeout(Duration::from_secs(timeout_secs));
    if let Some(tok) = bearer_token {
        req = req.bearer_auth(tok);
    }
    match req.send().await {
        Ok(resp) => {
            let status = resp.status();
            if status.is_redirection() {
                return (
                    StatusCode::BAD_GATEWAY,
                    json!({
                        "ok": false,
                        "error": format!("upstream redirect blocked (HTTP {})", status.as_u16()),
                    }),
                );
            }
            match read_bounded_json::<Value>(resp, MAX_SIDECAR_JSON_BYTES).await {
                Ok(mut v) => {
                    if !status.is_success() {
                        let out_status = if status.is_server_error() {
                            StatusCode::BAD_GATEWAY
                        } else {
                            StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::BAD_GATEWAY)
                        };
                        if let Some(obj) = v.as_object_mut() {
                            obj.entry("ok").or_insert(Value::Bool(false));
                            if !obj.contains_key("error") {
                                obj.insert(
                                    "error".to_string(),
                                    json!(format!("HTTP {}", status.as_u16())),
                                );
                            }
                            return (out_status, v);
                        }
                        return (
                            out_status,
                            json!({
                                "ok": false,
                                "error": format!("upstream HTTP {}", status.as_u16()),
                            }),
                        );
                    }
                    (StatusCode::OK, v)
                }
                Err(e) => {
                    tracing::warn!(
                        error = %monarr_kernel::http::redact_error(&e.to_string()),
                        "invalid JSON from upstream sidecar GET"
                    );
                    (
                        StatusCode::BAD_GATEWAY,
                        json!({ "ok": false, "error": "invalid JSON from upstream sidecar" }),
                    )
                }
            }
        }
        Err(e) => {
            let not_running = e.is_connect();
            let redacted = monarr_kernel::http::redact_error(&e.to_string());
            if quiet_if_not_running && not_running {
                tracing::debug!(
                    error = %redacted,
                    not_running,
                    "optional default sidecar not running"
                );
            } else {
                tracing::warn!(
                    error = %redacted,
                    not_running,
                    "upstream sidecar GET unreachable"
                );
            }
            (
                StatusCode::BAD_GATEWAY,
                json!({
                    "ok": false,
                    "error": "upstream sidecar unreachable",
                    "not_running": not_running,
                }),
            )
        }
    }
}

/// Both helpers are optional, and the default settings already name an address for each. One that
/// never answered at its default address is not in use, which is not a fault to show on every page.
fn unused_helper_reports_nothing(
    at_default_address: bool,
    seen: &AtomicBool,
    list: &str,
    reply: (StatusCode, Value),
) -> (StatusCode, Value) {
    if reply.1["not_running"] != true {
        seen.store(true, Ordering::Relaxed);
        return reply;
    }
    if at_default_address && !seen.load(Ordering::Relaxed) {
        return (StatusCode::OK, json!({ "ok": true, list: [] }));
    }
    reply
}

async fn proxy_json_post(url: String, payload: Value, timeout_secs: u64) -> (StatusCode, Value) {
    proxy_json_post_with_auth(url, payload, timeout_secs, None).await
}

pub(crate) async fn assistant_json_post(
    url: String,
    payload: Value,
    timeout_secs: u64,
) -> (StatusCode, Value) {
    let tok = assistant_auth_token();
    proxy_json_post_with_auth(url, payload, timeout_secs, tok.as_deref()).await
}

pub(crate) async fn proxy_json_post_with_auth(
    url: String,
    payload: Value,
    timeout_secs: u64,
    bearer_token: Option<&str>,
) -> (StatusCode, Value) {
    let parsed =
        match validate_http_url_with_policy(&url, IpScopePolicy::AllowPrivateButBlockMetadata) {
            Ok(u) => u,
            Err(e) => {
                tracing::warn!(
                    error = %monarr_kernel::http::redact_error(&e.to_string()),
                    "blocked outbound sidecar POST URL"
                );
                return (
                    StatusCode::BAD_GATEWAY,
                    json!({ "ok": false, "error": "blocked outbound sidecar URL" }),
                );
            }
        };
    let mut req = HttpClientPool::shared()
        .no_redirect_lan_safe()
        .post(parsed)
        .timeout(Duration::from_secs(timeout_secs))
        .json(&payload);
    if let Some(tok) = bearer_token {
        req = req.bearer_auth(tok);
    }
    match req.send().await {
        Ok(resp) => {
            let raw_status = resp.status();
            if raw_status.is_redirection() {
                return (
                    StatusCode::BAD_GATEWAY,
                    json!({
                        "ok": false,
                        "error": format!("upstream redirect blocked (HTTP {})", raw_status.as_u16()),
                    }),
                );
            }
            let status =
                StatusCode::from_u16(raw_status.as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
            let body = match read_bounded_json::<Value>(resp, MAX_SIDECAR_JSON_BYTES).await {
                Ok(v) => v,
                Err(e) => {
                    tracing::warn!(
                        error = %monarr_kernel::http::redact_error(&e.to_string()),
                        "invalid JSON from upstream sidecar POST"
                    );
                    json!({ "ok": false, "error": "invalid JSON from upstream sidecar" })
                }
            };
            (status, body)
        }
        Err(e) => {
            tracing::warn!(
                error = %monarr_kernel::http::redact_error(&e.to_string()),
                "upstream sidecar POST unreachable"
            );
            (
                StatusCode::BAD_GATEWAY,
                json!({ "ok": false, "error": "upstream sidecar unreachable" }),
            )
        }
    }
}

fn sidecar_payload_ok(payload: &Value) -> bool {
    if let Some(ok) = payload.get("ok").and_then(Value::as_bool) {
        return ok;
    }
    payload.is_object() && payload.get("error").is_none_or(|err| err.is_null())
}

/// Probe `monarr-assistant` (`/health`) and the optional living-room `tv_gateway` (`/v1/alerts/active`).
/// Top-level `ok` reflects `assistant_ok` (false when the primary assistant sidecar is unreachable or
/// unhealthy; true when healthy even if the optional `tv_alerts` gateway is absent), while additive
/// `assistant_ok`, `tv_alerts_ok`, `all_ok`, and `degraded` expose full per-sidecar state.
pub(crate) async fn api_assistant_status(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    headers: HeaderMap,
) -> Response {
    let eff_cfg = eff_cfg_ext
        .as_ref()
        .map(|Extension(c)| c.0.as_ref())
        .unwrap_or(&st.cfg);
    if !check_auth(eff_cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    if eff_cfg.assistant_builtin_diagnosis {
        // The local help page must not probe either optional service. A user
        // can inspect their TV gateway separately through the TV endpoints.
        return Json(json!({
            "ok": true, "degraded": false, "all_ok": true, "assistant_ok": true,
            "native_diagnosis_configured": true, "native_incidents": true,
            "builtin_diagnosis": true,
            "assistant": {"ok":true, "backend":"builtin", "model":diagnostics::BUILTIN_DIAGNOSIS_VERSION,
                "active_ready":false, "auto_repair_enabled":false, "allow_ui_merge":false},
            "tv_alerts_ok": false, "tv_alerts": {"checked":false}
        })).into_response();
    }
    let resolved_a = resolved_assistant_url(eff_cfg);
    let resolved_tv = resolved_tv_gateway_url(eff_cfg);
    let a_quiet = resolved_a == DEFAULT_ASSISTANT_URL && !ASSISTANT_SEEN.load(Ordering::Relaxed);
    let tv_quiet =
        resolved_tv == DEFAULT_TV_GATEWAY_URL && !TV_GATEWAY_SEEN.load(Ordering::Relaxed);
    let a_url = format!("{resolved_a}/health");
    let tv_url = format!("{resolved_tv}/v1/alerts/active");
    let ((_, assistant), (_, tv_alerts)) = tokio::join!(
        assistant_json_get_quiet(a_url, 5, a_quiet),
        proxy_json_get_quiet(tv_url, 5, tv_quiet),
    );
    if assistant["not_running"] != true {
        ASSISTANT_SEEN.store(true, Ordering::Relaxed);
    }
    if tv_alerts["not_running"] != true {
        TV_GATEWAY_SEEN.store(true, Ordering::Relaxed);
    }
    let assistant_ok = sidecar_payload_ok(&assistant);
    let tv_alerts_ok = sidecar_payload_ok(&tv_alerts);
    let degraded = !assistant_ok || !tv_alerts_ok;
    Json(json!({
        "ok": assistant_ok,
        "degraded": degraded,
        "all_ok": assistant_ok && tv_alerts_ok,
        "assistant_ok": assistant_ok,
        "native_diagnosis_configured": eff_cfg.assistant_ollama.is_some(),
        "native_incidents": eff_cfg.assistant_native_incidents,
        "tv_alerts_ok": tv_alerts_ok,
        "assistant": assistant,
        "tv_alerts": tv_alerts,
    }))
    .into_response()
}

pub(crate) async fn api_assistant_diagnose(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    headers: HeaderMap,
    Json(mut body): Json<Value>,
) -> Response {
    let eff_cfg = eff_cfg_ext
        .as_ref()
        .map(|Extension(c)| c.0.as_ref())
        .unwrap_or(&st.cfg);
    if !check_auth(eff_cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    if eff_cfg.assistant_builtin_diagnosis {
        // The local rules only need the reported symptom. Never attach the
        // event history or fall back to a sidecar on an unknown symptom.
        return diagnostics::diagnose_builtin(&body);
    }
    if let Some(obj) = body.as_object_mut() {
        obj.insert("recent_events".to_string(), json!(st.events.recent(15)));
    }
    if let Some(cfg) = eff_cfg.assistant_ollama.as_ref() {
        return diagnostics::diagnose(cfg, &body).await;
    }
    monarr_core::secret::redact_json_secrets(&mut body);
    let url = format!("{}/v1/diagnose", resolved_assistant_url(eff_cfg));
    let (status, payload) = assistant_json_post(url, body, 110).await;
    (status, Json(payload)).into_response()
}

fn builtin_read_only() -> Response {
    json_err(
        StatusCode::FORBIDDEN,
        "Built-in diagnosis is read-only. Repair and sidecar operations are disabled.",
    )
}

pub(crate) async fn api_assistant_repair(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    headers: HeaderMap,
    Json(mut body): Json<Value>,
) -> Response {
    let eff_cfg = eff_cfg_ext
        .as_ref()
        .map(|Extension(c)| c.0.as_ref())
        .unwrap_or(&st.cfg);
    if !check_auth(eff_cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    if eff_cfg.assistant_builtin_diagnosis {
        return builtin_read_only();
    }
    if let Some(obj) = body.as_object_mut() {
        obj.insert("recent_events".to_string(), json!(st.events.recent(15)));
    }
    monarr_core::secret::redact_json_secrets(&mut body);
    let url = format!("{}/v1/repair", resolved_assistant_url(eff_cfg));
    let (status, payload) = assistant_json_post(url, body, 330).await;
    (status, Json(payload)).into_response()
}

async fn assistant_proxy_get(
    cfg: &WebConfig,
    headers: &HeaderMap,
    path: &str,
    timeout_secs: u64,
) -> Response {
    if !check_auth(cfg, headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    if cfg.assistant_builtin_diagnosis {
        return if path == "/v1/config" {
            Json(json!({
                "ok": true, "backend":"builtin", "read_only":true,
                "auto_triage_enabled":cfg.assistant_auto_triage,
                "auto_repair_enabled":false, "allow_ui_merge":false
            }))
            .into_response()
        } else {
            builtin_read_only()
        };
    }
    let url = format!("{}{}", resolved_assistant_url(cfg), path);
    let (status, payload) = assistant_json_get(url, timeout_secs).await;
    (status, Json(payload)).into_response()
}

async fn assistant_proxy_post(
    cfg: &WebConfig,
    headers: &HeaderMap,
    path: &str,
    body: Value,
    timeout_secs: u64,
) -> Response {
    if !check_auth(cfg, headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    if cfg.assistant_builtin_diagnosis {
        return builtin_read_only();
    }
    let url = format!("{}{}", resolved_assistant_url(cfg), path);
    let (status, payload) = assistant_json_post(url, body, timeout_secs).await;
    (status, Json(payload)).into_response()
}

pub(crate) async fn api_assistant_config_get(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    headers: HeaderMap,
) -> Response {
    let eff_cfg = eff_cfg_ext
        .as_ref()
        .map(|Extension(c)| c.0.as_ref())
        .unwrap_or(&st.cfg);
    assistant_proxy_get(eff_cfg, &headers, "/v1/config", 8).await
}

pub(crate) async fn api_assistant_config_set(
    State(st): State<WebAppState>,
    Extension(tel): Extension<Arc<WebTelemetryState>>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let eff_cfg = eff_cfg_ext
        .as_ref()
        .map(|Extension(c)| c.0.as_ref())
        .unwrap_or(&st.cfg);
    if !check_auth(eff_cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    if eff_cfg.assistant_builtin_diagnosis {
        return builtin_read_only();
    }
    if let Err(msg) = validate_config_patch_urls(&body) {
        return json_err(StatusCode::BAD_REQUEST, msg);
    }
    if let Some(enabled) = body.get("auto_triage_enabled").and_then(Value::as_bool) {
        tel.auto_remediate_enabled.store(enabled, Ordering::Relaxed);
    }
    assistant_proxy_post(eff_cfg, &headers, "/v1/config", body, 15).await
}

pub(crate) async fn api_assistant_install(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let eff_cfg = eff_cfg_ext
        .as_ref()
        .map(|Extension(c)| c.0.as_ref())
        .unwrap_or(&st.cfg);
    assistant_proxy_post(eff_cfg, &headers, "/v1/backends/install", body, 15).await
}

pub(crate) async fn api_assistant_install_status(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    headers: HeaderMap,
) -> Response {
    let eff_cfg = eff_cfg_ext
        .as_ref()
        .map(|Extension(c)| c.0.as_ref())
        .unwrap_or(&st.cfg);
    assistant_proxy_get(eff_cfg, &headers, "/v1/backends/install/status", 8).await
}

pub(crate) async fn api_assistant_auth_start(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    headers: HeaderMap,
) -> Response {
    let eff_cfg = eff_cfg_ext
        .as_ref()
        .map(|Extension(c)| c.0.as_ref())
        .unwrap_or(&st.cfg);
    assistant_proxy_post(eff_cfg, &headers, "/v1/auth/start", json!({}), 25).await
}

pub(crate) async fn api_assistant_auth_submit(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let eff_cfg = eff_cfg_ext
        .as_ref()
        .map(|Extension(c)| c.0.as_ref())
        .unwrap_or(&st.cfg);
    assistant_proxy_post(eff_cfg, &headers, "/v1/auth/submit", body, 35).await
}

pub(crate) async fn api_assistant_auth_status(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    headers: HeaderMap,
) -> Response {
    let eff_cfg = eff_cfg_ext
        .as_ref()
        .map(|Extension(c)| c.0.as_ref())
        .unwrap_or(&st.cfg);
    assistant_proxy_get(eff_cfg, &headers, "/v1/auth/status", 8).await
}

pub(crate) async fn api_assistant_ollama_pull(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let eff_cfg = eff_cfg_ext
        .as_ref()
        .map(|Extension(c)| c.0.as_ref())
        .unwrap_or(&st.cfg);
    assistant_proxy_post(eff_cfg, &headers, "/v1/ollama/pull", body, 15).await
}

#[derive(Debug, Deserialize)]
pub(crate) struct IncidentsQueryParams {
    include_dismissed: Option<bool>,
}

fn valid_incident_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 96
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

pub(crate) async fn local_command(
    control: &dyn monarr_kernel::ControlPlane,
    command: IncidentCommand,
) -> (StatusCode, Value) {
    match control.assistant_incident(command).await {
        Ok(payload) => {
            let status = if payload["conflict"] == true {
                StatusCode::CONFLICT
            } else if payload["queued"] == true {
                StatusCode::ACCEPTED
            } else {
                StatusCode::OK
            };
            (status, payload)
        }
        Err(e) => {
            let status = crate::middleware::err_status(&e);
            let reason = match &e {
                monarr_core::MonarrError::Parse(msg) | monarr_core::MonarrError::Policy(msg) => {
                    msg.as_str()
                }
                monarr_core::MonarrError::NotFound(_) => "incident not found",
                monarr_core::MonarrError::RateLimited { .. } => "local incident limit reached",
                _ => "local incident state unavailable",
            };
            (status, json!({"ok":false,"error":reason}))
        }
    }
}

async fn local_response(st: &WebAppState, command: IncidentCommand) -> Response {
    let (status, payload) = local_command(st.control.as_ref(), command).await;
    (status, Json(payload)).into_response()
}

fn incident_id(body: &Value) -> Option<String> {
    body.get("incident_id")
        .or_else(|| body.get("id"))?
        .as_str()
        .filter(|id| valid_incident_id(id))
        .map(str::to_owned)
}

pub(crate) async fn api_assistant_incidents(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    headers: HeaderMap,
    Query(q): Query<IncidentsQueryParams>,
) -> Response {
    let eff_cfg = eff_cfg_ext
        .as_ref()
        .map(|Extension(c)| c.0.as_ref())
        .unwrap_or(&st.cfg);
    if !check_auth(eff_cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    if eff_cfg.assistant_native_incidents || eff_cfg.assistant_builtin_diagnosis {
        return local_response(
            &st,
            IncidentCommand::List {
                include_dismissed: q.include_dismissed.unwrap_or(false),
            },
        )
        .await;
    }
    let path = if q.include_dismissed.unwrap_or(false) {
        "/v1/incidents?include_dismissed=1"
    } else {
        "/v1/incidents"
    };
    let resolved = resolved_assistant_url(eff_cfg);
    let at_default = resolved == DEFAULT_ASSISTANT_URL;
    let quiet = at_default && !ASSISTANT_SEEN.load(Ordering::Relaxed);
    let url = format!("{resolved}{path}");
    let (status, mut payload) = unused_helper_reports_nothing(
        at_default,
        &ASSISTANT_SEEN,
        "incidents",
        assistant_json_get_quiet(url, 8, quiet).await,
    );
    if let Some(obj) = payload.as_object_mut() {
        obj.insert(
            "allow_ui_merge".to_string(),
            json!(eff_cfg.assistant_allow_ui_merge),
        );
    }
    (status, Json(payload)).into_response()
}

pub(crate) async fn api_assistant_auto_remediate(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    headers: HeaderMap,
    Json(mut body): Json<Value>,
) -> Response {
    let eff_cfg = eff_cfg_ext
        .as_ref()
        .map(|Extension(c)| c.0.as_ref())
        .unwrap_or(&st.cfg);
    if !check_auth(eff_cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    if eff_cfg.assistant_native_incidents || eff_cfg.assistant_builtin_diagnosis {
        return local_response(&st, IncidentCommand::Submit(body)).await;
    }
    if let Some(obj) = body.as_object_mut() {
        obj.entry("recent_events".to_string())
            .or_insert_with(|| json!(st.events.recent(15)));
        obj.entry("async_mode".to_string())
            .or_insert_with(|| json!(true));
    }
    monarr_core::secret::redact_json_secrets(&mut body);
    let url = format!("{}/v1/auto-remediate", resolved_assistant_url(eff_cfg));
    let (status, payload) = assistant_json_post(url, body, 15).await;
    (status, Json(payload)).into_response()
}

pub(crate) async fn api_assistant_incidents_dismiss(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let eff_cfg = eff_cfg_ext
        .as_ref()
        .map(|Extension(c)| c.0.as_ref())
        .unwrap_or(&st.cfg);
    if eff_cfg.assistant_native_incidents || eff_cfg.assistant_builtin_diagnosis {
        if !check_auth(eff_cfg, &headers) {
            return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
        }
        let id = if body["all"] == true {
            None
        } else if let Some(id) = incident_id(&body) {
            Some(id)
        } else {
            return json_err(StatusCode::BAD_REQUEST, "missing or invalid incident id");
        };
        let command = if let Some(expected) = body.get("expected") {
            let Some(id) = id else {
                return json_err(StatusCode::BAD_REQUEST, "Review one incident at a time.");
            };
            IncidentCommand::Reviewed {
                id,
                action: ReviewedIncidentAction::Dismiss,
                expected: expected.clone(),
            }
        } else {
            IncidentCommand::Dismiss(id)
        };
        return local_response(&st, command).await;
    }
    assistant_proxy_post(eff_cfg, &headers, "/v1/incidents/dismiss", body, 15).await
}

pub(crate) async fn api_assistant_incidents_retry(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let eff_cfg = eff_cfg_ext
        .as_ref()
        .map(|Extension(c)| c.0.as_ref())
        .unwrap_or(&st.cfg);
    if eff_cfg.assistant_native_incidents || eff_cfg.assistant_builtin_diagnosis {
        if !check_auth(eff_cfg, &headers) {
            return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
        }
        let Some(id) = incident_id(&body) else {
            return json_err(StatusCode::BAD_REQUEST, "missing or invalid incident id");
        };
        let command = if let Some(expected) = body.get("expected") {
            IncidentCommand::Reviewed {
                id,
                action: ReviewedIncidentAction::Retry,
                expected: expected.clone(),
            }
        } else {
            IncidentCommand::Retry(id)
        };
        return local_response(&st, command).await;
    }
    // A reviewed retry may need to verify and close a GitHub pull request.
    let timeout = if body.pointer("/expected/pr_url").is_some() {
        90
    } else {
        15
    };
    assistant_proxy_post(eff_cfg, &headers, "/v1/incidents/retry", body, timeout).await
}

pub(crate) async fn api_assistant_incidents_verification(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    let eff_cfg = eff_cfg_ext
        .as_ref()
        .map(|Extension(c)| c.0.as_ref())
        .unwrap_or(&st.cfg);
    if !check_auth(eff_cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    if eff_cfg.assistant_native_incidents || eff_cfg.assistant_builtin_diagnosis {
        return json_err(
            StatusCode::FORBIDDEN,
            "local incidents have no repository operations",
        );
    }
    if !valid_incident_id(&id) {
        return json_err(StatusCode::BAD_REQUEST, "invalid incident id");
    }
    let path = format!("/v1/incidents/{id}/verification");
    assistant_proxy_post(eff_cfg, &headers, &path, body, 90).await
}

pub(crate) async fn api_assistant_incidents_merge(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    let eff_cfg = eff_cfg_ext
        .as_ref()
        .map(|Extension(c)| c.0.as_ref())
        .unwrap_or(&st.cfg);
    if !check_auth(eff_cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    if !eff_cfg.assistant_allow_ui_merge {
        return json_err(
            StatusCode::FORBIDDEN,
            "UI PR merge is disabled (set web.assistant_allow_ui_merge = true to enable)",
        );
    }
    if eff_cfg.assistant_native_incidents || eff_cfg.assistant_builtin_diagnosis {
        return json_err(
            StatusCode::FORBIDDEN,
            "local incidents have no repository operations",
        );
    }
    if !valid_incident_id(&id) {
        return json_err(StatusCode::BAD_REQUEST, "invalid incident id");
    }
    let path = format!("/v1/incidents/{id}/merge");
    assistant_proxy_post(eff_cfg, &headers, &path, body, 90).await
}

pub(crate) async fn api_tv_alerts_list(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    headers: HeaderMap,
) -> Response {
    let eff_cfg = eff_cfg_ext
        .as_ref()
        .map(|Extension(c)| c.0.as_ref())
        .unwrap_or(&st.cfg);
    if !check_auth(eff_cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let resolved = resolved_tv_gateway_url(eff_cfg);
    let at_default = resolved == DEFAULT_TV_GATEWAY_URL;
    let quiet = at_default && !TV_GATEWAY_SEEN.load(Ordering::Relaxed);
    let url = format!("{resolved}/v1/alerts/active");
    let (status, payload) = unused_helper_reports_nothing(
        at_default,
        &TV_GATEWAY_SEEN,
        "alerts",
        proxy_json_get_quiet(url, 5, quiet).await,
    );
    (status, Json(payload)).into_response()
}

pub(crate) async fn api_tv_alerts_create(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let eff_cfg = eff_cfg_ext
        .as_ref()
        .map(|Extension(c)| c.0.as_ref())
        .unwrap_or(&st.cfg);
    if !check_auth(eff_cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let url = format!("{}/v1/alerts", resolved_tv_gateway_url(eff_cfg));
    let (status, payload) = proxy_json_post(url, body, 6).await;
    (status, Json(payload)).into_response()
}

pub(crate) async fn api_tv_alerts_clear(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    let eff_cfg = eff_cfg_ext
        .as_ref()
        .map(|Extension(c)| c.0.as_ref())
        .unwrap_or(&st.cfg);
    if !check_auth(eff_cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let clean_id: String = id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        .take(80)
        .collect();
    if clean_id.is_empty() || clean_id == "." || clean_id == ".." || clean_id.contains("..") {
        return json_err(StatusCode::BAD_REQUEST, "invalid alert id");
    }
    let url = format!(
        "{}/v1/alerts/{clean_id}/clear",
        resolved_tv_gateway_url(eff_cfg)
    );
    let (status, payload) = proxy_json_post(url, json!({}), 6).await;
    (status, Json(payload)).into_response()
}

pub(crate) async fn api_tv_alerts_clear_all(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    headers: HeaderMap,
) -> Response {
    let eff_cfg = eff_cfg_ext
        .as_ref()
        .map(|Extension(c)| c.0.as_ref())
        .unwrap_or(&st.cfg);
    if !check_auth(eff_cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let url = format!("{}/v1/alerts/clear-all", resolved_tv_gateway_url(eff_cfg));
    let (status, payload) = proxy_json_post(url, json!({}), 6).await;
    (status, Json(payload)).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_a_helper_in_use_is_reported_as_down() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1/alerts/active", listener.local_addr().unwrap());
        drop(listener);
        let down = proxy_json_get(url, 5).await;
        assert_eq!(down.0, StatusCode::BAD_GATEWAY);
        let seen = AtomicBool::new(false);
        let report = |at_default, reply: &(StatusCode, Value)| {
            unused_helper_reports_nothing(at_default, &seen, "alerts", reply.clone())
        };

        let (status, body) = report(true, &down);
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["alerts"], json!([]));
        assert_eq!(report(false, &down).0, StatusCode::BAD_GATEWAY);

        let up = (StatusCode::OK, json!({ "alerts": [{ "id": "a" }] }));
        assert_eq!(report(true, &up), up);
        assert_eq!(report(true, &down).0, StatusCode::BAD_GATEWAY);
    }
}
