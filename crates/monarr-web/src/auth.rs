//! Multi-user Seerr authentication, Argon2id password hashing, RBAC middleware,
//! requests, media issues, and notification channel REST handlers.

use crate::{
    check_auth, err_status, json_control_result, json_err, parse_optional_json_body, WebAppState,
    INTERNAL_LAN_BYPASS_HEADER, LAN_BYPASS_NONCE,
};
use argon2::password_hash::{PasswordHash, PasswordHasher as _, PasswordVerifier as _, SaltString};
use argon2::{Algorithm, Argon2, Params, Version};
use axum::body::Bytes;
use axum::extract::{Extension, Path as AxumPath, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, patch, post, put};
use axum::{Json, Router};
use monarr_core::{MediaKind, MonarrError, Result, SecretString};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;

pub const SESSION_COOKIE_NAME: &str = "monarr_session";
pub(crate) const INTERNAL_SESSION_AUTH_HEADER: &str = "x-monarr-internal-session-ok";
pub(crate) static SESSION_AUTH_NONCE: LazyLock<String> =
    LazyLock::new(|| uuid::Uuid::new_v4().to_string());

const MAX_AUTH_RATE_LIMIT_IPS: usize = 512;
const AUTH_RATE_LIMIT_MAX_ATTEMPTS: u32 = 10;
const AUTH_RATE_LIMIT_WINDOW: Duration = Duration::from_secs(300);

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

static AUTH_IP_LIMITER: LazyLock<Mutex<HashMap<IpAddr, AuthAttemptBucket>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn check_auth_ip_rate_limit(ip: Option<IpAddr>) -> bool {
    let Some(ip) = ip else {
        return true;
    };
    let now = Instant::now();
    let mut guard = AUTH_IP_LIMITER.lock().unwrap_or_else(|e| e.into_inner());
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

fn is_request_secure(headers: &HeaderMap, st: &WebAppState) -> bool {
    st.cfg.cookie_secure
        || headers
            .get("x-forwarded-proto")
            .and_then(|v| v.to_str().ok())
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

/// Public or portal routes accessible by authenticated non-admin (`requester` / `auto_approve`) users.
pub(crate) fn is_portal_allowed_route(method: &Method, path: &str) -> bool {
    if path == "/"
        || path == "/requests"
        || path == "/healthz"
        || path == "/favicon.ico"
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

/// Session + RBAC middleware layered inside `local_lan_auth_middleware`.
///
/// - Strips any client-supplied internal session header.
/// - Validates `monarr_session` cookie or Bearer session token via `ControlPlane::seerr_validate_session`.
/// - Attaches `AuthPrincipal` extension for downstream handlers.
/// - Enforces fail-closed `403 Forbidden` when a non-admin session calls an admin/compat/MCP route.
pub(crate) async fn session_rbac_middleware(
    State(st): State<WebAppState>,
    mut req: axum::extract::Request,
    next: Next,
) -> Response {
    req.headers_mut().remove(INTERNAL_SESSION_AUTH_HEADER);

    let bearer = extract_bearer_token(req.headers());
    let cookie_tok = extract_session_cookie(req.headers());
    let has_configured_token = st.cfg.auth_token.as_ref().is_some_and(|t| !t.is_empty());
    let matches_admin_token = bearer.as_deref().is_some_and(|tok| {
        st.cfg
            .auth_token
            .as_ref()
            .is_some_and(|expected| !expected.is_empty() && SecretString::new(tok.to_string()) == *expected)
    });
    let has_lan_bypass = st.cfg.auth_bypass_local_lan
        && req
            .headers()
            .get(INTERNAL_LAN_BYPASS_HEADER)
            .and_then(|v| v.to_str().ok())
            == Some(LAN_BYPASS_NONCE.as_str());

    let mut principal: Option<AuthPrincipal> = None;

    if matches_admin_token {
        principal = Some(AuthPrincipal::admin_token());
    } else if let Some(sess_tok) = cookie_tok.as_deref().or(bearer.as_deref()) {
        if let Ok(val) = st.control.seerr_validate_session(sess_tok).await {
            if let Some(p) = parse_principal_from_validation(&val) {
                principal = Some(p);
            }
        }
    }

    if principal.is_none() && (has_lan_bypass || !has_configured_token) {
        principal = Some(if has_lan_bypass {
            AuthPrincipal::lan_bypass()
        } else {
            AuthPrincipal::admin_token()
        });
    }

    if let Some(ref p) = principal {
        let method = req.method().clone();
        let path = req.uri().path().to_string();
        if !p.is_admin && !is_portal_allowed_route(&method, &path) {
            return json_err(
                StatusCode::FORBIDDEN,
                "forbidden: admin role required for this endpoint",
            );
        }
        if p.kind == "session" {
            if let Ok(hv) = HeaderValue::from_str(&SESSION_AUTH_NONCE) {
                req.headers_mut().insert(INTERNAL_SESSION_AUTH_HEADER, hv);
            }
        }
    }

    req.extensions_mut().insert(principal);
    next.run(req).await
}

fn require_admin(
    st: &WebAppState,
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
    }
    if !check_auth(&st.cfg, headers) {
        return Err(json_err(StatusCode::UNAUTHORIZED, "unauthorized"));
    }
    Ok(())
}

fn require_authenticated(
    st: &WebAppState,
    headers: &HeaderMap,
    principal: Option<&AuthPrincipal>,
) -> std::result::Result<(), Response> {
    if principal.is_some() && check_auth(&st.cfg, headers) {
        return Ok(());
    }
    if check_auth(&st.cfg, headers) {
        return Ok(());
    }
    Err(json_err(StatusCode::UNAUTHORIZED, "unauthorized"))
}

pub fn router() -> Router<WebAppState> {
    Router::new()
        .route("/api/v1/auth/me", get(api_auth_me))
        .route("/api/v1/auth/login", post(api_auth_login))
        .route("/api/v1/auth/logout", post(api_auth_logout))
        .route("/api/v1/auth/plex/pin", post(api_auth_plex_pin_create))
        .route("/api/v1/auth/plex/pin/{id}", get(api_auth_plex_pin_check))
        .route(
            "/api/v1/auth/plex/import-friends",
            post(api_auth_plex_import_friends),
        )
        .route("/api/v1/users/import-plex", post(api_auth_plex_import_friends))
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
        .route("/api/v1/issues", get(api_issues_list).post(api_issues_report))
        .route(
            "/api/v1/issues/{id}/comments",
            post(api_issue_comment_add),
        )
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
    Json(json!({
        "authenticated": false,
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

fn extract_client_ip(headers: &HeaderMap) -> Option<IpAddr> {
    if let Some(xff) = headers.get("x-forwarded-for").and_then(|v| v.to_str().ok()) {
        if let Some(first) = xff.split(',').next().map(str::trim) {
            if let Ok(ip) = first.parse::<IpAddr>() {
                return Some(ip);
            }
        }
    }
    headers
        .get("x-real-ip")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<IpAddr>().ok())
}

async fn api_auth_login(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<LocalLoginBody>,
) -> Response {
    let peer_ip = extract_client_ip(&headers);
    if !check_auth_ip_rate_limit(peer_ip) {
        return json_err(
            StatusCode::TOO_MANY_REQUESTS,
            "too many authentication attempts; try again later",
        );
    }
    let username = body.username.trim();
    if username.is_empty() || body.password.is_empty() {
        return json_err(StatusCode::BAD_REQUEST, "username and password are required");
    }
    match st
        .control
        .seerr_authenticate_local(username, &body.password)
        .await
    {
        Ok(v) => {
            let mut resp_headers = HeaderMap::new();
            if let Some(tok) = v.get("token").and_then(Value::as_str) {
                let ttl_secs = u64::from(st.cfg.session_ttl_days.max(1)) * 86_400;
                let cookie_val =
                    build_session_cookie_header(tok, ttl_secs, is_request_secure(&headers, &st));
                if let Ok(hv) = HeaderValue::from_str(&cookie_val) {
                    resp_headers.insert(header::SET_COOKIE, hv);
                }
            }
            (StatusCode::OK, resp_headers, Json(v)).into_response()
        }
        Err(MonarrError::Policy(msg)) => json_err(StatusCode::UNAUTHORIZED, msg),
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn api_auth_logout(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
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
    let cleared = build_clear_session_cookie_header(is_request_secure(&headers, &st));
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
    headers: HeaderMap,
) -> Response {
    let peer_ip = extract_client_ip(&headers);
    if !check_auth_ip_rate_limit(peer_ip) {
        return json_err(
            StatusCode::TOO_MANY_REQUESTS,
            "too many plex pin requests; try again later",
        );
    }
    json_control_result(st.control.plex_auth_pin_create().await)
}

async fn api_auth_plex_pin_check(
    State(st): State<WebAppState>,
    AxumPath(id): AxumPath<u64>,
) -> Response {
    json_control_result(st.control.plex_auth_pin_check(id, false, None).await)
}

async fn api_auth_plex_import_friends(
    State(st): State<WebAppState>,
    Extension(principal): Extension<Option<AuthPrincipal>>,
    headers: HeaderMap,
) -> Response {
    if let Err(r) = require_admin(&st, &headers, principal.as_ref()) {
        return r;
    }
    match st.control.plex_sync().await {
        Ok(v) => {
            let count = v
                .get("friends_imported")
                .or_else(|| v.get("imported_count"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            Json(json!({ "ok": true, "imported_count": count, "sync": v })).into_response()
        }
        Err(e) => json_err(err_status(&e), e.to_string()),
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
        Err(e) => json_err(err_status(&e), e.to_string()),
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
        Err(MonarrError::ModuleUnavailable(_)) => json_control_result(st.control.list_invites().await),
        Err(e) => json_err(err_status(&e), e.to_string()),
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
    match st.control.seerr_create_invite(payload.clone()).await {
        Ok(v) => (StatusCode::CREATED, Json(v)).into_response(),
        Err(MonarrError::ModuleUnavailable(_)) => match st.control.create_invite(payload).await {
            Ok(v) => (StatusCode::CREATED, Json(v)).into_response(),
            Err(e) => json_err(err_status(&e), e.to_string()),
        },
        Err(e) => json_err(err_status(&e), e.to_string()),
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
    peer_ip: Option<IpAddr>,
    headers: &HeaderMap,
    body: Value,
) -> Response {
    if !check_auth_ip_rate_limit(peer_ip) {
        return json_err(
            StatusCode::TOO_MANY_REQUESTS,
            "too many invite attempts; try again later",
        );
    }
    match st.control.seerr_redeem_invite(body.clone()).await {
        Ok(v) => {
            let mut resp_headers = HeaderMap::new();
            if let Some(tok) = v.get("token").and_then(Value::as_str) {
                let ttl_secs = u64::from(st.cfg.session_ttl_days.max(1)) * 86_400;
                let cookie_val =
                    build_session_cookie_header(tok, ttl_secs, is_request_secure(headers, st));
                if let Ok(hv) = HeaderValue::from_str(&cookie_val) {
                    resp_headers.insert(header::SET_COOKIE, hv);
                }
            }
            (StatusCode::OK, resp_headers, Json(v)).into_response()
        }
        Err(MonarrError::ModuleUnavailable(_)) => {
            let Some(code) = body.get("code").and_then(Value::as_str) else {
                return json_err(StatusCode::BAD_REQUEST, "missing 'code'");
            };
            let username = body.get("username").and_then(Value::as_str);
            let email = body.get("email").and_then(Value::as_str);
            json_control_result(
                st.control
                    .redeem_invite_with_user(code, username, email)
                    .await,
            )
        }
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn api_auth_invite_redeem(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let peer_ip = extract_client_ip(&headers);
    redeem_invite_with_cookie(&st, peer_ip, &headers, body).await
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
            Err(MonarrError::ModuleUnavailable(_)) => {}
            Err(e) => return json_err(err_status(&e), e.to_string()),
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
    if let Some(ref query) = q.q.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let kind = match q.kind.as_deref().and_then(MediaKind::parse) {
            Some(MediaKind::Tv) => "tv",
            _ => "movie",
        };
        return json_control_result(st.control.metadata_lookup(kind, query, None).await);
    }
    match st.control.movie_discover_recommendations().await {
        Ok(v) => Json(v).into_response(),
        Err(MonarrError::ModuleUnavailable(_)) => {
            json_control_result(st.control.horizon_recent(json!({ "limit": 30 })).await)
        }
        Err(e) => json_err(err_status(&e), e.to_string()),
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
    match category.trim().to_ascii_lowercase().as_str() {
        "trending" | "popular" | "movies" => {
            match st.control.movie_discover_recommendations().await {
                Ok(v) => Json(v).into_response(),
                Err(MonarrError::ModuleUnavailable(_)) => {
                    json_control_result(st.control.horizon_recent(json!({ "limit": 30 })).await)
                }
                Err(e) => json_err(err_status(&e), e.to_string()),
            }
        }
        "upcoming" => json_control_result(st.control.horizon_premieres(json!({ "limit": 30 })).await),
        "tv" => json_control_result(st.control.horizon_recent(json!({ "kind": "tv", "limit": 30 })).await),
        _ => api_requests_discover(State(st), Extension(principal), headers, Query(q)).await,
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
    json_control_result(st.control.metadata_lookup(&kind, &id, None).await)
}

pub(crate) async fn submit_request_normalized(
    st: &WebAppState,
    principal: Option<&AuthPrincipal>,
    mut body: Value,
) -> Response {
    if let Some(obj) = body.as_object_mut() {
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
            Err(MonarrError::ModuleUnavailable(_)) => {}
            Err(e) => return json_err(err_status(&e), e.to_string()),
        }
    }
    match st.control.submit_request(body).await {
        Ok(v) => (StatusCode::CREATED, Json(v)).into_response(),
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

pub(crate) async fn approve_request_normalized(
    st: &WebAppState,
    id: &str,
    opts: Value,
) -> Response {
    match st.control.seerr_approve_request_rich(id, opts).await {
        Ok(v) => Json(v).into_response(),
        Err(MonarrError::ModuleUnavailable(_)) => json_control_result(st.control.approve_request(id).await),
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn api_seerr_requests_list(
    State(st): State<WebAppState>,
    Extension(principal): Extension<Option<AuthPrincipal>>,
    headers: HeaderMap,
) -> Response {
    if let Err(r) = require_authenticated(&st, &headers, principal.as_ref()) {
        return r;
    }
    json_control_result(st.control.list_requests().await)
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
    if let Err(r) = require_admin(&st, &headers, principal.as_ref()) {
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
) -> Response {
    if let Err(r) = require_admin(&st, &headers, principal.as_ref()) {
        return r;
    }
    json_control_result(st.control.decline_request(&id).await)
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
    json_control_result(st.control.delete_request(&id).await)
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
        Err(e) => json_err(err_status(&e), e.to_string()),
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
    api_issue_resolve(
        State(st),
        Extension(principal),
        headers,
        AxumPath(id),
        body,
    )
    .await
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
        if let Some(target) = obj
            .get("webhook_url")
            .or_else(|| obj.get("url"))
            .cloned()
        {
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
