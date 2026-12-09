//! HTTP security middleware, auth/origin/CSRF/host guards, rate limiting, and compat router gates.

use crate::arr_compat;
use crate::auth;
use crate::handlers_media::sanitize_unsigned_artwork_urls;
use crate::prowlarr_routes;
use crate::seerr_compat;
use crate::telemetry::LiveWebConfig;
use crate::WebAppState;
use axum::body::Bytes;
use axum::extract::ConnectInfo;
use axum::extract::State;
use axum::http::header;
use axum::http::HeaderMap;
use axum::http::HeaderValue;
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::IntoResponse;
use axum::response::Response;
use axum::Json;
use monarr_core::config::WebConfig;
use monarr_core::ModuleId;
use monarr_core::MonarrError;
use monarr_core::Result;
use monarr_core::SecretString;
use monarr_kernel::ControlPlane;
use serde_json::json;
use serde_json::Value;
use std::collections::HashMap;
use std::net::IpAddr;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

/// Request-scoped snapshot of the effective (live-reloaded or boot) `WebConfig`.
#[derive(Clone)]
pub(crate) struct EffectiveWebConfig(pub(crate) Arc<WebConfig>);

pub const INTERNAL_AUTH_FAILED_HEADER: &str = "x-monarr-auth-failed";

pub(crate) fn bytes_json_response(bytes: Bytes) -> Response {
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        )],
        bytes,
    )
        .into_response()
}

pub(crate) const INTERNAL_LAN_BYPASS_HEADER: &str = "x-monarr-internal-lan-bypass";

pub(crate) static LAN_BYPASS_NONCE: LazyLock<String> =
    LazyLock::new(|| uuid::Uuid::new_v4().to_string());

/// Return the process-internal LAN-bypass header name and per-boot random nonce
/// injected by `monarr-web` for verified direct LAN connections (and stripped on ingress).
pub fn internal_lan_bypass_header() -> (&'static str, &'static str) {
    (INTERNAL_LAN_BYPASS_HEADER, LAN_BYPASS_NONCE.as_str())
}

pub(crate) fn is_local_lan_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback() || v4.is_private() || v4.is_link_local(),
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                v4.is_loopback() || v4.is_private() || v4.is_link_local()
            } else {
                v6.is_loopback()
                    || (v6.segments()[0] & 0xfe00) == 0xfc00
                    || (v6.segments()[0] & 0xffc0) == 0xfe80
            }
        }
    }
}

pub(crate) fn has_proxy_forwarding_header(headers: &HeaderMap) -> bool {
    const PROXY_HEADERS: [&str; 4] = [
        "x-forwarded-for",
        "forwarded",
        "cf-connecting-ip",
        "x-real-ip",
    ];
    PROXY_HEADERS.iter().any(|h| headers.contains_key(*h))
}

fn host_without_port(host_hdr: &str) -> String {
    let trimmed = host_hdr.trim();
    if let Some(rest) = trimmed.strip_prefix('[') {
        if let Some((ip, _)) = rest.split_once(']') {
            return ip.to_ascii_lowercase();
        }
    }
    trimmed.split(':').next().unwrap_or("").to_ascii_lowercase()
}

#[derive(Debug, Clone, Copy)]
struct AuthRateEntry {
    failures: u32,
    banned_until: Option<Instant>,
    last_seen: Instant,
}

const MAX_AUTH_RATE_LIMIT_ENTRIES: usize = 4096;

pub(crate) struct AuthRateLimiter {
    max_failures: u32,
    ban_secs: u64,
    entries: Mutex<HashMap<IpAddr, AuthRateEntry>>,
}

impl AuthRateLimiter {
    pub(crate) fn new(max_failures: u32, ban_secs: u64) -> Self {
        Self {
            max_failures,
            ban_secs,
            entries: Mutex::new(HashMap::new()),
        }
    }

    fn enabled(&self) -> bool {
        self.max_failures > 0 && self.ban_secs > 0
    }

    pub(crate) fn check_banned(&self, ip: IpAddr) -> Option<u64> {
        if !self.enabled() {
            return None;
        }
        let now = Instant::now();
        let mut guard = self.entries.lock().ok()?;
        let entry = guard.get(&ip).copied()?;
        match entry.banned_until {
            Some(until) if until > now => {
                let rem = until.saturating_duration_since(now).as_secs().max(1);
                Some(rem)
            }
            Some(_) => {
                guard.remove(&ip);
                None
            }
            None => None,
        }
    }

    pub(crate) fn record_failure(&self, ip: IpAddr) {
        if !self.enabled() {
            return;
        }
        let now = Instant::now();
        let Ok(mut guard) = self.entries.lock() else {
            return;
        };
        if guard.len() >= MAX_AUTH_RATE_LIMIT_ENTRIES && !guard.contains_key(&ip) {
            let stale_window = Duration::from_secs(self.ban_secs.max(60));
            // 1. Purge expired bans and stale non-banned failure counters; never evict active bans.
            guard.retain(|_, e| match e.banned_until {
                Some(until) => until > now,
                None => now.duration_since(e.last_seen) < stale_window,
            });
            // 2. If still at capacity, evict the single oldest non-banned entry; preserve active bans.
            if guard.len() >= MAX_AUTH_RATE_LIMIT_ENTRIES {
                if let Some(oldest_unbanned) = guard
                    .iter()
                    .filter(|(_, e)| e.banned_until.is_none_or(|u| u <= now))
                    .min_by_key(|(_, e)| e.last_seen)
                    .map(|(k, _)| *k)
                {
                    guard.remove(&oldest_unbanned);
                } else {
                    return;
                }
            }
        }
        let entry = guard.entry(ip).or_insert(AuthRateEntry {
            failures: 0,
            banned_until: None,
            last_seen: now,
        });
        if entry.banned_until.is_some_and(|u| u <= now) {
            entry.failures = 0;
            entry.banned_until = None;
        }
        entry.last_seen = now;
        entry.failures = entry.failures.saturating_add(1);
        if entry.failures >= self.max_failures {
            entry.failures = 0;
            entry.banned_until = Some(now + Duration::from_secs(self.ban_secs));
        }
    }

    pub(crate) fn record_success(&self, ip: IpAddr) {
        if !self.enabled() {
            return;
        }
        if let Ok(mut guard) = self.entries.lock() {
            guard.remove(&ip);
        }
    }
}

fn parse_host_and_port(host_hdr: &str, default_port: u16) -> Option<(String, u16)> {
    let trimmed = host_hdr.trim();
    if trimmed.is_empty()
        || trimmed
            .chars()
            .any(|c| c.is_ascii_whitespace() || c.is_control() || matches!(c, '/' | '@' | '?'))
    {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix('[') {
        let (inner, after) = rest.split_once(']')?;
        let v6: std::net::Ipv6Addr = inner.parse().ok()?;
        let port = if after.is_empty() {
            default_port
        } else {
            let p_str = after.strip_prefix(':')?;
            if p_str.is_empty() || !p_str.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            p_str.parse::<u16>().ok().filter(|&p| p > 0)?
        };
        return Some((format!("[{v6}]"), port));
    }
    if trimmed.contains('[') || trimmed.contains(']') {
        return None;
    }
    if let Some((host_part, port_str)) = trimmed.split_once(':') {
        if host_part.is_empty()
            || port_str.is_empty()
            || port_str.contains(':')
            || !port_str.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        let port = port_str.parse::<u16>().ok().filter(|&p| p > 0)?;
        return Some((host_part.to_ascii_lowercase(), port));
    }
    Some((trimmed.to_ascii_lowercase(), default_port))
}

fn expected_origin_scheme(
    cfg: &WebConfig,
    headers: &HeaderMap,
    peer_ip: Option<IpAddr>,
) -> &'static str {
    let trusted_proxy = cfg.trusted_proxy_hops > 0
        && peer_ip.is_some_and(|ip| monarr_core::net::canonicalize_ip(ip).is_loopback());
    if trusted_proxy {
        if let Some(proto) = headers
            .get("x-forwarded-proto")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.split(',').next())
            .map(str::trim)
        {
            if proto.eq_ignore_ascii_case("https") {
                return "https";
            }
            if proto.eq_ignore_ascii_case("http") {
                return "http";
            }
        }
    }
    if cfg.cookie_secure {
        "https"
    } else {
        "http"
    }
}

pub(crate) fn is_same_origin_header(
    origin_hdr: &str,
    host_hdr: &str,
    expected_scheme: &str,
) -> bool {
    if !matches!(expected_scheme, "http" | "https") {
        return false;
    }
    let Ok(parsed) = url::Url::parse(origin_hdr.trim()) else {
        return false;
    };
    if !parsed.scheme().eq_ignore_ascii_case(expected_scheme) {
        return false;
    }
    let Some(origin_host) = parsed.host_str().map(str::to_ascii_lowercase) else {
        return false;
    };
    let Some(origin_port) = parsed.port_or_known_default() else {
        return false;
    };
    let default_port = if expected_scheme == "https" { 443 } else { 80 };
    let Some((expected_host, expected_port)) = parse_host_and_port(host_hdr, default_port) else {
        return false;
    };
    origin_host == expected_host && origin_port == expected_port
}

fn request_presented_auth_credential(headers: &HeaderMap, query: Option<&str>) -> bool {
    if auth::extract_bearer_token(headers).is_some()
        || auth::extract_session_cookie(headers).is_some()
        || headers
            .get("x-api-key")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| !v.trim().is_empty())
    {
        return true;
    }
    query.is_some_and(|q| {
        url::form_urlencoded::parse(q.as_bytes()).any(|(k, v)| {
            matches!(k.as_ref(), "apikey" | "token" | "ticket") && !v.trim().is_empty()
        })
    })
}

fn is_allowed_host(cfg: &WebConfig, raw_host: &str) -> bool {
    let host = host_without_port(raw_host);
    if host.is_empty() {
        return false;
    }
    if host == "localhost" || host.ends_with(".localhost") || host.ends_with(".local") {
        return true;
    }
    if host
        .trim_matches(|c| c == '[' || c == ']')
        .parse::<IpAddr>()
        .is_ok()
    {
        return true;
    }
    let bind_host = host_without_port(&cfg.bind_addr);
    if !bind_host.is_empty() && bind_host != "0.0.0.0" && bind_host != "::" && host == bind_host {
        return true;
    }
    cfg.allowed_hosts.iter().any(|allowed| {
        let trimmed = allowed.trim();
        trimmed == "*" || (!trimmed.is_empty() && host_without_port(trimmed) == host)
    })
}

fn apply_security_headers(resp: &mut Response) {
    let headers = resp.headers_mut();
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers
        .entry(header::CACHE_CONTROL)
        .or_insert_with(|| HeaderValue::from_static("no-store"));
}

/// Fail closed if configured to bind non-loopback without `auth_token` (unless explicitly opted out).
pub fn validate_web_bind_security(cfg: &WebConfig) -> Result<()> {
    let addr_trim = cfg.bind_addr.trim();
    let is_loopback = if let Ok(sa) = addr_trim.parse::<SocketAddr>() {
        sa.ip().is_loopback()
    } else {
        let host = host_without_port(addr_trim);
        matches!(host.as_str(), "127.0.0.1" | "::1" | "localhost")
    };
    let has_token = cfg.auth_token.as_ref().is_some_and(|t| !t.is_empty());
    if !is_loopback && !has_token && !cfg.allow_unauthenticated_non_loopback {
        return Err(MonarrError::Policy(format!(
            "refusing unauthenticated non-loopback web bind on '{addr_trim}': set web.auth_token (or explicitly set web.allow_unauthenticated_non_loopback = true)"
        )));
    }
    Ok(())
}

pub(crate) async fn local_lan_auth_middleware(
    State((st, live_web_cfg)): State<(WebAppState, LiveWebConfig)>,
    mut req: axum::extract::Request,
    next: Next,
) -> Response {
    // Always strip any client-supplied internal headers to prevent spoofing.
    req.headers_mut().remove(INTERNAL_LAN_BYPASS_HEADER);
    req.headers_mut().remove(INTERNAL_AUTH_FAILED_HEADER);
    req.headers_mut().remove(auth::INTERNAL_SESSION_AUTH_HEADER);

    let eff_cfg: Arc<WebConfig> = if let Some(ref live) = live_web_cfg {
        Arc::new(live.read().await.clone())
    } else {
        Arc::new(st.cfg.clone())
    };
    req.extensions_mut()
        .insert(EffectiveWebConfig(Arc::clone(&eff_cfg)));

    if let Some(host_val) = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
    {
        if !is_allowed_host(&eff_cfg, host_val) {
            let mut resp = json_err(
                StatusCode::FORBIDDEN,
                "request Host header not permitted (DNS-rebinding guard)",
            );
            apply_security_headers(&mut resp);
            return resp;
        }
    }

    let limiter = req.extensions().get::<Arc<AuthRateLimiter>>().cloned();
    let peer_sa = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(sa)| *sa);
    let peer_ip = peer_sa.map(|sa| sa.ip());
    let rate_limit_ip =
        auth::resolve_request_client_ip(peer_sa, req.headers(), eff_cfg.trusted_proxy_hops);

    if let Some(ref l) = limiter {
        if let Some(retry_after) = l.check_banned(rate_limit_ip) {
            let mut resp = json_err(
                StatusCode::TOO_MANY_REQUESTS,
                "too many failed authentication attempts; temporarily locked out",
            );
            if let Ok(val) = HeaderValue::from_str(&retry_after.to_string()) {
                resp.headers_mut().insert(header::RETRY_AFTER, val);
            }
            apply_security_headers(&mut resp);
            return resp;
        }
    }

    if eff_cfg.auth_bypass_local_lan && !has_proxy_forwarding_header(req.headers()) {
        if let Some(ip) = peer_ip {
            if is_local_lan_ip(ip) {
                if let Ok(val) = HeaderValue::from_str(&LAN_BYPASS_NONCE) {
                    req.headers_mut().insert(INTERNAL_LAN_BYPASS_HEADER, val);
                }
            }
        }
    }

    // Strict full-origin (scheme + host + port) CSRF / CSWSH Origin check on browser
    // state-mutating requests and WebSocket upgrades when an Origin header is sent.
    let is_ws_upgrade = req
        .headers()
        .get(header::UPGRADE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("websocket"));
    if matches!(req.method().as_str(), "POST" | "PUT" | "PATCH" | "DELETE") || is_ws_upgrade {
        if let Some(origin_hdr) = req.headers().get(header::ORIGIN) {
            let exp_scheme = expected_origin_scheme(&eff_cfg, req.headers(), peer_ip);
            let origin_ok = origin_hdr.to_str().ok().is_some_and(|origin_str| {
                req.headers()
                    .get(header::HOST)
                    .and_then(|v| v.to_str().ok())
                    .is_some_and(|host_str| is_same_origin_header(origin_str, host_str, exp_scheme))
            });
            if !origin_ok {
                let mut resp =
                    json_err(StatusCode::FORBIDDEN, "cross-origin request blocked (CSRF)");
                apply_security_headers(&mut resp);
                return resp;
            }
        }
    }

    let req_method = req.method().clone();
    let req_path = req.uri().path().to_string();
    let is_public_route = auth::is_public_unauth_route(&req_method, &req_path);
    let presented_cred = request_presented_auth_credential(req.headers(), req.uri().query());

    let mut resp = next.run(req).await;
    // Check & strip handler-emitted x-monarr-auth-failed: 1 (e.g., Xtream Codes HTTP 200 auth:0)
    // BEFORE checking resp.status().is_success() so AuthRateLimiter still locks out brute force.
    let handler_flagged_auth_failed = resp
        .headers_mut()
        .remove(INTERNAL_AUTH_FAILED_HEADER)
        .and_then(|v| v.to_str().ok().map(|s| s.trim() == "1"))
        .unwrap_or(false);
    let login_succeeded = req_method == axum::http::Method::POST
        && req_path == "/api/v1/auth/login"
        && resp.status().is_success()
        && resp.headers().contains_key(header::SET_COOKIE);
    let authenticated_success = resp.status().is_success()
        && !handler_flagged_auth_failed
        && (login_succeeded || (!is_public_route && presented_cred));
    if let Some(ref l) = limiter {
        if handler_flagged_auth_failed || resp.status() == StatusCode::UNAUTHORIZED {
            l.record_failure(rate_limit_ip);
        } else if authenticated_success {
            l.record_success(rate_limit_ip);
        }
    }
    apply_security_headers(&mut resp);
    resp
}

pub(crate) fn check_auth(cfg: &WebConfig, headers: &HeaderMap) -> bool {
    let Some(ref expected) = cfg.auth_token else {
        return true;
    };
    if expected.is_empty() {
        return true;
    }
    if cfg.auth_bypass_local_lan
        && headers
            .get(INTERNAL_LAN_BYPASS_HEADER)
            .and_then(|v| v.to_str().ok())
            == Some(LAN_BYPASS_NONCE.as_str())
    {
        return true;
    }
    if headers
        .get(auth::INTERNAL_SESSION_AUTH_HEADER)
        .and_then(|v| v.to_str().ok())
        == Some(auth::SESSION_AUTH_NONCE.as_str())
    {
        return true;
    }
    let Some(auth) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    else {
        return false;
    };
    auth.strip_prefix("Bearer ")
        .map(|tok| SecretString::new(tok.to_string()) == *expected)
        .unwrap_or(false)
}

pub(crate) fn check_ws_query_token(cfg: &WebConfig, token: Option<&str>) -> bool {
    let Some(ref expected) = cfg.auth_token else {
        return true;
    };
    if expected.is_empty() {
        return true;
    }
    token
        .map(|tok| SecretString::new(tok.to_string()) == *expected)
        .unwrap_or(false)
}

pub(crate) fn err_status(e: &MonarrError) -> StatusCode {
    match e {
        MonarrError::Policy(_) => StatusCode::FORBIDDEN,
        MonarrError::NotFound(_) => StatusCode::NOT_FOUND,
        MonarrError::ModuleDisabled(_)
        | MonarrError::ModuleNotCompiled(_)
        | MonarrError::ModuleUnavailable(_) => StatusCode::SERVICE_UNAVAILABLE,
        MonarrError::Network(_) | MonarrError::Indexer { .. } | MonarrError::Transfer { .. } => {
            StatusCode::BAD_GATEWAY
        }
        MonarrError::Database(_)
        | MonarrError::Storage(_)
        | MonarrError::Internal(_)
        | MonarrError::Io(_) => StatusCode::INTERNAL_SERVER_ERROR,
        MonarrError::RateLimited { .. } => StatusCode::TOO_MANY_REQUESTS,
        MonarrError::Parse(_) | MonarrError::Config(_) => StatusCode::BAD_REQUEST,
    }
}

pub(crate) fn monarr_err_response(e: &MonarrError) -> Response {
    if let Some((module_opt, reason)) = e.module_unavailable_info() {
        let state = reason.as_str();
        let code = reason.error_code();
        let module_str = module_opt
            .map(|m| m.as_str().to_string())
            .or_else(|| match e {
                MonarrError::ModuleUnavailable(raw) => Some(raw.clone()),
                _ => None,
            });
        let body = json!({
            "error": e.to_string(),
            "code": code,
            "module": module_str,
            "state": state,
        });
        let mut resp = (StatusCode::SERVICE_UNAVAILABLE, Json(body)).into_response();
        resp.headers_mut().insert(
            header::HeaderName::from_static("x-monarr-module-unavailable"),
            HeaderValue::from_static("1"),
        );
        resp.headers_mut().insert(
            header::HeaderName::from_static("x-monarr-module-state"),
            HeaderValue::from_static(state),
        );
        return resp;
    }
    json_err(err_status(e), e.to_string())
}

pub(crate) fn torznab_xml_unavailable_response(e: &MonarrError) -> Response {
    let reason = e
        .module_unavailable_info()
        .map(|(_, r)| r)
        .unwrap_or(monarr_core::ModuleUnavailableReason::Disabled);
    let state = reason.as_str();
    let safe_msg = monarr_core::redact_url_secrets(&e.to_string())
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;");
    let body = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<error code=\"203\" description=\"{safe_msg}\"/>"
    );
    let mut resp = (
        StatusCode::SERVICE_UNAVAILABLE,
        [(header::CONTENT_TYPE, "application/xml; charset=utf-8")],
        body,
    )
        .into_response();
    resp.headers_mut().insert(
        header::HeaderName::from_static("x-monarr-module-unavailable"),
        HeaderValue::from_static("1"),
    );
    resp.headers_mut().insert(
        header::HeaderName::from_static("x-monarr-module-state"),
        HeaderValue::from_static(state),
    );
    resp
}

pub(crate) async fn require_module_middleware(
    State((control, module_id)): State<(Arc<dyn ControlPlane>, ModuleId)>,
    req: axum::extract::Request,
    next: Next,
) -> Response {
    if let Err(e) = control.require_module_enabled(module_id).await {
        return monarr_err_response(&e);
    }
    next.run(req).await
}

pub(crate) async fn prowlarr_gate_middleware(
    State(gate): State<CompatRouterGateState>,
    req: axum::extract::Request,
    next: Next,
) -> Response {
    let live_cfg = gate.resolve_web_config().await;
    let q_apikey = req.uri().query().and_then(|q| {
        url::form_urlencoded::parse(q.as_bytes())
            .find(|(k, _)| k == "apikey")
            .map(|(_, v)| v.into_owned())
    });
    let authorized = if check_auth(&live_cfg, req.headers()) {
        true
    } else if let Some(expected) = non_empty_secret(&live_cfg.auth_token) {
        let expected_sec = SecretString::new(expected.to_string());
        let hdr_ok = req
            .headers()
            .get("x-api-key")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| SecretString::new(v.trim().to_string()) == expected_sec);
        let q_ok = q_apikey
            .as_deref()
            .is_some_and(|v| SecretString::new(v.trim().to_string()) == expected_sec);
        hdr_ok || q_ok
    } else {
        true
    };
    if !authorized {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "message": "Unauthorized" })),
        )
            .into_response();
    }
    if let Err(e) = gate
        .control
        .require_module_enabled(ModuleId::Indexers)
        .await
    {
        return monarr_err_response(&e);
    }
    next.run(req).await
}

pub(crate) const CONTENT_SECURITY_POLICY_VALUE: &str = "default-src 'self'; script-src 'self' 'wasm-unsafe-eval'; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob: https:; connect-src 'self'; font-src 'self' data:; manifest-src 'self'; object-src 'none'; base-uri 'self'; frame-ancestors 'none'";

fn parse_validated_csp_host(raw: &str) -> Option<String> {
    if raw.is_empty()
        || raw.chars().any(|c| {
            c.is_ascii_whitespace()
                || c.is_control()
                || matches!(c, ';' | ',' | '/' | '\\' | '?' | '#' | '@' | '%')
        })
    {
        return None;
    }
    if raw.starts_with('[') {
        let (bracketed_host, rest) = raw.split_once(']')?;
        let host_with_brackets = format!("{bracketed_host}]");
        let url::Host::Ipv6(v6) = url::Host::parse(&host_with_brackets).ok()? else {
            return None;
        };
        if rest.is_empty() {
            return Some(format!("[{v6}]"));
        }
        let port_str = rest.strip_prefix(':')?;
        if port_str.is_empty() || !port_str.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let port = port_str.parse::<u16>().ok().filter(|&p| p > 0)?;
        return Some(format!("[{v6}]:{port}"));
    }
    if raw.contains('[') || raw.contains(']') {
        return None;
    }
    if let Some((host_part, port_str)) = raw.split_once(':') {
        if host_part.is_empty()
            || port_str.is_empty()
            || host_part.contains(':')
            || port_str.contains(':')
            || !port_str.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        let port = port_str.parse::<u16>().ok().filter(|&p| p > 0)?;
        let parsed = url::Host::parse(host_part).ok()?;
        if matches!(parsed, url::Host::Ipv6(_)) {
            return None;
        }
        return Some(format!("{parsed}:{port}"));
    }
    let parsed = url::Host::parse(raw).ok()?;
    if matches!(parsed, url::Host::Ipv6(_)) {
        return None;
    }
    Some(parsed.to_string())
}

fn build_csp_header_value(raw_host: Option<&str>, status: StatusCode) -> HeaderValue {
    if status != StatusCode::FORBIDDEN {
        if let Some(host) = raw_host.and_then(parse_validated_csp_host) {
            let csp = format!(
                "default-src 'self'; script-src 'self' 'wasm-unsafe-eval'; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob: https:; connect-src 'self' ws://{host} wss://{host}; font-src 'self' data:; manifest-src 'self'; object-src 'none'; base-uri 'self'; frame-ancestors 'none'"
            );
            if let Ok(hv) = HeaderValue::from_str(&csp) {
                return hv;
            }
        }
    }
    HeaderValue::from_static(CONTENT_SECURITY_POLICY_VALUE)
}

pub(crate) async fn security_headers_middleware(
    req: axum::extract::Request,
    next: Next,
) -> Response {
    let raw_host = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let mut resp = next.run(req).await;
    if resp.status() == StatusCode::SWITCHING_PROTOCOLS {
        return resp;
    }
    let csp_val = build_csp_header_value(raw_host.as_deref(), resp.status());
    let headers = resp.headers_mut();
    headers
        .entry(header::X_CONTENT_TYPE_OPTIONS)
        .or_insert_with(|| HeaderValue::from_static("nosniff"));
    headers
        .entry(header::X_FRAME_OPTIONS)
        .or_insert_with(|| HeaderValue::from_static("DENY"));
    headers
        .entry(header::REFERRER_POLICY)
        .or_insert_with(|| HeaderValue::from_static("no-referrer"));
    headers
        .entry(header::HeaderName::from_static(
            "cross-origin-opener-policy",
        ))
        .or_insert_with(|| HeaderValue::from_static("same-origin"));
    headers
        .entry(header::HeaderName::from_static(
            "cross-origin-resource-policy",
        ))
        .or_insert_with(|| HeaderValue::from_static("same-origin"));
    headers
        .entry(header::CONTENT_SECURITY_POLICY)
        .or_insert(csp_val);
    resp
}

#[derive(Clone)]
pub(crate) struct CompatRouterGateState {
    pub(crate) boot_cfg: WebConfig,
    pub(crate) control: Arc<dyn ControlPlane>,
    pub(crate) live_web_cfg: Option<Arc<tokio::sync::RwLock<WebConfig>>>,
}

impl CompatRouterGateState {
    async fn resolve_web_config(&self) -> WebConfig {
        if let Some(ref live) = self.live_web_cfg {
            return live.read().await.clone();
        }
        let mut cfg = self.boot_cfg.clone();
        if let Ok(status) = self.control.status_json().await {
            if let Some(shims) = status.get("compat_shims").and_then(Value::as_object) {
                if let Some(v) = shims.get("enable_sonarr_compat").and_then(Value::as_bool) {
                    cfg.enable_sonarr_compat = v;
                }
                if let Some(v) = shims.get("enable_radarr_compat").and_then(Value::as_bool) {
                    cfg.enable_radarr_compat = v;
                }
                if let Some(v) = shims.get("enable_torznab_proxy").and_then(Value::as_bool) {
                    cfg.enable_torznab_proxy = v;
                }
                if let Some(v) = shims
                    .get("seerr")
                    .or_else(|| shims.get("enable_seerr_compat"))
                    .and_then(Value::as_bool)
                {
                    cfg.enable_seerr_compat = v;
                }
            }
        }
        cfg
    }
}

fn non_empty_secret(sec: &Option<SecretString>) -> Option<&str> {
    sec.as_ref()
        .map(|s| s.expose_secret().trim())
        .filter(|s| !s.is_empty())
}

#[derive(Clone, Copy)]
pub(crate) struct TorznabGateVerified;

async fn control_has_db_users(control: &Arc<dyn ControlPlane>) -> bool {
    match control.seerr_auth_check().await {
        Ok(v) => {
            v.get("users_total")
                .and_then(Value::as_u64)
                .is_some_and(|n| n > 0)
                || v.get("setup_required").and_then(Value::as_bool) == Some(false)
        }
        Err(e) if e.is_module_unavailable() => false,
        Err(_) => true,
    }
}

/// Unified fail-closed Torznab API key check shared by `torznab_gate_middleware`
/// and `prowlarr_routes`.
///
/// When neither `torznab_api_key` nor `auth_token` is configured, fails closed unless
/// `cfg.allow_unauthenticated_non_loopback` is true or the request arrives on a direct
/// non-proxied loopback connection with zero DB users.
pub(crate) async fn validate_torznab_api_key(
    cfg: &WebConfig,
    control: &Arc<dyn ControlPlane>,
    headers: &HeaderMap,
    query_apikey: Option<&str>,
    connect_info: Option<SocketAddr>,
) -> bool {
    let expected =
        non_empty_secret(&cfg.torznab_api_key).or_else(|| non_empty_secret(&cfg.auth_token));
    if let Some(expected) = expected {
        let expected_sec = SecretString::new(expected.to_string());
        if let Some(hdr) = headers.get("x-api-key").and_then(|v| v.to_str().ok()) {
            if SecretString::new(hdr.trim().to_string()) == expected_sec {
                return true;
            }
        }
        if let Some(qk) = query_apikey {
            if SecretString::new(qk.trim().to_string()) == expected_sec {
                return true;
            }
        }
        return false;
    }
    if cfg.allow_unauthenticated_non_loopback {
        return true;
    }
    let peer_ip = connect_info.map(|sa| monarr_core::net::canonicalize_ip(sa.ip()));
    let direct_loopback =
        peer_ip.is_some_and(|ip| ip.is_loopback()) && !has_proxy_forwarding_header(headers);
    if !direct_loopback {
        return false;
    }
    !control_has_db_users(control).await
}

pub(crate) async fn torznab_gate_middleware(
    State(gate): State<CompatRouterGateState>,
    mut req: axum::extract::Request,
    next: Next,
) -> Response {
    req.extensions_mut().remove::<TorznabGateVerified>();
    let live_cfg = gate.resolve_web_config().await;
    if !live_cfg.enable_torznab_proxy {
        return StatusCode::NOT_FOUND.into_response();
    }
    let q_apikey = req.uri().query().and_then(|q| {
        url::form_urlencoded::parse(q.as_bytes())
            .find(|(k, _)| k == "apikey")
            .map(|(_, v)| v.into_owned())
    });
    let connect_info = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(sa)| *sa);
    if !validate_torznab_api_key(
        &live_cfg,
        &gate.control,
        req.headers(),
        q_apikey.as_deref(),
        connect_info,
    )
    .await
    {
        return prowlarr_routes::torznab_unauth_xml();
    }
    if let Err(e) = gate
        .control
        .require_module_enabled(ModuleId::Indexers)
        .await
    {
        return torznab_xml_unavailable_response(&e);
    }
    req.extensions_mut().insert(TorznabGateVerified);
    next.run(req).await
}

pub(crate) async fn arr_compat_gate_middleware(
    State((gate, domain)): State<(CompatRouterGateState, arr_compat::ArrCompatDomain)>,
    mut req: axum::extract::Request,
    next: Next,
) -> Response {
    let live_cfg = gate.resolve_web_config().await;
    let enabled = match domain {
        arr_compat::ArrCompatDomain::Sonarr => live_cfg.enable_sonarr_compat,
        arr_compat::ArrCompatDomain::Radarr => live_cfg.enable_radarr_compat,
    };
    if !enabled {
        return StatusCode::NOT_FOUND.into_response();
    }
    let q_apikey = req.uri().query().and_then(|q| {
        url::form_urlencoded::parse(q.as_bytes())
            .find(|(k, _)| k == "apikey")
            .map(|(_, v)| v.into_owned())
    });
    if !arr_compat::check_arr_auth(&live_cfg, domain, req.headers(), q_apikey.as_deref()) {
        return arr_compat::unauth_response();
    }
    if !arr_compat::check_arr_auth(&gate.boot_cfg, domain, req.headers(), q_apikey.as_deref()) {
        let boot_compat = match domain {
            arr_compat::ArrCompatDomain::Sonarr => {
                non_empty_secret(&gate.boot_cfg.sonarr_compat_api_key)
            }
            arr_compat::ArrCompatDomain::Radarr => {
                non_empty_secret(&gate.boot_cfg.radarr_compat_api_key)
            }
        };
        if let Some(k) = boot_compat {
            if let Ok(hv) = HeaderValue::from_str(k) {
                req.headers_mut().insert("x-api-key", hv);
            }
        } else if let Some(tok) = non_empty_secret(&gate.boot_cfg.auth_token) {
            if let Ok(hv) = HeaderValue::from_str(&format!("Bearer {tok}")) {
                req.headers_mut().insert(header::AUTHORIZATION, hv);
            }
        }
    }
    next.run(req).await
}

pub(crate) async fn seerr_compat_gate_middleware(
    State(gate): State<CompatRouterGateState>,
    req: axum::extract::Request,
    next: Next,
) -> Response {
    let live_cfg = gate.resolve_web_config().await;
    if !live_cfg.enable_seerr_compat {
        return StatusCode::NOT_FOUND.into_response();
    }
    let q_apikey = req.uri().query().and_then(|q| {
        url::form_urlencoded::parse(q.as_bytes())
            .find(|(k, _)| k == "apikey")
            .map(|(_, v)| v.into_owned())
    });
    if !seerr_compat::check_seerr_auth(&live_cfg, req.headers(), q_apikey.as_deref()) {
        return seerr_compat::unauth_response();
    }
    next.run(req).await
}

pub(crate) fn json_err(status: StatusCode, msg: impl Into<String>) -> Response {
    let msg = msg.into();
    let lower = msg.to_ascii_lowercase();
    let is_module_disabled = status == StatusCode::SERVICE_UNAVAILABLE
        && (lower.contains("disabled or unavailable")
            || lower.contains("is disabled")
            || lower.contains("not compiled")
            || lower.contains("module unavailable"));
    let mut resp = (status, Json(json!({ "error": msg }))).into_response();
    if is_module_disabled {
        resp.headers_mut().insert(
            header::HeaderName::from_static("x-monarr-module-unavailable"),
            HeaderValue::from_static("1"),
        );
        let state = if lower.contains("not compiled") {
            "not_compiled"
        } else {
            "disabled"
        };
        resp.headers_mut().insert(
            header::HeaderName::from_static("x-monarr-module-state"),
            HeaderValue::from_static(state),
        );
    }
    resp
}

pub(crate) fn parse_optional_json_body(
    body: &axum::body::Bytes,
) -> std::result::Result<Value, Response> {
    if body.is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_slice::<Value>(body)
        .map_err(|e| json_err(StatusCode::BAD_REQUEST, format!("invalid JSON body: {e}")))
}

pub(crate) fn json_control_result(res: Result<Value>) -> Response {
    match res {
        Ok(mut v) => {
            sanitize_unsigned_artwork_urls(&mut v);
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}
