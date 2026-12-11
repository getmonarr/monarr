//! Multi-user Seerr authentication, Argon2id password hashing, RBAC middleware,
//! requests, media issues, and notification channel REST handlers.

use crate::{
    check_auth, check_ws_query_token, has_proxy_forwarding_header, json_control_result, json_err,
    monarr_err_response, parse_optional_json_body, EffectiveWebConfig, WebAppState,
    INTERNAL_LAN_BYPASS_HEADER, LAN_BYPASS_NONCE,
};
use argon2::password_hash::{PasswordHash, PasswordHasher as _, PasswordVerifier as _, SaltString};
use argon2::{Algorithm, Argon2, Params, Version};
use axum::body::Bytes;
use axum::extract::{ConnectInfo, Extension, Path as AxumPath, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, patch, post, put};
use axum::{Json, Router};
use monarr_core::{MediaKind, MonarrError, Result, SecretString};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;

pub const SESSION_COOKIE_NAME: &str = "monarr_session";
pub const INTERNAL_SESSION_AUTH_HEADER: &str = "x-monarr-internal-session-ok";
pub(crate) static SESSION_AUTH_NONCE: LazyLock<String> =
    LazyLock::new(|| uuid::Uuid::new_v4().to_string());

/// Return the process-internal session authentication header name and per-boot random nonce
/// injected by `monarr-web` after verifying admin/session credentials (and stripped on ingress).
pub fn internal_session_auth_header() -> (&'static str, &'static str) {
    (INTERNAL_SESSION_AUTH_HEADER, SESSION_AUTH_NONCE.as_str())
}

const MAX_AUTH_RATE_LIMIT_IPS: usize = 512;
const AUTH_RATE_LIMIT_MAX_ATTEMPTS: u32 = 10;
const AUTH_RATE_LIMIT_WINDOW: Duration = Duration::from_secs(300);

pub(crate) const WS_TICKET_TTL_SECS: u64 = 30;
const MAX_WS_TICKETS: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WsTicketScope {
    Events,
    Globe,
}

impl WsTicketScope {
    pub(crate) fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "events" => Some(Self::Events),
            "globe" => Some(Self::Globe),
            _ => None,
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Events => "events",
            Self::Globe => "globe",
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct WsTicketEntry {
    scope: WsTicketScope,
    expires_at: Instant,
}

/// Bounded in-memory store for single-use, short-lived, scoped WebSocket tickets.
///
/// Only SHA-256 digests of minted tickets are stored in memory so plaintext tickets
/// never sit resident in heap maps.
#[derive(Debug, Default)]
pub(crate) struct WsTicketStore {
    entries: Mutex<HashMap<[u8; 32], WsTicketEntry>>,
}

impl WsTicketStore {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    fn digest(ticket: &str) -> [u8; 32] {
        Sha256::digest(ticket.as_bytes()).into()
    }

    pub(crate) fn issue(&self, scope: WsTicketScope) -> (String, u64) {
        self.issue_with_ttl(scope, Duration::from_secs(WS_TICKET_TTL_SECS))
    }

    pub(crate) fn issue_with_ttl(&self, scope: WsTicketScope, ttl: Duration) -> (String, u64) {
        let ticket = format!(
            "{}{}",
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple()
        );
        let key = Self::digest(&ticket);
        let now = Instant::now();
        let expires_at = now + ttl;
        let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|_, v| v.expires_at > now);
        if guard.len() >= MAX_WS_TICKETS {
            if let Some(oldest) = guard
                .iter()
                .min_by_key(|(_, v)| v.expires_at)
                .map(|(k, _)| *k)
            {
                guard.remove(&oldest);
            }
        }
        guard.insert(key, WsTicketEntry { scope, expires_at });
        (ticket, ttl.as_secs().max(1))
    }

    /// Consume a single-use ticket if it exists, has not expired, and matches `expected_scope`.
    pub(crate) fn consume(&self, ticket: &str, expected_scope: WsTicketScope) -> bool {
        let trimmed = ticket.trim();
        if trimmed.is_empty() || trimmed.len() > 128 {
            return false;
        }
        let key = Self::digest(trimmed);
        let now = Instant::now();
        let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|_, v| v.expires_at > now);
        match guard.get(&key) {
            Some(entry) if entry.scope == expected_scope && entry.expires_at > now => {
                guard.remove(&key);
                true
            }
            _ => false,
        }
    }
}

fn extract_query_param(query: Option<&str>, key: &str) -> Option<String> {
    let q = query?;
    url::form_urlencoded::parse(q.as_bytes())
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.into_owned())
        .filter(|v| !v.trim().is_empty())
}

/// Authenticated principal attached to requests by `auth_rbac_middleware`.
#[derive(Debug, Clone)]
pub struct AuthPrincipal {
    pub kind: String,
    pub user_id: Option<String>,
    pub username: String,
    pub role: String,
    pub is_admin: bool,
    pub movie_quota_limit: Option<u32>,
    pub tv_quota_limit: Option<u32>,
    pub raw_user: Option<Value>,
}

impl AuthPrincipal {
    pub fn admin_token() -> Self {
        Self {
            kind: "admin_token".to_string(),
            user_id: None,
            username: "admin".to_string(),
            role: "admin".to_string(),
            is_admin: true,
            movie_quota_limit: None,
            tv_quota_limit: None,
            raw_user: None,
        }
    }

    pub fn lan_bypass() -> Self {
        Self {
            kind: "lan_bypass".to_string(),
            user_id: None,
            username: "lan-admin".to_string(),
            role: "admin".to_string(),
            is_admin: true,
            movie_quota_limit: None,
            tv_quota_limit: None,
            raw_user: None,
        }
    }
}

/// Bounded-concurrency Argon2id password hasher (19 MiB memory cost, `Semaphore(1)`).
///
/// Serializing Argon2id executions guarantees peak transient RSS stays <= 19 MiB
/// inside the 256 MiB NAS container ceiling even under login bursts.
#[derive(Clone)]
pub struct Argon2idPasswordHasher {
    sem: Arc<Semaphore>,
}

impl Default for Argon2idPasswordHasher {
    fn default() -> Self {
        Self::new()
    }
}

impl Argon2idPasswordHasher {
    pub fn new() -> Self {
        Self {
            sem: Arc::new(Semaphore::new(1)),
        }
    }

    pub fn algorithm_id(&self) -> &'static str {
        "argon2id"
    }

    pub async fn hash_password(&self, password: &str) -> Result<String> {
        let _permit = tokio::time::timeout(Duration::from_secs(5), self.sem.acquire())
            .await
            .map_err(|_| MonarrError::RateLimited {
                retry_after_ms: 5000,
            })?
            .map_err(|_| MonarrError::Internal("argon2 semaphore closed".into()))?;
        let pw = password.to_string();
        tokio::task::spawn_blocking(move || {
            let salt_bytes = *uuid::Uuid::new_v4().as_bytes();
            let salt = SaltString::encode_b64(&salt_bytes)
                .map_err(|e| MonarrError::Internal(format!("argon2 salt encode: {e}")))?;
            let params = Params::new(19_456, 2, 1, None)
                .map_err(|e| MonarrError::Internal(format!("argon2 params: {e}")))?;
            let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
            argon2
                .hash_password(pw.as_bytes(), &salt)
                .map(|h| h.to_string())
                .map_err(|e| MonarrError::Internal(format!("argon2 hash: {e}")))
        })
        .await
        .map_err(|e| MonarrError::Internal(format!("argon2 task join: {e}")))?
    }

    pub async fn verify_password(&self, password: &str, encoded_hash: &str) -> Result<bool> {
        let _permit = tokio::time::timeout(Duration::from_secs(5), self.sem.acquire())
            .await
            .map_err(|_| MonarrError::RateLimited {
                retry_after_ms: 5000,
            })?
            .map_err(|_| MonarrError::Internal("argon2 semaphore closed".into()))?;
        let pw = password.to_string();
        let hash_str = encoded_hash.to_string();
        tokio::task::spawn_blocking(move || {
            let parsed = PasswordHash::new(&hash_str)
                .map_err(|e| MonarrError::Parse(format!("invalid password hash: {e}")))?;
            let argon2 = Argon2::default();
            Ok(argon2.verify_password(pw.as_bytes(), &parsed).is_ok())
        })
        .await
        .map_err(|e| MonarrError::Internal(format!("argon2 verify task join: {e}")))?
    }
}

#[derive(Debug, Clone)]
struct AuthAttemptBucket {
    count: u32,
    window_start: Instant,
}

#[derive(Debug)]
pub(crate) struct AuthIpLimiter {
    entries: Mutex<HashMap<IpAddr, AuthAttemptBucket>>,
}

impl AuthIpLimiter {
    pub(crate) fn new() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
        }
    }

    pub(crate) fn check(&self, ip: IpAddr) -> bool {
        let now = Instant::now();
        let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if guard.len() >= MAX_AUTH_RATE_LIMIT_IPS && !guard.contains_key(&ip) {
            guard.retain(|_, b| now.duration_since(b.window_start) < AUTH_RATE_LIMIT_WINDOW);
            if guard.len() >= MAX_AUTH_RATE_LIMIT_IPS {
                if let Some(oldest) = guard
                    .iter()
                    .min_by_key(|(_, b)| b.window_start)
                    .map(|(k, _)| *k)
                {
                    guard.remove(&oldest);
                }
            }
        }
        let entry = guard.entry(ip).or_insert(AuthAttemptBucket {
            count: 0,
            window_start: now,
        });
        if now.duration_since(entry.window_start) >= AUTH_RATE_LIMIT_WINDOW {
            entry.count = 0;
            entry.window_start = now;
        }
        if entry.count >= AUTH_RATE_LIMIT_MAX_ATTEMPTS {
            return false;
        }
        entry.count += 1;
        true
    }
}

static AUTH_IP_LIMITER: LazyLock<AuthIpLimiter> = LazyLock::new(AuthIpLimiter::new);

fn check_auth_ip_rate_limit(limiter: Option<&AuthIpLimiter>, ip: IpAddr) -> bool {
    limiter.unwrap_or(&AUTH_IP_LIMITER).check(ip)
}

/// Extract `monarr_session` cookie value from HTTP headers.
pub fn extract_session_cookie(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get(header::COOKIE).and_then(|v| v.to_str().ok())?;
    for part in raw.split(';') {
        let Some((k, v)) = part.trim().split_once('=') else {
            continue;
        };
        if k.trim() == SESSION_COOKIE_NAME {
            let tok = v.trim();
            if !tok.is_empty() {
                return Some(tok.to_string());
            }
        }
    }
    None
}

/// Extract `Authorization: Bearer <token>` value from HTTP headers.
pub fn extract_bearer_token(headers: &HeaderMap) -> Option<String> {
    let raw = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())?;
    raw.strip_prefix("Bearer ")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

pub(crate) fn is_request_secure_for_cfg(
    headers: &HeaderMap,
    cfg: &crate::WebConfig,
    peer_ip: Option<IpAddr>,
) -> bool {
    if cfg.cookie_secure {
        return true;
    }
    let trusted_proxy = cfg.trusted_proxy_hops > 0
        && peer_ip.is_some_and(|ip| monarr_core::net::canonicalize_ip(ip).is_loopback());
    trusted_proxy
        && headers
            .get("x-forwarded-proto")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.split(',').next())
            .is_some_and(|p| p.trim().eq_ignore_ascii_case("https"))
}

fn build_session_cookie_header(token: &str, max_age_secs: u64, secure: bool) -> String {
    let sec = if secure { "; Secure" } else { "" };
    format!(
        "{SESSION_COOKIE_NAME}={token}; HttpOnly; SameSite=Lax; Path=/; Max-Age={max_age_secs}{sec}"
    )
}

fn build_clear_session_cookie_header(secure: bool) -> String {
    let sec = if secure { "; Secure" } else { "" };
    format!("{SESSION_COOKIE_NAME}=; HttpOnly; SameSite=Lax; Path=/; Max-Age=0{sec}")
}

fn parse_principal_from_validation(val: &Value) -> Option<AuthPrincipal> {
    if !val.get("valid").and_then(Value::as_bool).unwrap_or(false) {
        return None;
    }
    let user = val.get("user")?;
    let role = user
        .get("role")
        .and_then(Value::as_str)
        .unwrap_or("requester")
        .to_ascii_lowercase();
    let is_admin = role == "admin";
    let user_id = user
        .get("id")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let username = user
        .get("username")
        .and_then(Value::as_str)
        .unwrap_or("user")
        .to_string();
    let movie_quota_limit = user
        .get("movie_quota_limit")
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok());
    let tv_quota_limit = user
        .get("tv_quota_limit")
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok());
    Some(AuthPrincipal {
        kind: "session".to_string(),
        user_id,
        username,
        role,
        is_admin,
        movie_quota_limit,
        tv_quota_limit,
        raw_user: Some(user.clone()),
    })
}

fn is_spa_shell_route(path: &str) -> bool {
    path == "/"
        || path == "/overview"
        || path == "/library"
        || path.starts_with("/library/")
        || path == "/schedule"
        || path.starts_with("/schedule/")
        || path == "/requests"
        || path.starts_with("/requests/")
        || path == "/pipeline"
        || path.starts_with("/pipeline/")
        || path == "/globe"
        || path == "/ops"
        || path.starts_with("/ops/")
        || path == "/settings"
        || path.starts_with("/settings/")
}

/// Public or portal routes accessible by authenticated non-admin (`requester` / `auto_approve`) users.
pub(crate) fn is_portal_allowed_route(method: &Method, path: &str) -> bool {
    // The SPA shell is static HTML with no data; serving it lets the client
    // route a non-admin to /requests instead of rendering a raw JSON 403.
    if *method == Method::GET && (is_spa_shell_route(path) || path.starts_with("/assets/")) {
        return true;
    }
    if path == "/"
        || path == "/requests"
        || path.starts_with("/requests/")
        || path == "/healthz"
        || path == "/favicon.ico"
        || path == "/manifest.webmanifest"
        || path == "/api/v1/health"
        || path == "/api/v1/auth/me"
        || path == "/api/v1/auth/login"
        || path == "/api/v1/auth/logout"
        || path == "/api/v1/auth/plex/pin"
        || path.starts_with("/api/v1/auth/plex/pin/")
        || path == "/api/v1/auth/invite/redeem"
        || path == "/api/v1/invites/redeem"
    {
        return true;
    }
    if path == "/api/v1/requests/discover"
        || path == "/api/v1/requests/quota"
        || path == "/api/v1/movies/discover"
        || path.starts_with("/api/v1/discover")
        || path.starts_with("/api/v1/posters/")
        || path.starts_with("/api/v1/artwork/")
    {
        return *method == Method::GET;
    }
    if path == "/api/v1/requests" || path == "/api/v1/request" {
        return *method == Method::GET || *method == Method::POST;
    }
    if let Some(rest) = path
        .strip_prefix("/api/v1/requests/")
        .or_else(|| path.strip_prefix("/api/v1/request/"))
    {
        if !rest.is_empty() && !rest.contains('/') && *method == Method::DELETE {
            return true;
        }
    }
    if path == "/api/v1/issues" {
        return *method == Method::GET || *method == Method::POST;
    }
    if let Some(rest) = path.strip_prefix("/api/v1/issues/") {
        if rest.ends_with("/comments") && *method == Method::POST {
            return true;
        }
    }
    false
}

/// Additional moderation routes accessible by authenticated `manager` sessions.
pub(crate) fn is_manager_allowed_route(method: &Method, path: &str) -> bool {
    if *method == Method::POST {
        if let Some(rest) = path
            .strip_prefix("/api/v1/requests/")
            .or_else(|| path.strip_prefix("/api/v1/request/"))
        {
            if let Some(id) = rest
                .strip_suffix("/approve")
                .or_else(|| rest.strip_suffix("/decline"))
            {
                return !id.is_empty() && !id.contains('/');
            }
        }
    }
    false
}

pub(crate) fn is_public_unauth_route(method: &Method, path: &str) -> bool {
    if *method == Method::GET
        && (is_spa_shell_route(path)
            || path == "/healthz"
            || path == "/favicon.ico"
            || path == "/manifest.webmanifest"
            || path == "/api/v1/health"
            || path == "/api/v1/auth/me"
            || path.starts_with("/assets/")
            || path.starts_with("/api/v1/auth/plex/pin/"))
    {
        return true;
    }
    *method == Method::POST
        && (path == "/api/v1/auth/login"
            || path == "/api/v1/auth/logout"
            || path == "/api/v1/auth/plex/pin"
            || path == "/api/v1/auth/invite/redeem"
            || path == "/api/v1/invites/redeem")
}

fn is_qbit_hook_route(method: &Method, path: &str) -> bool {
    if *method != Method::POST {
        return false;
    }
    let Some(rest) = path.strip_prefix("/api/v1/qbit/instances/") else {
        return false;
    };
    let Some(id) = rest.strip_suffix("/hook") else {
        return false;
    };
    !id.is_empty() && !id.contains('/')
}

fn is_compat_api_key_route(path: &str) -> bool {
    path.starts_with("/sonarr/")
        || path.starts_with("/radarr/")
        || path == "/seerr"
        || path.starts_with("/seerr/")
        || path.starts_with("/prowlarr/")
}

fn is_self_authed_external_route(cfg: &crate::WebConfig, method: &Method, path: &str) -> bool {
    if (*method == Method::POST && path == "/mcp")
        || (*method == Method::GET && path.starts_with("/api/v1/artwork/"))
        || (*method == Method::GET && path == "/api/v1/youtube/oauth/callback")
        || path.starts_with("/torznab/")
        || path.starts_with("/hdhr/")
        || path.starts_with("/xc/")
        || path.starts_with("/livetv/")
        || path == "/api/v1/crossseed/webhook"
        || path == "/api/v1/crossseed/announce"
        || is_qbit_hook_route(method, path)
    {
        return true;
    }
    if path.starts_with("/sonarr/")
        && cfg
            .sonarr_compat_api_key
            .as_ref()
            .is_some_and(|k| !k.is_empty())
    {
        return true;
    }
    if path.starts_with("/radarr/")
        && cfg
            .radarr_compat_api_key
            .as_ref()
            .is_some_and(|k| !k.is_empty())
    {
        return true;
    }
    if (path == "/seerr" || path.starts_with("/seerr/"))
        && cfg
            .seerr_compat_api_key
            .as_ref()
            .is_some_and(|k| !k.is_empty())
    {
        return true;
    }
    false
}

fn ws_scope_for_request(method: &Method, path: &str) -> Option<WsTicketScope> {
    if *method == Method::GET {
        match path {
            "/ws/events" => Some(WsTicketScope::Events),
            "/ws/globe" => Some(WsTicketScope::Globe),
            _ => None,
        }
    } else {
        None
    }
}

fn consume_valid_ws_ticket(req: &axum::extract::Request, method: &Method, path: &str) -> bool {
    let Some(scope) = ws_scope_for_request(method, path) else {
        return false;
    };
    extract_query_param(req.uri().query(), "ticket").is_some_and(|ticket| {
        req.extensions()
            .get::<Arc<WsTicketStore>>()
            .is_some_and(|store| store.consume(&ticket, scope))
    })
}

fn is_livetv_watch_ticket_request(method: &Method, path: &str, query: Option<&str>) -> bool {
    if *method != Method::GET && *method != Method::HEAD {
        return false;
    }
    let valid_path = if let Some(rest) = path.strip_prefix("/api/v1/livetv/channels/") {
        rest.strip_suffix("/watch")
            .is_some_and(|id| !id.is_empty() && !id.contains('/'))
    } else if let Some(rest) = path.strip_prefix("/api/v1/livetv/vod/") {
        rest.strip_suffix("/watch")
            .or_else(|| rest.strip_suffix("/download"))
            .is_some_and(|id| !id.is_empty() && !id.contains('/'))
    } else {
        false
    };
    if !valid_path {
        return false;
    }
    extract_query_param(query, "wt").is_some_and(|wt| wt.starts_with("wt_") && wt.len() > 16)
}

/// Session + RBAC middleware layered inside `local_lan_auth_middleware`.
///
/// - Strips any client-supplied internal session header.
/// - Reads live `EffectiveWebConfig` (when present) instead of stale boot-time `st.cfg`.
/// - Validates `monarr_session` cookie or Bearer session token via `ControlPlane::seerr_validate_session`.
/// - Attaches `AuthPrincipal` extension for downstream handlers.
/// - Enforces fail-closed `503 Service Unavailable` when `seerr_auth_check` fails with a DB/control error.
/// - Enforces fail-closed `401 Unauthorized` when users exist in DB (or live `auth_token` changed) and no credential/LAN bypass is valid.
/// - Enforces fail-closed `403 Forbidden` when a non-admin session calls an unauthorized route (permitting portal assets and `manager` request moderation).
/// - Authorizes `/media/*` (including admin `monarr_session` cookies) and injects `INTERNAL_SESSION_AUTH_HEADER` for downstream `MediaServerEngine`.
pub(crate) async fn session_rbac_middleware(
    State(st): State<WebAppState>,
    mut req: axum::extract::Request,
    next: Next,
) -> Response {
    req.headers_mut().remove(INTERNAL_SESSION_AUTH_HEADER);

    let eff_cfg_owned = req
        .extensions()
        .get::<EffectiveWebConfig>()
        .map(|c| Arc::clone(&c.0));
    let eff_cfg: &crate::WebConfig = eff_cfg_owned.as_deref().unwrap_or(&st.cfg);

    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let peer_ip = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(sa)| sa.ip());

    let bearer = extract_bearer_token(req.headers());
    let cookie_tok = extract_session_cookie(req.headers());
    let has_configured_token = eff_cfg.auth_token.as_ref().is_some_and(|t| !t.is_empty());
    let matches_admin_token = bearer.as_deref().is_some_and(|tok| {
        eff_cfg.auth_token.as_ref().is_some_and(|expected| {
            !expected.is_empty() && SecretString::new(tok.to_string()) == *expected
        })
    });
    let has_lan_bypass = eff_cfg.auth_bypass_local_lan
        && req
            .headers()
            .get(INTERNAL_LAN_BYPASS_HEADER)
            .and_then(|v| v.to_str().ok())
            == Some(LAN_BYPASS_NONCE.as_str());

    let mut principal: Option<AuthPrincipal> = None;

    if matches_admin_token {
        principal = Some(AuthPrincipal::admin_token());
        if let Ok(hv) = HeaderValue::from_str(&SESSION_AUTH_NONCE) {
            req.headers_mut().insert(INTERNAL_SESSION_AUTH_HEADER, hv);
        }
    } else if let Some(sess_tok) = cookie_tok.as_deref().or(bearer.as_deref()) {
        if let Ok(val) = st.control.seerr_validate_session(sess_tok).await {
            if let Some(p) = parse_principal_from_validation(&val) {
                principal = Some(p);
            }
        }
    }

    let is_public = is_public_unauth_route(&method, &path);
    let is_self_authed = is_self_authed_external_route(eff_cfg, &method, &path);
    let is_compat_key = is_compat_api_key_route(&path);
    let is_media_path = path == "/media" || path.starts_with("/media/");
    let is_livetv_watch_ticket = is_livetv_watch_ticket_request(&method, &path, req.uri().query());

    if principal.is_none() && has_lan_bypass {
        principal = Some(AuthPrincipal::lan_bypass());
        if eff_cfg.auth_token != st.cfg.auth_token || !st.cfg.auth_bypass_local_lan {
            if let Ok(hv) = HeaderValue::from_str(&SESSION_AUTH_NONCE) {
                req.headers_mut().insert(INTERNAL_SESSION_AUTH_HEADER, hv);
            }
        }
    } else if principal.is_none() && !has_configured_token {
        match st.control.seerr_auth_check().await {
            Ok(v) => {
                let has_users = v
                    .get("users_total")
                    .and_then(Value::as_u64)
                    .is_some_and(|n| n > 0)
                    || v.get("setup_required").and_then(Value::as_bool) == Some(false);
                if !has_users {
                    principal = Some(AuthPrincipal::admin_token());
                    if st.cfg.auth_token.as_ref().is_some_and(|t| !t.is_empty()) {
                        if let Ok(hv) = HeaderValue::from_str(&SESSION_AUTH_NONCE) {
                            req.headers_mut().insert(INTERNAL_SESSION_AUTH_HEADER, hv);
                        }
                    }
                } else if consume_valid_ws_ticket(&req, &method, &path) {
                    principal = Some(AuthPrincipal::admin_token());
                    if let Ok(hv) = HeaderValue::from_str(&SESSION_AUTH_NONCE) {
                        req.headers_mut().insert(INTERNAL_SESSION_AUTH_HEADER, hv);
                    }
                } else if !is_public && !is_self_authed && !is_media_path && !is_livetv_watch_ticket
                {
                    return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
                }
            }
            Err(e) if e.is_module_unavailable() => {
                principal = Some(AuthPrincipal::admin_token());
                if st.cfg.auth_token.as_ref().is_some_and(|t| !t.is_empty()) {
                    if let Ok(hv) = HeaderValue::from_str(&SESSION_AUTH_NONCE) {
                        req.headers_mut().insert(INTERNAL_SESSION_AUTH_HEADER, hv);
                    }
                }
            }
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    path = %path,
                    "seerr_auth_check failed; failing closed with 503"
                );
                if !is_public && !is_self_authed && !is_livetv_watch_ticket {
                    return json_err(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "authentication backend unavailable",
                    );
                }
            }
        }
    } else if principal.is_none() && has_configured_token {
        if consume_valid_ws_ticket(&req, &method, &path) {
            principal = Some(AuthPrincipal::admin_token());
            if let Ok(hv) = HeaderValue::from_str(&SESSION_AUTH_NONCE) {
                req.headers_mut().insert(INTERNAL_SESSION_AUTH_HEADER, hv);
            }
        } else if ws_scope_for_request(&method, &path).is_some() {
            let q_tok = extract_query_param(req.uri().query(), "token");
            if check_ws_query_token(eff_cfg, q_tok.as_deref()) {
                principal = Some(AuthPrincipal::admin_token());
                if let Ok(hv) = HeaderValue::from_str(&SESSION_AUTH_NONCE) {
                    req.headers_mut().insert(INTERNAL_SESSION_AUTH_HEADER, hv);
                }
            }
        } else if eff_cfg.auth_token != st.cfg.auth_token
            && !is_public
            && !is_self_authed
            && !is_compat_key
            && !is_media_path
            && !is_livetv_watch_ticket
        {
            return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
        }
    }

    if let Some(ref p) = principal {
        let is_manager = p.role.eq_ignore_ascii_case("manager");
        let allowed = p.is_admin
            || is_portal_allowed_route(&method, &path)
            || (is_manager && is_manager_allowed_route(&method, &path))
            || is_self_authed;
        if !allowed {
            return json_err(
                StatusCode::FORBIDDEN,
                "forbidden: admin role required for this endpoint",
            );
        }
        if p.is_admin {
            if let Ok(hv) = HeaderValue::from_str(&SESSION_AUTH_NONCE) {
                req.headers_mut().insert(INTERNAL_SESSION_AUTH_HEADER, hv);
            }
        }
    }

    if is_media_path {
        let is_direct_loopback = peer_ip
            .is_some_and(|ip| monarr_core::net::canonicalize_ip(ip).is_loopback())
            && !has_proxy_forwarding_header(req.headers());
        let has_admin_principal = principal.as_ref().is_some_and(|p| p.is_admin);
        let has_valid_query_tok = has_configured_token
            && extract_query_param(req.uri().query(), "token")
                .as_deref()
                .is_some_and(|t| check_ws_query_token(eff_cfg, Some(t)));
        if is_direct_loopback || has_admin_principal || has_valid_query_tok {
            if let Ok(hv) = HeaderValue::from_str(&SESSION_AUTH_NONCE) {
                req.headers_mut().insert(INTERNAL_SESSION_AUTH_HEADER, hv);
            }
        } else {
            return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
        }
    }

    req.extensions_mut().insert(principal);
    next.run(req).await
}

pub(crate) fn require_admin_with_cfg(
    cfg: &crate::WebConfig,
    headers: &HeaderMap,
    principal: Option<&AuthPrincipal>,
) -> std::result::Result<(), Response> {
    if let Some(p) = principal {
        if !p.is_admin {
            return Err(json_err(
                StatusCode::FORBIDDEN,
                "forbidden: admin role required",
            ));
        }
        if matches!(p.kind.as_str(), "session" | "admin_token" | "lan_bypass")
            || check_auth(cfg, headers)
        {
            return Ok(());
        }
    } else if cfg.auth_token.is_some() && check_auth(cfg, headers) {
        return Ok(());
    }
    Err(json_err(StatusCode::UNAUTHORIZED, "unauthorized"))
}

pub(crate) fn require_admin(
    st: &WebAppState,
    headers: &HeaderMap,
    principal: Option<&AuthPrincipal>,
) -> std::result::Result<(), Response> {
    require_admin_with_cfg(&st.cfg, headers, principal)
}

pub(crate) fn require_admin_or_manager(
    st: &WebAppState,
    headers: &HeaderMap,
    principal: Option<&AuthPrincipal>,
) -> std::result::Result<(), Response> {
    if let Some(p) = principal {
        if !p.is_admin && !p.role.eq_ignore_ascii_case("manager") {
            return Err(json_err(
                StatusCode::FORBIDDEN,
                "forbidden: admin or manager role required",
            ));
        }
        if matches!(p.kind.as_str(), "session" | "admin_token" | "lan_bypass")
            || check_auth(&st.cfg, headers)
        {
            return Ok(());
        }
    } else if st.cfg.auth_token.is_some() && check_auth(&st.cfg, headers) {
        return Ok(());
    }
    Err(json_err(StatusCode::UNAUTHORIZED, "unauthorized"))
}

pub(crate) fn require_authenticated(
    st: &WebAppState,
    headers: &HeaderMap,
    principal: Option<&AuthPrincipal>,
) -> std::result::Result<(), Response> {
    if let Some(p) = principal {
        if matches!(p.kind.as_str(), "session" | "admin_token" | "lan_bypass")
            || check_auth(&st.cfg, headers)
        {
            return Ok(());
        }
    } else if st.cfg.auth_token.is_some() && check_auth(&st.cfg, headers) {
        return Ok(());
    }
    Err(json_err(StatusCode::UNAUTHORIZED, "unauthorized"))
}

pub fn router() -> Router<WebAppState> {
    Router::new()
        .route("/api/v1/auth/me", get(api_auth_me))
        .route("/api/v1/auth/ws-ticket", post(api_auth_ws_ticket))
        .route("/api/v1/auth/login", post(api_auth_login))
        .route("/api/v1/auth/logout", post(api_auth_logout))
        .route("/api/v1/auth/plex/pin", post(api_auth_plex_pin_create))
        .route("/api/v1/auth/plex/pin/{id}", get(api_auth_plex_pin_check))
        .route(
            "/api/v1/auth/plex/import-friends",
            post(api_auth_plex_import_friends),
        )
        .route(
            "/api/v1/users/import-plex",
            post(api_auth_plex_import_friends),
        )
        .route(
            "/api/v1/auth/users",
            get(api_users_list).post(api_users_create),
        )
        .route("/api/v1/users", get(api_users_list).post(api_users_create))
        .route(
            "/api/v1/auth/users/{id}",
            patch(api_users_update)
                .put(api_users_update)
                .delete(api_users_delete),
        )
        .route(
            "/api/v1/users/{id}",
            patch(api_users_update)
                .put(api_users_update)
                .delete(api_users_delete),
        )
        .route(
            "/api/v1/auth/invites",
            get(api_auth_invites_list).post(api_auth_invites_create),
        )
        .route("/api/v1/auth/invites/{id}", delete(api_auth_invites_delete))
        .route("/api/v1/auth/invite/redeem", post(api_auth_invite_redeem))
        .route("/api/v1/requests/quota", get(api_requests_quota))
        .route("/api/v1/requests/discover", get(api_requests_discover))
        .route(
            "/api/v1/requests/sync-availability",
            post(api_seerr_requests_sync_availability),
        )
        .route(
            "/api/v1/request/sync-availability",
            post(api_seerr_requests_sync_availability),
        )
        .route("/api/v1/discover/genres", get(api_discover_genres))
        .route("/api/v1/discover/search", get(api_discover_search))
        .route("/api/v1/discover/{category}", get(api_discover_category))
        .route("/api/v1/discover/{kind}/{id}", get(api_discover_detail))
        .route(
            "/api/v1/request",
            get(api_seerr_requests_list).post(api_seerr_requests_submit),
        )
        .route("/api/v1/request/{id}", delete(api_seerr_request_delete))
        .route(
            "/api/v1/request/{id}/approve",
            post(api_seerr_request_approve),
        )
        .route(
            "/api/v1/request/{id}/decline",
            post(api_seerr_request_decline),
        )
        .route(
            "/api/v1/issues",
            get(api_issues_list).post(api_issues_report),
        )
        .route("/api/v1/issues/{id}/comments", post(api_issue_comment_add))
        .route("/api/v1/issues/{id}/resolve", post(api_issue_resolve))
        .route("/api/v1/issues/{id}/status", patch(api_issue_status_patch))
        .route(
            "/api/v1/notifications/channels",
            get(api_notif_channels_list).post(api_notif_channel_upsert),
        )
        .route(
            "/api/v1/notifications/channels/{id}",
            put(api_notif_channel_update)
                .patch(api_notif_channel_update)
                .delete(api_notif_channel_delete),
        )
        .route(
            "/api/v1/notifications/channels/{id}/test",
            post(api_notif_channel_test),
        )
        .route(
            "/api/v1/notifications/deliveries",
            get(api_notif_deliveries_list),
        )
        .route(
            "/api/v1/notifications/{id}",
            put(api_notif_channel_update)
                .patch(api_notif_channel_update)
                .delete(api_notif_channel_delete),
        )
}

async fn api_auth_ws_ticket(
    State(st): State<WebAppState>,
    Extension(principal): Extension<Option<AuthPrincipal>>,
    Extension(ws_tickets): Extension<Arc<WsTicketStore>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(resp) = require_admin(&st, &headers, principal.as_ref()) {
        return resp;
    }
    let req_body = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let scope_raw = req_body
        .get("scope")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("events");
    let Some(scope) = WsTicketScope::parse(scope_raw) else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "invalid ws ticket scope: expected 'events' or 'globe'",
        );
    };
    let (ticket, expires_in_secs) = ws_tickets.issue(scope);
    let mut resp = Json(json!({
        "ticket": ticket,
        "scope": scope.as_str(),
        "expires_in_secs": expires_in_secs,
    }))
    .into_response();
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

async fn api_auth_me(
    State(st): State<WebAppState>,
    Extension(principal): Extension<Option<AuthPrincipal>>,
    headers: HeaderMap,
) -> Response {
    if let Some(p) = principal {
        if check_auth(&st.cfg, &headers) || p.kind == "session" {
            let quota = if let Some(ref uid) = p.user_id {
                st.control.seerr_user_quota(uid).await.ok()
            } else {
                None
            };
            return Json(json!({
                "authenticated": true,
                "auth_required": true,
                "kind": p.kind,
                "user_id": p.user_id,
                "username": p.username,
                "role": p.role,
                "is_admin": p.is_admin,
                "movie_quota_limit": p.movie_quota_limit,
                "tv_quota_limit": p.tv_quota_limit,
                "quota": quota,
                "user": p.raw_user,
            }))
            .into_response();
        }
    }
    let auth_check = st.control.seerr_auth_check().await.ok();
    // No principal means the middleware found a configured token or local
    // users and no valid credential: the UI must show the sign-in gate.
    Json(json!({
        "authenticated": false,
        "auth_required": true,
        "setup_required": auth_check
            .as_ref()
            .and_then(|v| v.get("setup_required"))
            .and_then(Value::as_bool)
            .unwrap_or(false),
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
struct LocalLoginBody {
    username: String,
    password: String,
}

/// Resolve the effective client IP from socket `ConnectInfo` and right-to-left
/// `X-Forwarded-For` when `trusted_proxy_hops > 0` on a loopback peer.
/// Maps missing `ConnectInfo` to `0.0.0.0` so auth rate limiting never bypasses.
pub(crate) fn resolve_request_client_ip(
    connect_info: Option<SocketAddr>,
    headers: &HeaderMap,
    trusted_proxy_hops: usize,
) -> IpAddr {
    let xff_values = headers
        .get_all("x-forwarded-for")
        .iter()
        .filter_map(|v| v.to_str().ok());
    monarr_core::net::resolve_client_ip(connect_info, xff_values, trusted_proxy_hops)
        .unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED))
}

fn attach_session_cookie_from_value(
    resp_headers: &mut HeaderMap,
    cfg: &crate::WebConfig,
    req_headers: &HeaderMap,
    peer_ip: Option<IpAddr>,
    val: &Value,
) {
    if let Some(tok) = val.get("token").and_then(Value::as_str) {
        let ttl_secs = u64::from(cfg.session_ttl_days.max(1)) * 86_400;
        let cookie_val = build_session_cookie_header(
            tok,
            ttl_secs,
            is_request_secure_for_cfg(req_headers, cfg, peer_ip),
        );
        if let Ok(hv) = HeaderValue::from_str(&cookie_val) {
            resp_headers.insert(header::SET_COOKIE, hv);
        }
    }
}

async fn api_auth_login(
    State(st): State<WebAppState>,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    ip_limiter: Option<Extension<Arc<AuthIpLimiter>>>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    headers: HeaderMap,
    Json(body): Json<LocalLoginBody>,
) -> Response {
    let eff_cfg = eff_cfg_ext
        .as_ref()
        .map(|Extension(c)| c.0.as_ref())
        .unwrap_or(&st.cfg);
    let raw_sa = connect_info.map(|Extension(ConnectInfo(sa))| sa);
    let peer_ip = resolve_request_client_ip(raw_sa, &headers, eff_cfg.trusted_proxy_hops);
    if !check_auth_ip_rate_limit(ip_limiter.as_ref().map(|Extension(l)| l.as_ref()), peer_ip) {
        return json_err(
            StatusCode::TOO_MANY_REQUESTS,
            "too many authentication attempts; try again later",
        );
    }
    let username = body.username.trim();
    if username.is_empty() || body.password.is_empty() {
        return json_err(
            StatusCode::BAD_REQUEST,
            "username and password are required",
        );
    }
    match st
        .control
        .seerr_authenticate_local(username, &body.password)
        .await
    {
        Ok(v) => {
            let mut resp_headers = HeaderMap::new();
            attach_session_cookie_from_value(
                &mut resp_headers,
                eff_cfg,
                &headers,
                raw_sa.map(|sa| sa.ip()),
                &v,
            );
            (StatusCode::OK, resp_headers, Json(v)).into_response()
        }
        Err(MonarrError::Policy(msg)) => json_err(StatusCode::UNAUTHORIZED, msg),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_auth_logout(
    State(st): State<WebAppState>,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    headers: HeaderMap,
) -> Response {
    let eff_cfg = eff_cfg_ext
        .as_ref()
        .map(|Extension(c)| c.0.as_ref())
        .unwrap_or(&st.cfg);
    let raw_peer_ip = connect_info.map(|Extension(ConnectInfo(sa))| sa.ip());
    let token = extract_session_cookie(&headers).or_else(|| extract_bearer_token(&headers));
    let revoked = if let Some(tok) = token {
        st.control
            .seerr_logout_session(&tok)
            .await
            .ok()
            .and_then(|v| v.get("revoked").and_then(Value::as_bool))
            .unwrap_or(false)
    } else {
        false
    };
    let mut resp_headers = HeaderMap::new();
    let cleared = build_clear_session_cookie_header(is_request_secure_for_cfg(
        &headers,
        eff_cfg,
        raw_peer_ip,
    ));
    if let Ok(hv) = HeaderValue::from_str(&cleared) {
        resp_headers.insert(header::SET_COOKIE, hv);
    }
    (
        StatusCode::OK,
        resp_headers,
        Json(json!({ "ok": true, "revoked": revoked })),
    )
        .into_response()
}

async fn api_auth_plex_pin_create(
    State(st): State<WebAppState>,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    ip_limiter: Option<Extension<Arc<AuthIpLimiter>>>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    headers: HeaderMap,
) -> Response {
    let eff_cfg = eff_cfg_ext
        .as_ref()
        .map(|Extension(c)| c.0.as_ref())
        .unwrap_or(&st.cfg);
    let peer_ip = resolve_request_client_ip(
        connect_info.map(|Extension(ConnectInfo(sa))| sa),
        &headers,
        eff_cfg.trusted_proxy_hops,
    );
    if !check_auth_ip_rate_limit(ip_limiter.as_ref().map(|Extension(l)| l.as_ref()), peer_ip) {
        return json_err(
            StatusCode::TOO_MANY_REQUESTS,
            "too many plex pin requests; try again later",
        );
    }
    json_control_result(st.control.plex_auth_pin_create().await)
}

#[derive(Debug, Default, Deserialize)]
struct PlexPinCheckQuery {
    apply: Option<bool>,
}

#[allow(clippy::too_many_arguments)]
async fn api_auth_plex_pin_check(
    State(st): State<WebAppState>,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    ip_limiter: Option<Extension<Arc<AuthIpLimiter>>>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    Extension(principal): Extension<Option<AuthPrincipal>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<PlexPinCheckQuery>,
) -> Response {
    let eff_cfg = eff_cfg_ext
        .as_ref()
        .map(|Extension(c)| c.0.as_ref())
        .unwrap_or(&st.cfg);
    let raw_sa = connect_info.map(|Extension(ConnectInfo(sa))| sa);
    let peer_ip = resolve_request_client_ip(raw_sa, &headers, eff_cfg.trusted_proxy_hops);
    if !check_auth_ip_rate_limit(ip_limiter.as_ref().map(|Extension(l)| l.as_ref()), peer_ip) {
        return json_err(
            StatusCode::TOO_MANY_REQUESTS,
            "too many plex pin check attempts; try again later",
        );
    }
    let apply_requested = q.apply.unwrap_or(false);
    if apply_requested {
        if let Err(r) = require_admin_with_cfg(eff_cfg, &headers, principal.as_ref()) {
            return r;
        }
    }
    let mut pin_val = match st
        .control
        .plex_auth_pin_check(id, apply_requested, None)
        .await
    {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    let pin_authed = pin_val
        .get("authenticated")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !pin_authed {
        return Json(pin_val).into_response();
    }
    let pin_token_or_id = pin_val
        .get("auth_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| id.to_string());
    if let Some(obj) = pin_val.as_object_mut() {
        obj.remove("auth_token");
    }
    match st
        .control
        .seerr_authenticate_local("__plex_pin__", &pin_token_or_id)
        .await
    {
        Ok(sess_val) => {
            let mut resp_headers = HeaderMap::new();
            attach_session_cookie_from_value(
                &mut resp_headers,
                eff_cfg,
                &headers,
                raw_sa.map(|sa| sa.ip()),
                &sess_val,
            );
            if let Some(obj) = pin_val.as_object_mut() {
                obj.insert("session_authenticated".to_string(), json!(true));
                if let Some(u) = sess_val.get("user").cloned() {
                    obj.insert("user".to_string(), u);
                }
                if let Some(sid) = sess_val.get("session_id").cloned() {
                    obj.insert("session_id".to_string(), sid);
                }
            }
            (StatusCode::OK, resp_headers, Json(pin_val)).into_response()
        }
        Err(e) if e.is_module_unavailable() => Json(pin_val).into_response(),
        Err(MonarrError::Policy(msg)) => json_err(StatusCode::UNAUTHORIZED, msg),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_auth_plex_import_friends(
    State(st): State<WebAppState>,
    Extension(principal): Extension<Option<AuthPrincipal>>,
    headers: HeaderMap,
) -> Response {
    if let Err(r) = require_admin(&st, &headers, principal.as_ref()) {
        return r;
    }
    match st
        .control
        .seerr_create_user(json!({ "__action": "import_plex_friends" }))
        .await
    {
        Ok(v) => {
            let count = v
                .get("imported_count")
                .or_else(|| v.get("friends_imported"))
                .and_then(Value::as_u64)
                .unwrap_or_else(|| {
                    v.get("users")
                        .and_then(Value::as_array)
                        .map_or(0, |a| a.len() as u64)
                });
            Json(json!({ "ok": true, "imported_count": count, "result": v })).into_response()
        }
        Err(e) if e.is_module_unavailable() => match st.control.plex_sync().await {
            Ok(v) => {
                let count = v
                    .get("friends_imported")
                    .or_else(|| v.get("imported_count"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                Json(json!({ "ok": true, "imported_count": count, "sync": v })).into_response()
            }
            Err(e) => monarr_err_response(&e),
        },
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_users_list(
    State(st): State<WebAppState>,
    Extension(principal): Extension<Option<AuthPrincipal>>,
    headers: HeaderMap,
) -> Response {
    if let Err(r) = require_admin(&st, &headers, principal.as_ref()) {
        return r;
    }
    json_control_result(st.control.seerr_list_users().await)
}

async fn api_users_create(
    State(st): State<WebAppState>,
    Extension(principal): Extension<Option<AuthPrincipal>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if let Err(r) = require_admin(&st, &headers, principal.as_ref()) {
        return r;
    }
    match st.control.seerr_create_user(body).await {
        Ok(v) => (StatusCode::CREATED, Json(v)).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_users_update(
    State(st): State<WebAppState>,
    Extension(principal): Extension<Option<AuthPrincipal>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(r) = require_admin(&st, &headers, principal.as_ref()) {
        return r;
    }
    json_control_result(st.control.seerr_update_user(&id, body).await)
}

async fn api_users_delete(
    State(st): State<WebAppState>,
    Extension(principal): Extension<Option<AuthPrincipal>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if let Err(r) = require_admin(&st, &headers, principal.as_ref()) {
        return r;
    }
    json_control_result(st.control.seerr_delete_user(&id).await)
}

async fn api_auth_invites_list(
    State(st): State<WebAppState>,
    Extension(principal): Extension<Option<AuthPrincipal>>,
    headers: HeaderMap,
) -> Response {
    if let Err(r) = require_admin(&st, &headers, principal.as_ref()) {
        return r;
    }
    match st.control.seerr_list_invites().await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_auth_invites_create(
    State(st): State<WebAppState>,
    Extension(principal): Extension<Option<AuthPrincipal>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(r) = require_admin(&st, &headers, principal.as_ref()) {
        return r;
    }
    let mut payload = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    if let Some(obj) = payload.as_object_mut() {
        if !obj.contains_key("assigned_role") {
            if let Some(role) = obj.get("role").cloned() {
                obj.insert("assigned_role".to_string(), role);
            }
        }
        if !obj.contains_key("created_by_label") {
            let label = principal
                .as_ref()
                .map(|p| p.username.clone())
                .unwrap_or_else(|| "admin".to_string());
            obj.insert("created_by_label".to_string(), json!(label));
        }
        if !obj.contains_key("created_by_user_id") {
            if let Some(uid) = principal.as_ref().and_then(|p| p.user_id.clone()) {
                obj.insert("created_by_user_id".to_string(), json!(uid));
            }
        }
    }
    match st.control.seerr_create_invite(payload).await {
        Ok(v) => (StatusCode::CREATED, Json(v)).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_auth_invites_delete(
    State(st): State<WebAppState>,
    Extension(principal): Extension<Option<AuthPrincipal>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if let Err(r) = require_admin(&st, &headers, principal.as_ref()) {
        return r;
    }
    json_control_result(st.control.seerr_delete_invite(&id).await)
}

pub(crate) async fn redeem_invite_with_cookie(
    st: &WebAppState,
    cfg: &crate::WebConfig,
    ip_limiter: Option<&AuthIpLimiter>,
    peer_ip: IpAddr,
    raw_peer_ip: Option<IpAddr>,
    headers: &HeaderMap,
    body: Value,
) -> Response {
    if !check_auth_ip_rate_limit(ip_limiter, peer_ip) {
        return json_err(
            StatusCode::TOO_MANY_REQUESTS,
            "too many invite attempts; try again later",
        );
    }
    match st.control.seerr_redeem_invite(body).await {
        Ok(v) => {
            let mut resp_headers = HeaderMap::new();
            attach_session_cookie_from_value(&mut resp_headers, cfg, headers, raw_peer_ip, &v);
            (StatusCode::OK, resp_headers, Json(v)).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_auth_invite_redeem(
    State(st): State<WebAppState>,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    ip_limiter: Option<Extension<Arc<AuthIpLimiter>>>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let eff_cfg = eff_cfg_ext
        .as_ref()
        .map(|Extension(c)| c.0.as_ref())
        .unwrap_or(&st.cfg);
    let raw_sa = connect_info.map(|Extension(ConnectInfo(sa))| sa);
    let peer_ip = resolve_request_client_ip(raw_sa, &headers, eff_cfg.trusted_proxy_hops);
    redeem_invite_with_cookie(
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

async fn api_requests_quota(
    State(st): State<WebAppState>,
    Extension(principal): Extension<Option<AuthPrincipal>>,
    headers: HeaderMap,
) -> Response {
    if let Err(r) = require_authenticated(&st, &headers, principal.as_ref()) {
        return r;
    }
    if let Some(uid) = principal.as_ref().and_then(|p| p.user_id.as_deref()) {
        match st.control.seerr_user_quota(uid).await {
            Ok(v) => return Json(v).into_response(),
            Err(e) if e.is_module_unavailable() => {}
            Err(e) => return monarr_err_response(&e),
        }
    }
    Json(json!({
        "movie_used": 0,
        "movie_limit": Value::Null,
        "tv_used": 0,
        "tv_limit": Value::Null,
        "unlimited": true,
    }))
    .into_response()
}

#[derive(Debug, Default, Deserialize)]
struct DiscoverQuery {
    q: Option<String>,
    kind: Option<String>,
    genre: Option<String>,
    year: Option<i32>,
    page: Option<u32>,
    sort: Option<String>,
}

fn item_matches_genre(item: &Value, genre_filter: &str) -> bool {
    let target = genre_filter.trim().to_ascii_lowercase();
    if target.is_empty() {
        return true;
    }
    if let Some(genres) = item.get("genres").and_then(Value::as_array) {
        if genres.iter().any(|g| {
            g.as_str().is_some_and(|s| s.to_ascii_lowercase() == target)
                || g.get("name")
                    .and_then(Value::as_str)
                    .is_some_and(|s| s.to_ascii_lowercase() == target)
                || g.get("id")
                    .and_then(Value::as_u64)
                    .is_some_and(|n| n.to_string() == target)
        }) {
            return true;
        }
    }
    if let Some(gids) = item.get("genre_ids").and_then(Value::as_array) {
        if gids
            .iter()
            .any(|g| g.as_u64().is_some_and(|n| n.to_string() == target))
        {
            return true;
        }
    }
    false
}

fn item_year(item: &Value) -> Option<i32> {
    item.get("year")
        .and_then(Value::as_i64)
        .and_then(|y| i32::try_from(y).ok())
        .or_else(|| {
            item.get("release_date")
                .or_else(|| item.get("first_air_date"))
                .and_then(Value::as_str)
                .and_then(|s| s.get(..4))
                .and_then(|y| y.parse::<i32>().ok())
        })
}

fn extract_ext_ids(item: &Value) -> (Option<u64>, Option<u64>, Option<String>) {
    let tmdb = item
        .get("tmdb_id")
        .or_else(|| item.get("tmdbId"))
        .or_else(|| item.pointer("/external_ids/tmdb"))
        .and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        });
    let tvdb = item
        .get("tvdb_id")
        .or_else(|| item.get("tvdbId"))
        .or_else(|| item.pointer("/external_ids/tvdb"))
        .and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        });
    let imdb = item
        .get("imdb_id")
        .or_else(|| item.get("imdbId"))
        .or_else(|| item.pointer("/external_ids/imdb"))
        .and_then(Value::as_str)
        .map(str::to_ascii_lowercase);
    (tmdb, tvdb, imdb)
}

async fn enrich_discover_value(
    st: &WebAppState,
    mut val: Value,
    q: &DiscoverQuery,
    apply_filter_sort_page: bool,
) -> Value {
    let (lib_res, req_res, plex_res) = tokio::join!(
        st.control.list_library(None),
        st.control.list_requests(),
        st.control.plex_library_enrichment(),
    );
    let lib_items = lib_res.unwrap_or_default();
    let req_items: Vec<Value> = match req_res {
        Ok(Value::Array(arr)) => arr,
        Ok(v) => v
            .get("requests")
            .or_else(|| v.get("items"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        Err(_) => Vec::new(),
    };
    let plex_items: Vec<Value> = match plex_res {
        Ok(v) => v
            .get("items")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        Err(_) => Vec::new(),
    };

    let enrich_one = |item: &mut Value| {
        let Some(obj) = item.as_object_mut() else {
            return;
        };
        let obj_val = Value::Object(obj.clone());
        let (tmdb, tvdb, imdb) = extract_ext_ids(&obj_val);
        let title_lc = obj_val
            .get("title")
            .or_else(|| obj_val.get("name"))
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .unwrap_or_default();
        let yr = item_year(&obj_val);

        let matched_lib = lib_items.iter().find(|c| {
            let (ctmdb, ctvdb, cimdb) = extract_ext_ids(&c.metadata_json);
            (tmdb.is_some() && tmdb == ctmdb)
                || (tvdb.is_some() && tvdb == ctvdb)
                || (imdb.is_some() && imdb == cimdb)
                || (!title_lc.is_empty()
                    && c.title.trim().to_ascii_lowercase() == title_lc
                    && (yr.is_none() || c.year.is_none() || yr == c.year.map(i32::from)))
        });
        let in_library = matched_lib.is_some();

        let available_on_plex = plex_items.iter().any(|p| {
            let (ptmdb, ptvdb, pimdb) = extract_ext_ids(p);
            (tmdb.is_some() && tmdb == ptmdb)
                || (tvdb.is_some() && tvdb == ptvdb)
                || (imdb.is_some() && imdb == pimdb)
                || (!title_lc.is_empty()
                    && p.get("title")
                        .and_then(Value::as_str)
                        .is_some_and(|t| t.trim().to_ascii_lowercase() == title_lc))
        });

        let tmdb_str = tmdb.map(|id| id.to_string());
        let tvdb_str = tvdb.map(|id| id.to_string());
        let matched_req = req_items.iter().find(|r| {
            let (rtmdb, rtvdb, rimdb) = extract_ext_ids(r);
            let rext = r.get("external_id").and_then(Value::as_str);
            (tmdb.is_some() && (tmdb == rtmdb || (rext.is_some() && rext == tmdb_str.as_deref())))
                || (tvdb.is_some()
                    && (tvdb == rtvdb || (rext.is_some() && rext == tvdb_str.as_deref())))
                || (imdb.is_some() && imdb == rimdb)
                || (!title_lc.is_empty()
                    && r.get("title")
                        .and_then(Value::as_str)
                        .is_some_and(|t| t.trim().to_ascii_lowercase() == title_lc))
        });

        let req_status = matched_req
            .and_then(|r| r.get("status").and_then(Value::as_str))
            .map(ToOwned::to_owned);
        let req_media_status = matched_req
            .and_then(|r| r.get("media_status").and_then(Value::as_str))
            .filter(|s| matches!(*s, "available" | "partially_available"));
        let req_id = matched_req
            .and_then(|r| r.get("id").and_then(Value::as_str))
            .map(ToOwned::to_owned);
        let existing_avail = obj_val
            .get("availability_status")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "unknown");
        let availability_status = if let Some(av) = existing_avail {
            if av == "not_requested" {
                if in_library || available_on_plex {
                    "available"
                } else if let Some(ms) = req_media_status {
                    ms
                } else if let Some(ref rs) = req_status {
                    rs.as_str()
                } else {
                    "not_requested"
                }
            } else {
                av
            }
        } else if in_library || available_on_plex {
            "available"
        } else if let Some(ms) = req_media_status {
            ms
        } else if let Some(ref rs) = req_status {
            rs.as_str()
        } else {
            "not_requested"
        }
        .to_string();

        obj.entry("in_library".to_string())
            .or_insert_with(|| json!(in_library));
        if let Some(cat) = matched_lib {
            obj.entry("catalog_item_id".to_string())
                .or_insert_with(|| json!(cat.id));
        }
        obj.entry("available_on_plex".to_string())
            .or_insert_with(|| json!(available_on_plex));
        if obj.get("request_status").is_none_or(Value::is_null) && req_status.is_some() {
            obj.insert("request_status".to_string(), json!(req_status));
        }
        if obj.get("request_id").is_none_or(Value::is_null) && req_id.is_some() {
            obj.insert("request_id".to_string(), json!(req_id));
        }
        obj.insert(
            "availability_status".to_string(),
            json!(availability_status),
        );
        if availability_status != "not_requested" {
            obj.insert("monarr_status".to_string(), json!(availability_status));
            obj.insert("availability".to_string(), json!(availability_status));
        }
    };

    let list_key = if val.get("results").and_then(Value::as_array).is_some() {
        Some("results")
    } else if val.get("items").and_then(Value::as_array).is_some() {
        Some("items")
    } else if val
        .get("recommendations")
        .and_then(Value::as_array)
        .is_some()
    {
        Some("recommendations")
    } else {
        None
    };

    if let Some(key) = list_key {
        if let Some(mut arr) = val.get(key).and_then(Value::as_array).cloned() {
            if apply_filter_sort_page {
                if let Some(genre) = q.genre.as_deref().filter(|s| !s.trim().is_empty()) {
                    arr.retain(|it| item_matches_genre(it, genre));
                }
                if let Some(year) = q.year {
                    arr.retain(|it| item_year(it) == Some(year));
                }
                if let Some(ref sort) = q.sort.as_deref().map(|s| s.trim().to_ascii_lowercase()) {
                    match sort.as_str() {
                        "title" | "title_asc" => arr.sort_by(|a, b| {
                            let ta = a.get("title").and_then(Value::as_str).unwrap_or("");
                            let tb = b.get("title").and_then(Value::as_str).unwrap_or("");
                            ta.to_ascii_lowercase().cmp(&tb.to_ascii_lowercase())
                        }),
                        "year" | "release_date" | "newest" => arr.sort_by(|a, b| {
                            item_year(b).unwrap_or(0).cmp(&item_year(a).unwrap_or(0))
                        }),
                        "rating" | "vote_average" => arr.sort_by(|a, b| {
                            let ra = a.get("vote_average").and_then(Value::as_f64).unwrap_or(0.0);
                            let rb = b.get("vote_average").and_then(Value::as_f64).unwrap_or(0.0);
                            rb.partial_cmp(&ra).unwrap_or(std::cmp::Ordering::Equal)
                        }),
                        _ => {}
                    }
                }
            }
            for item in &mut arr {
                enrich_one(item);
            }
            let total = arr.len();
            let page = q.page.unwrap_or(1).max(1);
            let page_size = 20usize;
            if apply_filter_sort_page && q.page.is_some() {
                let skip = (page as usize - 1) * page_size;
                arr = arr.into_iter().skip(skip).take(page_size).collect();
            }
            if let Some(obj) = val.as_object_mut() {
                obj.insert(key.to_string(), Value::Array(arr));
                obj.entry("page".to_string()).or_insert_with(|| json!(page));
                obj.entry("total_results".to_string())
                    .or_insert_with(|| json!(total));
            }
        }
    } else if val.is_object() {
        enrich_one(&mut val);
    }
    val
}

async fn api_discover_genres(
    State(st): State<WebAppState>,
    Extension(principal): Extension<Option<AuthPrincipal>>,
    headers: HeaderMap,
    Query(q): Query<DiscoverQuery>,
) -> Response {
    if let Err(r) = require_authenticated(&st, &headers, principal.as_ref()) {
        return r;
    }
    let kind = match q.kind.as_deref().and_then(MediaKind::parse) {
        Some(MediaKind::Tv) => "tv",
        _ => "movie",
    };
    if let Ok(v) = st.control.metadata_lookup("genres", kind, None).await {
        if v.get("genres")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty())
        {
            return Json(v).into_response();
        }
    }
    let movie_genres = json!([
        {"id": 28, "name": "Action"},
        {"id": 12, "name": "Adventure"},
        {"id": 16, "name": "Animation"},
        {"id": 35, "name": "Comedy"},
        {"id": 80, "name": "Crime"},
        {"id": 99, "name": "Documentary"},
        {"id": 18, "name": "Drama"},
        {"id": 10751, "name": "Family"},
        {"id": 14, "name": "Fantasy"},
        {"id": 36, "name": "History"},
        {"id": 27, "name": "Horror"},
        {"id": 10402, "name": "Music"},
        {"id": 9648, "name": "Mystery"},
        {"id": 10749, "name": "Romance"},
        {"id": 878, "name": "Science Fiction"},
        {"id": 53, "name": "Thriller"},
        {"id": 10752, "name": "War"},
        {"id": 37, "name": "Western"}
    ]);
    let tv_genres = json!([
        {"id": 10759, "name": "Action & Adventure"},
        {"id": 16, "name": "Animation"},
        {"id": 35, "name": "Comedy"},
        {"id": 80, "name": "Crime"},
        {"id": 99, "name": "Documentary"},
        {"id": 18, "name": "Drama"},
        {"id": 10751, "name": "Family"},
        {"id": 10762, "name": "Kids"},
        {"id": 9648, "name": "Mystery"},
        {"id": 10763, "name": "News"},
        {"id": 10764, "name": "Reality"},
        {"id": 10765, "name": "Sci-Fi & Fantasy"},
        {"id": 10766, "name": "Soap"},
        {"id": 10767, "name": "Talk"},
        {"id": 10768, "name": "War & Politics"},
        {"id": 37, "name": "Western"}
    ]);
    let genres = if kind == "tv" {
        tv_genres.clone()
    } else {
        movie_genres.clone()
    };
    Json(json!({
        "kind": kind,
        "genres": genres,
        "movie": movie_genres,
        "tv": tv_genres,
    }))
    .into_response()
}

async fn try_seerr_discover(st: &WebAppState, payload: Value) -> Option<Value> {
    let v = st
        .control
        .submit_request(json!({ "__discover": payload }))
        .await
        .ok()?;
    if v.get("results")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty())
    {
        Some(v)
    } else {
        None
    }
}

async fn api_requests_discover(
    State(st): State<WebAppState>,
    Extension(principal): Extension<Option<AuthPrincipal>>,
    headers: HeaderMap,
    Query(q): Query<DiscoverQuery>,
) -> Response {
    if let Err(r) = require_authenticated(&st, &headers, principal.as_ref()) {
        return r;
    }
    if let Some(query) = q.q.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let kind = match q.kind.as_deref().and_then(MediaKind::parse) {
            Some(MediaKind::Tv) => "tv",
            _ => "movie",
        };
        return match st.control.metadata_lookup(kind, query, q.year).await {
            Ok(v) => Json(enrich_discover_value(&st, v, &q, true).await).into_response(),
            Err(e) => monarr_err_response(&e),
        };
    }
    if q.genre.is_some()
        || q.year.is_some()
        || q.page.is_some()
        || q.sort.is_some()
        || q.kind.is_some()
    {
        let payload = json!({
            "mode": "discover",
            "kind": q.kind.as_deref().unwrap_or("movie"),
            "genre": q.genre,
            "year": q.year,
            "page": q.page.unwrap_or(1),
            "sort": q.sort,
        });
        if let Some(v) = try_seerr_discover(&st, payload).await {
            return Json(enrich_discover_value(&st, v, &q, false).await).into_response();
        }
    }
    match st.control.movie_discover_recommendations().await {
        Ok(v) => Json(enrich_discover_value(&st, v, &q, true).await).into_response(),
        Err(e) if e.is_module_unavailable() => {
            match st.control.horizon_recent(json!({ "limit": 30 })).await {
                Ok(v) => Json(enrich_discover_value(&st, v, &q, true).await).into_response(),
                Err(e) => monarr_err_response(&e),
            }
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_discover_search(
    State(st): State<WebAppState>,
    Extension(principal): Extension<Option<AuthPrincipal>>,
    headers: HeaderMap,
    Query(q): Query<DiscoverQuery>,
) -> Response {
    api_requests_discover(State(st), Extension(principal), headers, Query(q)).await
}

async fn api_discover_category(
    State(st): State<WebAppState>,
    Extension(principal): Extension<Option<AuthPrincipal>>,
    headers: HeaderMap,
    AxumPath(category): AxumPath<String>,
    Query(q): Query<DiscoverQuery>,
) -> Response {
    if let Err(r) = require_authenticated(&st, &headers, principal.as_ref()) {
        return r;
    }
    let cat = category.trim().to_ascii_lowercase();
    let has_filters = q.genre.is_some() || q.year.is_some() || q.sort.is_some();
    let discover_payload = match cat.as_str() {
        "trending" if !has_filters => Some(json!({
            "mode": "trending_all",
            "kind": q.kind.as_deref().unwrap_or("movie"),
            "page": q.page.unwrap_or(1),
        })),
        "trending" | "popular" | "movies" => Some(json!({
            "mode": "discover",
            "kind": q.kind.as_deref().unwrap_or("movie"),
            "genre": q.genre,
            "year": q.year,
            "page": q.page.unwrap_or(1),
            "sort": q.sort,
        })),
        "tv" => Some(json!({
            "mode": "discover",
            "kind": "tv",
            "genre": q.genre,
            "year": q.year,
            "page": q.page.unwrap_or(1),
            "sort": q.sort,
        })),
        "upcoming" => Some(json!({
            "mode": if q.kind.as_deref().is_some_and(|k| k.eq_ignore_ascii_case("tv")) {
                "upcoming_tv"
            } else {
                "upcoming_movies"
            },
            "kind": q.kind.as_deref().unwrap_or("movie"),
            "page": q.page.unwrap_or(1),
        })),
        _ => None,
    };
    if let Some(payload) = discover_payload {
        if let Some(v) = try_seerr_discover(&st, payload).await {
            return Json(enrich_discover_value(&st, v, &q, false).await).into_response();
        }
    }
    let res = match cat.as_str() {
        "trending" | "popular" | "movies" => {
            match st.control.movie_discover_recommendations().await {
                Ok(v) => Ok(v),
                Err(e) if e.is_module_unavailable() => {
                    st.control.horizon_recent(json!({ "limit": 30 })).await
                }
                Err(e) => Err(e),
            }
        }
        "upcoming" => st.control.horizon_premieres(json!({ "limit": 30 })).await,
        "tv" => {
            st.control
                .horizon_recent(json!({ "kind": "tv", "limit": 30 }))
                .await
        }
        _ => {
            return api_requests_discover(State(st), Extension(principal), headers, Query(q)).await
        }
    };
    match res {
        Ok(v) => Json(enrich_discover_value(&st, v, &q, true).await).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_discover_detail(
    State(st): State<WebAppState>,
    Extension(principal): Extension<Option<AuthPrincipal>>,
    headers: HeaderMap,
    AxumPath((kind_raw, id)): AxumPath<(String, String)>,
) -> Response {
    if let Err(r) = require_authenticated(&st, &headers, principal.as_ref()) {
        return r;
    }
    if MediaKind::parse(&kind_raw).is_none() {
        return json_err(
            StatusCode::BAD_REQUEST,
            format!("invalid media kind '{kind_raw}'"),
        );
    }
    let kind = kind_raw.trim().to_ascii_lowercase();
    let trimmed_id = id.trim();
    if trimmed_id.is_empty() {
        return json_err(StatusCode::BAD_REQUEST, "missing discover item id");
    }
    match st.control.discover_detail(&kind, trimmed_id).await {
        Ok(v) => Json(enrich_discover_value(&st, v, &DiscoverQuery::default(), false).await)
            .into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn submit_request_normalized(
    st: &WebAppState,
    principal: Option<&AuthPrincipal>,
    mut body: Value,
) -> Response {
    if let Some(obj) = body.as_object_mut() {
        // The rich (per-user) request payload only knows `kind`; accept the
        // `media_kind` / `media_type` spellings the anonymous path and the
        // discover feed already use so both routes take the same body.
        if !obj.contains_key("kind") {
            if let Some(kind) = obj
                .get("media_kind")
                .or_else(|| obj.get("media_type"))
                .cloned()
            {
                obj.insert("kind".to_string(), kind);
            }
        }
        if !obj.contains_key("season_numbers") {
            if let Some(seasons) = obj.get("seasons").cloned() {
                obj.insert("season_numbers".to_string(), seasons);
            }
        }
        if let Some(uid) = principal.and_then(|p| p.user_id.as_deref()) {
            obj.insert("user_id".to_string(), json!(uid));
        }
    }
    let has_user_id = body
        .get("user_id")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty());
    if has_user_id {
        match st.control.seerr_submit_rich_request(body.clone()).await {
            Ok(v) => return (StatusCode::CREATED, Json(v)).into_response(),
            Err(e) if e.is_module_unavailable() => {}
            Err(e) => return monarr_err_response(&e),
        }
    }
    match st.control.submit_request(body).await {
        Ok(v) => (StatusCode::CREATED, Json(v)).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn approve_request_normalized(
    st: &WebAppState,
    id: &str,
    opts: Value,
) -> Response {
    match st.control.seerr_approve_request_rich(id, opts).await {
        Ok(v) => Json(v).into_response(),
        Err(e) if e.is_module_unavailable() => {
            json_control_result(st.control.approve_request(id).await)
        }
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn decline_request_normalized(
    st: &WebAppState,
    id: &str,
    body: Bytes,
) -> Response {
    let payload = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let reason = payload
        .get("reason")
        .or_else(|| payload.get("decline_reason"))
        .or_else(|| payload.get("note"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(reason_str) = reason {
        match st
            .control
            .submit_request(json!({
                "__action": "decline_request",
                "request_id": id,
                "reason": reason_str,
            }))
            .await
        {
            Ok(v) => return Json(v).into_response(),
            Err(e) if e.is_module_unavailable() || matches!(e, MonarrError::Parse(_)) => {}
            Err(e) => return monarr_err_response(&e),
        }
    }
    json_control_result(st.control.decline_request(id).await)
}

fn is_request_owned_by_principal(req_item: &Value, p: &AuthPrincipal) -> bool {
    let owner_uid = req_item
        .get("user_id")
        .or_else(|| req_item.get("requested_by_user_id"))
        .and_then(Value::as_str);
    let owner_name = req_item.get("requested_by").and_then(Value::as_str);
    match (owner_uid, p.user_id.as_deref()) {
        (Some(ouid), Some(puid)) => ouid == puid,
        _ => owner_name.is_some_and(|oname| oname == p.username),
    }
}

fn request_id_matches(req_item: &Value, target_id: &str) -> bool {
    let Some(id_val) = req_item.get("id") else {
        return false;
    };
    if id_val.as_str() == Some(target_id) {
        return true;
    }
    if let Some(n) = id_val.as_i64() {
        return n.to_string() == target_id;
    }
    if let Some(n) = id_val.as_u64() {
        return n.to_string() == target_id;
    }
    false
}

fn redact_other_user_request_entry(item: &mut Value) {
    let Some(obj) = item.as_object_mut() else {
        return;
    };
    for key in [
        "user_id",
        "requested_by_user_id",
        "requester_id",
        "owner_id",
        "email",
        "user_email",
        "requested_by_email",
        "requester_email",
        "plex_email",
        "plex_id",
    ] {
        obj.remove(key);
    }
    if let Some(rb) = obj.get("requested_by").and_then(Value::as_str) {
        if rb.contains('@') {
            obj.insert("requested_by".to_string(), json!("member"));
        }
    }
    for nested_key in ["user", "requestedBy", "requested_by_user"] {
        if let Some(nested) = obj.get_mut(nested_key).and_then(Value::as_object_mut) {
            for pii_key in [
                "id",
                "user_id",
                "email",
                "user_email",
                "plex_email",
                "plex_id",
            ] {
                nested.remove(pii_key);
            }
        }
    }
}

/// Redact other users' email addresses and internal user IDs from the shared
/// Overseerr-style `/api/v1/request{,s}` feed for non-admin, non-manager requesters.
pub(crate) fn redact_requests_feed_for_principal(
    val: &mut Value,
    principal: Option<&AuthPrincipal>,
) {
    let Some(p) = principal else {
        return;
    };
    if p.is_admin || p.role.eq_ignore_ascii_case("manager") {
        return;
    }
    let scrub_slice = |arr: &mut [Value]| {
        for item in arr {
            if !is_request_owned_by_principal(item, p) {
                redact_other_user_request_entry(item);
            }
        }
    };
    match val {
        Value::Array(arr) => scrub_slice(arr),
        Value::Object(map) => {
            if let Some(Value::Array(arr)) = map.get_mut("requests") {
                scrub_slice(arr);
            }
            if let Some(Value::Array(arr)) = map.get_mut("items") {
                scrub_slice(arr);
            }
        }
        _ => {}
    }
}

pub(crate) async fn delete_request_normalized(
    st: &WebAppState,
    principal: Option<&AuthPrincipal>,
    id: &str,
) -> Response {
    if let Some(p) = principal {
        if !p.is_admin && !p.role.eq_ignore_ascii_case("manager") {
            let v = match st.control.list_requests().await {
                Ok(v) => v,
                Err(e) => return monarr_err_response(&e),
            };
            let items: Vec<Value> = match v {
                Value::Array(arr) => arr,
                other => other
                    .get("requests")
                    .or_else(|| other.get("items"))
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default(),
            };
            let Some(req_item) = items.iter().find(|r| request_id_matches(r, id)) else {
                return json_err(StatusCode::NOT_FOUND, "request not found");
            };
            if !is_request_owned_by_principal(req_item, p) {
                return json_err(
                    StatusCode::FORBIDDEN,
                    "forbidden: cannot delete another user's request",
                );
            }
            let status = req_item
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("pending")
                .to_ascii_lowercase();
            if status != "pending" {
                return json_err(
                    StatusCode::FORBIDDEN,
                    "forbidden: only pending requests can be deleted by requester",
                );
            }
        }
    }
    json_control_result(st.control.delete_request(id).await)
}

async fn api_seerr_requests_list(
    State(st): State<WebAppState>,
    Extension(principal): Extension<Option<AuthPrincipal>>,
    headers: HeaderMap,
) -> Response {
    if let Err(r) = require_authenticated(&st, &headers, principal.as_ref()) {
        return r;
    }
    match st.control.list_requests().await {
        Ok(mut v) => {
            redact_requests_feed_for_principal(&mut v, principal.as_ref());
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_seerr_requests_submit(
    State(st): State<WebAppState>,
    Extension(principal): Extension<Option<AuthPrincipal>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if let Err(r) = require_authenticated(&st, &headers, principal.as_ref()) {
        return r;
    }
    submit_request_normalized(&st, principal.as_ref(), body).await
}

async fn api_seerr_request_approve(
    State(st): State<WebAppState>,
    Extension(principal): Extension<Option<AuthPrincipal>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    body: Bytes,
) -> Response {
    if let Err(r) = require_admin_or_manager(&st, &headers, principal.as_ref()) {
        return r;
    }
    let opts = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    approve_request_normalized(&st, &id, opts).await
}

async fn api_seerr_request_decline(
    State(st): State<WebAppState>,
    Extension(principal): Extension<Option<AuthPrincipal>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    body: Bytes,
) -> Response {
    if let Err(r) = require_admin_or_manager(&st, &headers, principal.as_ref()) {
        return r;
    }
    decline_request_normalized(&st, &id, body).await
}

async fn api_seerr_request_delete(
    State(st): State<WebAppState>,
    Extension(principal): Extension<Option<AuthPrincipal>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if let Err(r) = require_authenticated(&st, &headers, principal.as_ref()) {
        return r;
    }
    delete_request_normalized(&st, principal.as_ref(), &id).await
}

async fn api_seerr_requests_sync_availability(
    State(st): State<WebAppState>,
    Extension(principal): Extension<Option<AuthPrincipal>>,
    headers: HeaderMap,
) -> Response {
    if let Err(r) = require_admin(&st, &headers, principal.as_ref()) {
        return r;
    }
    match st
        .control
        .submit_request(json!({ "__action": "sync_availability" }))
        .await
    {
        Ok(v) => Json(v).into_response(),
        Err(e) if e.is_module_unavailable() || matches!(e, MonarrError::Parse(_)) => {
            let plex = st.control.plex_sync().await.ok();
            let reqs = st.control.list_requests().await.ok();
            Json(json!({
                "ok": true,
                "synced": true,
                "plex": plex,
                "requests": reqs,
            }))
            .into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

#[derive(Debug, Default, Deserialize)]
struct IssuesFilterQuery {
    status: Option<String>,
    issue_type: Option<String>,
    limit: Option<usize>,
}

async fn api_issues_list(
    State(st): State<WebAppState>,
    Extension(principal): Extension<Option<AuthPrincipal>>,
    headers: HeaderMap,
    Query(q): Query<IssuesFilterQuery>,
) -> Response {
    if let Err(r) = require_authenticated(&st, &headers, principal.as_ref()) {
        return r;
    }
    let filter = json!({
        "status": q.status,
        "issue_type": q.issue_type,
        "limit": q.limit.unwrap_or(100),
    });
    json_control_result(st.control.seerr_list_issues(filter).await)
}

async fn api_issues_report(
    State(st): State<WebAppState>,
    Extension(principal): Extension<Option<AuthPrincipal>>,
    headers: HeaderMap,
    Json(mut body): Json<Value>,
) -> Response {
    if let Err(r) = require_authenticated(&st, &headers, principal.as_ref()) {
        return r;
    }
    if let Some(obj) = body.as_object_mut() {
        if !obj.contains_key("issue_type") {
            // Overseerr-style clients send `issueType`/`type`; some send the
            // issue category in `kind`. The portal form sends none of them.
            let from_kind = obj
                .get("kind")
                .and_then(Value::as_str)
                .filter(|k| matches!(*k, "video" | "audio" | "subtitle" | "other"))
                .map(str::to_string);
            if from_kind.is_some() {
                obj.remove("kind");
            }
            let issue_type = obj
                .get("issueType")
                .or_else(|| obj.get("type"))
                .and_then(Value::as_str)
                .map(str::to_string)
                .or(from_kind)
                .unwrap_or_else(|| "other".to_string());
            obj.insert("issue_type".to_string(), json!(issue_type));
        }
        if !obj.contains_key("kind") {
            let kind = obj
                .get("media_kind")
                .cloned()
                .unwrap_or_else(|| json!("movie"));
            obj.insert("kind".to_string(), kind);
        }
        if !obj.contains_key("season_number") {
            if let Some(s) = obj.get("season").cloned() {
                obj.insert("season_number".to_string(), s);
            }
        }
        if !obj.contains_key("episode_number") {
            if let Some(ep) = obj.get("episode").cloned() {
                obj.insert("episode_number".to_string(), ep);
            }
        }
        if !obj.contains_key("message") {
            let msg = obj
                .get("description")
                .cloned()
                .unwrap_or_else(|| json!("Issue reported"));
            obj.insert("message".to_string(), msg);
        }
        if !obj.contains_key("title") {
            let title = obj
                .get("catalog_item_id")
                .cloned()
                .unwrap_or_else(|| json!("Media Issue"));
            obj.insert("title".to_string(), title);
        }
        if !obj.contains_key("reported_by_name") {
            let name = principal
                .as_ref()
                .map(|p| p.username.clone())
                .unwrap_or_else(|| "admin".to_string());
            obj.insert("reported_by_name".to_string(), json!(name));
        }
        if !obj.contains_key("reported_by_user_id") {
            if let Some(uid) = principal.as_ref().and_then(|p| p.user_id.clone()) {
                obj.insert("reported_by_user_id".to_string(), json!(uid));
            }
        }
    }
    match st.control.seerr_report_issue(body).await {
        Ok(v) => (StatusCode::CREATED, Json(v)).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_issue_comment_add(
    State(st): State<WebAppState>,
    Extension(principal): Extension<Option<AuthPrincipal>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Json(mut body): Json<Value>,
) -> Response {
    if let Err(r) = require_authenticated(&st, &headers, principal.as_ref()) {
        return r;
    }
    if let Some(obj) = body.as_object_mut() {
        if !obj.contains_key("body") {
            if let Some(msg) = obj.get("message").or_else(|| obj.get("text")).cloned() {
                obj.insert("body".to_string(), msg);
            }
        }
        if !obj.contains_key("author_name") {
            let author = principal
                .as_ref()
                .map(|p| p.username.clone())
                .unwrap_or_else(|| "user".to_string());
            obj.insert("author_name".to_string(), json!(author));
        }
        if !obj.contains_key("user_id") {
            if let Some(uid) = principal.as_ref().and_then(|p| p.user_id.clone()) {
                obj.insert("user_id".to_string(), json!(uid));
            }
        }
    }
    json_control_result(st.control.seerr_add_issue_comment(&id, body).await)
}

async fn api_issue_resolve(
    State(st): State<WebAppState>,
    Extension(principal): Extension<Option<AuthPrincipal>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    body: Bytes,
) -> Response {
    if let Err(r) = require_admin(&st, &headers, principal.as_ref()) {
        return r;
    }
    let payload = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let resolved_by = payload
        .get("resolved_by")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .or_else(|| principal.map(|p| p.username))
        .unwrap_or_else(|| "admin".to_string());
    json_control_result(st.control.seerr_resolve_issue(&id, &resolved_by).await)
}

async fn api_issue_status_patch(
    State(st): State<WebAppState>,
    Extension(principal): Extension<Option<AuthPrincipal>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    body: Bytes,
) -> Response {
    api_issue_resolve(State(st), Extension(principal), headers, AxumPath(id), body).await
}

fn normalize_notification_channel_payload(body: &mut Value, id_override: Option<&str>) {
    let Some(obj) = body.as_object_mut() else {
        return;
    };
    if let Some(id) = id_override {
        obj.insert("id".to_string(), json!(id));
    }
    if !obj.contains_key("kind") {
        if let Some(ct) = obj.get("channel_type").cloned() {
            obj.insert("kind".to_string(), ct);
        }
    }
    if !obj.contains_key("target") {
        if let Some(target) = obj.get("webhook_url").or_else(|| obj.get("url")).cloned() {
            obj.insert("target".to_string(), target);
        }
    }
}

async fn api_notif_channels_list(
    State(st): State<WebAppState>,
    Extension(principal): Extension<Option<AuthPrincipal>>,
    headers: HeaderMap,
) -> Response {
    if let Err(r) = require_admin(&st, &headers, principal.as_ref()) {
        return r;
    }
    json_control_result(st.control.notification_list_channels().await)
}

pub(crate) async fn notif_channel_upsert_normalized(
    st: &WebAppState,
    mut body: Value,
    id_override: Option<&str>,
) -> Response {
    normalize_notification_channel_payload(&mut body, id_override);
    json_control_result(st.control.notification_upsert_channel(body).await)
}

pub(crate) async fn api_notif_channel_upsert(
    State(st): State<WebAppState>,
    Extension(principal): Extension<Option<AuthPrincipal>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if let Err(r) = require_admin(&st, &headers, principal.as_ref()) {
        return r;
    }
    notif_channel_upsert_normalized(&st, body, None).await
}

async fn api_notif_channel_update(
    State(st): State<WebAppState>,
    Extension(principal): Extension<Option<AuthPrincipal>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(r) = require_admin(&st, &headers, principal.as_ref()) {
        return r;
    }
    notif_channel_upsert_normalized(&st, body, Some(&id)).await
}

async fn api_notif_channel_delete(
    State(st): State<WebAppState>,
    Extension(principal): Extension<Option<AuthPrincipal>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if let Err(r) = require_admin(&st, &headers, principal.as_ref()) {
        return r;
    }
    json_control_result(st.control.notification_delete_channel(&id).await)
}

async fn api_notif_channel_test(
    State(st): State<WebAppState>,
    Extension(principal): Extension<Option<AuthPrincipal>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if let Err(r) = require_admin(&st, &headers, principal.as_ref()) {
        return r;
    }
    json_control_result(st.control.notification_test_channel(&id).await)
}

#[derive(Debug, Default, Deserialize)]
struct DeliveriesQuery {
    limit: Option<usize>,
}

async fn api_notif_deliveries_list(
    State(st): State<WebAppState>,
    Extension(principal): Extension<Option<AuthPrincipal>>,
    headers: HeaderMap,
    Query(q): Query<DeliveriesQuery>,
) -> Response {
    if let Err(r) = require_admin(&st, &headers, principal.as_ref()) {
        return r;
    }
    let limit = q.limit.unwrap_or(50).clamp(1, 500);
    json_control_result(st.control.notification_list_deliveries(limit).await)
}
