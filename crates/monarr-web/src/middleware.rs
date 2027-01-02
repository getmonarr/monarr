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
    const PROXY_HEADERS: [&str; 7] = [
        "forwarded",
        "x-forwarded-for",
        "x-real-ip",
        "cf-connecting-ip",
        "true-client-ip",
        "x-forwarded-host",
        "x-forwarded-proto",
    ];
    PROXY_HEADERS.iter().any(|h| headers.contains_key(*h))
}

pub(crate) fn is_loopback_bind_addr(bind_addr: &str) -> bool {
    let addr_trim = bind_addr.trim();
    if let Ok(sa) = addr_trim.parse::<SocketAddr>() {
        sa.ip().is_loopback()
    } else {
        let host = host_without_port(addr_trim);
        matches!(host.as_str(), "127.0.0.1" | "::1" | "localhost")
    }
}

/// True only when a zero-user / unconfigured-token request is explicitly opted into
/// `allow_unauthenticated_non_loopback`, OR arrives directly from a loopback socket
/// (or an in-memory loopback router `oneshot` test without `ConnectInfo`) with zero proxy
/// forwarding headers and `trusted_proxy_hops == 0`.
pub(crate) fn allows_zero_user_direct_loopback(
    cfg: &WebConfig,
    headers: &HeaderMap,
    peer_ip: Option<IpAddr>,
) -> bool {
    if cfg.allow_unauthenticated_non_loopback {
        return true;
    }
    if cfg.trusted_proxy_hops != 0 || has_proxy_forwarding_header(headers) {
        return false;
    }
    match peer_ip {
        Some(ip) => monarr_core::net::canonicalize_ip(ip).is_loopback(),
        None => is_loopback_bind_addr(&cfg.bind_addr),
    }
}

pub(crate) fn allows_zero_user_direct_loopback_with_peer(
    cfg: &WebConfig,
    headers: &HeaderMap,
    peer_ip: Option<IpAddr>,
) -> bool {
    if cfg.allow_unauthenticated_non_loopback {
        return true;
    }
    cfg.trusted_proxy_hops == 0
        && !has_proxy_forwarding_header(headers)
        && peer_ip.is_some_and(|ip| monarr_core::net::canonicalize_ip(ip).is_loopback())
}

fn is_private_or_local_host_ip(raw_ip: IpAddr) -> bool {
    match monarr_core::net::canonicalize_ip(raw_ip) {
        IpAddr::V4(v4) => {
            let octets = v4.octets();
            let is_cgnat = octets[0] == 100 && (octets[1] & 0b1100_0000) == 64;
            v4.is_loopback() || v4.is_private() || v4.is_link_local() || is_cgnat
        }
        IpAddr::V6(v6) => {
            let seg0 = v6.segments()[0];
            let is_ula = (seg0 & 0xfe00) == 0xfc00;
            let is_link_local = (seg0 & 0xffc0) == 0xfe80;
            v6.is_loopback() || is_ula || is_link_local
        }
    }
}

fn host_without_port(host_hdr: &str) -> String {
    let trimmed = host_hdr.trim();
    if let Some(rest) = trimmed.strip_prefix('[') {
        let Some((ip, after)) = rest.split_once(']') else {
            return String::new();
        };
        if !after.is_empty() {
            let Some(port_str) = after.strip_prefix(':') else {
                return String::new();
            };
            if port_str.is_empty()
                || !port_str.bytes().all(|b| b.is_ascii_digit())
                || port_str.parse::<u16>().ok().filter(|&p| p > 0).is_none()
            {
                return String::new();
            }
        }
        return if ip.parse::<std::net::Ipv6Addr>().is_ok() {
            ip.to_ascii_lowercase()
        } else {
            String::new()
        };
    }
    if trimmed.contains('[') || trimmed.contains(']') {
        return String::new();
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

pub(crate) fn is_trusted_proxy_peer(cfg: &WebConfig, peer_ip: Option<IpAddr>) -> bool {
    cfg.trusted_proxy_hops > 0
        && peer_ip.is_some_and(|ip| monarr_core::net::canonicalize_ip(ip).is_loopback())
}

pub(crate) fn trusted_forwarded_proto(
    cfg: &WebConfig,
    headers: &HeaderMap,
    peer_ip: Option<IpAddr>,
) -> Option<&'static str> {
    if !is_trusted_proxy_peer(cfg, peer_ip) {
        return None;
    }
    let proto = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split(',').next())
        .map(str::trim)?;
    if proto.eq_ignore_ascii_case("https") {
        Some("https")
    } else if proto.eq_ignore_ascii_case("http") {
        Some("http")
    } else {
        None
    }
}

pub(crate) fn expected_origin_scheme(
    cfg: &WebConfig,
    headers: &HeaderMap,
    peer_ip: Option<IpAddr>,
) -> &'static str {
    if let Some(proto) = trusted_forwarded_proto(cfg, headers, peer_ip) {
        return proto;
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

fn is_health_probe_route(method: &axum::http::Method, path: &str) -> bool {
    matches!(*method, axum::http::Method::GET | axum::http::Method::HEAD)
        && matches!(path, "/livez" | "/readyz" | "/healthz")
}

fn is_body_login_route(method: &axum::http::Method, path: &str) -> bool {
    *method == axum::http::Method::POST
        && (matches!(
            path,
            "/api/v1/auth/login"
                | "/api/v1/auth/bootstrap"
                | "/api/v1/auth/invite/redeem"
                | "/api/v1/invites/redeem"
                | "/seerr/api/v1/auth/local"
                | "/seerr/api/v1/auth/plex"
                | "/seerr/api/v1/auth/jellyfin"
                | "/seerr/api/v1/auth/reset-password"
                | "/sabnzbd/api"
        ) || path.starts_with("/seerr/api/v1/auth/reset-password/")
            || path.eq_ignore_ascii_case("/media/Users/AuthenticateByName"))
}

fn request_presented_auth_credential(headers: &HeaderMap, query: Option<&str>) -> bool {
    if headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| !v.trim().is_empty())
        || auth::extract_session_cookie(headers).is_some()
        || [
            "x-api-key",
            "x-emby-token",
            "x-mediabrowser-token",
            "x-emby-authorization",
        ]
        .iter()
        .any(|name| {
            headers
                .get(*name)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| !v.trim().is_empty())
        })
    {
        return true;
    }
    query.is_some_and(|q| {
        url::form_urlencoded::parse(q.as_bytes()).any(|(k, v)| {
            matches!(
                k.to_ascii_lowercase().as_str(),
                "apikey" | "api_key" | "x-api-key" | "token" | "ticket" | "wt"
            ) && !v.trim().is_empty()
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
    if let Ok(ip) = host
        .trim_matches(|c| c == '[' || c == ']')
        .parse::<IpAddr>()
    {
        if is_private_or_local_host_ip(ip) {
            return true;
        }
    }
    let bind_host = host_without_port(&cfg.bind_addr);
    if !bind_host.is_empty() && bind_host != "0.0.0.0" && bind_host != "::" && host == bind_host {
        return true;
    }
    cfg.allowed_hosts.iter().any(|allowed| {
        let trimmed = allowed.trim();
        if trimmed == "*" {
            return true;
        }
        if trimmed.is_empty() {
            return false;
        }
        if let Ok(v6) = trimmed.parse::<std::net::Ipv6Addr>() {
            return v6.to_string().to_ascii_lowercase() == host;
        }
        host_without_port(trimmed) == host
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
    validate_web_bind_security_with_users(cfg, false)
}

/// Fail closed if configured to bind non-loopback when neither `auth_token` nor an enabled
/// admin user exists (unless explicitly opted out via `allow_unauthenticated_non_loopback`).
pub fn validate_web_bind_security_with_users(
    cfg: &WebConfig,
    has_enabled_admin_user: bool,
) -> Result<()> {
    let addr_trim = cfg.bind_addr.trim();
    let is_loopback = is_loopback_bind_addr(addr_trim);
    let has_token = cfg.auth_token.as_ref().is_some_and(|t| !t.is_empty());
    if !is_loopback
        && !has_token
        && !has_enabled_admin_user
        && !cfg.allow_unauthenticated_non_loopback
    {
        return Err(MonarrError::Policy(format!(
            "refusing unauthenticated non-loopback web bind on '{addr_trim}': set web.auth_token, provision an enabled admin user, or explicitly set web.allow_unauthenticated_non_loopback = true"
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

    let eff_cfg: Arc<WebConfig> =
        if let Some(existing) = req.extensions().get::<EffectiveWebConfig>() {
            Arc::clone(&existing.0)
        } else if let Some(ref live) = live_web_cfg {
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

    let is_health_probe = is_health_probe_route(req.method(), req.uri().path());
    if !is_health_probe {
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

    // Strict full-origin (scheme + host + port) CSRF / CSWSH guard on browser
    // state-mutating requests and WebSocket upgrades, including mandatory matching
    // Origin and Sec-Fetch-Site validation whenever session cookie auth is used.
    let is_ws_upgrade = req
        .headers()
        .get(header::UPGRADE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("websocket"));
    if matches!(req.method().as_str(), "POST" | "PUT" | "PATCH" | "DELETE") || is_ws_upgrade {
        let has_session_cookie = auth::extract_session_cookie(req.headers()).is_some();
        let has_non_cookie_cred = req
            .headers()
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| !v.trim().is_empty())
            || req
                .headers()
                .get("x-api-key")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| !v.trim().is_empty());
        let uses_cookie_auth = has_session_cookie && !has_non_cookie_cred;

        if has_session_cookie {
            let is_cross_site_fetch = req
                .headers()
                .get("sec-fetch-site")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| v.trim().eq_ignore_ascii_case("cross-site"));
            if is_cross_site_fetch {
                let mut resp =
                    json_err(StatusCode::FORBIDDEN, "cross-origin request blocked (CSRF)");
                apply_security_headers(&mut resp);
                return resp;
            }
        }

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
        } else if uses_cookie_auth
            && (req.headers().contains_key(header::HOST)
                || peer_ip.is_some()
                || req.headers().contains_key("sec-fetch-site")
                || req.headers().contains_key("sec-fetch-mode")
                || req.headers().contains_key(header::REFERER))
        {
            let mut resp = json_err(
                StatusCode::FORBIDDEN,
                "cross-origin request blocked (CSRF): Origin header required for session cookie auth",
            );
            apply_security_headers(&mut resp);
            return resp;
        }
    }

    let req_method = req.method().clone();
    let req_path = req.uri().path().to_string();
    let is_public_route = auth::is_public_unauth_route(&req_method, &req_path)
        || auth::is_media_public_info_route(&req_method, &req_path)
        || auth::is_jellyfin_prelogin_route(&req_method, &req_path);
    let presented_cred = request_presented_auth_credential(req.headers(), req.uri().query());

    let mut resp = next.run(req).await;
    // Check & strip handler-emitted x-monarr-auth-failed: 1 (e.g., Xtream Codes HTTP 200 auth:0)
    // BEFORE checking resp.status().is_success() so AuthRateLimiter still locks out brute force.
    let handler_flagged_auth_failed = resp
        .headers_mut()
        .remove(INTERNAL_AUTH_FAILED_HEADER)
        .and_then(|v| v.to_str().ok().map(|s| s.trim() == "1"))
        .unwrap_or(false);
    let login_succeeded = resp.status().is_success()
        && ((req_method == axum::http::Method::POST
            && req_path == "/api/v1/auth/login"
            && resp.headers().contains_key(header::SET_COOKIE))
            || (req_method == axum::http::Method::POST
                && req_path.eq_ignore_ascii_case("/media/Users/AuthenticateByName")));
    let authenticated_success = resp.status().is_success()
        && !handler_flagged_auth_failed
        && (login_succeeded || (!is_public_route && presented_cred));
    let is_body_login = is_body_login_route(&req_method, &req_path);
    if !is_health_probe {
        if let Some(ref l) = limiter {
            if handler_flagged_auth_failed
                || (resp.status() == StatusCode::UNAUTHORIZED && (presented_cred || is_body_login))
            {
                l.record_failure(rate_limit_ip);
            } else if authenticated_success {
                l.record_success(rate_limit_ip);
            }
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
        MonarrError::Policy(msg)
            if msg.starts_with("duplicate catalog item:")
                || msg.starts_with("Live TV client changed.")
                || msg.starts_with("Live TV client is inactive.") =>
        {
            StatusCode::CONFLICT
        }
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
        MonarrError::InsufficientPar2Recovery => StatusCode::UNPROCESSABLE_ENTITY,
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
        let safe_err = monarr_core::secret::redact_audit_detail(&e.to_string());
        let body = json!({
            "error": safe_err,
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
    let mut response = json_err(err_status(e), e.to_string());
    if let MonarrError::RateLimited { retry_after_ms } = e {
        let seconds = retry_after_ms.div_ceil(1_000).max(1);
        response
            .headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from(seconds));
    }
    response
}

pub(crate) fn torznab_xml_unavailable_response(e: &MonarrError) -> Response {
    let reason = e
        .module_unavailable_info()
        .map(|(_, r)| r)
        .unwrap_or(monarr_core::ModuleUnavailableReason::Disabled);
    let state = reason.as_str();
    let safe_msg = monarr_core::secret::redact_audit_detail(&e.to_string())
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

fn is_prowlarr_ping_probe(req: &axum::extract::Request) -> bool {
    if !matches!(
        *req.method(),
        axum::http::Method::GET | axum::http::Method::HEAD
    ) {
        return false;
    }
    let req_path = req.uri().path();
    if req_path != "/prowlarr/ping" {
        return false;
    }
    match req.extensions().get::<axum::extract::OriginalUri>() {
        Some(orig) => orig.0.path() == "/prowlarr/ping",
        None => true,
    }
}

pub(crate) async fn prowlarr_gate_middleware(
    State(gate): State<CompatRouterGateState>,
    mut req: axum::extract::Request,
    next: Next,
) -> Response {
    if let Err(e) = gate
        .control
        .require_module_enabled(ModuleId::Indexers)
        .await
    {
        return monarr_err_response(&e);
    }
    if is_prowlarr_ping_probe(&req) {
        return next.run(req).await;
    }
    let live_cfg = gate.resolve_web_config().await;
    let q_apikey = req.uri().query().and_then(|q| {
        url::form_urlencoded::parse(q.as_bytes())
            .find(|(k, _)| k == "apikey")
            .map(|(_, v)| v.into_owned())
    });
    let authorized = if let Some(expected) = non_empty_secret(&live_cfg.auth_token) {
        let expected_sec = SecretString::new(expected.to_string());
        let q_valid = q_apikey
            .as_deref()
            .map(|v| SecretString::new(v.trim().to_string()) == expected_sec);
        if q_valid == Some(false) {
            false
        } else if check_auth(&live_cfg, req.headers()) {
            true
        } else {
            let hdr_ok = req
                .headers()
                .get("x-api-key")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| SecretString::new(v.trim().to_string()) == expected_sec);
            hdr_ok || q_valid == Some(true)
        }
    } else {
        let peer_ip = req
            .extensions()
            .get::<ConnectInfo<SocketAddr>>()
            .map(|ConnectInfo(sa)| sa.ip());
        let has_verified_internal = (live_cfg.auth_bypass_local_lan
            && req
                .headers()
                .get(INTERNAL_LAN_BYPASS_HEADER)
                .and_then(|v| v.to_str().ok())
                == Some(LAN_BYPASS_NONCE.as_str()))
            || req
                .headers()
                .get(auth::INTERNAL_SESSION_AUTH_HEADER)
                .and_then(|v| v.to_str().ok())
                == Some(auth::SESSION_AUTH_NONCE.as_str());
        has_verified_internal
            || (allows_zero_user_direct_loopback(&live_cfg, req.headers(), peer_ip)
                && !control_has_db_users(&gate.control).await)
    };
    if !authorized {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "message": "Unauthorized" })),
        )
            .into_response();
    }
    req.extensions_mut()
        .insert(EffectiveWebConfig(Arc::new(live_cfg)));
    next.run(req).await
}

pub(crate) const CONTENT_SECURITY_POLICY_VALUE: &str = "default-src 'self'; script-src 'self' 'wasm-unsafe-eval'; style-src 'self'; img-src 'self' data: blob: https:; media-src 'self' blob:; connect-src 'self'; font-src 'self' data:; manifest-src 'self'; object-src 'none'; base-uri 'self'; frame-ancestors 'none'";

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
                "default-src 'self'; script-src 'self' 'wasm-unsafe-eval'; style-src 'self'; img-src 'self' data: blob: https:; media-src 'self' blob:; connect-src 'self' ws://{host} wss://{host}; font-src 'self' data:; manifest-src 'self'; object-src 'none'; base-uri 'self'; frame-ancestors 'none'"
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
                if let Some(v) = shims.get("enable_lidarr_compat").and_then(Value::as_bool) {
                    cfg.enable_lidarr_compat = v;
                }
                if let Some(v) = shims.get("enable_lidarr_rescan").and_then(Value::as_bool) {
                    cfg.enable_lidarr_rescan = v;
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

#[derive(Clone)]
pub(crate) struct TorznabGateVerified {
    pub(crate) principal: Option<String>,
    pub(crate) include_link_key: bool,
}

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
) -> Option<TorznabGateVerified> {
    use sha2::{Digest, Sha256};
    let expected =
        non_empty_secret(&cfg.torznab_api_key).or_else(|| non_empty_secret(&cfg.auth_token));
    if let Some(expected) = expected {
        let expected_sec = SecretString::new(expected.to_string());
        let matches = |value: &str| SecretString::new(value.trim()) == expected_sec;
        let header_valid = headers
            .get("x-api-key")
            .and_then(|v| v.to_str().ok())
            .is_some_and(matches);
        let include_link_key = query_apikey.is_some_and(matches);
        return (header_valid || include_link_key).then(|| TorznabGateVerified {
            principal: Some(hex::encode(Sha256::digest(expected.as_bytes()))),
            include_link_key,
        });
    }
    let open = TorznabGateVerified {
        principal: None,
        include_link_key: false,
    };
    if cfg.allow_unauthenticated_non_loopback {
        return Some(open);
    }
    let peer_ip = connect_info.map(|sa| sa.ip());
    if !allows_zero_user_direct_loopback_with_peer(cfg, headers, peer_ip) {
        return None;
    }
    (!control_has_db_users(control).await).then_some(open)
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
    let mut q_apikey = None;
    let mut has_walk = false;
    let mut ambiguous = false;
    for (name, value) in
        url::form_urlencoded::parse(req.uri().query().unwrap_or_default().as_bytes())
    {
        match name.as_ref() {
            "apikey" if q_apikey.is_none() => q_apikey = Some(value.into_owned()),
            "walkId" if !has_walk => has_walk = true,
            "apikey" | "walkId" => ambiguous = true,
            _ => {}
        }
    }
    // COMPAT-P1-11: Peek bounded application/x-www-form-urlencoded POST body for apikey
    // when absent from headers and query string (e.g. /nzbhydra/api, /prowlarr/{id}/api).
    const MAX_TORZNAB_FORM_PEEK_BYTES: usize = 64 * 1024;
    let has_header_key = req.headers().get("x-api-key").is_some();
    if q_apikey.is_none()
        && !has_header_key
        && *req.method() == axum::http::Method::POST
        && req
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.split(';').next())
            .map(str::trim)
            .is_some_and(|ct| ct.eq_ignore_ascii_case("application/x-www-form-urlencoded"))
    {
        let (parts, body) = req.into_parts();
        let bytes = match axum::body::to_bytes(body, MAX_TORZNAB_FORM_PEEK_BYTES).await {
            Ok(b) => b,
            Err(_) => {
                return (
                    StatusCode::PAYLOAD_TOO_LARGE,
                    [(header::CONTENT_TYPE, "application/xml; charset=utf-8")],
                    r#"<error code="201" description="Form body too large"/>"#,
                )
                    .into_response();
            }
        };
        let mut form_apikey: Option<String> = None;
        for (name, value) in url::form_urlencoded::parse(&bytes) {
            match name.as_ref() {
                "apikey" if form_apikey.is_none() => form_apikey = Some(value.into_owned()),
                "walkId" if !has_walk => has_walk = true,
                "apikey" | "walkId" => ambiguous = true,
                _ => {}
            }
        }
        q_apikey = form_apikey;
        req = axum::extract::Request::from_parts(parts, axum::body::Body::from(bytes));
    }
    let connect_info = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(sa)| *sa);
    let Some(verified) = validate_torznab_api_key(
        &live_cfg,
        &gate.control,
        req.headers(),
        q_apikey.as_deref(),
        connect_info,
    )
    .await
    else {
        return prowlarr_routes::torznab_unauth_xml();
    };
    if ambiguous {
        return (
            StatusCode::BAD_REQUEST,
            [(header::CONTENT_TYPE, "application/xml; charset=utf-8")],
            r#"<error code="201" description="Ambiguous search credentials or walk ID"/>"#,
        )
            .into_response();
    }
    if let Err(e) = gate
        .control
        .require_module_enabled(ModuleId::Indexers)
        .await
    {
        return torznab_xml_unavailable_response(&e);
    }
    req.extensions_mut().insert(verified);
    next.run(req).await
}

fn is_arr_compat_ping_probe(
    req: &axum::extract::Request,
    domain: arr_compat::ArrCompatDomain,
) -> bool {
    if !matches!(
        *req.method(),
        axum::http::Method::GET | axum::http::Method::HEAD
    ) {
        return false;
    }
    let expected_prefixed = match domain {
        arr_compat::ArrCompatDomain::Sonarr => "/sonarr/ping",
        arr_compat::ArrCompatDomain::Radarr => "/radarr/ping",
    };
    let req_path = req.uri().path();
    if req_path != "/ping" && req_path != expected_prefixed {
        return false;
    }
    match req.extensions().get::<axum::extract::OriginalUri>() {
        Some(orig) => {
            let orig_path = orig.0.path();
            orig_path == "/ping" || orig_path == expected_prefixed
        }
        None => true,
    }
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
    if is_arr_compat_ping_probe(&req, domain) {
        return next.run(req).await;
    }
    let q_apikey = req.uri().query().and_then(|q| {
        url::form_urlencoded::parse(q.as_bytes())
            .find(|(k, _)| k == "apikey")
            .map(|(_, v)| v.into_owned())
    });
    let has_dedicated_arr_key = match domain {
        arr_compat::ArrCompatDomain::Sonarr => {
            non_empty_secret(&live_cfg.sonarr_compat_api_key).is_some()
        }
        arr_compat::ArrCompatDomain::Radarr => {
            non_empty_secret(&live_cfg.radarr_compat_api_key).is_some()
        }
    };
    let has_any_arr_key = has_dedicated_arr_key || non_empty_secret(&live_cfg.auth_token).is_some();
    if !has_any_arr_key {
        let peer_ip = req
            .extensions()
            .get::<ConnectInfo<SocketAddr>>()
            .map(|ConnectInfo(sa)| sa.ip());
        let has_verified_internal = (live_cfg.auth_bypass_local_lan
            && req
                .headers()
                .get(INTERNAL_LAN_BYPASS_HEADER)
                .and_then(|v| v.to_str().ok())
                == Some(LAN_BYPASS_NONCE.as_str()))
            || req
                .headers()
                .get(auth::INTERNAL_SESSION_AUTH_HEADER)
                .and_then(|v| v.to_str().ok())
                == Some(auth::SESSION_AUTH_NONCE.as_str());
        if !has_verified_internal
            && (!allows_zero_user_direct_loopback(&live_cfg, req.headers(), peer_ip)
                || control_has_db_users(&gate.control).await)
        {
            return arr_compat::unauth_response();
        }
    }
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
    let principal = req
        .extensions()
        .get::<Option<auth::AuthPrincipal>>()
        .and_then(|p| p.as_ref());
    if let Some(p) = principal {
        if p.kind == "session" {
            if !live_cfg.enable_requests_portal {
                return json_err(StatusCode::FORBIDDEN, "forbidden: requests portal disabled");
            }
            if auth::has_seerr_api_key_credential(req.headers(), req.uri().query()) {
                return json_err(
                    StatusCode::FORBIDDEN,
                    "forbidden: mixed session and api key credentials",
                );
            }
            if p.user_id.as_deref().is_none_or(|id| id.trim().is_empty()) {
                return seerr_compat::unauth_response();
            }
            if !p.is_admin {
                let is_manager = p.role.eq_ignore_ascii_case("manager");
                let allowed_route =
                    if let Some(orig) = req.extensions().get::<axum::extract::OriginalUri>() {
                        auth::seerr_session_allowed_route(
                            req.method(),
                            orig.0.path(),
                            false,
                            is_manager,
                        )
                    } else {
                        auth::seerr_session_allowed_route(
                            req.method(),
                            req.uri().path(),
                            true,
                            is_manager,
                        )
                    };
                if !allowed_route {
                    return json_err(
                        StatusCode::FORBIDDEN,
                        "forbidden: admin role required for this endpoint",
                    );
                }
            }
            return next.run(req).await;
        }
        if !matches!(p.kind.as_str(), "admin_token" | "lan_bypass") {
            return json_err(
                StatusCode::FORBIDDEN,
                "forbidden: admin role required for this endpoint",
            );
        }
    } else if auth::extract_session_cookie(req.headers()).is_some() {
        return seerr_compat::unauth_response();
    } else if let Some(bearer) = auth::extract_bearer_token(req.headers()) {
        if auth::has_seerr_api_key_credential(req.headers(), req.uri().query()) {
            let bearer_sec = SecretString::new(bearer);
            let matches_key = non_empty_secret(&live_cfg.seerr_compat_api_key)
                .is_some_and(|k| SecretString::new(k.to_string()) == bearer_sec)
                || non_empty_secret(&live_cfg.auth_token)
                    .is_some_and(|k| SecretString::new(k.to_string()) == bearer_sec);
            if !matches_key {
                return seerr_compat::unauth_response();
            }
        }
    }
    let is_public_seerr = if let Some(orig) = req.extensions().get::<axum::extract::OriginalUri>() {
        auth::is_public_seerr_compat_route(req.method(), orig.0.path(), false)
    } else {
        auth::is_public_seerr_compat_route(req.method(), req.uri().path(), true)
    };
    if is_public_seerr {
        return next.run(req).await;
    }
    let q_apikey = req.uri().query().and_then(|q| {
        url::form_urlencoded::parse(q.as_bytes())
            .find(|(k, _)| k == "apikey")
            .map(|(_, v)| v.into_owned())
    });
    let has_any_seerr_key = non_empty_secret(&live_cfg.seerr_compat_api_key).is_some()
        || non_empty_secret(&live_cfg.auth_token).is_some();
    if !has_any_seerr_key && principal.is_none() {
        let peer_ip = req
            .extensions()
            .get::<ConnectInfo<SocketAddr>>()
            .map(|ConnectInfo(sa)| sa.ip());
        if !allows_zero_user_direct_loopback(&live_cfg, req.headers(), peer_ip)
            || control_has_db_users(&gate.control).await
        {
            return seerr_compat::unauth_response();
        }
    }
    if !seerr_compat::check_seerr_auth(&live_cfg, req.headers(), q_apikey.as_deref()) {
        return seerr_compat::unauth_response();
    }
    next.run(req).await
}

fn valid_lidarr_compat_key(sec: &Option<SecretString>) -> Option<SecretString> {
    sec.as_ref().and_then(|s| {
        let trimmed = s.expose_secret().trim();
        (!trimmed.is_empty() && !trimmed.contains("${") && trimmed != "[REDACTED]")
            .then(|| SecretString::new(trimmed.to_string()))
    })
}

fn has_query_credentials(query: Option<&str>) -> bool {
    let Some(q) = query else {
        return false;
    };
    url::form_urlencoded::parse(q.as_bytes()).any(|(k, _)| {
        matches!(
            k.to_ascii_lowercase().as_str(),
            "apikey" | "api_key" | "x-api-key" | "token" | "access_token" | "ticket"
        )
    })
}

fn lidarr_x_api_key_matches(headers: &HeaderMap, expected: &SecretString) -> bool {
    let mut values = headers.get_all("x-api-key").iter();
    let Some(first) = values.next() else {
        return false;
    };
    if values.next().is_some() {
        return false;
    }
    let Ok(raw) = first.to_str() else {
        return false;
    };
    let trimmed = raw.trim();
    !trimmed.is_empty() && SecretString::new(trimmed.to_string()) == *expected
}

fn is_lidarr_ping_probe(req: &axum::extract::Request) -> bool {
    if !matches!(
        *req.method(),
        axum::http::Method::GET | axum::http::Method::HEAD
    ) {
        return false;
    }
    let req_path = req.uri().path();
    if req_path != "/ping" && req_path != "/lidarr/ping" {
        return false;
    }
    match req.extensions().get::<axum::extract::OriginalUri>() {
        Some(orig) => matches!(orig.0.path(), "/ping" | "/lidarr/ping"),
        None => true,
    }
}

fn is_lidarr_ical_path(req: &axum::extract::Request) -> bool {
    *req.method() == axum::http::Method::GET
        && (req
            .uri()
            .path()
            .eq_ignore_ascii_case("/feed/v1/calendar/Lidarr.ics")
            || req
                .uri()
                .path()
                .eq_ignore_ascii_case("/lidarr/feed/v1/calendar/Lidarr.ics"))
}

fn lidarr_query_apikey_matches(query: Option<&str>, expected: &SecretString) -> bool {
    let Some(q) = query else {
        return false;
    };
    let mut found: Option<String> = None;
    for (k, v) in url::form_urlencoded::parse(q.as_bytes()) {
        let low = k.to_ascii_lowercase();
        if matches!(
            low.as_str(),
            "api_key" | "x-api-key" | "token" | "access_token" | "ticket"
        ) {
            return false;
        }
        if low == "apikey" {
            if found.is_some() {
                return false;
            }
            found = Some(v.into_owned());
        }
    }
    found.is_some_and(|raw| {
        let trimmed = raw.trim();
        !trimmed.is_empty() && SecretString::new(trimmed.to_string()) == *expected
    })
}

pub(crate) async fn lidarr_compat_gate_middleware(
    State(gate): State<CompatRouterGateState>,
    mut req: axum::extract::Request,
    next: Next,
) -> Response {
    let live_cfg = gate.resolve_web_config().await;
    if !live_cfg.enable_lidarr_compat {
        return StatusCode::NOT_FOUND.into_response();
    }
    if is_lidarr_ping_probe(&req) {
        return next.run(req).await;
    }
    let is_ical = is_lidarr_ical_path(&req);
    let authorized =
        valid_lidarr_compat_key(&live_cfg.lidarr_compat_api_key).is_some_and(|expected| {
            let has_q_creds = has_query_credentials(req.uri().query());
            if is_ical && has_q_creds {
                !req.headers().contains_key("x-api-key")
                    && lidarr_query_apikey_matches(req.uri().query(), &expected)
            } else {
                !has_q_creds && lidarr_x_api_key_matches(req.headers(), &expected)
            }
        });
    if !authorized {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "message": "Unauthorized" })),
        )
            .into_response();
    }
    req.extensions_mut()
        .insert(EffectiveWebConfig(Arc::new(live_cfg.clone())));
    let path = req.uri().path();
    let is_command_collection = path == "/api/v1/command";
    let is_command_path = is_command_collection || path.starts_with("/api/v1/command/");
    if !live_cfg.enable_lidarr_rescan {
        if *req.method() != axum::http::Method::GET {
            return (
                StatusCode::METHOD_NOT_ALLOWED,
                [(header::ALLOW, HeaderValue::from_static("GET"))],
                Json(json!({ "message": "Method Not Allowed" })),
            )
                .into_response();
        }
        if is_command_path {
            return StatusCode::NOT_FOUND.into_response();
        }
        return next.run(req).await;
    }
    let allowed_method = *req.method() == axum::http::Method::GET
        || (*req.method() == axum::http::Method::POST && is_command_collection);
    if !allowed_method {
        let allow = if is_command_collection {
            HeaderValue::from_static("GET, POST")
        } else {
            HeaderValue::from_static("GET")
        };
        return (
            StatusCode::METHOD_NOT_ALLOWED,
            [(header::ALLOW, allow)],
            Json(json!({ "message": "Method Not Allowed" })),
        )
            .into_response();
    }
    next.run(req).await
}

pub(crate) fn json_err(status: StatusCode, msg: impl Into<String>) -> Response {
    let msg = monarr_core::secret::redact_audit_detail(&msg.into());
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

/// Map catalog `NotFound` errors to a fixed 404 payload without echoing caller-supplied IDs.
pub(crate) fn catalog_err_response(e: &MonarrError) -> Response {
    match e {
        MonarrError::NotFound(_) => json_err(StatusCode::NOT_FOUND, "catalog item not found"),
        _ => monarr_err_response(e),
    }
}

/// Like [`json_control_result`], but normalizes `MonarrError::NotFound` via [`catalog_err_response`].
pub(crate) fn catalog_json_control_result(res: Result<Value>) -> Response {
    match res {
        Ok(mut v) => {
            sanitize_unsigned_artwork_urls(&mut v);
            Json(v).into_response()
        }
        Err(e) => catalog_err_response(&e),
    }
}

#[cfg(test)]
mod tests {
    use super::{has_query_credentials, lidarr_x_api_key_matches, valid_lidarr_compat_key};
    use axum::http::{HeaderMap, HeaderValue};
    use monarr_core::SecretString;

    #[test]
    fn lidarr_compat_gate_rejects_placeholders_multi_headers_and_query_credentials() {
        assert!(valid_lidarr_compat_key(&None).is_none());
        assert!(valid_lidarr_compat_key(&Some(SecretString::new(""))).is_none());
        assert!(valid_lidarr_compat_key(&Some(SecretString::new("   "))).is_none());
        assert!(valid_lidarr_compat_key(&Some(SecretString::new("${LIDARR_API_KEY}"))).is_none());
        assert!(valid_lidarr_compat_key(&Some(SecretString::new("[REDACTED]"))).is_none());

        let expected = valid_lidarr_compat_key(&Some(SecretString::new("lidarr-secret")))
            .expect("valid key should resolve");

        let mut headers = HeaderMap::new();
        assert!(!lidarr_x_api_key_matches(&headers, &expected));

        headers.insert("x-api-key", HeaderValue::from_static("lidarr-secret"));
        assert!(lidarr_x_api_key_matches(&headers, &expected));

        headers.append("x-api-key", HeaderValue::from_static("lidarr-secret"));
        assert!(!lidarr_x_api_key_matches(&headers, &expected));

        assert!(!has_query_credentials(None));
        assert!(!has_query_credentials(Some("page=1&pageSize=20")));
        assert!(has_query_credentials(Some("apikey=lidarr-secret")));
        assert!(has_query_credentials(Some("api_key=lidarr-secret")));
        assert!(has_query_credentials(Some("token=lidarr-secret")));
    }

    struct GateTestControl;

    #[async_trait::async_trait]
    impl monarr_kernel::ControlPlane for GateTestControl {
        async fn status_json(&self) -> monarr_core::Result<serde_json::Value> {
            Ok(serde_json::json!({}))
        }

        async fn list_modules(&self) -> Vec<monarr_core::ModuleDescriptor> {
            Vec::new()
        }

        async fn toggle_module(
            &self,
            id: monarr_core::ModuleId,
            _enabled: bool,
        ) -> monarr_core::Result<monarr_core::ModuleDescriptor> {
            Err(monarr_core::MonarrError::ModuleNotCompiled(id))
        }

        async fn get_redacted_config(&self) -> monarr_core::Result<serde_json::Value> {
            Ok(serde_json::json!({}))
        }

        async fn patch_config(
            &self,
            _patch: serde_json::Value,
        ) -> monarr_core::Result<serde_json::Value> {
            Ok(serde_json::json!({}))
        }
    }

    fn lidarr_gate_test_app(
        enable_lidarr_compat: bool,
        enable_lidarr_rescan: bool,
    ) -> axum::Router {
        use axum::routing::get;
        let cfg = monarr_core::config::WebConfig {
            enable_lidarr_compat,
            enable_lidarr_rescan,
            lidarr_compat_api_key: Some(SecretString::new("lidarr-secret")),
            ..Default::default()
        };
        let gate = super::CompatRouterGateState {
            boot_cfg: cfg,
            control: std::sync::Arc::new(GateTestControl),
            live_web_cfg: None,
        };
        axum::Router::new()
            .route("/api/v1/artist", get(|| async { "ok" }))
            .route(
                "/api/v1/command",
                get(|| async { "ok" }).post(|| async { "ok" }),
            )
            .route("/api/v1/command/{id}", get(|| async { "ok" }))
            .layer(axum::middleware::from_fn_with_state(
                gate,
                super::lidarr_compat_gate_middleware,
            ))
    }

    #[tokio::test]
    async fn lidarr_compat_gate_enforces_command_scope_and_read_only_readers() {
        use axum::body::Body;
        use axum::http::{Method, Request, StatusCode};
        use tower::ServiceExt;

        let disabled = lidarr_gate_test_app(false, true);
        let resp = disabled
            .oneshot(
                Request::builder()
                    .uri("/api/v1/command")
                    .header("x-api-key", "lidarr-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);

        let read_only = lidarr_gate_test_app(true, false);
        for (method, uri, expected) in [
            (Method::GET, "/api/v1/artist", StatusCode::OK),
            (
                Method::POST,
                "/api/v1/artist",
                StatusCode::METHOD_NOT_ALLOWED,
            ),
            (
                Method::POST,
                "/api/v1/command",
                StatusCode::METHOD_NOT_ALLOWED,
            ),
            (Method::GET, "/api/v1/command", StatusCode::NOT_FOUND),
            (Method::GET, "/api/v1/command/1", StatusCode::NOT_FOUND),
        ] {
            let resp = read_only
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(uri)
                        .header("x-api-key", "lidarr-secret")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), expected, "{uri}");
        }

        let rescan_enabled = lidarr_gate_test_app(true, true);
        for (method, uri, expected) in [
            (Method::GET, "/api/v1/artist", StatusCode::OK),
            (
                Method::POST,
                "/api/v1/artist",
                StatusCode::METHOD_NOT_ALLOWED,
            ),
            (Method::GET, "/api/v1/command", StatusCode::OK),
            (Method::GET, "/api/v1/command/1", StatusCode::OK),
            (Method::POST, "/api/v1/command", StatusCode::OK),
            (
                Method::POST,
                "/api/v1/command/",
                StatusCode::METHOD_NOT_ALLOWED,
            ),
            (
                Method::POST,
                "/api/v1/command/1",
                StatusCode::METHOD_NOT_ALLOWED,
            ),
            (
                Method::PUT,
                "/api/v1/command",
                StatusCode::METHOD_NOT_ALLOWED,
            ),
        ] {
            let resp = rescan_enabled
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(uri)
                        .header("x-api-key", "lidarr-secret")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), expected, "{uri}");
        }
    }

    fn seerr_gate_test_app(
        enable_seerr_compat: bool,
        enable_requests_portal: bool,
        injected_principal: Option<crate::auth::AuthPrincipal>,
    ) -> axum::Router {
        use axum::routing::get;
        let cfg = monarr_core::config::WebConfig {
            enable_seerr_compat,
            enable_requests_portal,
            seerr_compat_api_key: Some(SecretString::new("seerr-secret")),
            ..Default::default()
        };
        let gate = super::CompatRouterGateState {
            boot_cfg: cfg,
            control: std::sync::Arc::new(GateTestControl),
            live_web_cfg: None,
        };
        let inner = axum::Router::new()
            .route(
                "/api/v1/request",
                get(|| async { "ok" }).post(|| async { "ok" }),
            )
            .route("/api/v1/request/count", get(|| async { "ok" }))
            .route("/api/v1/request/{id}", get(|| async { "ok" }))
            .route(
                "/api/v1/request/{id}/approve",
                axum::routing::post(|| async { "ok" }),
            )
            .route("/api/v1/status", get(|| async { "ok" }))
            .route("/api/v1/settings/public", get(|| async { "ok" }))
            .route("/api/v1/auth/local", axum::routing::post(|| async { "ok" }))
            .route("/api/v1/auth/plex", axum::routing::post(|| async { "ok" }))
            .route(
                "/api/v1/auth/jellyfin",
                axum::routing::post(|| async { "ok" }),
            )
            .route(
                "/api/v1/auth/reset-password",
                axum::routing::post(|| async { "ok" }),
            )
            .layer(axum::middleware::from_fn_with_state(
                gate,
                super::seerr_compat_gate_middleware,
            ))
            .layer(axum::Extension(injected_principal));
        axum::Router::new().nest("/seerr", inner)
    }

    fn test_session_principal(user_id: Option<&str>, is_admin: bool) -> crate::auth::AuthPrincipal {
        crate::auth::AuthPrincipal {
            kind: "session".to_string(),
            user_id: user_id.map(ToOwned::to_owned),
            username: "alice".to_string(),
            role: if is_admin { "admin" } else { "requester" }.to_string(),
            is_admin,
            movie_quota_limit: None,
            tv_quota_limit: None,
            raw_user: None,
        }
    }

    #[tokio::test]
    async fn p08e_seerr_compat_gate_scopes_sessions_and_preserves_static_keys() {
        use axum::body::Body;
        use axum::http::{Method, Request, StatusCode};
        use tower::ServiceExt;

        // Disabled service still returns 404 for both static keys and sessions.
        let disabled = seerr_gate_test_app(
            false,
            true,
            Some(test_session_principal(Some("u-1"), false)),
        );
        let resp = disabled
            .oneshot(
                Request::builder()
                    .uri("/seerr/api/v1/request")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);

        // When portal is disabled, static key clients still work, but sessions are denied.
        let portal_off_key = seerr_gate_test_app(true, false, None);
        let resp = portal_off_key
            .oneshot(
                Request::builder()
                    .uri("/seerr/api/v1/request")
                    .header("x-api-key", "seerr-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let portal_off_sess = seerr_gate_test_app(
            true,
            false,
            Some(test_session_principal(Some("u-1"), false)),
        );
        let resp = portal_off_sess
            .oneshot(
                Request::builder()
                    .uri("/seerr/api/v1/request")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        // Non-admin session stays narrowed to GET readback; admin session may access all routes without API key.
        for is_admin in [false, true] {
            let app = seerr_gate_test_app(
                true,
                true,
                Some(test_session_principal(Some("u-1"), is_admin)),
            );
            let write_or_status = if is_admin {
                StatusCode::OK
            } else {
                StatusCode::FORBIDDEN
            };
            for (method, uri, expected) in [
                (Method::GET, "/seerr/api/v1/request", StatusCode::OK),
                (Method::GET, "/seerr/api/v1/request/count", StatusCode::OK),
                (Method::GET, "/seerr/api/v1/request/req-1", StatusCode::OK),
                (Method::POST, "/seerr/api/v1/request", StatusCode::OK),
                (
                    Method::POST,
                    "/seerr/api/v1/request/req-1/approve",
                    write_or_status,
                ),
                (Method::GET, "/seerr/api/v1/status", StatusCode::OK),
            ] {
                let resp = app
                    .clone()
                    .oneshot(
                        Request::builder()
                            .method(method)
                            .uri(uri)
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(resp.status(), expected, "{uri} is_admin={is_admin}");
            }

            // Mixed session + API key (header or query) must be rejected.
            for (uri, hdr) in [
                ("/seerr/api/v1/request", Some("seerr-secret")),
                ("/seerr/api/v1/request?apikey=seerr-secret", None),
            ] {
                let mut builder = Request::builder().uri(uri);
                if let Some(k) = hdr {
                    builder = builder.header("x-api-key", k);
                }
                let resp = app
                    .clone()
                    .oneshot(builder.body(Body::empty()).unwrap())
                    .await
                    .unwrap();
                assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{uri}");
            }
        }

        // Session with blank user_id is rejected.
        let blank_uid =
            seerr_gate_test_app(true, true, Some(test_session_principal(Some("  "), false)));
        let resp = blank_uid
            .oneshot(
                Request::builder()
                    .uri("/seerr/api/v1/request")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        // Revoked/unvalidated session cookie with valid API key must not fall through to global key.
        let revoked = seerr_gate_test_app(true, true, None);
        let resp = revoked
            .oneshot(
                Request::builder()
                    .uri("/seerr/api/v1/request")
                    .header("cookie", "monarr_session=revoked-tok")
                    .header("x-api-key", "seerr-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        // Unauthenticated public Seerr routes pass through without API key; private routes still fail closed.
        let public_app = seerr_gate_test_app(true, true, None);
        for (method, uri, expected) in [
            (Method::GET, "/seerr/api/v1/status", StatusCode::OK),
            (Method::GET, "/seerr/api/v1/settings/public", StatusCode::OK),
            (Method::POST, "/seerr/api/v1/auth/local", StatusCode::OK),
            (Method::POST, "/seerr/api/v1/auth/plex", StatusCode::OK),
            (Method::POST, "/seerr/api/v1/auth/jellyfin", StatusCode::OK),
            (
                Method::POST,
                "/seerr/api/v1/auth/reset-password",
                StatusCode::OK,
            ),
            (
                Method::GET,
                "/seerr/api/v1/request",
                StatusCode::UNAUTHORIZED,
            ),
        ] {
            let resp = public_app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(uri)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), expected, "public unauth {uri}");
        }
    }

    fn arr_gate_test_app(
        domain: crate::arr_compat::ArrCompatDomain,
        enabled: bool,
    ) -> axum::Router {
        use axum::routing::get;
        let cfg = monarr_core::config::WebConfig {
            enable_sonarr_compat: matches!(domain, crate::arr_compat::ArrCompatDomain::Sonarr)
                && enabled,
            enable_radarr_compat: matches!(domain, crate::arr_compat::ArrCompatDomain::Radarr)
                && enabled,
            sonarr_compat_api_key: Some(SecretString::new("sonarr-secret")),
            radarr_compat_api_key: Some(SecretString::new("radarr-secret")),
            ..Default::default()
        };
        let gate = super::CompatRouterGateState {
            boot_cfg: cfg,
            control: std::sync::Arc::new(GateTestControl),
            live_web_cfg: None,
        };
        let prefix = match domain {
            crate::arr_compat::ArrCompatDomain::Sonarr => "/sonarr",
            crate::arr_compat::ArrCompatDomain::Radarr => "/radarr",
        };
        let inner = axum::Router::new()
            .route(
                "/ping",
                get(|| async { "ok" })
                    .head(|| async { "ok" })
                    .post(|| async { "ok" }),
            )
            .route("/ping/extra", get(|| async { "ok" }))
            .route("/api", get(|| async { "ok" }))
            .layer(axum::middleware::from_fn_with_state(
                (gate, domain),
                super::arr_compat_gate_middleware,
            ));
        axum::Router::new().nest(prefix, inner)
    }

    #[tokio::test]
    async fn arr_compat_gate_allows_unauth_ping_probe_when_enabled_and_guards_other_routes() {
        use axum::body::Body;
        use axum::http::{Method, Request, StatusCode};
        use tower::ServiceExt;

        for (domain, prefix, api_key) in [
            (
                crate::arr_compat::ArrCompatDomain::Radarr,
                "/radarr",
                "radarr-secret",
            ),
            (
                crate::arr_compat::ArrCompatDomain::Sonarr,
                "/sonarr",
                "sonarr-secret",
            ),
        ] {
            let disabled = arr_gate_test_app(domain, false);
            let resp = disabled
                .oneshot(
                    Request::builder()
                        .method(Method::GET)
                        .uri(format!("{prefix}/ping"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::NOT_FOUND,
                "disabled {prefix}/ping"
            );

            let enabled = arr_gate_test_app(domain, true);
            for (method, path, expected) in [
                (Method::GET, "/ping", StatusCode::OK),
                (Method::HEAD, "/ping", StatusCode::OK),
                (Method::POST, "/ping", StatusCode::UNAUTHORIZED),
                (Method::GET, "/ping/extra", StatusCode::UNAUTHORIZED),
                (Method::GET, "/api", StatusCode::UNAUTHORIZED),
            ] {
                let resp = enabled
                    .clone()
                    .oneshot(
                        Request::builder()
                            .method(method.clone())
                            .uri(format!("{prefix}{path}"))
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(resp.status(), expected, "unauth {method} {prefix}{path}");
            }

            let authed_api = enabled
                .oneshot(
                    Request::builder()
                        .method(Method::GET)
                        .uri(format!("{prefix}/api"))
                        .header("x-api-key", api_key)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(authed_api.status(), StatusCode::OK, "authed {prefix}/api");
        }
    }

    #[test]
    fn err_status_maps_insufficient_par2_recovery_to_422() {
        assert_eq!(
            super::err_status(&monarr_core::MonarrError::InsufficientPar2Recovery),
            axum::http::StatusCode::UNPROCESSABLE_ENTITY
        );
    }

    #[tokio::test]
    async fn prowlarr_gate_uses_live_rotated_token_and_populates_effective_web_config() {
        use axum::body::Body;
        use axum::http::{Request, StatusCode};
        use axum::routing::get;
        use tower::ServiceExt;

        struct ProwlarrGateTestControl;

        #[async_trait::async_trait]
        impl monarr_kernel::ControlPlane for ProwlarrGateTestControl {
            async fn require_module_enabled(
                &self,
                _id: monarr_core::ModuleId,
            ) -> monarr_core::Result<()> {
                Ok(())
            }
            async fn status_json(&self) -> monarr_core::Result<serde_json::Value> {
                Ok(serde_json::json!({}))
            }
            async fn list_modules(&self) -> Vec<monarr_core::ModuleDescriptor> {
                Vec::new()
            }
            async fn toggle_module(
                &self,
                id: monarr_core::ModuleId,
                _enabled: bool,
            ) -> monarr_core::Result<monarr_core::ModuleDescriptor> {
                Err(monarr_core::MonarrError::ModuleNotCompiled(id))
            }
            async fn get_redacted_config(&self) -> monarr_core::Result<serde_json::Value> {
                Ok(serde_json::json!({}))
            }
            async fn patch_config(
                &self,
                _patch: serde_json::Value,
            ) -> monarr_core::Result<serde_json::Value> {
                Ok(serde_json::json!({}))
            }
        }

        let boot_cfg = monarr_core::config::WebConfig {
            auth_token: Some(SecretString::new("boot-prowlarr-tok")),
            ..Default::default()
        };
        let rotated_cfg = monarr_core::config::WebConfig {
            auth_token: Some(SecretString::new("rotated-prowlarr-tok")),
            ..Default::default()
        };
        let live_cfg = std::sync::Arc::new(tokio::sync::RwLock::new(rotated_cfg));
        let gate = super::CompatRouterGateState {
            boot_cfg,
            control: std::sync::Arc::new(ProwlarrGateTestControl),
            live_web_cfg: Some(live_cfg),
        };
        let app = axum::Router::new()
            .route(
                "/prowlarr/api/v1/system/status",
                get(
                    |ext: Option<axum::Extension<super::EffectiveWebConfig>>| async move {
                        let tok = ext
                            .and_then(|axum::Extension(c)| {
                                c.0.auth_token
                                    .as_ref()
                                    .map(|s| s.expose_secret().to_string())
                            })
                            .unwrap_or_default();
                        (StatusCode::OK, tok)
                    },
                ),
            )
            .layer(axum::middleware::from_fn_with_state(
                gate,
                super::prowlarr_gate_middleware,
            ));

        // Stale boot token must be rejected with 401.
        let stale_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/prowlarr/api/v1/system/status")
                    .header("x-api-key", "boot-prowlarr-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(stale_resp.status(), StatusCode::UNAUTHORIZED);

        // Wrong query apikey with valid header must fail closed with 401.
        let mixed_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/prowlarr/api/v1/system/status?apikey=boot-prowlarr-tok")
                    .header("x-api-key", "rotated-prowlarr-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(mixed_resp.status(), StatusCode::UNAUTHORIZED);

        // Rotated token succeeds and forwards EffectiveWebConfig with rotated token.
        let ok_resp = app
            .oneshot(
                Request::builder()
                    .uri("/prowlarr/api/v1/system/status")
                    .header("x-api-key", "rotated-prowlarr-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok_resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(ok_resp.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(body.as_ref(), b"rotated-prowlarr-tok");
    }
}
