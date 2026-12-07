use crate::capmail::{inspect_key_file_permissions, CapMailRuntime};
use crate::config::{DeploymentMode, StandaloneBtConfig, MIN_NON_LOOPBACK_TOKEN_LEN};
use crate::control::StandaloneBtControlPlane;
use crate::qbit::{build_qbit_compat_config, StandaloneQbitBackend, StandaloneQbitBridge};
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::Utc;
use monarr_capmail::{
    decode_ed25519_pubkey_b64, CapabilityError, SemanticCard, CAP_TOKEN_PREFIX,
    MAX_OUTBOUND_POW_BITS,
};
use monarr_core::config::PrivateTrackerMode;
use monarr_core::{ModuleId, MonarrError};
use monarr_kernel::ControlPlane;
use monarr_mcp::{McpCallerPolicy, McpServer, MAX_MCP_MESSAGE_BYTES};
use monarr_metainfo::metainfo::MAX_TORRENT_BYTES;
use monarr_qbit_compat::{QbitCompatBridge, QbitCompatStatsHandle};
use monarr_storage::StorageEngine;
use serde::Deserialize;
use serde_json::{json, Value};
use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

const CAPMAIL_BODY_LIMIT_BYTES: usize = 64 * 1024;

#[derive(Clone)]
pub struct HttpState {
    pub control: Arc<StandaloneBtControlPlane>,
    pub mcp: Arc<McpServer>,
    pub capmail: Arc<CapMailRuntime>,
    pub config_path: Option<PathBuf>,
    pub total_requests: Arc<AtomicU64>,
    pub mcp_requests: Arc<AtomicU64>,
    pub qbit_stats: Option<QbitCompatStatsHandle>,
}

impl HttpState {
    pub fn new(
        control: Arc<StandaloneBtControlPlane>,
        mcp: Arc<McpServer>,
        capmail: Arc<CapMailRuntime>,
        config_path: Option<PathBuf>,
    ) -> Self {
        Self {
            control,
            mcp,
            capmail,
            config_path,
            total_requests: Arc::new(AtomicU64::new(0)),
            mcp_requests: Arc::new(AtomicU64::new(0)),
            qbit_stats: None,
        }
    }
}

pub fn build_router(mut state: HttpState, cfg: &StandaloneBtConfig) -> Router {
    let normalized_mcp_path = {
        let p = cfg.mcp.http_path.trim();
        if p.is_empty() || !p.starts_with('/') {
            "/mcp".to_string()
        } else {
            p.to_string()
        }
    };

    let qbit_router = if cfg.qbit.enabled {
        let qbit_backend = Arc::new(StandaloneQbitBackend::new(Arc::clone(&state.control)));
        let qbit_bridge: Arc<dyn QbitCompatBridge> =
            Arc::new(StandaloneQbitBridge::new(Arc::clone(&state.control)));
        let qbit_cfg = build_qbit_compat_config(cfg);
        let add_limit = MAX_TORRENT_BYTES + 256 * 1024;
        let (r, stats) = monarr_qbit_compat::router_with_stats(
            qbit_backend,
            qbit_cfg,
            Some(qbit_bridge),
            add_limit,
        );
        state.qbit_stats = Some(stats);
        Some(r)
    } else {
        None
    };

    let mut base_router = Router::new()
        .route("/healthz", get(healthz_handler))
        .route("/metrics", get(metrics_handler))
        .route("/mcp", post(mcp_handler))
        .route("/api/v1/status", get(api_status_handler))
        .route("/api/v1/doctor", get(api_doctor_handler));

    if normalized_mcp_path != "/mcp" {
        base_router = base_router.route(&normalized_mcp_path, post(mcp_handler));
    }

    let mut app = base_router.layer(DefaultBodyLimit::max(MAX_MCP_MESSAGE_BYTES));

    if cfg.capmail_active() {
        let capmail_router = Router::new()
            .route("/api/v1/capmail/status", get(api_capmail_status_handler))
            .route("/api/v1/capmail/revoke", post(api_capmail_revoke_handler))
            .route(
                "/api/v1/capmail/approvals/decision",
                post(api_capmail_approval_decision_handler),
            )
            .layer(DefaultBodyLimit::max(CAPMAIL_BODY_LIMIT_BYTES));
        app = app.merge(capmail_router);
    }

    let mut app = app.with_state(state);

    if let Some(qbit_r) = qbit_router {
        if cfg.qbit.url_base.is_empty() {
            app = app.merge(qbit_r);
        } else {
            app = app.nest(&cfg.qbit.url_base, qbit_r);
        }
    }

    let is_loopback_bind = cfg
        .parse_http_bind()
        .is_ok_and(|addr| addr.ip().is_loopback());
    let guard_cfg = HostAndOriginGuardConfig {
        is_loopback_bind,
        mcp_http_path: normalized_mcp_path,
    };

    app.layer(middleware::from_fn_with_state(
        guard_cfg,
        host_and_origin_guard_middleware,
    ))
    .layer(middleware::from_fn(security_headers_middleware))
}

#[derive(Clone)]
struct HostAndOriginGuardConfig {
    is_loopback_bind: bool,
    mcp_http_path: String,
}

fn parse_host_header(raw: &str) -> Option<(String, Option<u16>)> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.chars().any(|c| c.is_whitespace() || c.is_control())
        || trimmed.contains('@')
        || trimmed.contains('/')
        || trimmed.contains('?')
        || trimmed.contains('#')
    {
        return None;
    }
    if trimmed.starts_with('[') {
        let end = trimmed.find(']')?;
        let host_lit = &trimmed[..=end];
        let inner = &host_lit[1..end];
        inner.parse::<std::net::Ipv6Addr>().ok()?;
        let rest = &trimmed[end + 1..];
        let port = if rest.is_empty() {
            None
        } else {
            let p_str = rest.strip_prefix(':')?;
            let p: u16 = p_str.parse().ok()?;
            if p == 0 {
                return None;
            }
            Some(p)
        };
        return Some((host_lit.to_ascii_lowercase(), port));
    }
    if trimmed.contains('[') || trimmed.contains(']') {
        return None;
    }
    if let Some((host, port_str)) = trimmed.split_once(':') {
        if host.is_empty() || port_str.contains(':') {
            return None;
        }
        let p: u16 = port_str.parse().ok()?;
        if p == 0 {
            return None;
        }
        Some((host.to_ascii_lowercase(), Some(p)))
    } else {
        Some((trimmed.to_ascii_lowercase(), None))
    }
}

fn origin_matches_host(origin_raw: &str, host_name: &str, host_port: Option<u16>) -> bool {
    let Ok(parsed) = url::Url::parse(origin_raw.trim()) else {
        return false;
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return false;
    }
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || !matches!(parsed.path(), "" | "/")
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return false;
    }
    let Some(orig_host) = parsed.host_str() else {
        return false;
    };
    if !orig_host.eq_ignore_ascii_case(host_name) {
        return false;
    }
    match host_port {
        Some(hp) => parsed.port_or_known_default() == Some(hp),
        None => parsed.port().is_none(),
    }
}

async fn host_and_origin_guard_middleware(
    State(guard): State<HostAndOriginGuardConfig>,
    req: Request,
    next: Next,
) -> Response {
    let path = req.uri().path();
    let is_guarded_origin_path = path == "/mcp"
        || path == guard.mcp_http_path
        || path == "/metrics"
        || path == "/api/v1"
        || path.starts_with("/api/v1/");

    let host_headers: Vec<_> = req.headers().get_all(header::HOST).iter().collect();
    if host_headers.len() > 1 {
        return json_error(StatusCode::FORBIDDEN, "ambiguous Host header");
    }
    let origin_headers: Vec<_> = req.headers().get_all(header::ORIGIN).iter().collect();
    if is_guarded_origin_path && origin_headers.len() > 1 {
        return json_error(StatusCode::FORBIDDEN, "ambiguous Origin header");
    }

    if let Some(host_val) = host_headers.first() {
        let Some((host_name, host_port)) = host_val.to_str().ok().and_then(parse_host_header)
        else {
            return json_error(StatusCode::FORBIDDEN, "invalid Host header");
        };
        if guard.is_loopback_bind
            && !matches!(host_name.as_str(), "127.0.0.1" | "localhost" | "[::1]")
        {
            return json_error(
                StatusCode::FORBIDDEN,
                "non-loopback Host header rejected on loopback bind",
            );
        }
        if is_guarded_origin_path {
            if let Some(origin_val) = origin_headers.first() {
                let ok = origin_val
                    .to_str()
                    .ok()
                    .is_some_and(|o| origin_matches_host(o, &host_name, host_port));
                if !ok {
                    return json_error(StatusCode::FORBIDDEN, "cross-origin request blocked");
                }
            }
        }
    } else if !origin_headers.is_empty() {
        return json_error(
            StatusCode::FORBIDDEN,
            "Origin header without Host header is forbidden",
        );
    }

    next.run(req).await
}

async fn security_headers_middleware(req: Request, next: Next) -> Response {
    let mut resp = next.run(req).await;
    let headers = resp.headers_mut();
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers.insert(
        header::HeaderName::from_static("cross-origin-resource-policy"),
        HeaderValue::from_static("same-origin"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    resp
}

/// Constant-time byte comparison that avoids length-leak early returns across equal-sized hashes
/// and folds length differences into the accumulator.
pub fn constant_time_eq_bytes(a: &[u8], b: &[u8]) -> bool {
    let max_len = a.len().max(b.len());
    let mut diff: u8 = u8::from(a.len() != b.len());
    for idx in 0..max_len {
        let x = a.get(idx).copied().unwrap_or(0);
        let y = b.get(idx).copied().unwrap_or(0);
        diff |= x ^ y;
    }
    diff == 0
}

fn extract_bearer_token(headers: &HeaderMap) -> Option<&str> {
    let raw = headers.get(header::AUTHORIZATION)?.to_str().ok()?.trim();
    let (scheme, token) = raw.split_once(' ')?;
    if scheme.eq_ignore_ascii_case("bearer") {
        let tok = token.trim();
        if !tok.is_empty() {
            return Some(tok);
        }
    }
    None
}

async fn authenticate_http_request(
    st: &HttpState,
    headers: &HeaderMap,
    required_http_scope: Option<&str>,
) -> std::result::Result<Option<McpCallerPolicy>, Response> {
    let cfg_token = {
        let cfg = st.control.config.read().await;
        cfg.mcp
            .auth_token
            .as_ref()
            .filter(|s| !s.is_empty())
            .map(|s| s.expose_secret().to_string())
    };

    if headers.contains_key(header::AUTHORIZATION) {
        let Some(presented) = extract_bearer_token(headers) else {
            return Err(json_error(StatusCode::UNAUTHORIZED, "unauthorized"));
        };
        if presented.starts_with(CAP_TOKEN_PREFIX) {
            if !st.capmail.is_active() {
                return Err((
                    StatusCode::FORBIDDEN,
                    Json(json!({
                        "error": "capmail_disabled",
                        "message": "CAPMail capability tokens are disabled on local installs (requires [daemon].deployment_mode = \"remote\" and [capmail].enabled = true)",
                        "status": 403,
                    })),
                )
                    .into_response());
            }
            match st
                .capmail
                .verify_bearer_capability(presented, required_http_scope)
                .await
            {
                Ok(policy) => return Ok(Some(policy)),
                Err(cap_err) => {
                    let status = match cap_err {
                        CapabilityError::ScopeDenied(_) => StatusCode::FORBIDDEN,
                        CapabilityError::Malformed(_)
                        | CapabilityError::SignatureInvalid(_)
                        | CapabilityError::Expired(_)
                        | CapabilityError::Revoked(_)
                        | CapabilityError::ParentRevoked(_) => StatusCode::UNAUTHORIZED,
                    };
                    return Err((
                        status,
                        Json(json!({
                            "error": cap_err.code(),
                            "message": cap_err.to_string(),
                            "status": status.as_u16(),
                        })),
                    )
                        .into_response());
                }
            }
        }
        return match cfg_token {
            Some(expected) if constant_time_eq_bytes(presented.as_bytes(), expected.as_bytes()) => {
                Ok(None)
            }
            _ => Err(json_error(StatusCode::UNAUTHORIZED, "unauthorized")),
        };
    }

    if cfg_token.is_some() {
        return Err(json_error(StatusCode::UNAUTHORIZED, "unauthorized"));
    }
    Ok(None)
}

fn json_error(status: StatusCode, msg: &str) -> Response {
    (
        status,
        Json(json!({
            "error": msg,
            "status": status.as_u16(),
        })),
    )
        .into_response()
}

async fn healthz_handler(State(st): State<HttpState>) -> Response {
    st.total_requests.fetch_add(1, Ordering::Relaxed);
    let db_ok = st.control.db.journal_mode().await.is_ok();
    let bt_enabled = st.control.registry.is_enabled_sync(ModuleId::BtNative);
    let summary = st.control.bt.engine_summary_metrics().await;
    #[cfg(not(feature = "bt-public-bench"))]
    let engine_ok = bt_enabled && !monarr_bt::PUBLIC_DISCOVERY_COMPILED;
    #[cfg(feature = "bt-public-bench")]
    let engine_ok = bt_enabled;
    let healthy = db_ok && engine_ok;

    let status_code = if healthy {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (
        status_code,
        Json(json!({
            "status": if healthy { "ok" } else { "unhealthy" },
            "service": "monarr-bt",
            "uptime_secs": summary.uptime_secs,
            "active_torrents": summary.active_torrents,
            "public_discovery_compiled": monarr_bt::PUBLIC_DISCOVERY_COMPILED,
            "db_ok": db_ok,
            "engine_ok": engine_ok,
            "sampled_at": summary.captured_at,
        })),
    )
        .into_response()
}

async fn metrics_handler(State(st): State<HttpState>, headers: HeaderMap) -> Response {
    st.total_requests.fetch_add(1, Ordering::Relaxed);
    if let Err(resp) = authenticate_http_request(&st, &headers, Some("read")).await {
        return resp;
    }

    let summary = st.control.bt.engine_summary_metrics().await;
    let snap = st.control.bt.telemetry_snapshot().await;
    let cap_snap = st.capmail.status_snapshot().await;

    let mut out = String::with_capacity(2048);
    let _ = writeln!(out, "# HELP monarr_bt_up Daemon health status (1=up).");
    let _ = writeln!(out, "# TYPE monarr_bt_up gauge");
    let _ = writeln!(out, "monarr_bt_up 1");

    let _ = writeln!(
        out,
        "# HELP monarr_bt_public_discovery_compiled Whether public BT discovery was compiled in (0=no, 1=yes)."
    );
    let _ = writeln!(out, "# TYPE monarr_bt_public_discovery_compiled gauge");
    let _ = writeln!(
        out,
        "monarr_bt_public_discovery_compiled {}",
        u8::from(monarr_bt::PUBLIC_DISCOVERY_COMPILED)
    );

    let gauges: [(&str, &str, u64); 19] = [
        (
            "monarr_bt_uptime_seconds",
            "Native BitTorrent engine uptime in seconds.",
            summary.uptime_secs,
        ),
        (
            "monarr_bt_listener_running",
            "Whether the BitTorrent TCP/uTP listener is active (1=yes, 0=no).",
            u64::from(snap.listener_running),
        ),
        (
            "monarr_bt_strict_private_mode_active",
            "Whether strict private-tracker mode is active (1=yes, 0=no).",
            u64::from(snap.strict_private_mode_active),
        ),
        (
            "monarr_bt_dht_socket_running",
            "Whether DHT UDP socket is running (0=disabled).",
            u64::from(snap.dht_socket_running),
        ),
        (
            "monarr_bt_active_torrents",
            "Total tracked torrents.",
            summary.active_torrents as u64,
        ),
        (
            "monarr_bt_downloading_torrents",
            "Downloading torrents count.",
            summary.downloading_torrents as u64,
        ),
        (
            "monarr_bt_seeding_torrents",
            "Seeding torrents count.",
            summary.seeding_torrents as u64,
        ),
        (
            "monarr_bt_paused_torrents",
            "Paused torrents count.",
            summary.paused_torrents as u64,
        ),
        (
            "monarr_bt_queued_torrents",
            "Queued torrents count.",
            summary.queued_torrents as u64,
        ),
        (
            "monarr_bt_error_torrents",
            "Errored torrents count.",
            summary.error_torrents as u64,
        ),
        (
            "monarr_bt_connected_peers",
            "Total connected BitTorrent peers.",
            summary.connected_peers_total as u64,
        ),
        (
            "monarr_bt_download_rate_bytes_per_sec",
            "Aggregate download rate in bytes/sec.",
            summary.total_download_rate_bps,
        ),
        (
            "monarr_bt_upload_rate_bytes_per_sec",
            "Aggregate upload rate in bytes/sec.",
            summary.total_upload_rate_bps,
        ),
        (
            "monarr_bt_banned_ips",
            "Currently banned peer IP count.",
            snap.banned_ips_count as u64,
        ),
        (
            "monarr_bt_announces_total",
            "Total tracker announces attempted.",
            snap.counters.announces_total,
        ),
        (
            "monarr_bt_announces_failed",
            "Total failed tracker announces.",
            snap.counters.announces_failed,
        ),
        (
            "monarr_bt_ssrf_blocks",
            "Total SSRF guard blocks.",
            snap.counters.ssrf_blocks,
        ),
        (
            "monarr_bt_strict_whitelist_blocks",
            "Total strict-whitelist or policy blocks.",
            snap.counters.strict_whitelist_blocks,
        ),
        (
            "monarr_bt_http_requests_total",
            "Total HTTP requests handled by monarr-bt.",
            st.total_requests.load(Ordering::Relaxed),
        ),
    ];

    for (name, help, val) in gauges {
        let _ = writeln!(out, "# HELP {name} {help}");
        let _ = writeln!(out, "# TYPE {name} gauge");
        let _ = writeln!(out, "{name} {val}");
    }

    let _ = writeln!(
        out,
        "# HELP monarr_bt_mcp_requests_total Total MCP JSON-RPC requests handled over HTTP."
    );
    let _ = writeln!(out, "# TYPE monarr_bt_mcp_requests_total counter");
    let _ = writeln!(
        out,
        "monarr_bt_mcp_requests_total {}",
        st.mcp_requests.load(Ordering::Relaxed)
    );

    let cap_metrics: [(&str, &str, &str, u64); 9] = [
        (
            "monarr_bt_capmail_enabled",
            "gauge",
            "Whether CAPMail control-plane capability auth and bridge are enabled (1=yes, 0=no).",
            u64::from(cap_snap.enabled),
        ),
        (
            "monarr_bt_capmail_auth_successes_total",
            "counter",
            "Total successful cap1 capability authentications.",
            cap_snap.counters.auth_successes,
        ),
        (
            "monarr_bt_capmail_auth_denials_total",
            "counter",
            "Total rejected cap1 capability authentications or HTTP scope denials.",
            cap_snap.counters.auth_denials,
        ),
        (
            "monarr_bt_capmail_tokens_revoked_total",
            "counter",
            "Total capability tokens revoked via CAPMail.",
            cap_snap.counters.tokens_revoked,
        ),
        (
            "monarr_bt_capmail_approvals_requested_total",
            "counter",
            "Total remote HITL approval requests created.",
            cap_snap.counters.approvals_requested,
        ),
        (
            "monarr_bt_capmail_approvals_granted_total",
            "counter",
            "Total remote HITL approvals consumed for execution.",
            cap_snap.counters.approvals_granted,
        ),
        (
            "monarr_bt_capmail_approvals_denied_total",
            "counter",
            "Total remote HITL approvals denied.",
            cap_snap.counters.approvals_denied,
        ),
        (
            "monarr_bt_capmail_alerts_sent_total",
            "counter",
            "Total CAPMail EventBus operational alerts delivered.",
            cap_snap.counters.alerts_sent,
        ),
        (
            "monarr_bt_capmail_alerts_failed_total",
            "counter",
            "Total CAPMail EventBus operational alert delivery failures.",
            cap_snap.counters.alerts_failed,
        ),
    ];
    for (name, kind, help, val) in cap_metrics {
        let _ = writeln!(out, "# HELP {name} {help}");
        let _ = writeln!(out, "# TYPE {name} {kind}");
        let _ = writeln!(out, "{name} {val}");
    }

    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/plain; version=0.0.4; charset=utf-8"),
        )],
        out,
    )
        .into_response()
}

async fn mcp_handler(State(st): State<HttpState>, req: Request) -> Response {
    st.total_requests.fetch_add(1, Ordering::Relaxed);
    st.mcp_requests.fetch_add(1, Ordering::Relaxed);

    let caller_policy = match authenticate_http_request(&st, req.headers(), Some("mcp")).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };

    let http_enabled = {
        let cfg = st.control.config.read().await;
        cfg.mcp.enable_http
    };
    if !http_enabled {
        return json_error(StatusCode::NOT_FOUND, "MCP over HTTP is disabled");
    }

    if let Err(err) = st.control.require_module_enabled(ModuleId::Mcp).await {
        let (code, state_label) = match err {
            MonarrError::ModuleDisabled(_) => (-32010, "disabled"),
            _ => (-32011, "not_compiled"),
        };
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "jsonrpc": "2.0",
                "id": Value::Null,
                "error": {
                    "code": code,
                    "message": err.to_string(),
                    "data": { "module": "mcp", "state": state_label }
                }
            })),
        )
            .into_response();
    }

    let is_json_ct = req
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split(';').next())
        .map(str::trim)
        .is_some_and(|ct| ct.eq_ignore_ascii_case("application/json"));
    if !is_json_ct {
        return json_error(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "Content-Type must be application/json",
        );
    }

    let Ok(body) = axum::body::to_bytes(req.into_body(), MAX_MCP_MESSAGE_BYTES).await else {
        return json_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            &format!("MCP JSON-RPC payload exceeds {MAX_MCP_MESSAGE_BYTES} byte limit"),
        );
    };

    match st
        .mcp
        .handle_jsonrpc_bytes_with_policy(&body, caller_policy.as_ref())
        .await
    {
        Some(resp) => (StatusCode::OK, Json(resp)).into_response(),
        None => StatusCode::ACCEPTED.into_response(),
    }
}

async fn api_status_handler(State(st): State<HttpState>, headers: HeaderMap) -> Response {
    st.total_requests.fetch_add(1, Ordering::Relaxed);
    if let Err(resp) = authenticate_http_request(&st, &headers, Some("read")).await {
        return resp;
    }

    let capmail_snap = st.capmail.status_snapshot().await;
    match st.control.status_json().await {
        Ok(mut val) => {
            let cfg = st.control.config.read().await;
            if let Some(obj) = val.as_object_mut() {
                obj.insert(
                    "wire_user_agent".to_string(),
                    json!(st.control.bt.wire_user_agent()),
                );
                obj.insert(
                    "wire_peer_id_prefix".to_string(),
                    json!(st.control.bt.wire_peer_id_prefix()),
                );
                obj.insert(
                    "strict_whitelist_enabled".to_string(),
                    json!(cfg.bt.use_default_strict_whitelist),
                );
                obj.insert(
                    "approved_private_trackers".to_string(),
                    json!(cfg.bt.approved_private_trackers),
                );
                obj.insert(
                    "deployment_mode".to_string(),
                    json!(cfg.daemon.deployment_mode.as_str()),
                );
                obj.insert("mcp_toolsets".to_string(), json!(cfg.mcp.toolsets));
                obj.insert("mcp_read_only".to_string(), json!(cfg.mcp.read_only));
                obj.insert("http_bind".to_string(), json!(cfg.daemon.http_bind));
                obj.insert(
                    "auth_configured".to_string(),
                    json!(cfg.mcp.auth_token.as_ref().is_some_and(|s| !s.is_empty())),
                );
                let password_source = if cfg
                    .qbit
                    .password
                    .as_ref()
                    .is_some_and(|s| !s.expose_secret().trim().is_empty())
                {
                    "qbit.password"
                } else if cfg
                    .mcp
                    .auth_token
                    .as_ref()
                    .is_some_and(|s| !s.expose_secret().trim().is_empty())
                {
                    "mcp.auth_token"
                } else {
                    "none"
                };
                obj.insert(
                    "qbit_compat".to_string(),
                    json!({
                        "enabled": cfg.qbit.enabled,
                        "url_base": cfg.qbit.url_base,
                        "username": cfg.qbit.username,
                        "password_source": password_source,
                        "active_sessions": st.qbit_stats.as_ref().map_or(0, QbitCompatStatsHandle::active_sessions),
                    }),
                );
                obj.insert("capmail".to_string(), json!(capmail_snap));
            }
            (StatusCode::OK, Json(val)).into_response()
        }
        Err(e) => json_error(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

async fn api_doctor_handler(State(st): State<HttpState>, headers: HeaderMap) -> Response {
    st.total_requests.fetch_add(1, Ordering::Relaxed);
    if let Err(resp) = authenticate_http_request(&st, &headers, Some("read")).await {
        return resp;
    }

    let cfg = st.control.config.read().await.clone();
    let snap = st.control.bt.telemetry_snapshot().await;
    let diag = st.control.bt.diagnose().await;
    let journal = st.control.db.journal_mode().await;
    let quick = st.control.db.quick_check().await;
    let disk = StorageEngine::disk_space(&cfg.bt.download_dir);

    let mut checks: Vec<Value> = Vec::new();
    let mut has_error = false;
    let mut has_warn = false;

    // 1. Compile-time public discovery removal
    let pub_ok = !monarr_bt::PUBLIC_DISCOVERY_COMPILED;
    #[cfg(not(feature = "bt-public-bench"))]
    if !pub_ok {
        has_error = true;
    }
    #[cfg(feature = "bt-public-bench")]
    if !pub_ok {
        has_warn = true;
    }
    let pub_status = if pub_ok {
        "ok"
    } else if cfg!(feature = "bt-public-bench") {
        "warn"
    } else {
        "error"
    };
    checks.push(json!({
        "name": "compile_time_zero_discovery",
        "status": pub_status,
        "detail": if cfg!(feature = "bt-public-bench") {
            format!(
                "public_discovery_compiled={}, public_bench_soak_mode=true",
                monarr_bt::PUBLIC_DISCOVERY_COMPILED
            )
        } else {
            format!(
                "public_discovery_compiled={}",
                monarr_bt::PUBLIC_DISCOVERY_COMPILED
            )
        },
    }));

    // 2. Strict private-tracker enforcement
    let private_ok = cfg.daemon.require_private_torrents
        && cfg.bt.private_tracker_mode == PrivateTrackerMode::AlwaysStrict
        && snap.strict_private_mode_active
        && !snap.dht_socket_running;
    if !private_ok {
        has_warn = true;
    }
    checks.push(json!({
        "name": "private_only_policy",
        "status": if private_ok { "ok" } else { "warn" },
        "detail": format!(
            "require_private_torrents={}, mode={:?}, strict_active={}, dht_running={}",
            cfg.daemon.require_private_torrents,
            cfg.bt.private_tracker_mode,
            snap.strict_private_mode_active,
            snap.dht_socket_running
        ),
    }));

    // 3. HTTP auth boundary
    let http_addr = cfg.parse_http_bind();
    let has_strong_tok = cfg
        .mcp
        .auth_token
        .as_ref()
        .is_some_and(|s| s.expose_secret().trim().len() >= 16);
    let auth_ok = match http_addr {
        Ok(addr) => addr.ip().is_loopback() || has_strong_tok,
        Err(_) => false,
    };
    if !auth_ok {
        has_error = true;
    }
    checks.push(json!({
        "name": "http_auth_boundary",
        "status": if auth_ok { "ok" } else { "error" },
        "detail": format!("http_bind={}, strong_token={}", cfg.daemon.http_bind, has_strong_tok),
    }));

    // 4. SQLite WAL exclusive health
    let db_ok = journal
        .as_ref()
        .is_ok_and(|j| j.eq_ignore_ascii_case("wal"))
        && quick
            .as_ref()
            .is_ok_and(|rows| rows.iter().any(|r| r.eq_ignore_ascii_case("ok")));
    if !db_ok {
        has_error = true;
    }
    checks.push(json!({
        "name": "sqlite_wal",
        "status": if db_ok { "ok" } else { "error" },
        "detail": format!(
            "journal={}, quick_check={:?}",
            journal.unwrap_or_else(|e| format!("err:{e}")),
            quick.unwrap_or_else(|e| vec![format!("err:{e}")])
        ),
    }));

    // 5. BT listener status
    let listener_status = if snap.listener_running { "ok" } else { "warn" };
    if !snap.listener_running {
        has_warn = true;
    }
    checks.push(json!({
        "name": "bt_listener",
        "status": listener_status,
        "detail": format!("running={}, port={}", snap.listener_running, snap.listen_port),
    }));

    // 6. Free disk space check
    let avail_gib = disk.free_space_bytes as f64 / (1024.0 * 1024.0 * 1024.0);
    let disk_ok = disk.accessible
        && (cfg.bt.min_free_disk_gib <= 0.0 || avail_gib >= cfg.bt.min_free_disk_gib);
    let disk_status = if !disk.accessible {
        has_error = true;
        "error"
    } else if !disk_ok {
        has_warn = true;
        "warn"
    } else {
        "ok"
    };
    checks.push(json!({
        "name": "disk_space",
        "status": disk_status,
        "detail": format!(
            "path={}, accessible={}, free_gib={:.2}, min_reserve_gib={:.2}",
            cfg.bt.download_dir.display(),
            disk.accessible,
            avail_gib,
            cfg.bt.min_free_disk_gib
        ),
    }));

    // 7. Engine compliance & bottleneck diagnosis
    let compliance_ok = diag
        .get("compliance_ok")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    if !compliance_ok {
        has_error = true;
    }
    checks.push(json!({
        "name": "bt_compliance_diagnosis",
        "status": if compliance_ok { "ok" } else { "error" },
        "detail": diag,
    }));

    // 8. Config file permissions check (Unix)
    #[cfg(unix)]
    if let Some(ref cfg_path) = st.config_path {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = std::fs::metadata(cfg_path) {
            let mode = meta.permissions().mode() & 0o777;
            let perms_ok = (mode & 0o077) == 0;
            if !perms_ok {
                has_warn = true;
            }
            checks.push(json!({
                "name": "config_file_permissions",
                "status": if perms_ok { "ok" } else { "warn" },
                "detail": format!("path={}, mode={:04o}", cfg_path.display(), mode),
            }));
        }
    }

    // 9. qBittorrent WebAPI v2 compatibility auth & exposure boundary
    if !cfg.qbit.enabled {
        checks.push(json!({
            "name": "qbit_compat_boundary",
            "status": "ok",
            "detail": "enabled=false (qBittorrent WebAPI v2 disabled)",
        }));
    } else {
        let eff_pw = cfg.effective_qbit_password();
        let has_pw = eff_pw.is_some();
        let is_loopback = http_addr.as_ref().is_ok_and(|a| a.ip().is_loopback());
        let strong_pw = eff_pw.is_some_and(|s| {
            let tok = s.expose_secret().trim();
            tok.len() >= MIN_NON_LOOPBACK_TOKEN_LEN && !tok.chars().any(char::is_whitespace)
        });
        let qbit_ok = has_pw && (is_loopback || strong_pw) && !cfg.qbit.username.trim().is_empty();
        if !qbit_ok {
            has_error = true;
        }
        checks.push(json!({
            "name": "qbit_compat_boundary",
            "status": if qbit_ok { "ok" } else { "error" },
            "detail": format!(
                "enabled=true, url_base='{}', username='{}', has_password={}, strong_password={}, active_sessions={}",
                cfg.qbit.url_base,
                cfg.qbit.username,
                has_pw,
                strong_pw,
                st.qbit_stats.as_ref().map_or(0, QbitCompatStatsHandle::active_sessions),
            ),
        }));
    }

    // 10. Compile-time immutable wire identity verification
    let identity_check = monarr_bt::policy::compiled_wire_identity();
    let (id_ok, id_detail) = match identity_check {
        Ok((ref ua, ref prefix)) => {
            let matches = st.control.bt.wire_user_agent() == ua
                && st.control.bt.wire_peer_id_prefix() == prefix;
            (
                matches,
                format!(
                    "wire_user_agent={}, wire_peer_id_prefix={}, strict_whitelist_enabled={}",
                    st.control.bt.wire_user_agent(),
                    st.control.bt.wire_peer_id_prefix(),
                    cfg.bt.use_default_strict_whitelist
                ),
            )
        }
        Err(ref e) => (false, format!("invalid compiled wire identity: {e}")),
    };
    if !id_ok {
        has_error = true;
    }
    checks.push(json!({
        "name": "wire_identity",
        "status": if id_ok { "ok" } else { "error" },
        "detail": id_detail,
    }));

    // 11. Network kill-switch / proxy_url validation
    let (ks_status, ks_detail) = match cfg
        .bt
        .proxy_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw_proxy) => match monarr_bt::net_guard::validate_proxy_url(raw_proxy) {
            Ok(parsed) if matches!(parsed.scheme(), "socks5" | "socks5h") => {
                if snap.listener_running {
                    has_error = true;
                    (
                        "error",
                        format!(
                            "proxy_url={} active but inbound BT listener is still running on port {}",
                            monarr_core::secret::redact_url_secrets(raw_proxy),
                            snap.listen_port
                        ),
                    )
                } else {
                    (
                        "ok",
                        format!(
                            "proxy_url={} (scheme={}, inbound_listener_blocked=true, bind_interface={:?})",
                            monarr_core::secret::redact_url_secrets(raw_proxy),
                            parsed.scheme(),
                            cfg.bt.bind_interface
                        ),
                    )
                }
            }
            Ok(parsed) => {
                has_error = true;
                (
                    "error",
                    format!(
                        "unsupported proxy_url scheme '{}' (expected socks5:// or socks5h://)",
                        parsed.scheme()
                    ),
                )
            }
            Err(e) => {
                has_error = true;
                (
                    "error",
                    monarr_core::secret::redact_audit_detail(&e.to_string()),
                )
            }
        },
        None => (
            "ok",
            format!(
                "proxy_url=none, bind_interface={:?}, ssrf_mitigation={}",
                cfg.bt.bind_interface, cfg.bt.ssrf_mitigation
            ),
        ),
    };
    checks.push(json!({
        "name": "network_kill_switch",
        "status": ks_status,
        "detail": ks_detail,
    }));

    // 12. CAPMail Ed25519 key permissions check (.capmail.key 0600 on Unix; absent on local/disabled)
    if !cfg.capmail_active() && !st.capmail.key_path().exists() {
        checks.push(json!({
            "name": "capmail_key_permissions",
            "status": "ok",
            "detail": format!(
                "inactive (deployment_mode={}; .capmail.key not created)",
                cfg.daemon.deployment_mode.as_str()
            ),
        }));
    } else {
        let (key_perms_ok, key_mode) = inspect_key_file_permissions(st.capmail.key_path());
        if !key_perms_ok {
            has_warn = true;
        }
        checks.push(json!({
            "name": "capmail_key_permissions",
            "status": if key_perms_ok { "ok" } else { "warn" },
            "detail": format!(
                "path={}, mode={}, public_key_b64={}",
                st.capmail.key_path().display(),
                key_mode.unwrap_or_else(|| "n/a".to_string()),
                st.capmail.public_key_b64()
            ),
        }));
    }

    // 13. CAPMail remote-only policy & federation boundary check
    let cap_snap = st.capmail.status_snapshot().await;
    if cfg.capmail.enabled && cfg.daemon.deployment_mode != DeploymentMode::Remote {
        has_error = true;
        checks.push(json!({
            "name": "capmail_boundary",
            "status": "error",
            "detail": "policy violation: capmail.enabled=true requires daemon.deployment_mode=remote",
        }));
    } else if !cfg.capmail_active() {
        checks.push(json!({
            "name": "capmail_boundary",
            "status": "ok",
            "detail": format!(
                "deployment_mode={}, enabled=false (CAPMail control-plane capabilities & alerts disabled)",
                cfg.daemon.deployment_mode.as_str()
            ),
        }));
    } else {
        let keys_ok = cfg
            .capmail
            .trusted_approvers
            .values()
            .all(|pk| decode_ed25519_pubkey_b64(pk).is_ok())
            && cfg
                .capmail
                .muddle_server_pubkey_b64
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .is_none_or(|pk| decode_ed25519_pubkey_b64(pk).is_ok());
        let pow_ok = cfg.capmail.max_outbound_pow_bits <= MAX_OUTBOUND_POW_BITS;
        let url_https_ok = cfg.capmail.allow_private_endpoints
            || cfg
                .capmail
                .muddle_base_url
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .is_none_or(|u| u.trim().starts_with("https://"));
        let cap_ok = keys_ok && pow_ok && url_https_ok;
        if !cap_ok {
            has_error = true;
        } else if cfg.capmail.allow_private_endpoints {
            has_warn = true;
        }
        let status_label = if !cap_ok {
            "error"
        } else if cfg.capmail.allow_private_endpoints {
            "warn"
        } else {
            "ok"
        };
        checks.push(json!({
            "name": "capmail_boundary",
            "status": status_label,
            "detail": format!(
                "enabled=true, node_domain={}, trusted_approvers={}, require_remote_hitl={}, require_webauthn={}, allow_private_endpoints={}, max_pow_bits={}, revoked_tokens={}",
                cap_snap.node_domain,
                cap_snap.trusted_approvers_count,
                cap_snap.require_remote_approval_for_destructive,
                cap_snap.require_webauthn_for_approval,
                cap_snap.allow_private_endpoints,
                cap_snap.max_outbound_pow_bits,
                cap_snap.revoked_tokens_count
            ),
        }));
    }
    let overall_status = if has_error {
        "error"
    } else if has_warn {
        "warn"
    } else {
        "ok"
    };

    (
        StatusCode::OK,
        Json(json!({
            "ok": !has_error,
            "status": overall_status,
            "service": "monarr-bt",
            "checked_at": Utc::now(),
            "checks": checks,
        })),
    )
        .into_response()
}

async fn api_capmail_status_handler(State(st): State<HttpState>, headers: HeaderMap) -> Response {
    st.total_requests.fetch_add(1, Ordering::Relaxed);
    if let Err(resp) = authenticate_http_request(&st, &headers, Some("read")).await {
        return resp;
    }
    let snap = st.capmail.status_snapshot().await;
    (StatusCode::OK, Json(snap)).into_response()
}

#[derive(Debug, Deserialize)]
struct RevokeTokenBody {
    token_id: String,
    #[serde(default)]
    reason: Option<String>,
}

async fn api_capmail_revoke_handler(State(st): State<HttpState>, req: Request) -> Response {
    st.total_requests.fetch_add(1, Ordering::Relaxed);
    let caller_policy = match authenticate_http_request(&st, req.headers(), Some("admin")).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };

    if let Some(ct_hdr) = req.headers().get(header::CONTENT_TYPE) {
        let is_json = ct_hdr
            .to_str()
            .ok()
            .and_then(|s| s.split(';').next())
            .map(str::trim)
            .is_some_and(|ct| ct.eq_ignore_ascii_case("application/json"));
        if !is_json {
            return json_error(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "Content-Type must be application/json",
            );
        }
    }

    let Ok(body) = axum::body::to_bytes(req.into_body(), CAPMAIL_BODY_LIMIT_BYTES).await else {
        return json_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            &format!("CAPMail revoke payload exceeds {CAPMAIL_BODY_LIMIT_BYTES} byte limit"),
        );
    };
    let parsed: RevokeTokenBody = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return json_error(StatusCode::BAD_REQUEST, &format!("invalid JSON body: {e}")),
    };

    let revoked_by = caller_policy
        .as_ref()
        .map(|p| p.actor_id.as_str())
        .unwrap_or("operator");

    match st
        .capmail
        .revoke_token(&parsed.token_id, parsed.reason.as_deref(), revoked_by)
        .await
    {
        Ok(rec) => (
            StatusCode::OK,
            Json(json!({
                "ok": true,
                "revocation": rec,
            })),
        )
            .into_response(),
        Err(MonarrError::Parse(msg)) => json_error(StatusCode::BAD_REQUEST, &msg),
        Err(e) => json_error(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

async fn api_capmail_approval_decision_handler(
    State(st): State<HttpState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    st.total_requests.fetch_add(1, Ordering::Relaxed);

    if let Some(ct_hdr) = headers.get(header::CONTENT_TYPE) {
        let is_json = ct_hdr
            .to_str()
            .ok()
            .and_then(|s| s.split(';').next())
            .map(str::trim)
            .is_some_and(|ct| ct.eq_ignore_ascii_case("application/json"));
        if !is_json {
            return json_error(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "Content-Type must be application/json",
            );
        }
    }

    if body.len() > CAPMAIL_BODY_LIMIT_BYTES {
        return json_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            &format!(
                "CAPMail approval decision payload exceeds {CAPMAIL_BODY_LIMIT_BYTES} byte limit"
            ),
        );
    }

    let card: SemanticCard = match serde_json::from_slice(&body) {
        Ok(c) => c,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "error": "invalid_payload",
                    "message": format!("invalid SemanticCard JSON: {e}"),
                    "status": 400,
                })),
            )
                .into_response();
        }
    };

    match st.capmail.submit_approval_decision(&card).await {
        Ok(val) => (StatusCode::OK, Json(val)).into_response(),
        Err(err) => (
            err.status,
            Json(json!({
                "error": err.code,
                "message": err.message,
                "status": err.status.as_u16(),
            })),
        )
            .into_response(),
    }
}
