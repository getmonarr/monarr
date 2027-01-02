//! Multi-user Seerr authentication, Argon2id password hashing, RBAC middleware,
//! requests, media issues, and notification channel REST handlers.

use crate::{
    check_auth, check_ws_query_token, json_control_result, json_err, monarr_err_response,
    parse_optional_json_body, EffectiveWebConfig, WebAppState, WebReadCache,
    INTERNAL_LAN_BYPASS_HEADER, LAN_BYPASS_NONCE,
};
use argon2::password_hash::{phc::PasswordHash, PasswordHasher as _, PasswordVerifier as _};
use argon2::{Algorithm, Argon2, Params, Version};
use axum::body::Bytes;
use axum::extract::{ConnectInfo, Extension, Path as AxumPath, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode, Uri};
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

mod studios;
mod suggestions;

pub const SESSION_COOKIE_NAME: &str = "monarr_session";
pub const INTERNAL_SESSION_AUTH_HEADER: &str = "x-monarr-internal-session-ok";
pub(crate) static SESSION_AUTH_NONCE: LazyLock<String> =
    LazyLock::new(|| uuid::Uuid::new_v4().to_string());
pub(crate) static PLEX_PIN_INTERNAL_SENTINEL: LazyLock<String> =
    LazyLock::new(|| format!("__plex_pin_internal_{}__", uuid::Uuid::new_v4().simple()));

/// Return the process-internal session authentication header name and per-boot random nonce
/// injected by `monarr-web` after verifying admin/session credentials (and stripped on ingress).
pub fn internal_session_auth_header() -> (&'static str, &'static str) {
    (INTERNAL_SESSION_AUTH_HEADER, SESSION_AUTH_NONCE.as_str())
}

/// Return the process-internal sentinel passed to `ControlPlane::seerr_authenticate_local`
/// strictly after `monarr-web` verifies a Plex PIN login callback.
pub fn internal_plex_pin_sentinel() -> &'static str {
    PLEX_PIN_INTERNAL_SENTINEL.as_str()
}

const MAX_AUTH_RATE_LIMIT_IPS: usize = 512;
const AUTH_RATE_LIMIT_MAX_ATTEMPTS: u32 = 10;
const AUTH_RATE_LIMIT_WINDOW: Duration = Duration::from_secs(300);

const MAX_PLEX_PIN_POLL_KEYS: usize = 2048;
const PLEX_PIN_POLL_MAX_ATTEMPTS: u32 = 60;
const PLEX_PIN_POLL_WINDOW: Duration = Duration::from_secs(300);
/// Distinct PIN ids one address may poll per window. Creating PINs is limited to
/// `AUTH_RATE_LIMIT_MAX_ATTEMPTS` per window, so only a client walking ids gets here.
const MAX_PLEX_PIN_IDS_PER_IP: usize = 20;
const MAX_PLEX_PIN_NONCES: usize = 1024;
/// Same lifetime as the PIN codes `monarr-plex` remembers.
const PLEX_PIN_NONCE_TTL: Duration = Duration::from_secs(15 * 60);
/// Where a client without cookies sends back `pin_nonce` from the create response.
const PLEX_PIN_NONCE_HEADER: &str = "x-monarr-pin-nonce";

pub(crate) const WS_TICKET_TTL_SECS: u64 = 30;
const MAX_WS_TICKETS: usize = 256;

// Native <video> and <track> requests cannot send the dashboard's Bearer header.
// Grant only reads of one file. Never upgrade a playback cookie to a principal.
const PLAYBACK_TTL: Duration = Duration::from_secs(600);

#[derive(Default)]
pub(crate) struct PlaybackTickets(Mutex<HashMap<[u8; 32], Instant>>);

fn video_path(path: &str) -> Option<(&str, &str)> {
    let (file, resource) = path.strip_prefix("/media/Videos/")?.split_once('/')?;
    if file.is_empty()
        || file.len() > 128
        || !file
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b':'))
    {
        return None;
    }
    Some((file, resource))
}

impl PlaybackTickets {
    fn key(
        token: &SecretString,
        session_scope: Option<&str>,
        file: &str,
        ticket: &str,
    ) -> [u8; 32] {
        let mut hash = Sha256::new();
        // Bind to the active credential so rotating the token or logging out
        // invalidates prior playback grants.
        hash.update(Sha256::digest(token.expose_secret().as_bytes()));
        match session_scope {
            Some(scope) => {
                hash.update([1]);
                hash.update(Sha256::digest(scope.as_bytes()));
            }
            None => hash.update([0]),
        }
        hash.update(file.as_bytes());
        hash.update([0]);
        hash.update(ticket.as_bytes());
        hash.finalize().into()
    }

    fn issue(
        &self,
        token: &SecretString,
        session_scope: Option<&str>,
        file: &str,
        secure: bool,
    ) -> Option<HeaderValue> {
        let ticket = uuid::Uuid::new_v4().simple().to_string();
        let now = Instant::now();
        let mut tickets = self.0.lock().ok()?;
        tickets.retain(|_, expiry| *expiry > now);
        if tickets.len() >= 256 {
            if let Some(oldest) = tickets
                .iter()
                .min_by_key(|(_, expiry)| **expiry)
                .map(|(k, _)| *k)
            {
                tickets.remove(&oldest);
            }
        }
        tickets.insert(
            Self::key(token, session_scope, file, &ticket),
            now + PLAYBACK_TTL,
        );
        HeaderValue::from_str(&format!(
            "monarr_play={ticket}; HttpOnly; SameSite=Strict; Path=/media/Videos/{file}/; Max-Age={}{}",
            PLAYBACK_TTL.as_secs(),
            if secure { "; Secure" } else { "" }
        )).ok()
    }

    fn allows(
        &self,
        token: &SecretString,
        session_scope: Option<&str>,
        path: &str,
        headers: &HeaderMap,
    ) -> bool {
        let Some((file, resource)) = video_path(path) else {
            return false;
        };
        if resource != "stream"
            && resource
                .strip_prefix("subtitles/")
                .is_none_or(|s| s.parse::<usize>().is_err())
            && !resource
                .strip_prefix("hls/")
                .is_some_and(monarr_kernel::ffmpeg::is_valid_hls_segment_name)
        {
            return false;
        }
        let Some(cookie) = headers.get(header::COOKIE).and_then(|v| v.to_str().ok()) else {
            return false;
        };
        let Some(ticket) = cookie
            .split(';')
            .find_map(|part| part.trim().strip_prefix("monarr_play="))
        else {
            return false;
        };
        let key = Self::key(token, session_scope, file, ticket);
        self.0.lock().is_ok_and(|tickets| {
            tickets
                .get(&key)
                .is_some_and(|expiry| *expiry > Instant::now())
        })
    }
}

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

    /// True when the principal is an admin or an active, enabled user session carrying an
    /// explicit playback permission grant (`Permission::Playback` bit `256`, `allow_playback`,
    /// or `media_playback`).
    pub fn allows_media_playback(&self) -> bool {
        if self.is_admin {
            return true;
        }
        if self.kind != "session" {
            return false;
        }
        if self
            .user_id
            .as_deref()
            .map(str::trim)
            .is_none_or(str::is_empty)
        {
            return false;
        }
        let Some(ref raw) = self.raw_user else {
            return false;
        };
        if raw.get("enabled").and_then(Value::as_bool) == Some(false) {
            return false;
        }
        let perm_bits = raw.get("permissions").and_then(Value::as_u64).unwrap_or(0);
        let has_perm_bit = (perm_bits & ((1 << 8) | (1 << 7))) != 0;
        let has_explicit_flag = raw.get("allow_playback").and_then(Value::as_bool) == Some(true)
            || raw.get("media_playback").and_then(Value::as_bool) == Some(true)
            || raw
                .get("notify_prefs_json")
                .and_then(|p| p.get("media_playback"))
                .and_then(Value::as_bool)
                == Some(true)
            || raw
                .get("notify_prefs_json")
                .and_then(|p| p.get("invite_scope"))
                .and_then(|s| s.get("allow_playback"))
                .and_then(Value::as_bool)
                == Some(true);
        has_perm_bit || has_explicit_flag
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
            let params = Params::new(19_456, 2, 1, None)
                .map_err(|e| MonarrError::Internal(format!("argon2 params: {e}")))?;
            let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
            argon2
                .hash_password_with_salt(pw.as_bytes(), &salt_bytes)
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

pub(crate) fn check_auth_ip_rate_limit(limiter: Option<&AuthIpLimiter>, ip: IpAddr) -> bool {
    limiter.unwrap_or(&AUTH_IP_LIMITER).check(ip)
}

/// Per-app state of the public Plex PIN login: poll limits, and the nonce that ties each PIN
/// to the client that asked for it. PIN ids are sequential at plex.tv, so an id alone must
/// never be enough to pick up somebody else's login.
#[derive(Debug)]
pub(crate) struct PlexPinPollLimiter {
    entries: Mutex<HashMap<(IpAddr, u64), AuthAttemptBucket>>,
    nonces: Mutex<HashMap<u64, (SecretString, Instant)>>,
}

impl PlexPinPollLimiter {
    pub(crate) fn new() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            nonces: Mutex::new(HashMap::new()),
        }
    }

    fn issue_nonce(&self, pin_id: u64, ttl: Duration) -> String {
        let nonce = uuid::Uuid::new_v4().simple().to_string();
        let now = Instant::now();
        let mut guard = self.nonces.lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|_, (_, expires)| *expires > now);
        while guard.len() >= MAX_PLEX_PIN_NONCES {
            let Some(oldest) = guard
                .iter()
                .min_by_key(|(_, (_, expires))| *expires)
                .map(|(id, _)| *id)
            else {
                break;
            };
            guard.remove(&oldest);
        }
        guard.insert(pin_id, (SecretString::new(nonce.clone()), now + ttl));
        nonce
    }

    fn nonce_matches(&self, pin_id: u64, presented: Option<String>) -> bool {
        let Some(presented) = presented.map(SecretString::new) else {
            return false;
        };
        let guard = self.nonces.lock().unwrap_or_else(|e| e.into_inner());
        // `SecretString` compares in constant time.
        guard
            .get(&pin_id)
            .is_some_and(|(nonce, expires)| *expires > Instant::now() && *nonce == presented)
    }

    fn forget_nonce(&self, pin_id: u64) {
        let mut guard = self.nonces.lock().unwrap_or_else(|e| e.into_inner());
        guard.remove(&pin_id);
    }

    pub(crate) fn check(&self, ip: IpAddr, pin_id: u64) -> bool {
        let now = Instant::now();
        let key = (ip, pin_id);
        let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.contains_key(&key)
            && guard
                .iter()
                .filter(|((addr, _), b)| {
                    *addr == ip && now.duration_since(b.window_start) < PLEX_PIN_POLL_WINDOW
                })
                .count()
                >= MAX_PLEX_PIN_IDS_PER_IP
        {
            return false;
        }
        if guard.len() >= MAX_PLEX_PIN_POLL_KEYS && !guard.contains_key(&key) {
            guard.retain(|_, b| now.duration_since(b.window_start) < PLEX_PIN_POLL_WINDOW);
            if guard.len() >= MAX_PLEX_PIN_POLL_KEYS {
                if let Some(oldest) = guard
                    .iter()
                    .min_by_key(|(_, b)| b.window_start)
                    .map(|(k, _)| *k)
                {
                    guard.remove(&oldest);
                }
            }
        }
        let entry = guard.entry(key).or_insert(AuthAttemptBucket {
            count: 0,
            window_start: now,
        });
        if now.duration_since(entry.window_start) >= PLEX_PIN_POLL_WINDOW {
            entry.count = 0;
            entry.window_start = now;
        }
        if entry.count >= PLEX_PIN_POLL_MAX_ATTEMPTS {
            return false;
        }
        entry.count += 1;
        true
    }
}

static PLEX_PIN_POLL_LIMITER: LazyLock<PlexPinPollLimiter> = LazyLock::new(PlexPinPollLimiter::new);

/// One cookie per PIN, so a second login started in another tab does not break the first.
fn plex_pin_cookie_name(pin_id: u64) -> String {
    format!("monarr_plex_pin_{pin_id}")
}

fn build_plex_pin_cookie(pin_id: u64, nonce: &str, max_age_secs: u64, secure: bool) -> String {
    let sec = if secure { "; Secure" } else { "" };
    format!(
        "{}={nonce}; HttpOnly; SameSite=Lax; Path=/; Max-Age={max_age_secs}{sec}",
        plex_pin_cookie_name(pin_id)
    )
}

fn presented_plex_pin_nonce(headers: &HeaderMap, pin_id: u64) -> Option<String> {
    headers
        .get(PLEX_PIN_NONCE_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| extract_cookie(headers, &plex_pin_cookie_name(pin_id)))
}

/// Extract `monarr_session` cookie value from HTTP headers.
pub fn extract_session_cookie(headers: &HeaderMap) -> Option<String> {
    extract_cookie(headers, SESSION_COOKIE_NAME)
}

fn extract_cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    let raw = headers.get(header::COOKIE).and_then(|v| v.to_str().ok())?;
    for part in raw.split(';') {
        let Some((k, v)) = part.trim().split_once('=') else {
            continue;
        };
        if k.trim() == name {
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
    crate::middleware::trusted_forwarded_proto(cfg, headers, peer_ip) == Some("https")
}

pub(crate) fn build_session_cookie_header(token: &str, max_age_secs: u64, secure: bool) -> String {
    let sec = if secure { "; Secure" } else { "" };
    format!(
        "{SESSION_COOKIE_NAME}={token}; HttpOnly; SameSite=Lax; Path=/; Max-Age={max_age_secs}{sec}"
    )
}

pub(crate) fn build_clear_session_cookie_header(secure: bool) -> String {
    let sec = if secure { "; Secure" } else { "" };
    format!("{SESSION_COOKIE_NAME}=; HttpOnly; SameSite=Lax; Path=/; Max-Age=0{sec}")
}

pub(crate) fn parse_principal_from_validation(val: &Value) -> Option<AuthPrincipal> {
    if !val.get("valid").and_then(Value::as_bool).unwrap_or(false) {
        return None;
    }
    let user = val.get("user")?;
    let role = user
        .get("role")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("requester")
        .to_ascii_lowercase();
    let is_admin = role == "admin";
    let user_id = user
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)?;
    let username = user
        .get("username")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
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
        user_id: Some(user_id),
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
        || path == "/calendar"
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
        || matches!(path, "/healthz" | "/livez" | "/readyz")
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
    if path == "/api/v1/requests/mine"
        || path == "/api/v1/requests/tracking"
        || path == "/api/v1/requests/count"
        || path == "/api/v1/requests/blocklist"
    {
        return *method == Method::GET;
    }
    if path == "/api/v1/requests/suggestions" {
        return *method == Method::GET || *method == Method::PUT;
    }
    if let Some(tmdb_id) = path.strip_prefix("/api/v1/requests/blocklist/") {
        if !tmdb_id.is_empty() && !tmdb_id.contains('/') && *method == Method::GET {
            return true;
        }
    }
    if let Some(rest) = path
        .strip_prefix("/api/v1/requests/")
        .or_else(|| path.strip_prefix("/api/v1/request/"))
    {
        let is_reserved = matches!(
            rest,
            "rules"
                | "blocklist"
                | "sync-availability"
                | "count"
                | "quota"
                | "mine"
                | "discover"
                | "suggestions"
                | "service-defaults"
                | "media"
        );
        if !rest.is_empty()
            && !rest.contains('/')
            && !is_reserved
            && matches!(
                *method,
                Method::GET | Method::PATCH | Method::PUT | Method::DELETE
            )
        {
            return true;
        }
    }
    if path == "/api/v1/watchlist" {
        return *method == Method::GET || *method == Method::POST;
    }
    if let Some(rest) = path.strip_prefix("/api/v1/watchlist/") {
        if !rest.is_empty() && !rest.contains('/') && *method == Method::DELETE {
            return true;
        }
    }
    if path == "/api/v1/issues" {
        return *method == Method::GET || *method == Method::POST;
    }
    if let Some(rest) = path.strip_prefix("/api/v1/issues/") {
        if let Some(comment_id) = rest.strip_prefix("comments/") {
            if !comment_id.is_empty()
                && !comment_id.contains('/')
                && matches!(
                    *method,
                    Method::GET | Method::PATCH | Method::PUT | Method::DELETE
                )
            {
                return true;
            }
        }
        if rest.ends_with("/comments") && *method == Method::POST {
            return true;
        }
        if !rest.is_empty() && !rest.contains('/') && rest != "comments" && *method == Method::GET {
            return true;
        }
    }
    if let Some(rest) = path.strip_prefix("/api/v1/users/") {
        let mut parts = rest.split('/');
        if let (Some(uid), Some(sub)) = (parts.next(), parts.next()) {
            if !uid.is_empty() && uid != "import-plex" {
                match (sub, parts.next(), parts.next()) {
                    ("quota" | "watchlist", None, None) if *method == Method::GET => {
                        return true;
                    }
                    ("settings", Some(section), None)
                        if matches!(
                            section,
                            "main" | "permissions" | "password" | "notifications"
                        ) && matches!(*method, Method::GET | Method::PUT | Method::PATCH) =>
                    {
                        return true;
                    }
                    _ => {}
                }
            }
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
                .or_else(|| rest.strip_suffix("/retry"))
            {
                return !id.is_empty() && !id.contains('/');
            }
        }
    }
    if path == "/api/v1/requests/service-defaults" && *method == Method::GET {
        return true;
    }
    if path == "/api/v1/requests/rules/evaluate" && *method == Method::POST {
        return true;
    }
    if let Some(media_id) = path.strip_prefix("/api/v1/requests/watch-data/") {
        if !media_id.is_empty() && !media_id.contains('/') && *method == Method::GET {
            return true;
        }
    }
    if path == "/api/v1/requests/rules" {
        return matches!(*method, Method::GET | Method::POST);
    }
    if let Some(rule_id) = path.strip_prefix("/api/v1/requests/rules/") {
        if !rule_id.is_empty()
            && !rule_id.contains('/')
            && matches!(*method, Method::PUT | Method::PATCH | Method::DELETE)
        {
            return true;
        }
    }
    if path == "/api/v1/requests/blocklist" && *method == Method::POST {
        return true;
    }
    if let Some(tmdb_id) = path.strip_prefix("/api/v1/requests/blocklist/") {
        if !tmdb_id.is_empty() && !tmdb_id.contains('/') && *method == Method::DELETE {
            return true;
        }
    }
    if let Some(rest) = path.strip_prefix("/api/v1/issues/") {
        if !rest.is_empty()
            && !rest.contains('/')
            && rest != "comments"
            && *method == Method::DELETE
        {
            return true;
        }
        // Status changes are administrator decisions, including reopen.
    }
    false
}

pub(crate) fn is_public_unauth_route(method: &Method, path: &str) -> bool {
    if matches!(*method, Method::GET | Method::HEAD)
        && matches!(path, "/healthz" | "/livez" | "/readyz")
    {
        return true;
    }
    if *method == Method::GET
        && (is_spa_shell_route(path)
            || path == "/favicon.ico"
            || path == "/manifest.webmanifest"
            || path == "/requests/manifest.webmanifest"
            || path == "/requests/sw.js"
            || path == "/requests/icon-192.png"
            || path == "/requests/icon-512.png"
            || path == "/requests/apple-touch-icon.png"
            || path == "/api/v1/health"
            || path == "/api/v1/auth/me"
            || path.starts_with("/assets/")
            || path.starts_with("/api/v1/auth/plex/pin/"))
    {
        return true;
    }
    *method == Method::POST
        && (path == "/api/v1/auth/login"
            || path == "/api/v1/auth/bootstrap"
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
        || path.starts_with("/lidarr/")
        || path == "/seerr"
        || path.starts_with("/seerr/")
        || path.starts_with("/prowlarr/")
        || path.starts_with("/bazarr/")
        || path == "/tautulli/api/v2"
        || path.starts_with("/tautulli/api/v2/")
}

pub(crate) fn has_seerr_api_key_credential(headers: &HeaderMap, query: Option<&str>) -> bool {
    if headers.contains_key("x-api-key") {
        return true;
    }
    query.is_some_and(|q| {
        url::form_urlencoded::parse(q.as_bytes()).any(|(k, _)| {
            matches!(
                k.to_ascii_lowercase().as_str(),
                "apikey" | "api_key" | "x-api-key"
            )
        })
    })
}

/// Public unauthenticated Seerr compatibility routes (login, reset-password, public settings, status).
pub(crate) fn is_public_seerr_compat_route(method: &Method, path: &str, nested: bool) -> bool {
    let sub = if nested {
        path.strip_prefix("/seerr").unwrap_or(path)
    } else {
        let Some(sub) = path.strip_prefix("/seerr") else {
            return false;
        };
        sub
    };
    match *method {
        Method::GET => matches!(sub, "/api/v1/status" | "/api/v1/settings/public"),
        Method::POST => {
            matches!(
                sub,
                "/api/v1/auth/local"
                    | "/api/v1/auth/plex"
                    | "/api/v1/auth/jellyfin"
                    | "/api/v1/auth/reset-password"
            ) || sub
                .strip_prefix("/api/v1/auth/reset-password/")
                .is_some_and(|guid| !guid.is_empty() && !guid.contains('/'))
        }
        _ => false,
    }
}

pub(crate) fn is_media_public_info_route(method: &Method, path: &str) -> bool {
    matches!(*method, Method::GET | Method::HEAD)
        && path.eq_ignore_ascii_case("/media/System/Info/Public")
}

pub(crate) fn is_jellyfin_prelogin_route(method: &Method, path: &str) -> bool {
    (*method == Method::POST && path.eq_ignore_ascii_case("/media/Users/AuthenticateByName"))
        || (matches!(*method, Method::GET | Method::HEAD | Method::POST)
            && path.eq_ignore_ascii_case("/media/System/Ping"))
        || (matches!(*method, Method::GET | Method::HEAD)
            && path.eq_ignore_ascii_case("/media/Users/Public"))
}

fn has_jellyfin_auth_credential(headers: &HeaderMap, query: Option<&str>) -> bool {
    for hname in ["x-emby-token", "x-mediabrowser-token"] {
        if headers
            .get(hname)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|s| !s.trim().is_empty())
        {
            return true;
        }
    }
    for hname in ["x-emby-authorization", "authorization"] {
        if let Some(raw) = headers.get(hname).and_then(|v| v.to_str().ok()) {
            let lower = raw.trim().to_ascii_lowercase();
            if (lower.starts_with("mediabrowser ") || lower.starts_with("emby "))
                && lower.contains("token=")
            {
                return true;
            }
        }
    }
    query.is_some_and(|q| {
        url::form_urlencoded::parse(q.as_bytes())
            .any(|(k, v)| k.eq_ignore_ascii_case("api_key") && !v.trim().is_empty())
    })
}

/// Narrow allowlist for validated user-session GETs on `/seerr/api/v1/auth/me`
/// and `/seerr/api/v1/request*`.
///
/// `nested = false` requires the full `/seerr/...` prefix (outer `session_rbac_middleware`);
/// `nested = true` accepts either `/seerr/...` or the stripped `/api/v1/...` path inside `.nest("/seerr", ...)`.
pub(crate) fn seerr_session_read_route(method: &Method, path: &str, nested: bool) -> bool {
    if *method != Method::GET {
        return false;
    }
    let sub = if nested {
        path.strip_prefix("/seerr").unwrap_or(path)
    } else {
        let Some(sub) = path.strip_prefix("/seerr") else {
            return false;
        };
        sub
    };
    if sub == "/api/v1/auth/me" || sub == "/api/v1/request" || sub == "/api/v1/request/count" {
        return true;
    }
    if let Some(id) = sub.strip_prefix("/api/v1/request/") {
        return !id.is_empty() && !id.contains('/');
    }
    false
}

pub(crate) fn seerr_session_allowed_route(
    method: &Method,
    path: &str,
    nested: bool,
    is_manager: bool,
) -> bool {
    let sub = if nested {
        path.strip_prefix("/seerr").unwrap_or(path)
    } else {
        let Some(sub) = path.strip_prefix("/seerr") else {
            return false;
        };
        sub
    };
    if seerr_session_read_route(method, path, nested)
        || (*method == Method::GET && is_public_seerr_compat_route(method, path, nested))
    {
        return true;
    }
    if *method == Method::POST && (sub == "/api/v1/auth/logout" || sub == "/api/v1/request") {
        return true;
    }
    if *method == Method::PUT {
        if let Some(id) = sub.strip_prefix("/api/v1/request/") {
            if !id.is_empty() && !id.contains('/') {
                return true;
            }
        }
    }
    if *method == Method::GET
        && (sub.starts_with("/api/v1/discover/")
            || matches!(
                sub,
                "/api/v1/search"
                    | "/api/v1/search/company"
                    | "/api/v1/search/keyword"
                    | "/api/v1/watchproviders/regions"
                    | "/api/v1/watchproviders/movies"
                    | "/api/v1/watchproviders/tv"
                    | "/api/v1/certifications/movie"
                    | "/api/v1/certifications/tv"
            )
            || ["/api/v1/studio/", "/api/v1/network/", "/api/v1/keyword/"]
                .iter()
                .any(|prefix| {
                    sub.strip_prefix(prefix)
                        .is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))
                })
            || sub.starts_with("/api/v1/genres/")
            || sub == "/api/v1/regions"
            || sub == "/api/v1/languages"
            || sub.starts_with("/api/v1/movie/")
            || sub.starts_with("/api/v1/tv/")
            || sub.starts_with("/api/v1/collection/")
            || sub.starts_with("/api/v1/person/"))
    {
        return true;
    }
    if sub == "/api/v1/watchlist" && matches!(*method, Method::GET | Method::POST) {
        return true;
    }
    if *method == Method::DELETE {
        if let Some(id) = sub.strip_prefix("/api/v1/watchlist/") {
            if !id.is_empty() && !id.contains('/') {
                return true;
            }
        }
    }
    if sub == "/api/v1/issue" && matches!(*method, Method::GET | Method::POST) {
        return true;
    }
    if sub == "/api/v1/issue/count" && *method == Method::GET {
        return true;
    }
    if let Some(rest) = sub.strip_prefix("/api/v1/issue/") {
        if !rest.is_empty() && !rest.contains('/') && *method == Method::GET {
            return true;
        }
        if let Some(id) = rest.strip_suffix("/comment") {
            if !id.is_empty() && !id.contains('/') && *method == Method::POST {
                return true;
            }
        }
        if is_manager {
            if let Some(id) = rest
                .strip_suffix("/resolved")
                .or_else(|| rest.strip_suffix("/open"))
            {
                if !id.is_empty() && !id.contains('/') && *method == Method::POST {
                    return true;
                }
            }
            if !rest.is_empty() && !rest.contains('/') && *method == Method::DELETE {
                return true;
            }
        }
    }
    if let Some(cid) = sub.strip_prefix("/api/v1/issueComment/") {
        if !cid.is_empty()
            && !cid.contains('/')
            && matches!(*method, Method::GET | Method::PUT | Method::DELETE)
        {
            return true;
        }
    }
    if is_manager && *method == Method::POST {
        if let Some(id) = sub
            .strip_prefix("/api/v1/request/")
            .and_then(|r| r.strip_suffix("/retry"))
        {
            if !id.is_empty() && !id.contains('/') {
                return true;
            }
        }
        if sub == "/api/v1/overrideRule/advancedRequest" {
            return true;
        }
    }
    if let Some(rest) = sub.strip_prefix("/api/v1/user/") {
        let mut parts = rest.split('/');
        if let Some(uid) = parts.next().filter(|s| !s.is_empty()) {
            if uid == "import-from-plex" || uid == "import-from-jellyfin" {
                return false;
            }
            return match (parts.next(), parts.next(), parts.next(), parts.next()) {
                (None, None, None, None) => *method == Method::GET,
                (Some("requests" | "quota" | "watchlist" | "watch_data"), None, None, None) => {
                    *method == Method::GET
                }
                (Some("settings"), Some("main" | "notifications" | "password"), None, None) => {
                    matches!(*method, Method::GET | Method::POST)
                }
                (Some("settings"), Some("permissions"), None, None) => *method == Method::GET,
                (Some("settings"), Some("linked-accounts"), Some("plex" | "jellyfin"), None) => {
                    matches!(*method, Method::POST | Method::DELETE)
                }
                _ => false,
            };
        }
    }
    false
}

fn is_self_authed_external_route(cfg: &crate::WebConfig, method: &Method, path: &str) -> bool {
    if (*method == Method::GET
        && (path.starts_with("/api/v1/artwork/") || path == "/api/v1/youtube/oauth/callback"))
        || (matches!(*method, Method::GET | Method::HEAD)
            && matches!(
                path,
                "/sonarr/ping" | "/radarr/ping" | "/lidarr/ping" | "/prowlarr/ping"
            ))
        || path == "/torznab"
        || path.starts_with("/torznab/")
        || path.starts_with("/api/v2.0/indexers/")
        || path.starts_with("/nzbhydra/")
        || path.strip_prefix("/prowlarr/").is_some_and(|rest| {
            rest.split_once('/').is_some_and(|(id, tail)| {
                !id.is_empty() && id != "api" && matches!(tail, "api" | "download")
            })
        })
        || path.starts_with("/hdhr/")
        || path.starts_with("/xc/")
        || path.starts_with("/livetv/")
        || path == "/api/v1/crossseed/webhook"
        || path == "/api/v1/crossseed/announce"
        || (*method == Method::POST && matches!(path, "/sabnzbd/api" | "/nzbget/jsonrpc"))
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
    if path.starts_with("/lidarr/")
        && cfg
            .lidarr_compat_api_key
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

fn validate_media_uid(raw: &str) -> std::result::Result<String, Response> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 128
        || trimmed == "."
        || trimmed == ".."
        || trimmed.contains("..")
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'@'))
    {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "invalid authenticated user id",
        ));
    }
    Ok(trimmed.to_string())
}

fn parse_mediabrowser_user_ids(header_val: &str) -> std::result::Result<Vec<String>, Response> {
    let trimmed = header_val.trim();
    let lower = trimmed.to_ascii_lowercase();
    if !lower.starts_with("mediabrowser ") && !lower.starts_with("emby ") {
        return Ok(Vec::new());
    }
    let mut uids = Vec::new();
    for part in trimmed.split(',') {
        let kv = part.trim();
        let Some((k, v)) = kv.split_once('=') else {
            continue;
        };
        let key_clean = k.split_ascii_whitespace().last().unwrap_or("");
        if key_clean.eq_ignore_ascii_case("userid") {
            let val = v.trim().trim_matches('"').trim_matches('\'');
            uids.push(validate_media_uid(val)?);
        }
    }
    Ok(uids)
}

fn is_single_media_segment(seg: &str) -> bool {
    !seg.is_empty() && !seg.contains('/') && !seg.contains('\\') && seg != "." && seg != ".."
}

fn is_library_playback_provenance_route(method: &Method, path: &str) -> bool {
    *method == Method::GET
        && path
            .strip_prefix("/api/v1/library/")
            .and_then(|rest| rest.strip_suffix("/provenance"))
            .is_some_and(is_single_media_segment)
}

/// Strictly scopes non-admin playback-granted requester sessions to viewer playback,
/// subtitle/HLS/stream, playback progress, reader page/progress, and the requester’s own
/// resume routes; admin-only/unmatched paths (like `/media/test.mkv` or foreign users) stay denied.
fn is_requester_playback_route(method: &Method, path: &str, principal_uid: Option<&str>) -> bool {
    let Some(sub) = path.strip_prefix("/media") else {
        return false;
    };
    if let Some(rest) = sub.strip_prefix("/Videos/") {
        let Some((id, tail)) = rest.split_once('/') else {
            return false;
        };
        if !is_single_media_segment(id) {
            return false;
        }
        return match *method {
            Method::GET | Method::HEAD => {
                matches!(
                    tail,
                    "stream"
                        | "subtitles"
                        | "media-info"
                        | "hls/master.m3u8"
                        | "master.m3u8"
                        | "main.m3u8"
                ) || tail
                    .strip_prefix("subtitles/")
                    .is_some_and(is_single_media_segment)
                    || tail
                        .strip_prefix("hls/")
                        .is_some_and(is_single_media_segment)
                    || tail.strip_prefix("Trickplay/").is_some_and(|tp| {
                        tp.split_once('/').is_some_and(|(w, seg)| {
                            is_single_media_segment(w) && is_single_media_segment(seg)
                        })
                    })
            }
            Method::POST => tail == "hls/start",
            _ => false,
        };
    }
    if let Some(rest) = sub.strip_prefix("/Audio/") {
        let Some((id, tail)) = rest.split_once('/') else {
            return false;
        };
        return is_single_media_segment(id)
            && matches!(*method, Method::GET | Method::HEAD)
            && matches!(tail, "stream" | "universal");
    }
    if let Some(id) = sub.strip_prefix("/stream/") {
        return is_single_media_segment(id) && matches!(*method, Method::GET | Method::HEAD);
    }
    if sub == "/hls/sessions" {
        return *method == Method::GET;
    }
    if let Some(rest) = sub.strip_prefix("/hls/sessions/") {
        if is_single_media_segment(rest) {
            return matches!(*method, Method::GET | Method::DELETE);
        }
        return *method == Method::POST
            && rest
                .strip_suffix("/seek")
                .or_else(|| rest.strip_suffix("/stop"))
                .is_some_and(is_single_media_segment);
    }
    if let Some(id) = sub.strip_prefix("/progress/") {
        return is_single_media_segment(id) && matches!(*method, Method::GET | Method::POST);
    }
    if let Some(rest) = sub.strip_prefix("/reader/items/") {
        let Some((id, tail)) = rest.split_once('/') else {
            return false;
        };
        if !is_single_media_segment(id) {
            return false;
        }
        return match *method {
            Method::GET => {
                tail == "manifest"
                    || tail
                        .strip_prefix("pages/")
                        .is_some_and(is_single_media_segment)
            }
            Method::POST => tail == "progress",
            _ => false,
        };
    }
    if sub == "/System/Info/Public" || sub == "/Items" || sub == "/Items/Resume" || sub == "/resume"
    {
        return *method == Method::GET;
    }
    if let Some(rest) = sub.strip_prefix("/Users").and_then(|p| p.strip_prefix('/')) {
        let Some((req_uid, tail)) = rest.split_once('/') else {
            return false;
        };
        if !is_single_media_segment(req_uid) || principal_uid != Some(req_uid) {
            return false;
        }
        if *method == Method::GET && tail == "Items/Resume" {
            return true;
        }
        if let Some(item_id) = tail.strip_prefix("PlayedItems/") {
            return is_single_media_segment(item_id)
                && matches!(*method, Method::POST | Method::DELETE);
        }
        return false;
    }
    if sub == "/Sessions" {
        return *method == Method::GET;
    }
    if matches!(
        sub,
        "/Sessions/Playing" | "/Sessions/Playing/Progress" | "/Sessions/Playing/Stopped"
    ) {
        return *method == Method::POST;
    }
    if let Some(rest) = sub.strip_prefix("/Sessions/") {
        if is_single_media_segment(rest) {
            return matches!(*method, Method::GET | Method::DELETE);
        }
        return *method == Method::POST
            && rest
                .strip_suffix("/Playing/Seek")
                .or_else(|| rest.strip_suffix("/Playing/Stopped"))
                .is_some_and(is_single_media_segment);
    }
    false
}

fn enforce_media_user_binding(
    headers: &HeaderMap,
    expected_uid: &str,
) -> std::result::Result<(), Response> {
    for hname in ["x-monarr-user", "x-user-id", "x-emby-user-id"] {
        let mut count = 0usize;
        for val in headers.get_all(hname) {
            count += 1;
            if count > 1 {
                return Err(json_err(
                    StatusCode::BAD_REQUEST,
                    "multiple user identity headers",
                ));
            }
            let s = val
                .to_str()
                .map_err(|_| json_err(StatusCode::BAD_REQUEST, "invalid user header encoding"))?;
            let uid = validate_media_uid(s)?;
            if uid != expected_uid {
                return Err(json_err(
                    StatusCode::FORBIDDEN,
                    "conflicting user identity headers",
                ));
            }
        }
    }

    for hname in ["x-emby-authorization", "authorization"] {
        let mut count = 0usize;
        for val in headers.get_all(hname) {
            count += 1;
            if count > 1 {
                return Err(json_err(
                    StatusCode::BAD_REQUEST,
                    "multiple authorization headers",
                ));
            }
            let s = val.to_str().map_err(|_| {
                json_err(
                    StatusCode::BAD_REQUEST,
                    "invalid authorization header encoding",
                )
            })?;
            let uids = parse_mediabrowser_user_ids(s)?;
            if uids.len() > 1 {
                return Err(json_err(
                    StatusCode::BAD_REQUEST,
                    "multiple user identity fields in authorization header",
                ));
            }
            if let Some(uid) = uids.into_iter().next() {
                if uid != expected_uid {
                    return Err(json_err(
                        StatusCode::FORBIDDEN,
                        "conflicting user identity headers",
                    ));
                }
            }
        }
    }

    Ok(())
}

const DASHBOARD_TOKEN_PREFIX: &str = "monarr_dash_";

fn is_lower_hex_64(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_valid_dashboard_token_literal(tok: &str) -> bool {
    tok.strip_prefix(DASHBOARD_TOKEN_PREFIX)
        .is_some_and(is_lower_hex_64)
}

fn sha256_lower_hex(input: &[u8]) -> String {
    use std::fmt::Write as _;
    let digest = Sha256::digest(input);
    let mut out = String::with_capacity(64);
    for byte in digest {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn has_reserved_dashboard_credential(headers: &HeaderMap) -> bool {
    let auth_has_dash = headers.get_all(header::AUTHORIZATION).iter().any(|v| {
        v.to_str().ok().is_some_and(|raw| {
            let trimmed = raw.trim();
            trimmed
                .get(..7)
                .is_some_and(|p| p.eq_ignore_ascii_case("bearer "))
                && trimmed[7..]
                    .trim()
                    .get(..DASHBOARD_TOKEN_PREFIX.len())
                    .is_some_and(|p| p.eq_ignore_ascii_case(DASHBOARD_TOKEN_PREFIX))
        })
    });
    let api_key_has_dash = headers.get_all("x-api-key").iter().any(|v| {
        v.to_str().ok().is_some_and(|raw| {
            raw.trim()
                .get(..DASHBOARD_TOKEN_PREFIX.len())
                .is_some_and(|p| p.eq_ignore_ascii_case(DASHBOARD_TOKEN_PREFIX))
        })
    });
    auth_has_dash || api_key_has_dash
}

fn validate_dashboard_bearer_token(cfg: &crate::WebConfig, headers: &HeaderMap) -> bool {
    if cfg.auth_bypass_local_lan {
        return false;
    }
    if cfg
        .auth_token
        .as_ref()
        .is_none_or(|t| t.expose_secret().trim().is_empty())
    {
        return false;
    }
    let Some(expected_digest) = cfg
        .dashboard_token_sha256
        .as_deref()
        .filter(|d| is_lower_hex_64(d))
    else {
        return false;
    };
    let mut auth_headers = headers.get_all(header::AUTHORIZATION).iter();
    let Some(first) = auth_headers.next() else {
        return false;
    };
    if auth_headers.next().is_some() {
        return false;
    }
    let Ok(raw) = first.to_str() else {
        return false;
    };
    let Some(tok) = raw.strip_prefix("Bearer ") else {
        return false;
    };
    if !is_valid_dashboard_token_literal(tok) {
        return false;
    }
    SecretString::new(sha256_lower_hex(tok.as_bytes()))
        == SecretString::new(expected_digest.to_string())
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
    req.extensions_mut()
        .remove::<crate::dashboard::DashboardRead>();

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

    let is_dashboard_health_route = path == "/api/v1/dashboard/health";
    let has_reserved_dash = has_reserved_dashboard_credential(req.headers());
    if has_reserved_dash || is_dashboard_health_route {
        if !validate_dashboard_bearer_token(eff_cfg, req.headers()) {
            return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
        }
        let is_allowed_dashboard_route = method == Method::GET
            && (path == "/api/v1/dashboard/health" || path == "/api/v1/metrics");
        if !is_allowed_dashboard_route {
            return json_err(
                StatusCode::FORBIDDEN,
                "forbidden: dashboard token not permitted on this route",
            );
        }
        let has_upgrade_connection = req
            .headers()
            .get(header::CONNECTION)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| {
                v.split(',')
                    .any(|part| part.trim().eq_ignore_ascii_case("upgrade"))
            });
        if req.uri().query().is_some()
            || req.headers().contains_key(header::COOKIE)
            || req.headers().contains_key(header::UPGRADE)
            || has_upgrade_connection
            || req.headers().contains_key("x-api-key")
            || req.headers().contains_key("x-emby-authorization")
            || req.headers().contains_key(header::PROXY_AUTHORIZATION)
        {
            return json_err(
                StatusCode::FORBIDDEN,
                "forbidden: unsupported request attributes for dashboard token",
            );
        }
        req.extensions_mut().insert(crate::dashboard::DashboardRead);
        return next.run(req).await;
    }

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
    let is_mcp_http_post =
        method == Method::POST && path == st.mcp.as_ref().map_or("/mcp", |m| m.http_path());
    let is_self_authed = is_self_authed_external_route(eff_cfg, &method, &path)
        || (is_mcp_http_post && principal.as_ref().is_none_or(|p| p.is_admin));
    let is_compat_key = is_compat_api_key_route(&path);
    let is_seerr_path = path == "/seerr" || path.starts_with("/seerr/");
    let has_seerr_api_key = has_seerr_api_key_credential(req.headers(), req.uri().query());
    let is_media_path = path == "/media" || path.starts_with("/media/");
    let is_livetv_watch_ticket = is_livetv_watch_ticket_request(&method, &path, req.uri().query());

    // A revoked/invalid session cookie on /seerr, /media, or non-public protected routes
    // must never fall through to LAN bypass or API-key auth.
    let revoked_session_cookie = cookie_tok.is_some() && principal.is_none();
    if is_seerr_path && eff_cfg.enable_seerr_compat && revoked_session_cookie {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }

    if principal.is_none()
        && has_lan_bypass
        && !(revoked_session_cookie && !is_public && !is_self_authed && !is_livetv_watch_ticket)
    {
        principal = Some(AuthPrincipal::lan_bypass());
        if eff_cfg.auth_token != st.cfg.auth_token || !st.cfg.auth_bypass_local_lan {
            if let Ok(hv) = HeaderValue::from_str(&SESSION_AUTH_NONCE) {
                req.headers_mut().insert(INTERNAL_SESSION_AUTH_HEADER, hv);
            }
        }
    } else if principal.is_none() && !has_configured_token {
        if is_public && path != "/api/v1/auth/me" {
            // Public static/health/login routes do not need a DB auth-state check
            // when no session cookie or bearer credential was supplied.
        } else {
            match st.control.seerr_auth_check().await {
                Ok(v) => {
                    let has_users = v
                        .get("users_total")
                        .and_then(Value::as_u64)
                        .is_some_and(|n| n > 0)
                        || v.get("setup_required").and_then(Value::as_bool) == Some(false);
                    if !has_users
                        && crate::middleware::allows_zero_user_direct_loopback(
                            eff_cfg,
                            req.headers(),
                            peer_ip,
                        )
                    {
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
                    } else if !(is_public
                        || is_self_authed
                        || is_compat_key
                        || is_media_path
                        || is_livetv_watch_ticket
                        || (eff_cfg.enable_seerr_compat
                            && is_public_seerr_compat_route(&method, &path, false)))
                    {
                        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
                    }
                }
                Err(e) if e.is_module_unavailable() => {
                    tracing::warn!(
                        error = %e,
                        path = %path,
                        "seerr_auth_check module unavailable without web.auth_token; failing closed"
                    );
                    if !(is_public
                        || is_self_authed
                        || is_compat_key
                        || is_media_path
                        || is_livetv_watch_ticket
                        || (eff_cfg.enable_seerr_compat
                            && is_public_seerr_compat_route(&method, &path, false)))
                    {
                        return json_err(
                            StatusCode::UNAUTHORIZED,
                            "authentication required: configure web.auth_token or enable requests module",
                        );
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
            } else {
                return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
            }
        } else if !is_public
            && !is_self_authed
            && !is_compat_key
            && !is_media_path
            && !is_livetv_watch_ticket
        {
            let resp = json_err(StatusCode::UNAUTHORIZED, "unauthorized");
            return if path == "/api/v1/requests/mine" {
                with_no_store_private(resp)
            } else {
                resp
            };
        }
    }

    if let Some(ref p) = principal {
        if is_seerr_path && !eff_cfg.enable_seerr_compat {
            return StatusCode::NOT_FOUND.into_response();
        }
        let is_seerr_session = p.kind == "session" && is_seerr_path;
        let allowed = if is_seerr_session {
            let is_manager = p.role.eq_ignore_ascii_case("manager");
            eff_cfg.enable_requests_portal
                && eff_cfg.enable_seerr_compat
                && p.user_id.as_deref().is_some_and(|id| !id.trim().is_empty())
                && !has_seerr_api_key
                && (p.is_admin || seerr_session_allowed_route(&method, &path, false, is_manager))
        } else {
            let is_manager = p.role.eq_ignore_ascii_case("manager");
            let requester_media_allowed = p.allows_media_playback()
                && ((is_media_path
                    && is_requester_playback_route(&method, &path, p.user_id.as_deref()))
                    || is_library_playback_provenance_route(&method, &path));
            p.is_admin
                || is_portal_allowed_route(&method, &path)
                || (is_manager && is_manager_allowed_route(&method, &path))
                || requester_media_allowed
                || is_self_authed
        };
        if !allowed {
            return json_err(
                StatusCode::FORBIDDEN,
                "forbidden: admin role required for this endpoint",
            );
        }
        if p.is_admin && !is_seerr_session {
            if let Ok(hv) = HeaderValue::from_str(&SESSION_AUTH_NONCE) {
                req.headers_mut().insert(INTERNAL_SESSION_AUTH_HEADER, hv);
            }
        }
    }

    let mut playback_grant = None;
    if is_media_path {
        // A direct local client gets a principal above when LAN bypass is
        // enabled. Media requests must respect the same opt-in as other routes.
        let has_admin_principal = principal.as_ref().is_some_and(|p| p.is_admin);
        let has_requester_playback = !has_admin_principal
            && principal.as_ref().is_some_and(|p| {
                p.allows_media_playback()
                    && is_requester_playback_route(&method, &path, p.user_id.as_deref())
            });
        let has_session_playback = principal.as_ref().is_some_and(|p| {
            p.kind == "session"
                && (p.is_admin
                    || (p.allows_media_playback()
                        && is_requester_playback_route(&method, &path, p.user_id.as_deref())))
        });
        let has_unprivileged_session = principal
            .as_ref()
            .is_some_and(|p| p.kind == "session" && !p.is_admin && !p.allows_media_playback());
        let has_valid_query_tok = has_configured_token
            && extract_query_param(req.uri().query(), "token")
                .as_deref()
                .is_some_and(|t| check_ws_query_token(eff_cfg, Some(t)));
        // A revoked or invalid session cookie on /media must fail closed rather
        // than falling back to a standalone playback ticket.
        if cookie_tok.is_some()
            && principal.is_none()
            && !matches_admin_token
            && !has_valid_query_tok
        {
            return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
        }
        let store = req.extensions().get::<Arc<PlaybackTickets>>();
        let session_ticket_scope = if has_session_playback {
            cookie_tok.clone().or_else(|| bearer.clone())
        } else {
            None
        };
        let has_playback_ticket = !has_unprivileged_session
            && matches!(method, Method::GET | Method::HEAD)
            && has_configured_token
            && store
                .zip(eff_cfg.auth_token.as_ref())
                .is_some_and(|(tickets, token)| {
                    tickets.allows(token, session_ticket_scope.as_deref(), &path, req.headers())
                });
        if method == Method::GET
            && (matches_admin_token || has_session_playback)
            && req
                .headers()
                .get("x-monarr-playback")
                .is_some_and(|h| h == "1")
        {
            if let (Some(store), Some((file, "media-info"))) = (store, video_path(&path)) {
                let secure = is_request_secure_for_cfg(req.headers(), eff_cfg, peer_ip);
                playback_grant = Some((Arc::clone(store), session_ticket_scope, file, secure));
            }
        }
        if has_admin_principal
            || has_requester_playback
            || has_valid_query_tok
            || has_playback_ticket
        {
            let is_file_ticket_only = has_playback_ticket
                && !has_admin_principal
                && !has_requester_playback
                && !has_valid_query_tok;
            if let Some(ref p) = principal {
                if p.kind == "session" {
                    let Some(raw_uid) = p.user_id.as_deref() else {
                        return json_err(StatusCode::UNAUTHORIZED, "missing authenticated user id");
                    };
                    let uid = match validate_media_uid(raw_uid) {
                        Ok(uid) => uid,
                        Err(resp) => return resp,
                    };
                    if let Err(resp) = enforce_media_user_binding(req.headers(), &uid) {
                        return resp;
                    }
                    req.headers_mut().remove("x-monarr-user");
                    let Ok(hv) = HeaderValue::from_str(&uid) else {
                        return json_err(StatusCode::BAD_REQUEST, "invalid authenticated user id");
                    };
                    req.headers_mut().insert("x-monarr-user", hv);
                } else if p.is_admin
                    && matches!(p.kind.as_str(), "admin_token" | "lan_bypass")
                    && path.starts_with("/media/reader/")
                {
                    let admin_uid = if p.kind == "lan_bypass" {
                        "lan-admin"
                    } else {
                        "admin-token"
                    };
                    if let Err(resp) = enforce_media_user_binding(req.headers(), admin_uid) {
                        return resp;
                    }
                    req.headers_mut().remove("x-monarr-user");
                    req.headers_mut()
                        .insert("x-monarr-user", HeaderValue::from_static(admin_uid));
                }
            } else if is_file_ticket_only {
                if let Err(resp) = enforce_media_user_binding(req.headers(), "default") {
                    return resp;
                }
                req.headers_mut().remove("x-monarr-user");
            }
            if let Ok(hv) = HeaderValue::from_str(&SESSION_AUTH_NONCE) {
                req.headers_mut().insert(INTERNAL_SESSION_AUTH_HEADER, hv);
            }
        } else if is_media_public_info_route(&method, &path)
            || (cookie_tok.is_none()
                && principal.is_none()
                && (is_jellyfin_prelogin_route(&method, &path)
                    || has_jellyfin_auth_credential(req.headers(), req.uri().query())))
        {
            // Let MediaServerEngine / jellyfin_livetv_router perform their own fail-closed
            // Jellyfin/Emby/LiveTV credential verification without internal session bypass.
        } else {
            return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
        }
    }

    req.extensions_mut().insert(principal);
    let mut response = next.run(req).await;
    if response.status().is_success() {
        if let (Some((store, session_scope, file, secure)), Some(token)) =
            (playback_grant, &eff_cfg.auth_token)
        {
            if let Some(cookie) = store.issue(token, session_scope.as_deref(), file, secure) {
                response.headers_mut().append(header::SET_COOKIE, cookie);
                response.headers_mut().insert(
                    header::CACHE_CONTROL,
                    HeaderValue::from_static("private, no-store"),
                );
            }
        }
    }
    response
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
        .route("/api/v1/auth/bootstrap", post(api_auth_bootstrap))
        .route("/api/v1/auth/ws-ticket", post(api_auth_ws_ticket))
        .route("/api/v1/auth/login", post(api_auth_login))
        .route("/api/v1/auth/logout", post(api_auth_logout))
        .route("/api/v1/auth/plex/pin", post(api_auth_plex_pin_create))
        .route("/api/v1/auth/plex/pin/{id}", get(api_auth_plex_pin_check))
        .route(
            "/api/v1/auth/plex/friends",
            get(api_auth_plex_friends).post(api_auth_plex_import_selected),
        )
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
        .route("/api/v1/users/{id}/quota", get(api_user_quota_by_id))
        .route("/api/v1/users/{id}/watchlist", get(api_user_watchlist))
        .route(
            "/api/v1/users/{id}/settings/{section}",
            get(api_user_settings_get)
                .put(api_user_settings_update)
                .patch(api_user_settings_update),
        )
        .route(
            "/api/v1/auth/invites",
            get(api_auth_invites_list).post(api_auth_invites_create),
        )
        .route("/api/v1/auth/invites/{id}", delete(api_auth_invites_delete))
        .route("/api/v1/auth/invite/redeem", post(api_auth_invite_redeem))
        .route("/api/v1/requests/quota", get(api_requests_quota))
        .route("/api/v1/requests/count", get(api_seerr_requests_count))
        .route("/api/v1/requests/mine", get(api_requests_mine))
        .route("/api/v1/requests/tracking", get(tracking::list))
        .route("/api/v1/requests/discover", get(api_requests_discover))
        .route(
            "/api/v1/requests/rules",
            get(api_seerr_rules_list).post(api_seerr_rules_create),
        )
        .route(
            "/api/v1/requests/rules/{rule_id}",
            put(api_seerr_rules_update)
                .patch(api_seerr_rules_update)
                .delete(api_seerr_rules_delete),
        )
        .route(
            "/api/v1/requests/blocklist",
            get(api_seerr_blocklist_list).post(api_seerr_blocklist_add),
        )
        .route(
            "/api/v1/requests/blocklist/{tmdb_id}",
            delete(api_seerr_blocklist_delete),
        )
        .route("/api/v1/requests/{id}/retry", post(api_seerr_request_retry))
        .route(
            "/api/v1/requests/suggestions",
            get(suggestions::api_requests_suggestions_get)
                .put(suggestions::api_requests_suggestions_put),
        )
        .route(
            "/api/v1/requests/sync-availability",
            post(api_seerr_requests_sync_availability),
        )
        .route(
            "/api/v1/request/sync-availability",
            post(api_seerr_requests_sync_availability),
        )
        .route(
            "/api/v1/watchlist",
            get(api_watchlist_list).post(api_watchlist_add),
        )
        .route("/api/v1/watchlist/{tmdb_id}", delete(api_watchlist_delete))
        .route("/api/v1/discover/genres", get(api_discover_genres))
        .route("/api/v1/discover/search", get(api_requests_discover))
        .route("/api/v1/discover/{category}", get(api_discover_category))
        .route("/api/v1/discover/{kind}/{id}", get(api_discover_detail))
        .route(
            "/api/v1/request",
            get(api_seerr_requests_list).post(api_seerr_requests_submit),
        )
        .route(
            "/api/v1/request/{id}",
            get(api_seerr_request_get)
                .patch(api_seerr_request_edit)
                .put(api_seerr_request_edit)
                .delete(api_seerr_request_delete),
        )
        .route("/api/v1/request/{id}/retry", post(api_seerr_request_retry))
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
        .route(
            "/api/v1/issues/comments/{comment_id}",
            get(api_issue_comment_get)
                .patch(api_issue_comment_update)
                .put(api_issue_comment_update)
                .delete(api_issue_comment_delete),
        )
        .route(
            "/api/v1/issues/{id}",
            get(api_issue_get).delete(api_issue_delete),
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
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    Extension(principal): Extension<Option<AuthPrincipal>>,
    headers: HeaderMap,
) -> Response {
    let eff_cfg = eff_cfg_ext
        .as_ref()
        .map(|Extension(c)| c.0.as_ref())
        .unwrap_or(&st.cfg);
    let raw_peer_ip = connect_info.map(|Extension(ConnectInfo(sa))| sa.ip());
    if let Some(p) = principal {
        if check_auth(eff_cfg, &headers) || p.kind == "session" {
            // The member portal cannot fetch the admin module list. Its existing
            // quota check already tells us whether Requests is explicitly off.
            let (quota, requests_available) = if let Some(ref uid) = p.user_id {
                match st.control.seerr_user_quota(uid).await {
                    Ok(quota) => (Some(quota), Some(true)),
                    Err(err) if err.is_module_unavailable() => (None, Some(false)),
                    Err(_) => (None, None),
                }
            } else {
                (None, None)
            };
            let setup_required = if p.kind != "session" {
                st.control
                    .seerr_auth_check()
                    .await
                    .ok()
                    .and_then(|v| {
                        let zero_users = v.get("users_total").and_then(Value::as_u64) == Some(0);
                        v.get("setup_required")
                            .and_then(Value::as_bool)
                            .map(|sr| sr && zero_users)
                    })
                    .unwrap_or(false)
            } else {
                false
            };
            return Json(json!({
                "authenticated": true,
                "auth_required": true,
                "setup_required": setup_required,
                "kind": p.kind,
                "user_id": p.user_id,
                "username": p.username,
                "role": p.role,
                "is_admin": p.is_admin,
                "allow_playback": p.allows_media_playback(),
                "movie_quota_limit": p.movie_quota_limit,
                "tv_quota_limit": p.tv_quota_limit,
                "quota": quota,
                "requests_available": requests_available,
                "user": p.raw_user,
            }))
            .into_response();
        }
    }
    let auth_check = st.control.seerr_auth_check().await.ok();
    let setup_required = auth_check
        .as_ref()
        .and_then(|v| v.get("setup_required"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let zero_users = auth_check
        .as_ref()
        .and_then(|v| v.get("users_total"))
        .and_then(Value::as_u64)
        .is_none_or(|n| n == 0)
        && auth_check
            .as_ref()
            .and_then(|v| v.get("admins_total"))
            .and_then(Value::as_u64)
            .is_none_or(|n| n == 0);
    let loopback_onboarding = setup_required
        && zero_users
        && crate::middleware::allows_zero_user_direct_loopback_with_peer(
            eff_cfg,
            &headers,
            raw_peer_ip,
        );
    // No principal means the middleware found a configured token or local
    // users and no valid credential: the UI must show the sign-in gate.
    Json(json!({
        "authenticated": false,
        "auth_required": true,
        "setup_required": setup_required,
        "loopback_onboarding": loopback_onboarding,
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
struct Day0BootstrapBody {
    username: String,
    password: String,
    #[serde(default)]
    bootstrap_token: Option<String>,
}

async fn api_auth_bootstrap(
    State(st): State<WebAppState>,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    ip_limiter: Option<Extension<Arc<AuthIpLimiter>>>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    Extension(principal): Extension<Option<AuthPrincipal>>,
    headers: HeaderMap,
    Json(body): Json<Day0BootstrapBody>,
) -> Response {
    let eff_cfg = eff_cfg_ext
        .as_ref()
        .map(|Extension(c)| c.0.as_ref())
        .unwrap_or(&st.cfg);
    let raw_sa = connect_info.map(|Extension(ConnectInfo(sa))| sa);
    let raw_peer_ip = raw_sa.map(|sa| sa.ip());
    let peer_ip = resolve_request_client_ip(raw_sa, &headers, eff_cfg.trusted_proxy_hops);
    if !check_auth_ip_rate_limit(ip_limiter.as_ref().map(|Extension(l)| l.as_ref()), peer_ip) {
        return json_err(
            StatusCode::TOO_MANY_REQUESTS,
            "too many authentication attempts; try again later",
        );
    }

    // Strict browser CSRF guard even before a session cookie exists: block cross-site
    // fetches and require matching Origin whenever browser fetch/origin headers appear.
    if headers
        .get("sec-fetch-site")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("cross-site"))
    {
        return json_err(StatusCode::FORBIDDEN, "cross-origin request blocked (CSRF)");
    }
    let has_browser_context = headers.contains_key(header::ORIGIN)
        || headers.contains_key("sec-fetch-site")
        || headers.contains_key("sec-fetch-mode")
        || headers.contains_key(header::REFERER);
    if has_browser_context {
        let exp_scheme = crate::middleware::expected_origin_scheme(eff_cfg, &headers, raw_peer_ip);
        let origin_ok = headers
            .get(header::ORIGIN)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|origin_str| {
                headers
                    .get(header::HOST)
                    .and_then(|v| v.to_str().ok())
                    .is_some_and(|host_str| {
                        crate::middleware::is_same_origin_header(origin_str, host_str, exp_scheme)
                    })
            });
        if !origin_ok {
            return json_err(
                StatusCode::FORBIDDEN,
                "cross-origin request blocked (CSRF): matching Origin header required",
            );
        }
    }

    let auth_state = match st.control.seerr_auth_check().await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    let setup_required = auth_state
        .get("setup_required")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let has_existing_users = auth_state
        .get("users_total")
        .and_then(Value::as_u64)
        .is_some_and(|n| n > 0)
        || auth_state
            .get("admins_total")
            .and_then(Value::as_u64)
            .is_some_and(|n| n > 0);
    if !setup_required || has_existing_users {
        return json_err(
            StatusCode::CONFLICT,
            "Initial administrator setup is already complete. Sign in with your account.",
        );
    }

    let supplied_tok = body
        .bootstrap_token
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let body_tok_matches = supplied_tok.is_some_and(|tok| {
        eff_cfg.auth_token.as_ref().is_some_and(|expected| {
            !expected.is_empty() && SecretString::new(tok.to_string()) == *expected
        })
    });
    let header_admin_ok =
        principal.as_ref().is_some_and(|p| p.is_admin) || check_auth(eff_cfg, &headers);
    let direct_loopback_ok = supplied_tok.is_none()
        && crate::middleware::allows_zero_user_direct_loopback_with_peer(
            eff_cfg,
            &headers,
            raw_peer_ip,
        );
    if !body_tok_matches && !header_admin_ok && !direct_loopback_ok {
        return json_err(
            StatusCode::UNAUTHORIZED,
            if supplied_tok.is_some() {
                "That bootstrap token didn't match. Check bootstrap.token and try again."
            } else {
                "Enter the one-time bootstrap token from bootstrap.token to set up Monarr over the network."
            },
        );
    }

    let username = body.username.trim();
    if username.is_empty() || body.password.is_empty() {
        return json_err(
            StatusCode::BAD_REQUEST,
            "Choose an administrator username and password.",
        );
    }
    if username.starts_with("__") {
        return json_err(
            StatusCode::BAD_REQUEST,
            "Choose a username without the reserved __ prefix.",
        );
    }
    if body.password.len() > 1024 || body.password.chars().count() < 8 {
        return json_err(
            StatusCode::BAD_REQUEST,
            "Choose a password with at least 8 characters (1,024 bytes max).",
        );
    }

    let created = match st
        .control
        .seerr_create_user(json!({
            "username": username,
            "password": body.password,
            "role": "admin",
            "enabled": true,
        }))
        .await
    {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };

    match st
        .control
        .seerr_authenticate_local(username, &body.password)
        .await
    {
        Ok(sess) => {
            let mut resp_headers = HeaderMap::new();
            attach_session_cookie_from_value(
                &mut resp_headers,
                eff_cfg,
                &headers,
                raw_peer_ip,
                &sess,
            );
            with_no_store_private(
                (
                    StatusCode::CREATED,
                    resp_headers,
                    Json(json!({
                        "ok": true,
                        "authenticated": true,
                        "user": sess.get("user").unwrap_or(&created),
                    })),
                )
                    .into_response(),
            )
        }
        Err(e) => monarr_err_response(&e),
    }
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
    if username.starts_with("__") {
        return json_err(StatusCode::UNAUTHORIZED, "invalid credentials");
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
        match st.control.seerr_logout_session(&tok).await {
            Ok(v) => v.get("revoked").and_then(Value::as_bool).unwrap_or(false),
            Err(e) => return monarr_err_response(&e),
        }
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
    pin_state: Option<Extension<Arc<PlexPinPollLimiter>>>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    headers: HeaderMap,
) -> Response {
    let eff_cfg = eff_cfg_ext
        .as_ref()
        .map(|Extension(c)| c.0.as_ref())
        .unwrap_or(&st.cfg);
    if !eff_cfg.enable_requests_portal {
        return json_err(StatusCode::FORBIDDEN, "requests portal is disabled");
    }
    let raw_sa = connect_info.map(|Extension(ConnectInfo(sa))| sa);
    let peer_ip = resolve_request_client_ip(raw_sa, &headers, eff_cfg.trusted_proxy_hops);
    if !check_auth_ip_rate_limit(ip_limiter.as_ref().map(|Extension(l)| l.as_ref()), peer_ip) {
        return json_err(
            StatusCode::TOO_MANY_REQUESTS,
            "too many plex pin requests; try again later",
        );
    }
    let mut pin = match st.control.plex_auth_pin_create().await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    let mut resp_headers = HeaderMap::new();
    if let Some(id) = pin.get("id").and_then(Value::as_u64) {
        let ttl = pin
            .get("expires_at")
            .and_then(Value::as_str)
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .and_then(|at| at.signed_duration_since(chrono::Utc::now()).to_std().ok())
            .map_or(PLEX_PIN_NONCE_TTL, |left| left.min(PLEX_PIN_NONCE_TTL));
        let nonce = plex_pin_state(pin_state.as_ref()).issue_nonce(id, ttl);
        let secure = is_request_secure_for_cfg(&headers, eff_cfg, raw_sa.map(|sa| sa.ip()));
        let cookie = build_plex_pin_cookie(id, &nonce, ttl.as_secs(), secure);
        if let Ok(hv) = HeaderValue::from_str(&cookie) {
            resp_headers.append(header::SET_COOKIE, hv);
        }
        if let Some(obj) = pin.as_object_mut() {
            obj.insert("pin_nonce".to_string(), json!(nonce));
        }
    }
    with_no_store_private((StatusCode::OK, resp_headers, Json(pin)).into_response())
}

fn plex_pin_state(ext: Option<&Extension<Arc<PlexPinPollLimiter>>>) -> &PlexPinPollLimiter {
    ext.map_or(&*PLEX_PIN_POLL_LIMITER, |Extension(s)| s.as_ref())
}

#[derive(Debug, Default, Deserialize)]
struct PlexPinCheckQuery {
    apply: Option<bool>,
}

#[allow(clippy::too_many_arguments)]
async fn api_auth_plex_pin_check(
    State(st): State<WebAppState>,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    pin_limiter: Option<Extension<Arc<PlexPinPollLimiter>>>,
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
    let pin_state = plex_pin_state(pin_limiter.as_ref());
    if !pin_state.check(peer_ip, id) {
        return json_err(
            StatusCode::TOO_MANY_REQUESTS,
            "too many plex pin check attempts; try again later",
        );
    }
    if q.apply.unwrap_or(false) {
        if let Err(r) = require_admin_with_cfg(eff_cfg, &headers, principal.as_ref()) {
            return r;
        }
        return (
            StatusCode::METHOD_NOT_ALLOWED,
            [(header::ALLOW, "POST")],
            Json(json!({
                "error": "PIN apply is not allowed on GET; use POST /api/v1/plex/auth/pin/{id}/apply"
            })),
        )
            .into_response();
    }
    if !eff_cfg.enable_requests_portal {
        return json_err(StatusCode::FORBIDDEN, "requests portal is disabled");
    }
    if !pin_state.nonce_matches(id, presented_plex_pin_nonce(&headers, id)) {
        return json_err(
            StatusCode::FORBIDDEN,
            "this Plex PIN expired or was not started by this client; start the sign-in again",
        );
    }
    let mut pin_val = match st.control.plex_auth_pin_check(id, false, None).await {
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
        .seerr_authenticate_local(internal_plex_pin_sentinel(), &pin_token_or_id)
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
            // One login per PIN: the nonce must not bring the session back after a logout.
            pin_state.forget_nonce(id);
            let secure = is_request_secure_for_cfg(&headers, eff_cfg, raw_sa.map(|sa| sa.ip()));
            if let Ok(hv) = HeaderValue::from_str(&build_plex_pin_cookie(id, "", 0, secure)) {
                resp_headers.append(header::SET_COOKIE, hv);
            }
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

async fn api_auth_plex_friends(
    State(st): State<WebAppState>,
    Extension(principal): Extension<Option<AuthPrincipal>>,
    headers: HeaderMap,
) -> Response {
    if let Err(r) = require_admin(&st, &headers, principal.as_ref()) {
        return r;
    }
    json_control_result(
        st.control
            .seerr_create_user(json!({ "__action": "preview_plex_friends" }))
            .await,
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PlexFriendSelection {
    friends: Vec<SelectedPlexFriend>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SelectedPlexFriend {
    id: String,
    username: String,
}

async fn api_auth_plex_import_selected(
    State(st): State<WebAppState>,
    Extension(principal): Extension<Option<AuthPrincipal>>,
    headers: HeaderMap,
    Json(selection): Json<PlexFriendSelection>,
) -> Response {
    if let Err(r) = require_admin(&st, &headers, principal.as_ref()) {
        return r;
    }
    if !(1..=500).contains(&selection.friends.len()) {
        return json_err(
            StatusCode::BAD_REQUEST,
            "Select between 1 and 500 Plex friends.",
        );
    }
    let mut ids = std::collections::HashSet::with_capacity(selection.friends.len());
    let mut friends = Vec::with_capacity(selection.friends.len());
    for friend in &selection.friends {
        let id = friend.id.trim();
        let username = friend.username.trim();
        if id.is_empty() || username.is_empty() || !ids.insert(id) {
            return json_err(
                StatusCode::BAD_REQUEST,
                "The selection has a missing name, missing ID or duplicate friend. Refresh the list and select again.",
            );
        }
        friends.push(json!({ "id": id, "username": username }));
    }
    json_control_result(
        st.control
            .seerr_create_user(json!({
                "__action": "import_selected_plex_friends",
                "friends": friends,
            }))
            .await,
    )
}

async fn api_auth_plex_import_friends(
    State(st): State<WebAppState>,
    Extension(principal): Extension<Option<AuthPrincipal>>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Response {
    if let Err(r) = require_admin(&st, &headers, principal.as_ref()) {
        return r;
    }
    // The legacy aliases import everyone. Never silently widen a selection
    // or malformed payload to the entire friends list.
    let payload = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    if uri.query().is_some_and(|q| !q.is_empty())
        || !payload.as_object().is_some_and(|obj| obj.is_empty())
    {
        return json_err(
            StatusCode::BAD_REQUEST,
            "This endpoint imports every eligible friend. Use /api/v1/auth/plex/friends to choose accounts.",
        );
    }
    match st
        .control
        .seerr_create_user(json!({ "__action": "import_plex_friends" }))
        .await
    {
        Ok(v) => {
            let Some(count) = ["imported_count", "friends_imported", "imported"]
                .iter()
                .find_map(|key| v.get(*key).and_then(Value::as_u64))
                .or_else(|| v.get("users")?.as_array().map(|users| users.len() as u64))
            else {
                return json_err(
                    StatusCode::BAD_GATEWAY,
                    "Plex did not confirm the import count. Check Users before retrying.",
                );
            };
            Json(json!({ "ok": true, "imported_count": count, "result": v })).into_response()
        }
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
    if body.get("__action").is_some() {
        return json_err(
            StatusCode::BAD_REQUEST,
            "Use the Plex friends import page to import accounts.",
        );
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
    if let Err(r) = refuse_own_password_without_current(principal.as_ref(), &id, &body) {
        return r;
    }
    if let Err(r) = refuse_self_demote_or_disable(principal.as_ref(), &id, &body) {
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
    if is_own_account(principal.as_ref(), &id) {
        return json_err(
            StatusCode::FORBIDDEN,
            "cannot delete or demote your own admin account",
        );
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
        return json_control_result(st.control.seerr_user_quota(uid).await);
    }
    if let Err(r) = require_admin(&st, &headers, principal.as_ref()) {
        return r;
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

pub(crate) mod tracking;

fn filter_sort(arr: &mut Vec<Value>, q: &DiscoverQuery) {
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
            "year" | "release_date" | "newest" => {
                arr.sort_by_key(|b| std::cmp::Reverse(item_year(b).unwrap_or(0)))
            }
            "rating" | "vote_average" => arr.sort_by(|a, b| {
                let ra = a.get("vote_average").and_then(Value::as_f64).unwrap_or(0.0);
                let rb = b.get("vote_average").and_then(Value::as_f64).unwrap_or(0.0);
                rb.partial_cmp(&ra).unwrap_or(std::cmp::Ordering::Equal)
            }),
            _ => {}
        }
    }
}

async fn enrich_discover_value(
    st: &WebAppState,
    mut val: Value,
    q: &DiscoverQuery,
    apply_filter_sort_page: bool,
) -> Value {
    let tracking = st.control.request_tracking().await;
    // A native lookup has already done all local reads. Legacy adapters retain
    // their existing behavior, including sort and pagination.
    let (lib_items, req_items, plex_items) = if matches!(&tracking, Ok(None)) {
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
            Ok(v) => match v.get("items") {
                Some(Value::Array(arr)) => arr.clone(),
                Some(Value::Object(map)) => map.values().cloned().collect(),
                _ => Vec::new(),
            },
            Err(_) => Vec::new(),
        };

        (lib_items, req_items, plex_items)
    } else {
        (Vec::new(), Vec::new(), Vec::new())
    };
    let lookup = tracking
        .as_ref()
        .ok()
        .and_then(|v| v.as_ref())
        .map(tracking::Index::new);
    let enrich_one = |item: &mut Value| {
        if let Some(index) = &lookup {
            index.enrich(item, q.kind.as_deref().unwrap_or("movie"));
            return;
        }
        if tracking.is_err() {
            tracking::clear(item, "unknown");
            return;
        }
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

    let list_key = if val.get("candidates").and_then(Value::as_array).is_some() {
        Some("candidates")
    } else if val.get("results").and_then(Value::as_array).is_some() {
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
                filter_sort(&mut arr, q);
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

async fn studio_movies(
    st: &WebAppState,
    cache: &WebReadCache,
    q: &DiscoverQuery,
    query: &str,
) -> Result<Value> {
    let page = q.page.unwrap_or(1).clamp(1, 500);
    let sort = match q.sort.as_deref() {
        Some("title" | "title_asc") => "title.asc",
        Some("year" | "release_date" | "newest") => "primary_release_date.desc",
        Some("rating" | "vote_average") => "vote_average.desc",
        _ => "popularity.desc",
    };
    let studio = async {
        let Some((name, companies)) = studios::resolve(st, cache, query).await? else {
            return Ok(None);
        };
        let movies = st
            .control
            .submit_request(json!({
                "__discover": {
                    "mode": "studio_search", "kind": "movie", "studio": companies,
                    "page": page, "year": q.year, "genre": q.genre, "sort": sort,
                }
            }))
            .await?;
        Ok(Some((name, movies)))
    };
    // Title lookup has one small result set. Keep it available on the first
    // page even if the studio provider is unavailable, and vice versa.
    let titles = async {
        if page == 1 {
            st.control.metadata_lookup("movie", query, q.year).await
        } else {
            Ok(json!({"kind":"movie", "query":query, "year":q.year}))
        }
    };
    let (studio, titles) = tokio::join!(studio, titles);
    let (name, mut movies) = match studio {
        Ok(Some(found)) => found,
        Err(e) if page > 1 => return Err(e),
        Ok(None) if page > 1 => {
            let titles = st.control.metadata_lookup("movie", query, q.year).await?;
            return Ok(enrich_discover_value(st, titles, q, true).await);
        }
        _ => return Ok(enrich_discover_value(st, titles?, q, true).await),
    };
    let mut candidates = Vec::new();
    let mut seen = std::collections::HashSet::new();
    if let Some(rows) = movies["results"].as_array_mut() {
        for mut row in rows.drain(..) {
            let Some(id) = row["id"].as_u64().filter(|&n| n > 0) else {
                continue;
            };
            if row["adult"] == true || !seen.insert(id) {
                continue;
            }
            row["tmdb_id"] = json!(id);
            row["kind"] = json!("movie");
            row["studio_match"] = json!(true);
            candidates.push(row);
        }
    }
    if page == 1 && candidates.is_empty() {
        return Ok(enrich_discover_value(st, titles?, q, true).await);
    }
    let mut result = titles.unwrap_or_else(|_| json!({"kind":"movie", "query":query}));
    if let Some(rows) = result["candidates"].as_array_mut() {
        filter_sort(rows, q);
        candidates.extend(
            rows.drain(..)
                .filter(|r| r["tmdb_id"].as_u64().is_none_or(|id| seen.insert(id))),
        );
    }
    result["studio"] = json!(name);
    result["page"] = json!(page);
    result["total_pages"] = json!(movies["total_pages"].as_u64().unwrap_or(1).clamp(1, 500));
    if let Some(total) = movies["total_results"].as_u64() {
        result["total_results"] = json!(total);
    }
    result["candidates"] = Value::Array(candidates);
    // TMDB paged the studio results already. Do not slice the combined page again.
    Ok(enrich_discover_value(st, result, q, false).await)
}

async fn api_requests_discover(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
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
        let result = if kind == "movie" {
            studio_movies(&st, &cache, &q, query).await
        } else {
            match st.control.metadata_lookup(kind, query, q.year).await {
                Ok(v) => Ok(enrich_discover_value(&st, v, &q, true).await),
                Err(e) => Err(e),
            }
        };
        return match result {
            Ok(v) => with_no_store_private(Json(v).into_response()),
            Err(e) => monarr_err_response(&e),
        };
    }
    let category = if q.kind.is_none() {
        "trending"
    } else {
        "movies"
    };
    browse_discover(&st, category, q).await
}

async fn api_discover_category(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    Extension(principal): Extension<Option<AuthPrincipal>>,
    headers: HeaderMap,
    AxumPath(category): AxumPath<String>,
    Query(q): Query<DiscoverQuery>,
) -> Response {
    if let Err(r) = require_authenticated(&st, &headers, principal.as_ref()) {
        return r;
    }
    let cat = category.trim().to_ascii_lowercase();
    if !matches!(
        cat.as_str(),
        "trending" | "popular" | "movies" | "tv" | "upcoming"
    ) {
        return api_requests_discover(
            State(st),
            Extension(cache),
            Extension(principal),
            headers,
            Query(q),
        )
        .await;
    }
    browse_discover(&st, &cat, q).await
}

async fn browse_discover(st: &WebAppState, category: &str, q: DiscoverQuery) -> Response {
    let kind = if category == "tv"
        || q.kind.as_deref().and_then(MediaKind::parse) == Some(MediaKind::Tv)
    {
        "tv"
    } else {
        "movie"
    };
    let filtered = q.genre.is_some() || q.year.is_some() || q.sort.is_some();
    if category == "trending" && !filtered && kind == "movie" {
        return tracking::trending(st, q.page).await;
    }
    let mode = match category {
        "upcoming" if kind == "tv" => "upcoming_tv",
        "upcoming" => "upcoming_movies",
        "trending" if !filtered => "trending",
        _ => "discover",
    };
    let payload = json!({
        "mode":mode, "kind":kind, "genre":q.genre, "year":q.year,
        "page":q.page.unwrap_or(1).max(1), "sort":q.sort,
    });
    if let Some(v) = try_seerr_discover(st, payload).await {
        return tracking::browse(st, v, kind, &q, true).await;
    }
    let fallback = match category {
        "upcoming" => st.control.horizon_premieres(json!({ "kind":kind })).await,
        _ if kind == "tv" => {
            st.control
                .horizon_recent(json!({ "kind":kind, "limit":30 }))
                .await
        }
        _ => tracking::movies_or_recent(st).await,
    };
    match fallback {
        Ok(v) => tracking::browse(st, v, kind, &q, false).await,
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
        Ok(v) => {
            let query = DiscoverQuery {
                kind: Some(kind),
                ..Default::default()
            };
            with_no_store_private(
                Json(enrich_discover_value(&st, v, &query, false).await).into_response(),
            )
        }
        Err(e) => monarr_err_response(&e),
    }
}

/// Stable ownership label for an authorized caller without a user account.
/// It derives only from the server-assigned principal kind, never from the request body.
fn service_request_label(principal: Option<&AuthPrincipal>) -> String {
    format!(
        "service:{}",
        principal.map_or("api_token", |p| p.kind.as_str())
    )
}

fn contains_reserved_internal_field(val: &Value) -> bool {
    match val {
        Value::Object(map) => map
            .iter()
            .any(|(k, v)| k.starts_with("__") || contains_reserved_internal_field(v)),
        Value::Array(arr) => arr.iter().any(contains_reserved_internal_field),
        _ => false,
    }
}

const MAX_IDEMPOTENCY_KEY_BYTES: usize = 255;
pub(crate) const IDEMPOTENCY_KEY_HEADER: &str = "idempotency-key";

fn validate_idempotency_key_str(raw: &str, label: &str) -> std::result::Result<String, Response> {
    if raw.chars().any(char::is_control) {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            format!("{label} must be 1 to {MAX_IDEMPOTENCY_KEY_BYTES} printable bytes"),
        ));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_IDEMPOTENCY_KEY_BYTES {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            format!("{label} must be 1 to {MAX_IDEMPOTENCY_KEY_BYTES} printable bytes"),
        ));
    }
    Ok(trimmed.to_owned())
}

fn extract_idempotency_key_header(
    headers: &HeaderMap,
) -> std::result::Result<Option<String>, Response> {
    let mut values = headers.get_all(IDEMPOTENCY_KEY_HEADER).iter();
    let Some(first) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "duplicate Idempotency-Key header",
        ));
    }
    let Ok(raw) = first.to_str() else {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            format!(
                "invalid Idempotency-Key header: must be 1 to {MAX_IDEMPOTENCY_KEY_BYTES} printable bytes"
            ),
        ));
    };
    validate_idempotency_key_str(raw, "Idempotency-Key header").map(Some)
}

/// Validate and normalize optional `Idempotency-Key` header and `idempotency_key` /
/// `idempotencyKey` JSON body fields into canonical `idempotency_key` without revealing keys.
pub(crate) fn normalize_idempotency_key(
    headers: &HeaderMap,
    body: &mut Value,
) -> std::result::Result<Option<String>, Response> {
    let header_key = extract_idempotency_key_header(headers)?;
    let Some(obj) = body.as_object_mut() else {
        return Ok(header_key);
    };
    if obj.contains_key("idempotency_key") && obj.contains_key("idempotencyKey") {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "request body cannot specify both idempotency_key and idempotencyKey",
        ));
    }
    let body_key = match obj
        .get("idempotency_key")
        .or_else(|| obj.get("idempotencyKey"))
    {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(validate_idempotency_key_str(s, "idempotency key")?),
        Some(_) => {
            return Err(json_err(
                StatusCode::BAD_REQUEST,
                format!(
                    "idempotency key must be a non-empty string of at most {MAX_IDEMPOTENCY_KEY_BYTES} printable bytes"
                ),
            ));
        }
    };
    let resolved = match (header_key, body_key) {
        (Some(hk), Some(bk)) if hk != bk => {
            return Err(json_err(
                StatusCode::BAD_REQUEST,
                "Idempotency-Key header conflicts with request body idempotency key",
            ));
        }
        (Some(hk), _) => Some(hk),
        (None, Some(bk)) => Some(bk),
        (None, None) => None,
    };
    obj.remove("idempotencyKey");
    if let Some(ref key) = resolved {
        obj.insert("idempotency_key".to_string(), json!(key));
    } else {
        obj.remove("idempotency_key");
    }
    Ok(resolved)
}

#[cfg(test)]
pub(crate) async fn submit_request_normalized(
    st: &WebAppState,
    principal: Option<&AuthPrincipal>,
    body: Value,
) -> Response {
    submit_request_normalized_with_headers(st, principal, &HeaderMap::new(), body).await
}

pub(crate) async fn submit_request_normalized_with_headers(
    st: &WebAppState,
    principal: Option<&AuthPrincipal>,
    headers: &HeaderMap,
    mut body: Value,
) -> Response {
    // Requester identity comes only from verified claims. A session must carry a
    // verified account id and non-blank username. Only admin service principals
    // (`admin_token` / `lan_bypass` with `is_admin`) or `None` (`api_token`) may
    // use the labeled service path, so no caller can escalate or choose `user_id`.
    let session_user = match principal {
        Some(p) if p.kind == "session" => {
            let uid = match p
                .user_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(uid) => uid.to_string(),
                None => {
                    return json_err(
                        StatusCode::UNAUTHORIZED,
                        "unauthorized: session has no verified user id",
                    )
                }
            };
            let username = p.username.trim();
            if username.is_empty() {
                return json_err(
                    StatusCode::UNAUTHORIZED,
                    "unauthorized: session has no verified username",
                );
            }
            Some((uid, username.to_string()))
        }
        Some(p) => {
            if !p.is_admin || !matches!(p.kind.as_str(), "admin_token" | "lan_bypass") {
                return json_err(
                    StatusCode::FORBIDDEN,
                    "forbidden: principal cannot use service request path",
                );
            }
            None
        }
        None => None,
    };
    if !body.is_object() {
        return json_err(
            StatusCode::BAD_REQUEST,
            "request body must be a JSON object",
        );
    }
    // `__action` and `__discover` steer the labeled control-plane entry point into
    // discovery or moderation (decline, delete_as, sync_availability). Only the
    // explicit moderation handlers build them server-side, so a submission body
    // that carries any reserved `__` field (top-level or nested) is refused before any write.
    if contains_reserved_internal_field(&body) {
        return json_err(
            StatusCode::BAD_REQUEST,
            "request body contains a reserved internal field",
        );
    }
    if let Err(resp) = normalize_idempotency_key(headers, &mut body) {
        return resp;
    }
    let Some(obj) = body.as_object_mut() else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "request body must be a JSON object",
        );
    };
    for key in [
        "requested_by_user_id",
        "requester_id",
        "owner_id",
        "approved_by",
        "declined_reason",
        "status",
        "media_status",
        "role",
        "is_admin",
        "permissions",
    ] {
        obj.remove(key);
    }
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
    if let Some((uid, username)) = &session_user {
        obj.insert("user_id".to_string(), json!(uid));
        obj.insert("requested_by".to_string(), json!(username));
    } else {
        obj.remove("user_id");
        obj.insert(
            "requested_by".to_string(),
            json!(service_request_label(principal)),
        );
    }
    if session_user.is_some() {
        // A verified session is bound to the per-user route that enforces its
        // permissions and quota. Any failure there, including an unavailable
        // module, is returned as is and never downgraded to the labeled path.
        return match st.control.seerr_submit_rich_request(body).await {
            Ok(v) => (StatusCode::CREATED, Json(v)).into_response(),
            Err(e) => monarr_err_response(&e),
        };
    }
    // The legacy API token has no AuthPrincipal. Require the same verified
    // administrator credential as the quota endpoint before exempting it.
    if let Err(resp) = require_admin(st, headers, principal) {
        return resp;
    }
    match st.control.submit_admin_request(body).await {
        Ok(v) => (StatusCode::CREATED, Json(v)).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn approve_request_normalized(
    st: &WebAppState,
    id: &str,
    mut opts: Value,
    principal: Option<&AuthPrincipal>,
) -> Response {
    let Some(body) = opts.as_object_mut() else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "approval options must be an object",
        );
    };
    if body
        .get("expected_revision")
        .is_some_and(|v| !v.is_string())
    {
        return json_err(
            StatusCode::BAD_REQUEST,
            "expected_revision must be a timestamp",
        );
    }
    // The role gate has already run. Never accept an actor supplied in JSON.
    body.remove("moderator_user_id");
    body.remove("approved_by");
    let legacy = body.is_empty() && principal.is_none_or(|p| p.kind != "session");
    let actor = match principal.filter(|p| p.kind == "session") {
        Some(p) => {
            let Some(uid) = p.user_id.as_deref().filter(|s| !s.is_empty()) else {
                return json_err(StatusCode::FORBIDDEN, "missing moderator identity");
            };
            body.insert("moderator_user_id".into(), json!(uid));
            uid
        }
        None => "admin",
    };
    body.insert("approved_by".into(), json!(actor));
    match st.control.seerr_approve_request_rich(id, opts).await {
        Ok(v) => Json(v).into_response(),
        Err(e) if legacy && e.is_module_unavailable() => {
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
        // Moderation command built server-side behind the admin or manager gate.
        // Only the reason is taken from the caller body.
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

/// Ownership requires a verified session whose stable account id equals the
/// record's owner id. Display names and service labels in `requested_by` are
/// not identities, so a session never owns a record by matching one of them.
fn is_request_owned_by_principal(req_item: &Value, p: &AuthPrincipal) -> bool {
    if p.kind != "session" {
        return false;
    }
    let Some(puid) = p
        .user_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return false;
    };
    ["user_id", "requested_by_user_id"]
        .iter()
        .filter_map(|k| req_item.get(*k).and_then(Value::as_str))
        .map(str::trim)
        .find(|s| !s.is_empty())
        .is_some_and(|ouid| ouid == puid)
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
fn redact_requests_feed_for_principal(val: &mut Value, principal: Option<&AuthPrincipal>) {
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
            for key in ["requests", "items", "results"] {
                if let Some(Value::Array(arr)) = map.get_mut(key) {
                    scrub_slice(arr);
                }
            }
        }
        _ => {}
    }
}

/// Prepare a request feed for its caller: apply `arr.requests.show_other_users_requests`,
/// then redact whatever still belongs to someone else. Admins and managers see every row.
pub(crate) async fn scope_requests_feed_for_principal(
    st: &WebAppState,
    val: &mut Value,
    principal: Option<&AuthPrincipal>,
) {
    if let Some(p) = principal {
        if !p.is_admin && !p.role.eq_ignore_ascii_case("manager") {
            // An unreadable config hides other users' rows; an absent key keeps the default (shown).
            let show_others = match st.control.get_redacted_config().await {
                Ok(cfg) => cfg
                    .pointer("/arr/requests/show_other_users_requests")
                    .and_then(Value::as_bool)
                    .unwrap_or(true),
                Err(_) => false,
            };
            if !show_others {
                retain_own_requests(val, p);
            }
        }
    }
    redact_requests_feed_for_principal(val, principal);
}

fn retain_own_requests(val: &mut Value, p: &AuthPrincipal) {
    match val {
        Value::Array(rows) => rows.retain(|r| is_request_owned_by_principal(r, p)),
        Value::Object(map) => {
            for key in ["requests", "items", "results"] {
                if let Some(Value::Array(rows)) = map.get_mut(key) {
                    rows.retain(|r| is_request_owned_by_principal(r, p));
                }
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

pub(crate) fn with_no_store_private(mut resp: Response) -> Response {
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    resp
}

fn require_session_identity(
    headers: &HeaderMap,
    principal: Option<&AuthPrincipal>,
) -> std::result::Result<(String, String), Response> {
    if headers.contains_key("x-api-key") {
        return Err(with_no_store_private(json_err(
            StatusCode::FORBIDDEN,
            "forbidden: session authentication required",
        )));
    }
    if extract_bearer_token(headers).is_some() && principal.is_none_or(|p| p.kind != "session") {
        return Err(with_no_store_private(json_err(
            StatusCode::FORBIDDEN,
            "forbidden: session authentication required",
        )));
    }
    let Some(p) = principal else {
        return Err(with_no_store_private(json_err(
            StatusCode::UNAUTHORIZED,
            "unauthorized: session authentication required",
        )));
    };
    if p.kind != "session" {
        return Err(with_no_store_private(json_err(
            StatusCode::FORBIDDEN,
            "forbidden: session authentication required",
        )));
    }
    let Some(uid) = p
        .user_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.chars().any(char::is_control))
    else {
        return Err(with_no_store_private(json_err(
            StatusCode::UNAUTHORIZED,
            "unauthorized: session has no verified user id",
        )));
    };
    let username = p.username.trim();
    if username.is_empty() || username.chars().any(char::is_control) {
        return Err(with_no_store_private(json_err(
            StatusCode::UNAUTHORIZED,
            "unauthorized: session has no verified username",
        )));
    }
    Ok((uid.to_string(), username.to_string()))
}

fn validate_personal_request_row(row: &Value, expected_uid: &str) -> Option<String> {
    let obj = row.as_object()?;
    let id = obj
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && *s == s.trim() && !s.chars().any(char::is_control))?;
    let mut found_owner = false;
    for key in [
        "user_id",
        "requested_by_user_id",
        "requester_id",
        "owner_id",
    ] {
        if let Some(val) = obj.get(key) {
            if val.is_null() {
                continue;
            }
            let s = val.as_str()?;
            if s.is_empty() || s != expected_uid {
                return None;
            }
            if matches!(key, "user_id" | "requested_by_user_id") {
                found_owner = true;
            }
        }
    }
    if !found_owner {
        return None;
    }
    Some(id.to_string())
}

const PERSONAL_REQUEST_PUBLIC_FIELDS: &[&str] = &[
    "id",
    "user_id",
    "requested_by_user_id",
    "title",
    "kind",
    "status",
    "media_status",
    "created_at",
    "updated_at",
    "requested_by",
    "is_4k",
];

fn is_json_scalar_or_null(val: &Value) -> bool {
    matches!(
        val,
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_)
    )
}

fn project_personal_request_row(row: &Value, allows_playback: bool) -> Value {
    let mut out = serde_json::Map::new();
    if let Some(obj) = row.as_object() {
        for &key in PERSONAL_REQUEST_PUBLIC_FIELDS {
            if let Some(val) = obj.get(key) {
                if is_json_scalar_or_null(val) {
                    out.insert(key.to_string(), val.clone());
                }
            }
        }
        if allows_playback {
            for key in ["catalog_item_id", "media_file_id"] {
                if let Some(s) = obj
                    .get(key)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| is_single_media_segment(s))
                {
                    out.insert(key.to_string(), json!(s));
                }
            }
        }
    }
    Value::Object(out)
}

async fn api_requests_mine(
    State(st): State<WebAppState>,
    Extension(principal): Extension<Option<AuthPrincipal>>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    if uri.query().is_some() {
        return with_no_store_private(json_err(
            StatusCode::BAD_REQUEST,
            "query parameters are not permitted",
        ));
    }
    let (uid, _) = match require_session_identity(&headers, principal.as_ref()) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let raw = match st.control.seerr_compat_user_request_snapshot(&uid).await {
        Ok(v) => v,
        Err(e) => return with_no_store_private(monarr_err_response(&e)),
    };
    let rows = match raw {
        Value::Array(arr) => arr,
        other => match other
            .get("requests")
            .or_else(|| other.get("results"))
            .or_else(|| other.get("items"))
            .and_then(Value::as_array)
        {
            Some(arr) => arr.clone(),
            None => {
                return with_no_store_private(json_err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "invalid personal request snapshot",
                ));
            }
        },
    };
    let allows_playback = principal
        .as_ref()
        .is_some_and(AuthPrincipal::allows_media_playback);
    let mut seen_ids = std::collections::HashSet::with_capacity(rows.len());
    let mut projected = Vec::with_capacity(rows.len());
    for row in &rows {
        let Some(id) = validate_personal_request_row(row, &uid) else {
            return with_no_store_private(json_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "invalid personal request snapshot",
            ));
        };
        if !seen_ids.insert(id) {
            return with_no_store_private(json_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "invalid personal request snapshot",
            ));
        }
        projected.push(project_personal_request_row(row, allows_playback));
    }
    with_no_store_private(Json(Value::Array(projected)).into_response())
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
            scope_requests_feed_for_principal(&st, &mut v, principal.as_ref()).await;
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
    submit_request_normalized_with_headers(&st, principal.as_ref(), &headers, body).await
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
    approve_request_normalized(&st, &id, opts, principal.as_ref()).await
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

fn map_native_seerr_policy_err(e: &MonarrError) -> Response {
    if let MonarrError::Policy(msg) = e {
        let lower = msg.to_ascii_lowercase();
        if lower.contains("forbidden")
            || lower.contains("belongs to another")
            || lower.contains("only the comment author")
            || lower.contains("only the request owner")
            || lower.contains("4k requests are not enabled")
            || lower.contains("requires manager")
            || lower.contains("requires manage_users")
        {
            return json_err(StatusCode::FORBIDDEN, msg.clone());
        }
        if lower.contains("cannot be edited")
            || lower.contains("cannot be retried")
            || lower.contains("only failed requests")
            || lower.contains("changed since review")
            || lower.contains("fulfilled")
        {
            return json_err(StatusCode::CONFLICT, msg.clone());
        }
    }
    monarr_err_response(e)
}

fn extract_request_rows(v: Value) -> Vec<Value> {
    match v {
        Value::Array(arr) => arr,
        other => other
            .get("requests")
            .or_else(|| other.get("items"))
            .or_else(|| other.get("results"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
    }
}

fn validate_native_id(raw: &str, field: &str) -> std::result::Result<String, Response> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed != raw
        || trimmed.len() > 128
        || trimmed == "."
        || trimmed == ".."
        || trimmed.contains("..")
        || trimmed
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || matches!(c, '/' | '\\'))
    {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            format!("invalid {field}"),
        ));
    }
    Ok(trimmed.to_string())
}

fn parse_positive_u64_param(raw: &str, field: &str) -> std::result::Result<u64, Response> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('0')
        || !trimmed.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            format!("invalid positive integer {field}"),
        ));
    }
    trimmed
        .parse::<u64>()
        .ok()
        .filter(|&n| n > 0)
        .ok_or_else(|| {
            json_err(
                StatusCode::BAD_REQUEST,
                format!("invalid positive integer {field}"),
            )
        })
}

pub(crate) async fn api_seerr_request_get(
    State(st): State<WebAppState>,
    Extension(principal): Extension<Option<AuthPrincipal>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if let Err(r) = require_authenticated(&st, &headers, principal.as_ref()) {
        return r;
    }
    let id = match validate_native_id(&id, "request id") {
        Ok(id) => id,
        Err(r) => return r,
    };
    let raw = match st.control.list_requests().await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    let Some(found) = extract_request_rows(raw)
        .into_iter()
        .find(|r| request_id_matches(r, &id))
    else {
        return json_err(StatusCode::NOT_FOUND, "request not found");
    };
    let mut wrapped = Value::Array(vec![found]);
    scope_requests_feed_for_principal(&st, &mut wrapped, principal.as_ref()).await;
    match wrapped.as_array_mut().and_then(Vec::pop) {
        Some(single) => Json(single).into_response(),
        None => json_err(StatusCode::NOT_FOUND, "request not found"),
    }
}

pub(crate) async fn api_seerr_request_edit(
    State(st): State<WebAppState>,
    Extension(principal): Extension<Option<AuthPrincipal>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Json(mut body): Json<Value>,
) -> Response {
    if let Err(r) = require_authenticated(&st, &headers, principal.as_ref()) {
        return r;
    }
    let id = match validate_native_id(&id, "request id") {
        Ok(id) => id,
        Err(r) => return r,
    };
    if !body.is_object() {
        return json_err(
            StatusCode::BAD_REQUEST,
            "request body must be a JSON object",
        );
    }

    let is_privileged = principal
        .as_ref()
        .is_none_or(|p| p.is_admin || p.role.eq_ignore_ascii_case("manager"));
    let session_uid = if is_privileged {
        principal.as_ref().and_then(|p| p.user_id.clone())
    } else {
        let (uid, _) = match require_session_identity(&headers, principal.as_ref()) {
            Ok(id_pair) => id_pair,
            Err(r) => return r,
        };
        if contains_reserved_internal_field(&body) {
            return json_err(
                StatusCode::BAD_REQUEST,
                "request body contains a reserved internal field",
            );
        }
        Some(uid)
    };

    let raw_list = match st.control.list_requests().await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    let Some(existing) = extract_request_rows(raw_list)
        .into_iter()
        .find(|r| request_id_matches(r, &id))
    else {
        return json_err(StatusCode::NOT_FOUND, "request not found");
    };

    if !is_privileged {
        let Some(p) = principal.as_ref() else {
            return json_err(StatusCode::FORBIDDEN, "forbidden");
        };
        if !is_request_owned_by_principal(&existing, p) {
            return json_err(
                StatusCode::FORBIDDEN,
                "forbidden: cannot edit another user's request",
            );
        }
    }

    let status = existing
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("pending")
        .to_ascii_lowercase();
    let media_status = existing
        .get("media_status")
        .and_then(Value::as_str)
        .unwrap_or("pending")
        .to_ascii_lowercase();
    if media_status == "available" || status != "pending" {
        return json_err(
            StatusCode::CONFLICT,
            "cannot edit a fulfilled, approved, or declined request",
        );
    }

    if let Some(obj) = body.as_object_mut() {
        obj.remove("is_privileged_editor");
        obj.remove("editor_user_id");
        if !is_privileged {
            for priv_key in [
                "profileId",
                "profile_id",
                "qualityProfile",
                "quality_profile",
                "rootFolder",
                "root_path",
                "serverId",
                "server_id",
                "tags",
            ] {
                if obj.get(priv_key).is_some_and(|v| !v.is_null()) {
                    return json_err(
                        StatusCode::FORBIDDEN,
                        format!("forbidden: '{priv_key}' requires manager or admin permission"),
                    );
                }
            }
            if obj
                .get("is4k")
                .or_else(|| obj.get("is_4k"))
                .and_then(Value::as_bool)
                == Some(true)
            {
                let can_4k = principal.as_ref().is_some_and(|p| {
                    p.raw_user.as_ref().is_some_and(|u| {
                        u.get("allow_4k_requests")
                            .and_then(Value::as_bool)
                            .unwrap_or(false)
                            || (u.get("permissions").and_then(Value::as_u64).unwrap_or(0)
                                & (1 << 1))
                                != 0
                    })
                });
                if !can_4k {
                    return json_err(
                        StatusCode::FORBIDDEN,
                        "forbidden: 4K requests are not enabled for this account",
                    );
                }
            }
        }
        obj.insert("is_privileged_editor".into(), json!(is_privileged));
        if let Some(uid) = session_uid {
            obj.insert("editor_user_id".into(), json!(uid));
        }
    }

    match st.control.seerr_edit_request(&id, body).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => map_native_seerr_policy_err(&e),
    }
}

async fn api_seerr_requests_count(
    State(st): State<WebAppState>,
    Extension(principal): Extension<Option<AuthPrincipal>>,
    headers: HeaderMap,
) -> Response {
    if let Err(r) = require_authenticated(&st, &headers, principal.as_ref()) {
        return r;
    }
    let raw = match st.control.list_requests().await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    let rows = extract_request_rows(raw);
    let scoped: Vec<Value> = match principal.as_ref() {
        Some(p) if !p.is_admin && !p.role.eq_ignore_ascii_case("manager") => rows
            .into_iter()
            .filter(|r| is_request_owned_by_principal(r, p))
            .collect(),
        _ => rows,
    };
    let mut movie = 0usize;
    let mut tv = 0usize;
    let mut pending = 0usize;
    let mut approved = 0usize;
    let mut declined = 0usize;
    let mut processing = 0usize;
    let mut available = 0usize;
    let mut failed = 0usize;
    for r in &scoped {
        match r
            .get("kind")
            .or_else(|| r.get("type"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase()
            .as_str()
        {
            "movie" => movie += 1,
            "tv" => tv += 1,
            _ => {}
        }
        let st_s = r
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        let ms_s = r
            .get("media_status")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        match st_s.as_str() {
            "pending" => pending += 1,
            "approved" | "processing" | "partially_available" | "available" => approved += 1,
            "declined" => declined += 1,
            "failed" => failed += 1,
            _ => {}
        }
        if ms_s == "available" {
            available += 1;
        } else if st_s == "approved"
            && matches!(
                ms_s.as_str(),
                "pending" | "processing" | "partially_available"
            )
        {
            processing += 1;
        }
    }
    Json(json!({
        "total": scoped.len(),
        "movie": movie,
        "tv": tv,
        "pending": pending,
        "approved": approved,
        "declined": declined,
        "processing": processing,
        "available": available,
        "failed": failed,
    }))
    .into_response()
}

async fn api_seerr_request_retry(
    State(st): State<WebAppState>,
    Extension(principal): Extension<Option<AuthPrincipal>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    body: Bytes,
) -> Response {
    if let Err(r) = require_admin_or_manager(&st, &headers, principal.as_ref()) {
        return r;
    }
    let id = match validate_native_id(&id, "request id") {
        Ok(id) => id,
        Err(r) => return r,
    };
    let opts = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(r) => return r,
    };
    match st.control.seerr_retry_request(&id, opts).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => map_native_seerr_policy_err(&e),
    }
}

async fn api_seerr_rules_list(
    State(st): State<WebAppState>,
    Extension(principal): Extension<Option<AuthPrincipal>>,
    headers: HeaderMap,
) -> Response {
    if let Err(r) = require_admin_or_manager(&st, &headers, principal.as_ref()) {
        return r;
    }
    json_control_result(st.control.seerr_override_rules_list().await)
}

async fn api_seerr_rules_create(
    State(st): State<WebAppState>,
    Extension(principal): Extension<Option<AuthPrincipal>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if let Err(r) = require_admin_or_manager(&st, &headers, principal.as_ref()) {
        return r;
    }
    match st.control.seerr_override_rule_create(body).await {
        Ok(v) => (StatusCode::CREATED, Json(v)).into_response(),
        Err(e) => map_native_seerr_policy_err(&e),
    }
}

async fn api_seerr_rules_update(
    State(st): State<WebAppState>,
    Extension(principal): Extension<Option<AuthPrincipal>>,
    headers: HeaderMap,
    AxumPath(rule_id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(r) = require_admin_or_manager(&st, &headers, principal.as_ref()) {
        return r;
    }
    let rule_id = match parse_positive_u64_param(&rule_id, "rule_id") {
        Ok(id) => id,
        Err(r) => return r,
    };
    match st.control.seerr_override_rule_update(rule_id, body).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => map_native_seerr_policy_err(&e),
    }
}

async fn api_seerr_rules_delete(
    State(st): State<WebAppState>,
    Extension(principal): Extension<Option<AuthPrincipal>>,
    headers: HeaderMap,
    AxumPath(rule_id): AxumPath<String>,
) -> Response {
    if let Err(r) = require_admin_or_manager(&st, &headers, principal.as_ref()) {
        return r;
    }
    let rule_id = match parse_positive_u64_param(&rule_id, "rule_id") {
        Ok(id) => id,
        Err(r) => return r,
    };
    match st.control.seerr_override_rule_delete(rule_id).await {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => json_err(StatusCode::NOT_FOUND, "override rule not found"),
        Err(e) => map_native_seerr_policy_err(&e),
    }
}

async fn api_seerr_blocklist_list(
    State(st): State<WebAppState>,
    Extension(principal): Extension<Option<AuthPrincipal>>,
    headers: HeaderMap,
) -> Response {
    if let Err(r) = require_authenticated(&st, &headers, principal.as_ref()) {
        return r;
    }
    json_control_result(st.control.seerr_blocklist_list().await)
}

async fn api_seerr_blocklist_add(
    State(st): State<WebAppState>,
    Extension(principal): Extension<Option<AuthPrincipal>>,
    headers: HeaderMap,
    Json(mut body): Json<Value>,
) -> Response {
    if let Err(r) = require_admin_or_manager(&st, &headers, principal.as_ref()) {
        return r;
    }
    if let Some(obj) = body.as_object_mut() {
        if let Some(uid) = principal.as_ref().and_then(|p| p.user_id.as_deref()) {
            obj.insert("userId".into(), json!(uid));
        }
    }
    match st.control.seerr_blocklist_add(body).await {
        Ok(v) => (StatusCode::CREATED, Json(v)).into_response(),
        Err(e) => map_native_seerr_policy_err(&e),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum ListTitleKind {
    Movie,
    Tv,
}

impl From<ListTitleKind> for MediaKind {
    fn from(kind: ListTitleKind) -> Self {
        match kind {
            ListTitleKind::Movie => Self::Movie,
            ListTitleKind::Tv => Self::Tv,
        }
    }
}

#[derive(Deserialize)]
pub(crate) struct ListTitleQuery {
    #[serde(rename = "mediaType", alias = "media_type", alias = "kind")]
    pub(crate) kind: Option<ListTitleKind>,
}

async fn api_seerr_blocklist_delete(
    State(st): State<WebAppState>,
    Extension(principal): Extension<Option<AuthPrincipal>>,
    headers: HeaderMap,
    AxumPath(tmdb_id): AxumPath<String>,
    Query(query): Query<ListTitleQuery>,
) -> Response {
    if let Err(r) = require_admin_or_manager(&st, &headers, principal.as_ref()) {
        return r;
    }
    let tmdb_id = match parse_positive_u64_param(&tmdb_id, "tmdb_id") {
        Ok(id) => id,
        Err(r) => return r,
    };
    match st
        .control
        .seerr_blocklist_remove(tmdb_id, query.kind.map(Into::into))
        .await
    {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => json_err(StatusCode::NOT_FOUND, "blocklist entry not found"),
        Err(e) => map_native_seerr_policy_err(&e),
    }
}

fn resolve_native_watchlist_owner(
    principal: Option<&AuthPrincipal>,
) -> std::result::Result<String, Response> {
    if let Some(p) = principal {
        if p.kind == "session" {
            let Some(uid) = p
                .user_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return Err(json_err(
                    StatusCode::UNAUTHORIZED,
                    "unauthorized: missing verified user id",
                ));
            };
            return Ok(uid.to_string());
        }
        if p.is_admin {
            return Ok("admin".to_string());
        }
        return Err(json_err(
            StatusCode::FORBIDDEN,
            "forbidden: verified user session or admin required",
        ));
    }
    Ok("admin".to_string())
}

async fn api_watchlist_list(
    State(st): State<WebAppState>,
    Extension(principal): Extension<Option<AuthPrincipal>>,
    headers: HeaderMap,
) -> Response {
    if let Err(r) = require_authenticated(&st, &headers, principal.as_ref()) {
        return r;
    }
    let owner = match resolve_native_watchlist_owner(principal.as_ref()) {
        Ok(o) => o,
        Err(r) => return r,
    };
    json_control_result(st.control.seerr_watchlist_list(&owner).await)
}

async fn api_watchlist_add(
    State(st): State<WebAppState>,
    Extension(principal): Extension<Option<AuthPrincipal>>,
    headers: HeaderMap,
    Json(mut body): Json<Value>,
) -> Response {
    if let Err(r) = require_authenticated(&st, &headers, principal.as_ref()) {
        return r;
    }
    let owner = match resolve_native_watchlist_owner(principal.as_ref()) {
        Ok(o) => o,
        Err(r) => return r,
    };
    if let Some(obj) = body.as_object_mut() {
        // Normalize auto_request / autoRequest so both spellings are forwarded consistently.
        let auto_req = obj
            .get("auto_request")
            .or_else(|| obj.get("autoRequest"))
            .and_then(Value::as_bool);
        if let Some(ar) = auto_req {
            obj.insert("auto_request".into(), json!(ar));
            obj.insert("autoRequest".into(), json!(ar));
        }
    }
    match st.control.seerr_watchlist_add(&owner, body).await {
        Ok(v) => (StatusCode::CREATED, Json(v)).into_response(),
        Err(e) => map_native_seerr_policy_err(&e),
    }
}

async fn api_watchlist_delete(
    State(st): State<WebAppState>,
    Extension(principal): Extension<Option<AuthPrincipal>>,
    headers: HeaderMap,
    AxumPath(tmdb_id): AxumPath<String>,
    Query(query): Query<ListTitleQuery>,
) -> Response {
    if let Err(r) = require_authenticated(&st, &headers, principal.as_ref()) {
        return r;
    }
    let owner = match resolve_native_watchlist_owner(principal.as_ref()) {
        Ok(o) => o,
        Err(r) => return r,
    };
    let tmdb_id = match parse_positive_u64_param(&tmdb_id, "tmdb_id") {
        Ok(id) => id,
        Err(r) => return r,
    };
    match st
        .control
        .seerr_watchlist_remove(&owner, tmdb_id, query.kind.map(Into::into))
        .await
    {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => json_err(StatusCode::NOT_FOUND, "watchlist item not found"),
        Err(e) => map_native_seerr_policy_err(&e),
    }
}

/// True when a session caller names their own account, whatever their role is.
pub(crate) fn is_own_account(principal: Option<&AuthPrincipal>, target_user_id: &str) -> bool {
    principal.is_some_and(|p| {
        p.kind == "session" && p.user_id.as_deref().map(str::trim) == Some(target_user_id)
    })
}

/// Tells the control layer whether the caller of a user-settings write is a full admin.
/// Always overwrites the key, so a client cannot claim it in the request body.
pub(crate) fn stamp_actor_is_admin(body: &mut Value, is_admin: bool) {
    if let Some(obj) = body.as_object_mut() {
        obj.insert("__actor_is_admin".into(), json!(is_admin));
    }
}

/// The generic user update sets a password without asking for the current one, so nobody,
/// admins included, may use it on their own account.
pub(crate) fn refuse_own_password_without_current(
    principal: Option<&AuthPrincipal>,
    target_user_id: &str,
    body: &Value,
) -> std::result::Result<(), Response> {
    if is_own_account(principal, target_user_id)
        && body.get("password").is_some_and(|v| !v.is_null())
    {
        return Err(json_err(
            StatusCode::FORBIDDEN,
            "forbidden: change your own password through the password settings, with currentPassword",
        ));
    }
    Ok(())
}

pub(crate) fn refuse_self_demote_or_disable(
    principal: Option<&AuthPrincipal>,
    target_user_id: &str,
    body: &Value,
) -> std::result::Result<(), Response> {
    if !is_own_account(principal, target_user_id) {
        return Ok(());
    }
    let disables = body.get("enabled").and_then(Value::as_bool) == Some(false);
    let demotes = body
        .get("role")
        .and_then(Value::as_str)
        .is_some_and(|r| !r.trim().eq_ignore_ascii_case("admin"));
    if disables || demotes {
        return Err(json_err(
            StatusCode::FORBIDDEN,
            "cannot delete or demote your own admin account",
        ));
    }
    Ok(())
}

fn require_self_or_admin_user_scope(
    st: &WebAppState,
    headers: &HeaderMap,
    principal: Option<&AuthPrincipal>,
    target_user_id: &str,
) -> std::result::Result<bool, Response> {
    require_authenticated(st, headers, principal)?;
    let is_privileged = principal.is_none_or(|p| p.is_admin);
    if is_privileged {
        return Ok(true);
    }
    let Some(p) = principal else {
        return Err(json_err(StatusCode::FORBIDDEN, "forbidden"));
    };
    let uid = p
        .user_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if p.kind == "session" && uid == Some(target_user_id) {
        return Ok(false);
    }
    Err(json_err(
        StatusCode::FORBIDDEN,
        "forbidden: cannot access another user's resources",
    ))
}

async fn api_user_watchlist(
    State(st): State<WebAppState>,
    Extension(principal): Extension<Option<AuthPrincipal>>,
    headers: HeaderMap,
    AxumPath(user_id): AxumPath<String>,
) -> Response {
    let target = match validate_native_id(&user_id, "user id") {
        Ok(id) => id,
        Err(r) => return r,
    };
    if let Err(r) = require_self_or_admin_user_scope(&st, &headers, principal.as_ref(), &target) {
        return r;
    }
    json_control_result(st.control.seerr_watchlist_list(&target).await)
}

async fn api_user_quota_by_id(
    State(st): State<WebAppState>,
    Extension(principal): Extension<Option<AuthPrincipal>>,
    headers: HeaderMap,
    AxumPath(user_id): AxumPath<String>,
) -> Response {
    let target = match validate_native_id(&user_id, "user id") {
        Ok(id) => id,
        Err(r) => return r,
    };
    if let Err(r) = require_self_or_admin_user_scope(&st, &headers, principal.as_ref(), &target) {
        return r;
    }
    json_control_result(st.control.seerr_user_quota(&target).await)
}

async fn api_user_settings_get(
    State(st): State<WebAppState>,
    Extension(principal): Extension<Option<AuthPrincipal>>,
    headers: HeaderMap,
    AxumPath((user_id, section)): AxumPath<(String, String)>,
) -> Response {
    let target = match validate_native_id(&user_id, "user id") {
        Ok(id) => id,
        Err(r) => return r,
    };
    if !matches!(
        section.as_str(),
        "main" | "permissions" | "password" | "notifications"
    ) {
        return json_err(
            StatusCode::BAD_REQUEST,
            "invalid settings section; expected main|permissions|password|notifications",
        );
    }
    if let Err(r) = require_self_or_admin_user_scope(&st, &headers, principal.as_ref(), &target) {
        return r;
    }
    match st.control.seerr_user_settings_get(&target, &section).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => map_native_seerr_policy_err(&e),
    }
}

async fn api_user_settings_update(
    State(st): State<WebAppState>,
    Extension(principal): Extension<Option<AuthPrincipal>>,
    headers: HeaderMap,
    AxumPath((user_id, section)): AxumPath<(String, String)>,
    Json(mut body): Json<Value>,
) -> Response {
    let target = match validate_native_id(&user_id, "user id") {
        Ok(id) => id,
        Err(r) => return r,
    };
    if !matches!(
        section.as_str(),
        "main" | "permissions" | "password" | "notifications"
    ) {
        return json_err(
            StatusCode::BAD_REQUEST,
            "invalid settings section; expected main|permissions|password|notifications",
        );
    }
    let is_admin =
        match require_self_or_admin_user_scope(&st, &headers, principal.as_ref(), &target) {
            Ok(p) => p,
            Err(r) => return r,
        };
    // Changing your own password takes the current one, whatever your role is.
    let is_privileged =
        is_admin && !(section == "password" && is_own_account(principal.as_ref(), &target));
    let Some(obj) = body.as_object() else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "request body must be a JSON object",
        );
    };
    if section == "permissions" && !is_privileged {
        return json_err(
            StatusCode::FORBIDDEN,
            "forbidden: admin permission required to modify permissions",
        );
    }
    if section == "main" && !is_privileged {
        for forbidden in [
            "permissions",
            "role",
            "is_admin",
            "isAdmin",
            "enabled",
            "movieQuotaLimit",
            "movie_quota_limit",
            "movieQuotaDays",
            "movie_quota_days",
            "tvQuotaLimit",
            "tv_quota_limit",
            "tvQuotaDays",
            "tv_quota_days",
            "autoApproveMovies",
            "auto_approve_movies",
            "autoApproveTv",
            "auto_approve_tv",
            "autoApprove4k",
            "auto_approve_4k",
            "allow4kRequests",
            "allow_4k_requests",
        ] {
            if obj.contains_key(forbidden) {
                return json_err(
                    StatusCode::FORBIDDEN,
                    format!("forbidden: '{forbidden}' requires admin permission"),
                );
            }
        }
    }
    if section == "password" && !is_privileged {
        let has_current_pw = obj
            .get("currentPassword")
            .or_else(|| obj.get("current_password"))
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty());
        if !has_current_pw {
            return json_err(
                StatusCode::BAD_REQUEST,
                "currentPassword is required to change your password",
            );
        }
    }
    if section == "notifications" {
        for forbidden in ["permissions", "role", "is_admin", "isAdmin", "enabled"] {
            if obj.contains_key(forbidden) {
                return json_err(
                    StatusCode::FORBIDDEN,
                    format!("forbidden: '{forbidden}' cannot be modified via notifications"),
                );
            }
        }
    }
    stamp_actor_is_admin(&mut body, is_admin);
    match st
        .control
        .seerr_user_settings_update(&target, &section, body, is_privileged)
        .await
    {
        Ok(v) => {
            if section == "password" {
                with_no_store_private(StatusCode::NO_CONTENT.into_response())
            } else {
                Json(v).into_response()
            }
        }
        Err(e) => map_native_seerr_policy_err(&e),
    }
}

async fn api_issue_get(
    State(st): State<WebAppState>,
    Extension(principal): Extension<Option<AuthPrincipal>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if let Err(r) = require_authenticated(&st, &headers, principal.as_ref()) {
        return r;
    }
    let id = match validate_native_id(&id, "issue id") {
        Ok(id) => id,
        Err(r) => return r,
    };
    let owner = if is_privileged_issue_actor(principal.as_ref()) {
        None
    } else {
        match require_session_identity(&headers, principal.as_ref()) {
            Ok((uid, _)) => Some(uid),
            Err(r) => return r,
        }
    };
    let found = match st.control.seerr_get_issue(&id).await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    if found.get("id").and_then(Value::as_str) != Some(id.as_str())
        || owner.is_some_and(|uid| !verify_issue_owned_by_user(&found, &uid))
    {
        return json_err(StatusCode::NOT_FOUND, "issue not found");
    }
    Json(found).into_response()
}

async fn api_issue_delete(
    State(st): State<WebAppState>,
    Extension(principal): Extension<Option<AuthPrincipal>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if let Err(r) = require_admin_or_manager(&st, &headers, principal.as_ref()) {
        return r;
    }
    let id = match validate_native_id(&id, "issue id") {
        Ok(id) => id,
        Err(r) => return r,
    };
    match st.control.seerr_delete_issue(&id).await {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => json_err(StatusCode::NOT_FOUND, "issue not found"),
        Err(e) => map_native_seerr_policy_err(&e),
    }
}

async fn api_issue_comment_get(
    State(st): State<WebAppState>,
    Extension(principal): Extension<Option<AuthPrincipal>>,
    headers: HeaderMap,
    AxumPath(comment_id): AxumPath<String>,
) -> Response {
    if let Err(r) = require_authenticated(&st, &headers, principal.as_ref()) {
        return r;
    }
    let cid = match validate_native_id(&comment_id, "comment id") {
        Ok(id) => id,
        Err(r) => return r,
    };
    let privileged = is_privileged_issue_actor(principal.as_ref());
    let actor_uid = if privileged {
        None
    } else {
        match require_session_identity(&headers, principal.as_ref()) {
            Ok((uid, _)) => Some(uid),
            Err(r) => return r,
        }
    };
    match st
        .control
        .seerr_get_issue_comment(&cid, actor_uid.as_deref(), privileged)
        .await
    {
        Ok(Some(v)) => Json(v).into_response(),
        Ok(None) => json_err(StatusCode::NOT_FOUND, "comment not found"),
        Err(e) => map_native_seerr_policy_err(&e),
    }
}

async fn api_issue_comment_update(
    State(st): State<WebAppState>,
    Extension(principal): Extension<Option<AuthPrincipal>>,
    headers: HeaderMap,
    AxumPath(comment_id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(r) = require_authenticated(&st, &headers, principal.as_ref()) {
        return r;
    }
    let cid = match validate_native_id(&comment_id, "comment id") {
        Ok(id) => id,
        Err(r) => return r,
    };
    let new_msg = body
        .get("body")
        .or_else(|| body.get("message"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if new_msg.is_empty() || new_msg.len() > 4096 {
        return json_err(
            StatusCode::BAD_REQUEST,
            "comment body must be 1..=4096 characters",
        );
    }
    let privileged = is_privileged_issue_actor(principal.as_ref());
    let actor_uid = if privileged {
        None
    } else {
        match require_session_identity(&headers, principal.as_ref()) {
            Ok((uid, _)) => Some(uid),
            Err(r) => return r,
        }
    };
    match st
        .control
        .seerr_update_issue_comment(&cid, new_msg, actor_uid.as_deref(), privileged)
        .await
    {
        Ok(v) => Json(v).into_response(),
        Err(e) => map_native_seerr_policy_err(&e),
    }
}

async fn api_issue_comment_delete(
    State(st): State<WebAppState>,
    Extension(principal): Extension<Option<AuthPrincipal>>,
    headers: HeaderMap,
    AxumPath(comment_id): AxumPath<String>,
) -> Response {
    if let Err(r) = require_authenticated(&st, &headers, principal.as_ref()) {
        return r;
    }
    let cid = match validate_native_id(&comment_id, "comment id") {
        Ok(id) => id,
        Err(r) => return r,
    };
    let privileged = is_privileged_issue_actor(principal.as_ref());
    let actor_uid = if privileged {
        None
    } else {
        match require_session_identity(&headers, principal.as_ref()) {
            Ok((uid, _)) => Some(uid),
            Err(r) => return r,
        }
    };
    match st
        .control
        .seerr_delete_issue_comment(&cid, actor_uid.as_deref(), privileged)
        .await
    {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => json_err(StatusCode::NOT_FOUND, "comment not found"),
        Err(e) => map_native_seerr_policy_err(&e),
    }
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
    cursor: Option<String>,
}

fn is_privileged_issue_actor(principal: Option<&AuthPrincipal>) -> bool {
    principal.is_none_or(|p| p.is_admin || p.role.eq_ignore_ascii_case("manager"))
}

fn verify_issue_owned_by_user(item: &Value, expected_uid: &str) -> bool {
    let Some(obj) = item.as_object() else {
        return false;
    };
    let mut found_owner = false;
    for key in ["reported_by_user_id", "user_id", "reporter_id"] {
        if let Some(val) = obj.get(key) {
            if val.is_null() {
                continue;
            }
            let Some(s) = val.as_str() else {
                return false;
            };
            if s.is_empty() || s != expected_uid {
                return false;
            }
            if matches!(key, "reported_by_user_id" | "user_id") {
                found_owner = true;
            }
        }
    }
    found_owner
}

fn verify_issues_response_owned_by_user(val: &Value, expected_uid: &str) -> bool {
    let arr = match val {
        Value::Array(arr) => arr,
        Value::Object(map) => match map
            .get("issues")
            .or_else(|| map.get("items"))
            .or_else(|| map.get("results"))
            .and_then(Value::as_array)
        {
            Some(arr) => arr,
            None => return false,
        },
        _ => return false,
    };
    arr.iter()
        .all(|item| verify_issue_owned_by_user(item, expected_uid))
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
    if is_privileged_issue_actor(principal.as_ref()) {
        let filter = json!({
            "status": q.status,
            "issue_type": q.issue_type,
            "limit": q.limit.unwrap_or(100),
            "cursor": q.cursor,
        });
        return json_control_result(st.control.seerr_list_issues(filter).await);
    }
    let (uid, _) = match require_session_identity(&headers, principal.as_ref()) {
        Ok(id) => id,
        Err(r) => return r,
    };
    let filter = json!({
        "status": q.status,
        "issue_type": q.issue_type,
        "limit": q.limit.unwrap_or(100),
            "cursor": q.cursor,
        "reported_by_user_id": uid,
    });
    match st.control.seerr_list_issues(filter).await {
        Ok(val) => {
            if !verify_issues_response_owned_by_user(&val, &uid) {
                return json_err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "invalid issue list scope",
                );
            }
            Json(val).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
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
    let session_identity = if is_privileged_issue_actor(principal.as_ref()) {
        None
    } else {
        let id = match require_session_identity(&headers, principal.as_ref()) {
            Ok(id) => id,
            Err(r) => return r,
        };
        if !body.is_object() {
            return json_err(
                StatusCode::BAD_REQUEST,
                "request body must be a JSON object",
            );
        }
        if contains_reserved_internal_field(&body) {
            return json_err(
                StatusCode::BAD_REQUEST,
                "request body contains a reserved internal field",
            );
        }
        Some(id)
    };
    if let Some(obj) = body.as_object_mut() {
        if session_identity.is_some() {
            for key in [
                "reported_by_user_id",
                "reported_by_name",
                "reported_by",
                "reporter_id",
                "user_id",
                "requester_id",
                "owner_id",
                "author_name",
                "author_id",
                "resolved_by",
                "role",
                "is_admin",
                "permissions",
            ] {
                obj.remove(key);
            }
        }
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
        if let Some((uid, username)) = session_identity {
            obj.insert("reported_by_name".to_string(), json!(username));
            obj.insert("reported_by_user_id".to_string(), json!(uid));
        } else {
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
    let session_identity = if is_privileged_issue_actor(principal.as_ref()) {
        None
    } else {
        let identity = match require_session_identity(&headers, principal.as_ref()) {
            Ok(id) => id,
            Err(r) => return r,
        };
        if !body.is_object() {
            return json_err(
                StatusCode::BAD_REQUEST,
                "request body must be a JSON object",
            );
        }
        if contains_reserved_internal_field(&body) {
            return json_err(
                StatusCode::BAD_REQUEST,
                "request body contains a reserved internal field",
            );
        }
        Some(identity)
    };
    let mut scoped_uid = None;
    if let Some(obj) = body.as_object_mut() {
        if session_identity.is_some() {
            for key in [
                "author_name",
                "author_id",
                "user_id",
                "reported_by_user_id",
                "reported_by_name",
                "reporter_id",
                "owner_id",
                "role",
                "is_admin",
                "permissions",
            ] {
                obj.remove(key);
            }
        }
        if !obj.contains_key("body") {
            if let Some(msg) = obj.get("message").or_else(|| obj.get("text")).cloned() {
                obj.insert("body".to_string(), msg);
            }
        }
        if let Some((uid, username)) = session_identity {
            obj.insert("author_name".to_string(), json!(username));
            obj.insert("user_id".to_string(), json!(uid));
            scoped_uid = Some(uid);
        } else {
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
    }
    if let Some(uid) = scoped_uid {
        return json_control_result(
            st.control
                .seerr_add_own_issue_comment(&id, &uid, body)
                .await,
        );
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
    let id = match validate_native_id(&id, "issue id") {
        Ok(id) => id,
        Err(r) => return r,
    };
    if let Err(r) = parse_optional_json_body(&body) {
        return r;
    }
    let actor = principal.as_ref().map_or("admin", |p| p.username.as_str());
    json_control_result(st.control.seerr_resolve_issue(&id, actor).await)
}

async fn api_issue_status_patch(
    State(st): State<WebAppState>,
    Extension(principal): Extension<Option<AuthPrincipal>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    body: Bytes,
) -> Response {
    if let Err(r) = require_admin(&st, &headers, principal.as_ref()) {
        return r;
    }
    let id = match validate_native_id(&id, "issue id") {
        Ok(id) => id,
        Err(r) => return r,
    };
    let payload = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(r) => return r,
    };
    match payload.get("status").and_then(Value::as_str) {
        Some("open") => json_control_result(st.control.seerr_reopen_issue(&id).await),
        Some("resolved") => {
            let actor = principal.as_ref().map_or("admin", |p| p.username.as_str());
            json_control_result(st.control.seerr_resolve_issue(&id, actor).await)
        }
        _ => json_err(StatusCode::BAD_REQUEST, "status must be open or resolved"),
    }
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

#[cfg(test)]
mod p08a_request_identity_tests {
    use super::{submit_request_normalized, AuthPrincipal};
    use crate::{WebAppState, WebConfig};
    use async_trait::async_trait;
    use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
    use monarr_core::{EventBus, ModuleDescriptor, ModuleId, ModuleState, Result};
    use monarr_kernel::ControlPlane;
    use serde_json::{json, Value};
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct CaptureControl {
        calls: Mutex<Vec<(&'static str, Value)>>,
    }

    impl CaptureControl {
        fn take(&self) -> Vec<(&'static str, Value)> {
            std::mem::take(&mut *self.calls.lock().unwrap())
        }
    }

    #[async_trait]
    impl ControlPlane for CaptureControl {
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            vec![]
        }
        async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
            Ok(ModuleDescriptor {
                id,
                display_name: id.as_str().into(),
                description: String::new(),
                compiled: true,
                enabled,
                state: ModuleState::Running,
                last_error: None,
            })
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn patch_config(&self, _patch: Value) -> Result<Value> {
            Ok(json!({}))
        }
        async fn seerr_submit_rich_request(&self, req: Value) -> Result<Value> {
            self.calls.lock().unwrap().push(("rich", req));
            Ok(json!({ "id": "req-rich" }))
        }
        async fn submit_admin_request(&self, req: Value) -> Result<Value> {
            self.calls.lock().unwrap().push(("admin", req));
            Ok(json!({ "id": "req-labeled" }))
        }
    }

    fn legacy_auth() -> (WebConfig, HeaderMap) {
        let cfg = WebConfig {
            auth_token: Some(super::SecretString::new("fixture")),
            ..WebConfig::default()
        };
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer fixture"),
        );
        (cfg, headers)
    }

    fn session(user_id: Option<&str>, username: &str) -> AuthPrincipal {
        AuthPrincipal {
            kind: "session".to_string(),
            user_id: user_id.map(ToOwned::to_owned),
            username: username.to_string(),
            role: "requester".to_string(),
            is_admin: false,
            movie_quota_limit: None,
            tv_quota_limit: None,
            raw_user: None,
        }
    }

    fn spoofed_body() -> Value {
        json!({
            "kind": "movie",
            "title": "Dune",
            "tmdb_id": 438631,
            "user_id": "u-victim",
            "requested_by": "victim",
        })
    }

    #[tokio::test]
    async fn p08a_submit_binds_requester_to_verified_claims() {
        let ctrl = Arc::new(CaptureControl::default());
        let (cfg, api_headers) = legacy_auth();
        let st = WebAppState {
            cfg,
            control: Arc::clone(&ctrl) as Arc<dyn ControlPlane>,
            mcp: None,
            events: EventBus::default(),
        };

        for field in ["__action", "__discover"] {
            let mut input = spoofed_body();
            input[field] = json!("delete_as");
            let resp = submit_request_normalized(&st, None, input).await;
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
            assert!(ctrl.take().is_empty());
        }
        let alice = session(Some("alice-id"), "alice");
        assert!(!super::is_request_owned_by_principal(
            &json!({"requested_by":"alice"}),
            &alice
        ));
        assert!(super::is_request_owned_by_principal(
            &json!({"requested_by":"former-name", "user_id":"alice-id"}),
            &alice
        ));

        // Equal display names on different accounts stay separate, and the body
        // cannot redirect the request to another account or label.
        for uid in ["u-alice-a", "u-alice-b"] {
            let p = session(Some(uid), "alice");
            let resp = submit_request_normalized(&st, Some(&p), spoofed_body()).await;
            assert_eq!(resp.status(), StatusCode::CREATED);
            let calls = ctrl.take();
            assert_eq!(calls.len(), 1, "{uid}");
            assert_eq!(calls[0].0, "rich", "{uid}");
            assert_eq!(calls[0].1["user_id"], uid);
            assert_eq!(calls[0].1["requested_by"], "alice");
        }

        // A session without a verified account id is refused before any write.
        let unverified = session(None, "victim");
        let resp = submit_request_normalized(&st, Some(&unverified), spoofed_body()).await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert!(ctrl.take().is_empty());

        let resp = submit_request_normalized(&st, None, spoofed_body()).await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert!(ctrl.take().is_empty());

        // Other authorized principals get a fixed service label and never reach
        // the per-user path with a caller-chosen account.
        let no_headers = HeaderMap::new();
        for (p, label, headers) in [
            (
                Some(AuthPrincipal::admin_token()),
                "service:admin_token",
                &no_headers,
            ),
            (
                Some(AuthPrincipal::lan_bypass()),
                "service:lan_bypass",
                &no_headers,
            ),
            (None, "service:api_token", &api_headers),
        ] {
            let resp = super::submit_request_normalized_with_headers(
                &st,
                p.as_ref(),
                headers,
                spoofed_body(),
            )
            .await;
            assert_eq!(resp.status(), StatusCode::CREATED, "{label}");
            let calls = ctrl.take();
            assert_eq!(calls.len(), 1, "{label}");
            assert_eq!(calls[0].0, "admin", "{label}");
            assert!(calls[0].1.get("user_id").is_none(), "{label}");
            assert_eq!(calls[0].1["requested_by"], label);
        }
    }

    #[tokio::test]
    async fn p08a_submit_blocks_nested_internal_fields_blank_user_and_role_escalation() {
        let ctrl = Arc::new(CaptureControl::default());
        let st = WebAppState {
            cfg: WebConfig::default(),
            control: Arc::clone(&ctrl) as Arc<dyn ControlPlane>,
            mcp: None,
            events: EventBus::default(),
        };

        // Nested reserved internal fields in objects or arrays must be rejected.
        for nested in [
            json!({
                "kind": "movie",
                "title": "Dune",
                "extra": { "__action": "decline_request" }
            }),
            json!({
                "kind": "movie",
                "title": "Dune",
                "items": [{ "__discover": { "mode": "trending" } }]
            }),
        ] {
            let resp = submit_request_normalized(&st, None, nested).await;
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
            assert!(ctrl.take().is_empty());
        }

        // Session with blank user_id or blank username is rejected.
        for bad_session in [
            session(Some("   "), "alice"),
            session(Some("u-alice"), "   "),
            session(Some("u-alice"), ""),
        ] {
            let resp = submit_request_normalized(&st, Some(&bad_session), spoofed_body()).await;
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
            assert!(ctrl.take().is_empty());
        }

        // Validation parser must reject sessions missing a stable user id, even if role=admin.
        assert!(super::parse_principal_from_validation(&json!({
            "valid": true,
            "user": { "role": "admin", "username": "alice" }
        }))
        .is_none());
        assert!(super::parse_principal_from_validation(&json!({
            "valid": true,
            "user": { "id": "   ", "role": "admin", "username": "alice" }
        }))
        .is_none());

        // Non-session principals without admin privilege or with unknown kind cannot
        // escalate into the labeled service path.
        for bad_principal in [
            AuthPrincipal {
                kind: "requester".to_string(),
                user_id: None,
                username: "bob".to_string(),
                role: "requester".to_string(),
                is_admin: false,
                movie_quota_limit: None,
                tv_quota_limit: None,
                raw_user: None,
            },
            AuthPrincipal {
                kind: "admin_token".to_string(),
                user_id: None,
                username: "fake".to_string(),
                role: "requester".to_string(),
                is_admin: false,
                movie_quota_limit: None,
                tv_quota_limit: None,
                raw_user: None,
            },
            AuthPrincipal {
                kind: "".to_string(),
                user_id: None,
                username: "blank".to_string(),
                role: "admin".to_string(),
                is_admin: true,
                movie_quota_limit: None,
                tv_quota_limit: None,
                raw_user: None,
            },
        ] {
            let resp = submit_request_normalized(&st, Some(&bad_principal), spoofed_body()).await;
            assert_eq!(resp.status(), StatusCode::FORBIDDEN);
            assert!(ctrl.take().is_empty());
        }

        // Caller-supplied role/moderation/owner fields are stripped before dispatch.
        let alice = session(Some("u-alice"), "alice");
        let mut escalated = spoofed_body();
        escalated["role"] = json!("admin");
        escalated["is_admin"] = json!(true);
        escalated["status"] = json!("approved");
        escalated["approved_by"] = json!("admin");
        escalated["requested_by_user_id"] = json!("u-victim");
        let resp = submit_request_normalized(&st, Some(&alice), escalated).await;
        assert_eq!(resp.status(), StatusCode::CREATED);
        let calls = ctrl.take();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "rich");
        assert_eq!(calls[0].1["user_id"], "u-alice");
        assert_eq!(calls[0].1["requested_by"], "alice");
        for stripped in [
            "role",
            "is_admin",
            "status",
            "approved_by",
            "requested_by_user_id",
        ] {
            assert!(calls[0].1.get(stripped).is_none(), "{stripped}");
        }
    }

    #[tokio::test]
    async fn p08d_submit_carries_idempotency_key_preserving_verified_identity() {
        let ctrl = Arc::new(CaptureControl::default());
        let st = WebAppState {
            cfg: WebConfig::default(),
            control: Arc::clone(&ctrl) as Arc<dyn ControlPlane>,
            mcp: None,
            events: EventBus::default(),
        };
        let alice = session(Some("u-alice"), "alice");
        let mut headers = HeaderMap::new();
        headers.insert(
            super::IDEMPOTENCY_KEY_HEADER,
            HeaderValue::from_static("  idem-session-1  "),
        );
        let mut body = spoofed_body();
        body["id"] = json!("req-client-id-untouched");
        let resp =
            super::submit_request_normalized_with_headers(&st, Some(&alice), &headers, body).await;
        assert_eq!(resp.status(), StatusCode::CREATED);
        let calls = ctrl.take();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "rich");
        assert_eq!(calls[0].1["user_id"], "u-alice");
        assert_eq!(calls[0].1["requested_by"], "alice");
        assert_eq!(calls[0].1["idempotency_key"], "idem-session-1");
        assert_eq!(calls[0].1["id"], "req-client-id-untouched");
    }

    #[tokio::test]
    async fn p08e_submit_rich_and_shared_paths_handle_key_no_key_and_redact_errors() {
        use axum::body::to_bytes;

        let ctrl = Arc::new(CaptureControl::default());
        let (cfg, api_headers) = legacy_auth();
        let st = WebAppState {
            cfg,
            control: Arc::clone(&ctrl) as Arc<dyn ControlPlane>,
            mcp: None,
            events: EventBus::default(),
        };

        // Native rich (session) path with no idempotency key (and null stripped).
        let alice = session(Some("u-alice"), "alice");
        let mut no_key_body = spoofed_body();
        no_key_body["idempotency_key"] = Value::Null;
        let resp = super::submit_request_normalized_with_headers(
            &st,
            Some(&alice),
            &HeaderMap::new(),
            no_key_body,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::CREATED);
        let calls = ctrl.take();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "rich");
        assert_eq!(calls[0].1["user_id"], "u-alice");
        assert_eq!(calls[0].1["requested_by"], "alice");
        assert!(calls[0].1.get("idempotency_key").is_none());

        // Shared/labeled path with Idempotency-Key header.
        let admin = AuthPrincipal::admin_token();
        let mut headers = HeaderMap::new();
        headers.insert(
            super::IDEMPOTENCY_KEY_HEADER,
            HeaderValue::from_static("  idem-shared-1  "),
        );
        let resp = super::submit_request_normalized_with_headers(
            &st,
            Some(&admin),
            &headers,
            spoofed_body(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::CREATED);
        let calls = ctrl.take();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "admin");
        assert!(calls[0].1.get("user_id").is_none());
        assert_eq!(calls[0].1["requested_by"], "service:admin_token");
        assert_eq!(calls[0].1["idempotency_key"], "idem-shared-1");

        // Shared/labeled path with camelCase body key and no header.
        let mut camel_body = spoofed_body();
        camel_body["idempotencyKey"] = json!("  idem-shared-camel  ");
        let resp =
            super::submit_request_normalized_with_headers(&st, None, &api_headers, camel_body)
                .await;
        assert_eq!(resp.status(), StatusCode::CREATED);
        let calls = ctrl.take();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "admin");
        assert!(calls[0].1.get("user_id").is_none());
        assert_eq!(calls[0].1["requested_by"], "service:api_token");
        assert_eq!(calls[0].1["idempotency_key"], "idem-shared-camel");
        assert!(calls[0].1.get("idempotencyKey").is_none());

        // Shared/labeled path with no key.
        let resp =
            super::submit_request_normalized_with_headers(&st, None, &api_headers, spoofed_body())
                .await;
        assert_eq!(resp.status(), StatusCode::CREATED);
        let calls = ctrl.take();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "admin");
        assert_eq!(calls[0].1["requested_by"], "service:api_token");
        assert!(calls[0].1.get("idempotency_key").is_none());

        // Conflicting header and body keys must fail without echoing caller keys.
        let mut conflict_headers = HeaderMap::new();
        conflict_headers.insert(
            super::IDEMPOTENCY_KEY_HEADER,
            HeaderValue::from_static("secret-header-key-123"),
        );
        let mut conflict_body = spoofed_body();
        conflict_body["idempotency_key"] = json!("secret-body-key-456");
        let resp = super::submit_request_normalized_with_headers(
            &st,
            Some(&alice),
            &conflict_headers,
            conflict_body,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert!(ctrl.take().is_empty());
        let err_bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let err_text = String::from_utf8_lossy(&err_bytes);
        assert!(!err_text.contains("secret-header-key-123"));
        assert!(!err_text.contains("secret-body-key-456"));

        // Control characters in key must fail without echoing caller key.
        let mut ctrl_body = spoofed_body();
        ctrl_body["idempotency_key"] = json!("secret-ctrl-\n-key");
        let resp =
            super::submit_request_normalized_with_headers(&st, None, &HeaderMap::new(), ctrl_body)
                .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert!(ctrl.take().is_empty());
        let err_bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let err_text = String::from_utf8_lossy(&err_bytes);
        assert!(!err_text.contains("secret-ctrl"));
    }

    #[test]
    fn lidarr_compat_outer_auth_allowlist_only_matches_lidarr_prefix_with_key() {
        use super::{Method, SecretString};

        assert!(super::is_compat_api_key_route(
            "/lidarr/api/v1/system/status"
        ));
        assert!(!super::is_compat_api_key_route("/lidarr"));
        assert!(!super::is_compat_api_key_route(
            "/lidarr2/api/v1/system/status"
        ));

        let mut cfg = crate::WebConfig::default();
        assert!(!super::is_self_authed_external_route(
            &cfg,
            &Method::GET,
            "/lidarr/api/v1/system/status"
        ));

        cfg.lidarr_compat_api_key = Some(SecretString::new("lidarr-test-key"));
        assert!(super::is_self_authed_external_route(
            &cfg,
            &Method::GET,
            "/lidarr/api/v1/system/status"
        ));
        assert!(!super::is_self_authed_external_route(
            &cfg,
            &Method::GET,
            "/api/v1/library"
        ));
    }

    #[test]
    fn sabnzbd_self_authed_external_route_enforces_strict_post_only() {
        use super::Method;

        let cfg = crate::WebConfig::default();

        // Existing POST routes remain self-authed.
        assert!(super::is_self_authed_external_route(
            &cfg,
            &Method::POST,
            "/sabnzbd/api"
        ));
        assert!(super::is_self_authed_external_route(
            &cfg,
            &Method::POST,
            "/nzbget/jsonrpc"
        ));

        // GET, HEAD, trailing slashes, and other HTTP methods are unconditionally denied.
        for (method, path) in [
            (Method::GET, "/sabnzbd/api"),
            (Method::HEAD, "/sabnzbd/api"),
            (Method::GET, "/sabnzbd/api/"),
            (Method::POST, "/sabnzbd/api/"),
            (Method::GET, "/nzbget/jsonrpc"),
            (Method::HEAD, "/nzbget/jsonrpc"),
            (Method::GET, "/nzbget/jsonrpc/"),
            (Method::PUT, "/sabnzbd/api"),
            (Method::DELETE, "/sabnzbd/api"),
        ] {
            assert!(
                !super::is_self_authed_external_route(&cfg, &method, path),
                "{method} {path}"
            );
        }
    }
}

#[cfg(test)]
mod p08e_seerr_session_read_tests {
    use super::{
        seerr_session_read_route, session_rbac_middleware, sha256_lower_hex, AuthPrincipal,
        INTERNAL_LAN_BYPASS_HEADER, INTERNAL_SESSION_AUTH_HEADER, LAN_BYPASS_NONCE,
    };
    use crate::{WebAppState, WebConfig};
    use async_trait::async_trait;
    use axum::body::Body;
    use axum::http::{header, Method, Request, StatusCode};
    use axum::routing::get;
    use axum::Router;
    use monarr_core::{EventBus, ModuleDescriptor, ModuleId, ModuleState, Result, SecretString};
    use monarr_kernel::ControlPlane;
    use serde_json::{json, Value};
    use std::sync::Arc;
    use tower::ServiceExt;

    struct SessionTestControl;

    #[async_trait]
    impl ControlPlane for SessionTestControl {
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            vec![]
        }
        async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
            Ok(ModuleDescriptor {
                id,
                display_name: id.as_str().into(),
                description: String::new(),
                compiled: true,
                enabled,
                state: ModuleState::Running,
                last_error: None,
            })
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn patch_config(&self, _patch: Value) -> Result<Value> {
            Ok(json!({}))
        }
        async fn seerr_auth_check(&self) -> Result<Value> {
            Ok(json!({ "users_total": 1, "setup_required": false }))
        }
        async fn seerr_validate_session(&self, token: &str) -> Result<Value> {
            match token {
                "valid-user" => Ok(json!({
                    "valid": true,
                    "user": { "id": "u-alice", "username": "alice", "role": "requester" }
                })),
                "valid-admin" => Ok(json!({
                    "valid": true,
                    "user": { "id": "u-admin", "username": "root", "role": "admin" }
                })),
                _ => Ok(json!({ "valid": false })),
            }
        }
    }

    fn rbac_test_app(enable_requests_portal: bool, enable_seerr_compat: bool) -> Router {
        let cfg = WebConfig {
            enable_requests_portal,
            enable_seerr_compat,
            seerr_compat_api_key: Some(SecretString::new("seerr-secret")),
            ..Default::default()
        };
        let st = WebAppState {
            cfg,
            control: Arc::new(SessionTestControl),
            mcp: None,
            events: EventBus::default(),
        };
        Router::new()
            .route(
                "/seerr/api/v1/request",
                get(|req: axum::extract::Request| async move {
                    if req.headers().contains_key(INTERNAL_SESSION_AUTH_HEADER) {
                        StatusCode::INTERNAL_SERVER_ERROR
                    } else {
                        StatusCode::OK
                    }
                })
                .post(|| async { StatusCode::OK }),
            )
            .route(
                "/seerr/api/v1/request/count",
                get(|| async { StatusCode::OK }),
            )
            .route(
                "/seerr/api/v1/request/{id}",
                get(|| async { StatusCode::OK }),
            )
            .route("/seerr/api/v1/status", get(|| async { StatusCode::OK }))
            .route("/seerr/api/v1/requests", get(|| async { StatusCode::OK }))
            .layer(axum::middleware::from_fn_with_state(
                st,
                session_rbac_middleware,
            ))
    }

    #[test]
    fn seerr_session_read_route_matches_only_exact_get_routes() {
        for (method, path, nested, expected) in [
            (Method::GET, "/seerr/api/v1/request", false, true),
            (Method::GET, "/seerr/api/v1/request/count", false, true),
            (Method::GET, "/seerr/api/v1/request/req-1", false, true),
            (Method::GET, "/api/v1/request", false, false),
            (Method::GET, "/api/v1/request/count", false, false),
            (Method::GET, "/api/v1/request", true, true),
            (Method::GET, "/api/v1/request/count", true, true),
            (Method::GET, "/api/v1/request/req-1", true, true),
            (Method::POST, "/seerr/api/v1/request", false, false),
            (Method::HEAD, "/seerr/api/v1/request", false, false),
            (Method::DELETE, "/seerr/api/v1/request/req-1", false, false),
            (Method::GET, "/seerr/api/v1/request/", false, false),
            (Method::GET, "/seerr/api/v1/request/req-1/", false, false),
            (
                Method::GET,
                "/seerr/api/v1/request/req-1/approve",
                false,
                false,
            ),
            (Method::GET, "/seerr/api/v1/requests", false, false),
            (Method::GET, "/seerr/api/v1/status", false, false),
            (Method::GET, "/seerr2/api/v1/request", false, false),
        ] {
            assert_eq!(
                seerr_session_read_route(&method, path, nested),
                expected,
                "{method} {path} nested={nested}"
            );
        }
    }

    #[tokio::test]
    async fn session_rbac_middleware_narrows_seerr_sessions_and_blocks_mixed_or_revoked() {
        let app = rbac_test_app(true, true);

        for tok in ["valid-user", "valid-admin"] {
            for uri in [
                "/seerr/api/v1/request",
                "/seerr/api/v1/request/count",
                "/seerr/api/v1/request/req-1",
            ] {
                let resp = app
                    .clone()
                    .oneshot(
                        Request::builder()
                            .uri(uri)
                            .header(header::COOKIE, format!("monarr_session={tok}"))
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(resp.status(), StatusCode::OK, "{tok} {uri}");
            }

            // Session (even admin) cannot access compat writes or non-readback endpoints.
            for (method, uri) in [
                (Method::POST, "/seerr/api/v1/request"),
                (Method::GET, "/seerr/api/v1/status"),
                (Method::GET, "/seerr/api/v1/requests"),
            ] {
                let resp = app
                    .clone()
                    .oneshot(
                        Request::builder()
                            .method(method)
                            .uri(uri)
                            .header(header::COOKIE, format!("monarr_session={tok}"))
                            .header("x-api-key", "seerr-secret")
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{tok} {uri}");
            }

            // Mixed session + API key on readback route must be denied.
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/seerr/api/v1/request?apikey=seerr-secret")
                        .header(header::COOKIE, format!("monarr_session={tok}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{tok} mixed query");
        }

        // Revoked session cookie with valid API key must fail closed with 401.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/seerr/api/v1/request")
                    .header(header::COOKIE, "monarr_session=revoked")
                    .header("x-api-key", "seerr-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        // Static API key client without session passes through unchanged.
        let resp = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/seerr/api/v1/request")
                    .header("x-api-key", "seerr-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        // Flag-off denies sessions: 404 when Seerr service (compat) is disabled,
        // 403 only when portal is disabled with compat enabled.
        for (portal, compat, expected) in [
            (false, true, StatusCode::FORBIDDEN),
            (true, false, StatusCode::NOT_FOUND),
            (false, false, StatusCode::NOT_FOUND),
        ] {
            let disabled = rbac_test_app(portal, compat);
            let resp = disabled
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/seerr/api/v1/request")
                        .header(header::COOKIE, "monarr_session=valid-user")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), expected, "portal={portal} compat={compat}");
        }
    }

    fn dashboard_test_app(
        auth_token: Option<&str>,
        auth_bypass_local_lan: bool,
        dashboard_token_sha256: Option<&str>,
    ) -> Router {
        let cfg = WebConfig {
            auth_token: auth_token.map(|t| SecretString::new(t.to_string())),
            auth_bypass_local_lan,
            dashboard_token_sha256: dashboard_token_sha256.map(ToOwned::to_owned),
            ..Default::default()
        };
        let st = WebAppState {
            cfg,
            control: Arc::new(SessionTestControl),
            mcp: None,
            events: EventBus::default(),
        };
        let ok_handler = |req: axum::extract::Request| async move {
            let has_dash = req
                .extensions()
                .get::<crate::dashboard::DashboardRead>()
                .is_some();
            let has_principal = req
                .extensions()
                .get::<Option<AuthPrincipal>>()
                .is_some_and(|p| p.is_some());
            let has_nonce = req.headers().contains_key(INTERNAL_SESSION_AUTH_HEADER);
            if has_dash && (has_principal || has_nonce) {
                return StatusCode::INTERNAL_SERVER_ERROR;
            }
            StatusCode::OK
        };
        Router::new()
            .route("/api/v1/dashboard/health", get(ok_handler))
            .route("/api/v1/metrics", get(ok_handler))
            .route("/api/v1/status", get(ok_handler))
            .route("/api/v1/requests", get(ok_handler))
            .route("/sonarr/api/v3/system/status", get(ok_handler))
            .layer(axum::middleware::from_fn_with_state(
                st,
                session_rbac_middleware,
            ))
    }

    #[tokio::test]
    async fn dashboard_token_auth_contract_allows_only_narrow_reads_and_denies_other_routes() {
        let valid_tok = format!("monarr_dash_{}", "a".repeat(64));
        let valid_digest = sha256_lower_hex(valid_tok.as_bytes());
        let stale_tok = format!("monarr_dash_{}", "b".repeat(64));
        let app = dashboard_test_app(Some("admin-secret"), false, Some(&valid_digest));

        for uri in ["/api/v1/dashboard/health", "/api/v1/metrics"] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(uri)
                        .header(header::AUTHORIZATION, format!("Bearer {valid_tok}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "allowed {uri}");
        }

        // Reject query, cookies, upgrades, conflicting headers, and mutations.
        for req in [
            Request::builder()
                .uri("/api/v1/dashboard/health?x=1")
                .header(header::AUTHORIZATION, format!("Bearer {valid_tok}"))
                .body(Body::empty())
                .unwrap(),
            Request::builder()
                .uri("/api/v1/metrics")
                .header(header::AUTHORIZATION, format!("Bearer {valid_tok}"))
                .header(header::COOKIE, "monarr_session=valid-admin")
                .body(Body::empty())
                .unwrap(),
            Request::builder()
                .uri("/api/v1/dashboard/health")
                .header(header::AUTHORIZATION, format!("Bearer {valid_tok}"))
                .header(header::UPGRADE, "websocket")
                .body(Body::empty())
                .unwrap(),
            Request::builder()
                .uri("/api/v1/dashboard/health")
                .header(header::AUTHORIZATION, format!("Bearer {valid_tok}"))
                .header("x-api-key", "other")
                .body(Body::empty())
                .unwrap(),
            Request::builder()
                .uri("/api/v1/dashboard/health")
                .header(header::AUTHORIZATION, format!("Bearer {valid_tok}"))
                .header(header::AUTHORIZATION, "Bearer admin-secret")
                .body(Body::empty())
                .unwrap(),
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/metrics")
                .header(header::AUTHORIZATION, format!("Bearer {valid_tok}"))
                .body(Body::empty())
                .unwrap(),
        ] {
            let resp = app.clone().oneshot(req).await.unwrap();
            assert!(
                matches!(
                    resp.status(),
                    StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
                ),
                "unexpected status {}",
                resp.status()
            );
        }

        // Deny reserved dashboard header on all other routes even with valid session cookie.
        for uri in [
            "/api/v1/status",
            "/api/v1/requests",
            "/sonarr/api/v3/system/status",
        ] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(uri)
                        .header(header::AUTHORIZATION, format!("Bearer {valid_tok}"))
                        .header(header::COOKIE, "monarr_session=valid-admin")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::FORBIDDEN, "denied {uri}");
        }

        // Reject stale/invalid token, admin token on dashboard health, and disabled configs.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/dashboard/health")
                    .header(header::AUTHORIZATION, format!("Bearer {stale_tok}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/dashboard/health")
                    .header(header::AUTHORIZATION, "Bearer admin-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        for disabled_app in [
            dashboard_test_app(None, false, Some(&valid_digest)),
            dashboard_test_app(Some("admin-secret"), true, Some(&valid_digest)),
            dashboard_test_app(Some("admin-secret"), false, None),
            dashboard_test_app(
                Some("admin-secret"),
                false,
                Some(&valid_digest.to_ascii_uppercase()),
            ),
        ] {
            let resp = disabled_app
                .oneshot(
                    Request::builder()
                        .uri("/api/v1/dashboard/health")
                        .header(header::AUTHORIZATION, format!("Bearer {valid_tok}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        }
    }

    #[tokio::test]
    async fn dashboard_reserved_bearer_rejected_on_non_dashboard_routes_with_cookies_and_lan_bypass(
    ) {
        let valid_tok = format!("monarr_dash_{}", "a".repeat(64));
        let valid_digest = sha256_lower_hex(valid_tok.as_bytes());
        let stale_tok = format!("monarr_dash_{}", "b".repeat(64));

        let non_lan_app = dashboard_test_app(Some("admin-secret"), false, Some(&valid_digest));
        for uri in [
            "/api/v1/status",
            "/api/v1/requests",
            "/sonarr/api/v3/system/status",
        ] {
            let resp = non_lan_app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(uri)
                        .header(header::AUTHORIZATION, format!("Bearer {valid_tok}"))
                        .header(header::COOKIE, "arbitrary=cookie")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::FORBIDDEN, "non-lan {uri}");
        }

        let lan_app = dashboard_test_app(Some("admin-secret"), true, Some(&valid_digest));
        for uri in [
            "/api/v1/status",
            "/api/v1/requests",
            "/sonarr/api/v3/system/status",
        ] {
            for (tok, cookie) in [
                (valid_tok.as_str(), "arbitrary=cookie"),
                (stale_tok.as_str(), "monarr_session=valid-admin"),
            ] {
                let resp = lan_app
                    .clone()
                    .oneshot(
                        Request::builder()
                            .uri(uri)
                            .header(header::AUTHORIZATION, format!("Bearer {tok}"))
                            .header(header::COOKIE, cookie)
                            .header(INTERNAL_LAN_BYPASS_HEADER, LAN_BYPASS_NONCE.as_str())
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(
                    resp.status(),
                    StatusCode::UNAUTHORIZED,
                    "lan bypass {uri} cookie={cookie}"
                );
            }
        }
    }
}

#[cfg(test)]
mod p08_personal_requests_and_issues_tests {
    use super::{
        is_portal_allowed_route, router, session_rbac_middleware, AuthPrincipal, PlaybackTickets,
        INTERNAL_LAN_BYPASS_HEADER, LAN_BYPASS_NONCE,
    };
    use crate::{WebAppState, WebConfig};
    use async_trait::async_trait;
    use axum::body::{to_bytes, Body};
    use axum::http::{header, Method, Request, StatusCode};
    use axum::Router;
    use monarr_core::{
        EventBus, ModuleDescriptor, ModuleId, ModuleState, MonarrError, Result, SecretString,
    };
    use monarr_kernel::ControlPlane;
    use serde_json::{json, Value};
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};
    use tower::ServiceExt;

    #[derive(Default)]
    struct MockPersonalControl {
        config_response: Mutex<Option<Value>>,
        requests_response: Mutex<Option<Value>>,
        snapshot_calls: Mutex<Vec<String>>,
        snapshot_response: Mutex<Option<Value>>,
        issue_list_calls: Mutex<Vec<Value>>,
        issue_list_response: Mutex<Option<Value>>,
        issue_report_calls: Mutex<Vec<Value>>,
        issue_owners: Mutex<HashMap<String, String>>,
        issue_comment_calls: Mutex<Vec<(String, Value)>>,
        own_issue_comment_calls: Mutex<Vec<(String, String, Value)>>,
        session_overrides: Mutex<HashMap<String, Value>>,
    }

    #[async_trait]
    impl ControlPlane for MockPersonalControl {
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            vec![]
        }
        async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
            Ok(ModuleDescriptor {
                id,
                display_name: id.as_str().into(),
                description: String::new(),
                compiled: true,
                enabled,
                state: ModuleState::Running,
                last_error: None,
            })
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(self
                .config_response
                .lock()
                .unwrap()
                .clone()
                .unwrap_or_else(|| json!({})))
        }
        async fn list_requests(&self) -> Result<Value> {
            Ok(self
                .requests_response
                .lock()
                .unwrap()
                .clone()
                .unwrap_or_else(|| json!([])))
        }
        async fn patch_config(&self, _patch: Value) -> Result<Value> {
            Ok(json!({}))
        }
        async fn seerr_auth_check(&self) -> Result<Value> {
            Ok(json!({ "users_total": 1, "setup_required": false }))
        }
        async fn seerr_validate_session(&self, token: &str) -> Result<Value> {
            if let Some(ov) = self.session_overrides.lock().unwrap().get(token).cloned() {
                return Ok(ov);
            }
            match token {
                "valid-requester" => Ok(json!({
                    "valid": true,
                    "user": { "id": "u-alice", "username": "alice", "role": "requester" }
                })),
                "valid-manager" => Ok(json!({
                    "valid": true,
                    "user": { "id": "u-mgr", "username": "mgr", "role": "manager" }
                })),
                "valid-admin" => Ok(json!({
                    "valid": true,
                    "user": { "id": "u-admin", "username": "root", "role": "admin" }
                })),
                _ => Ok(json!({ "valid": false })),
            }
        }
        async fn seerr_compat_user_request_snapshot(&self, user_id: &str) -> Result<Value> {
            self.snapshot_calls
                .lock()
                .unwrap()
                .push(user_id.to_string());
            Ok(self
                .snapshot_response
                .lock()
                .unwrap()
                .clone()
                .unwrap_or_else(|| json!([])))
        }
        async fn seerr_list_issues(&self, filter: Value) -> Result<Value> {
            self.issue_list_calls.lock().unwrap().push(filter);
            Ok(self
                .issue_list_response
                .lock()
                .unwrap()
                .clone()
                .unwrap_or_else(|| json!([])))
        }
        async fn seerr_report_issue(&self, req: Value) -> Result<Value> {
            self.issue_report_calls.lock().unwrap().push(req);
            Ok(json!({ "id": "iss-1" }))
        }
        async fn seerr_add_issue_comment(&self, issue_id: &str, req: Value) -> Result<Value> {
            self.issue_comment_calls
                .lock()
                .unwrap()
                .push((issue_id.to_string(), req));
            Ok(json!({ "id": "cmt-1" }))
        }
        async fn seerr_add_own_issue_comment(
            &self,
            issue_id: &str,
            authenticated_user_id: &str,
            req: Value,
        ) -> Result<Value> {
            self.own_issue_comment_calls.lock().unwrap().push((
                issue_id.to_string(),
                authenticated_user_id.to_string(),
                req,
            ));
            let owner = self.issue_owners.lock().unwrap().get(issue_id).cloned();
            match owner {
                Some(ref uid) if uid == authenticated_user_id => Ok(json!({ "id": "cmt-1" })),
                Some(_) => Err(MonarrError::Policy(
                    "forbidden: cannot comment on another user's issue".into(),
                )),
                None => Err(MonarrError::NotFound(format!("issue {issue_id} not found"))),
            }
        }
    }

    fn test_app(ctrl: Arc<MockPersonalControl>, auth_bypass_local_lan: bool) -> Router {
        let cfg = WebConfig {
            auth_token: Some(SecretString::new("admin-secret".to_string())),
            auth_bypass_local_lan,
            ..Default::default()
        };
        let st = WebAppState {
            cfg,
            control: ctrl,
            mcp: None,
            events: EventBus::default(),
        };
        router()
            .with_state(st.clone())
            .layer(axum::middleware::from_fn_with_state(
                st,
                session_rbac_middleware,
            ))
    }

    #[tokio::test]
    async fn show_other_users_requests_off_hides_other_rows_from_requesters_only() {
        let ctrl = Arc::new(MockPersonalControl::default());
        *ctrl.requests_response.lock().unwrap() = Some(json!([
            { "id": "req-mine", "title": "Mine", "user_id": "u-alice" },
            { "id": "req-theirs", "title": "Theirs", "user_id": "u-bob" },
        ]));
        let app = test_app(Arc::clone(&ctrl), false);
        let get = |token: &'static str, uri: &'static str| {
            let app = app.clone();
            async move {
                let resp = app
                    .oneshot(
                        Request::builder()
                            .uri(uri)
                            .header(header::COOKIE, format!("monarr_session={token}"))
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                let status = resp.status();
                let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
                let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
                (status, body)
            }
        };
        let ids = |v: &Value| -> Vec<String> {
            v.as_array()
                .unwrap()
                .iter()
                .map(|r| r["id"].as_str().unwrap().to_string())
                .collect()
        };

        // Default: everyone's rows, with the other user's identity redacted.
        let (_, body) = get("valid-requester", "/api/v1/request").await;
        assert_eq!(ids(&body), ["req-mine", "req-theirs"]);
        assert!(body[1].get("user_id").is_none());

        *ctrl.config_response.lock().unwrap() =
            Some(json!({ "arr": { "requests": { "show_other_users_requests": false } } }));
        let (_, body) = get("valid-requester", "/api/v1/request").await;
        assert_eq!(ids(&body), ["req-mine"]);
        let (status, _) = get("valid-requester", "/api/v1/request/req-theirs").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = get("valid-requester", "/api/v1/request/req-mine").await;
        assert_eq!(status, StatusCode::OK);
        for token in ["valid-manager", "valid-admin"] {
            let (_, body) = get(token, "/api/v1/request").await;
            assert_eq!(ids(&body), ["req-mine", "req-theirs"], "{token}");
        }
    }

    #[tokio::test]
    async fn p08_requests_mine_enforces_session_only_no_store_query_and_fail_closed_ownership() {
        assert!(is_portal_allowed_route(
            &Method::GET,
            "/api/v1/requests/mine"
        ));
        for method in [
            Method::POST,
            Method::PUT,
            Method::PATCH,
            Method::DELETE,
            Method::HEAD,
        ] {
            assert!(!is_portal_allowed_route(&method, "/api/v1/requests/mine"));
        }

        let ctrl = Arc::new(MockPersonalControl::default());
        let app = test_app(Arc::clone(&ctrl), true);

        // Unauthenticated / anonymous rejected.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/requests/mine")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            resp.headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("private, no-store")
        );

        // Bearer admin token, API key, and LAN bypass rejected (403);
        // valid Bearer session token is accepted (WEB-P1-04).
        for req in [
            Request::builder()
                .uri("/api/v1/requests/mine")
                .header(header::AUTHORIZATION, "Bearer admin-secret")
                .body(Body::empty())
                .unwrap(),
            Request::builder()
                .uri("/api/v1/requests/mine")
                .header("x-api-key", "some-key")
                .body(Body::empty())
                .unwrap(),
            Request::builder()
                .uri("/api/v1/requests/mine")
                .header(INTERNAL_LAN_BYPASS_HEADER, LAN_BYPASS_NONCE.as_str())
                .body(Body::empty())
                .unwrap(),
        ] {
            let resp = app.clone().oneshot(req).await.unwrap();
            assert!(
                matches!(
                    resp.status(),
                    StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
                ),
                "unexpected status {}",
                resp.status()
            );
            assert_eq!(
                resp.headers()
                    .get(header::CACHE_CONTROL)
                    .and_then(|v| v.to_str().ok()),
                Some("private, no-store")
            );
        }
        assert!(ctrl.snapshot_calls.lock().unwrap().is_empty());

        // WEB-P1-04: Valid Bearer session token returned by login succeeds on /api/v1/requests/mine.
        let bearer_sess = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/requests/mine")
                    .header(header::AUTHORIZATION, "Bearer valid-requester")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bearer_sess.status(), StatusCode::OK);
        assert_eq!(
            bearer_sess
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("private, no-store")
        );
        ctrl.snapshot_calls.lock().unwrap().clear();

        // Any query parameter is rejected.
        for uri in ["/api/v1/requests/mine?take=5", "/api/v1/requests/mine?"] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(uri)
                        .header(header::COOKIE, "monarr_session=valid-requester")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{uri}");
            assert_eq!(
                resp.headers()
                    .get(header::CACHE_CONTROL)
                    .and_then(|v| v.to_str().ok()),
                Some("private, no-store")
            );
        }
        assert!(ctrl.snapshot_calls.lock().unwrap().is_empty());

        // Valid session returns native JSON array with original string IDs and private, no-store.
        *ctrl.snapshot_response.lock().unwrap() = Some(json!([
            {
                "id": "req-uuid-1",
                "user_id": "u-alice",
                "title": "Dune",
                "status": "pending"
            }
        ]));
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/requests/mine")
                    .header(header::COOKIE, "monarr_session=valid-requester")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("private, no-store")
        );
        let body_bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let body_json: Value = serde_json::from_slice(&body_bytes).unwrap();
        let arr = body_json.as_array().unwrap();
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["id"], "req-uuid-1");
        assert_eq!(
            *ctrl.snapshot_calls.lock().unwrap(),
            vec!["u-alice".to_string()]
        );

        // Fail closed on foreign, missing, conflicting owner, or malformed entries.
        for bad_snapshot in [
            json!([{ "id": "req-1", "user_id": "u-bob" }]),
            json!([{ "id": "req-1", "title": "No owner" }]),
            json!([{ "id": "req-1", "user_id": "u-alice", "requested_by_user_id": "u-bob" }]),
            json!([{ "id": 123, "user_id": "u-alice" }]),
            json!([{ "id": "", "user_id": "u-alice" }]),
            json!([
                { "id": "req-dup", "user_id": "u-alice" },
                { "id": "req-dup", "user_id": "u-alice" }
            ]),
            json!("not-an-array"),
        ] {
            *ctrl.snapshot_response.lock().unwrap() = Some(bad_snapshot);
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/api/v1/requests/mine")
                        .header(header::COOKIE, "monarr_session=valid-requester")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
            assert_eq!(
                resp.headers()
                    .get(header::CACHE_CONTROL)
                    .and_then(|v| v.to_str().ok()),
                Some("private, no-store")
            );
            let err_bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
            let err_text = String::from_utf8_lossy(&err_bytes);
            assert!(!err_text.contains("u-alice"));
            assert!(!err_text.contains("u-bob"));
        }
    }

    #[tokio::test]
    async fn p08_requests_mine_projects_only_public_personal_fields_and_strips_secrets() {
        let ctrl = Arc::new(MockPersonalControl::default());
        let app = test_app(Arc::clone(&ctrl), false);

        *ctrl.snapshot_response.lock().unwrap() = Some(json!([
            {
                "id": "req-pub-1",
                "user_id": "u-alice",
                "title": "Dune",
                "kind": "movie",
                "status": "approved",
                "media_status": null,
                "created_at": "2026-01-01T00:00:00Z",
                "updated_at": "2026-01-02T00:00:00Z",
                "requested_by": "alice",
                "is_4k": true,
                "root": "/mnt/nas/movies",
                "root_folder": "/mnt/nas/movies",
                "note": "internal admin note",
                "declined_reason": "internal reason",
                "plex_key": "/library/metadata/999",
                "plex_token": "secret-plex-tok",
                "catalog_id": "cat-123",
                "catalog_item_id": 456,
                "tmdb_id": 438631,
                "external_id": "438631",
                "metadata": { "secret": "blob" },
                "extra_metadata": [1, 2, 3],
                "requester_id": "u-alice",
                "owner_id": "u-alice",
                "approved_by": "root"
            },
            {
                "id": "req-pub-2",
                "requested_by_user_id": "u-alice",
                "title": { "nested": "malicious" },
                "kind": ["tv"],
                "status": "pending",
                "media_status": { "leak": true },
                "created_at": "2026-01-03T00:00:00Z",
                "requested_by": { "email": "alice@example.com" },
                "is_4k": { "override": true },
                "root": "/secret/path",
                "note": "secret",
                "plex_key": "plex-secret",
                "catalog_id": "cat-999",
                "metadata": { "nested": { "deep": "x" } }
            }
        ]));

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/requests/mine")
                    .header(header::COOKIE, "monarr_session=valid-requester")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("private, no-store")
        );

        let body_bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let body_text = String::from_utf8_lossy(&body_bytes);
        for forbidden in [
            "root",
            "root_folder",
            "note",
            "declined_reason",
            "plex_key",
            "plex_token",
            "catalog_id",
            "catalog_item_id",
            "tmdb_id",
            "external_id",
            "metadata",
            "extra_metadata",
            "requester_id",
            "owner_id",
            "approved_by",
            "malicious",
            "alice@example.com",
            "/mnt/nas/movies",
            "secret-plex-tok",
        ] {
            assert!(!body_text.contains(forbidden), "leaked {forbidden}");
        }

        let body_json: Value = serde_json::from_slice(&body_bytes).unwrap();
        let arr = body_json.as_array().unwrap();
        assert_eq!(arr.len(), 2);

        let r1 = arr[0].as_object().unwrap();
        assert_eq!(r1.len(), 10);
        assert_eq!(r1["id"], "req-pub-1");
        assert_eq!(r1["user_id"], "u-alice");
        assert!(!r1.contains_key("requested_by_user_id"));
        assert_eq!(r1["title"], "Dune");
        assert_eq!(r1["kind"], "movie");
        assert_eq!(r1["status"], "approved");
        assert_eq!(r1["media_status"], Value::Null);
        assert_eq!(r1["created_at"], "2026-01-01T00:00:00Z");
        assert_eq!(r1["updated_at"], "2026-01-02T00:00:00Z");
        assert_eq!(r1["requested_by"], "alice");
        assert_eq!(r1["is_4k"], true);

        let r2 = arr[1].as_object().unwrap();
        assert_eq!(r2.len(), 4);
        assert_eq!(r2["id"], "req-pub-2");
        assert_eq!(r2["requested_by_user_id"], "u-alice");
        assert!(!r2.contains_key("user_id"));
        assert_eq!(r2["status"], "pending");
        assert_eq!(r2["created_at"], "2026-01-03T00:00:00Z");
        assert!(!r2.contains_key("title"));
        assert!(!r2.contains_key("kind"));
        assert!(!r2.contains_key("media_status"));
        assert!(!r2.contains_key("updated_at"));
        assert!(!r2.contains_key("requested_by"));
        assert!(!r2.contains_key("is_4k"));

        // Malformed rows still fail closed.
        for bad in [
            json!([null]),
            json!([123]),
            json!([["nested"]]),
            json!([{ "id": "req-1\n", "user_id": "u-alice" }]),
        ] {
            *ctrl.snapshot_response.lock().unwrap() = Some(bad);
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/api/v1/requests/mine")
                        .header(header::COOKIE, "monarr_session=valid-requester")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
            assert_eq!(
                resp.headers()
                    .get(header::CACHE_CONTROL)
                    .and_then(|v| v.to_str().ok()),
                Some("private, no-store")
            );
        }
    }

    #[tokio::test]
    async fn p08_issues_scope_and_identity_enforcement() {
        let ctrl = Arc::new(MockPersonalControl::default());
        let app = test_app(Arc::clone(&ctrl), false);

        // Ordinary requester GET /api/v1/issues scopes by reported_by_user_id before limit.
        *ctrl.issue_list_response.lock().unwrap() = Some(json!([
            { "id": "iss-1", "reported_by_user_id": "u-alice", "title": "Audio sync" }
        ]));
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/issues?status=open&limit=25")
                    .header(header::COOKIE, "monarr_session=valid-requester")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let calls = std::mem::take(&mut *ctrl.issue_list_calls.lock().unwrap());
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["reported_by_user_id"], "u-alice");
        assert_eq!(calls[0]["limit"], 25);
        assert_eq!(calls[0]["status"], "open");

        // Fail closed if backend returns foreign issue to ordinary requester.
        *ctrl.issue_list_response.lock().unwrap() = Some(json!([
            { "id": "iss-2", "reported_by_user_id": "u-bob", "title": "Foreign" }
        ]));
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/issues")
                    .header(header::COOKIE, "monarr_session=valid-requester")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        ctrl.issue_list_calls.lock().unwrap().clear();

        // Manager/admin GET /api/v1/issues preserves unscoped behavior.
        for tok in ["valid-manager", "valid-admin"] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/api/v1/issues?limit=50")
                        .header(header::COOKIE, format!("monarr_session={tok}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "{tok}");
            let calls = std::mem::take(&mut *ctrl.issue_list_calls.lock().unwrap());
            assert_eq!(calls.len(), 1, "{tok}");
            assert!(calls[0].get("reported_by_user_id").is_none(), "{tok}");
        }

        // Ordinary requester cannot forge identity in issue report or comment.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v1/issues")
                    .header(header::COOKIE, "monarr_session=valid-requester")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "title": "Bad audio",
                            "message": "Out of sync",
                            "reported_by_user_id": "u-victim",
                            "reported_by_name": "victim",
                            "user_id": "u-victim",
                            "role": "admin",
                            "is_admin": true
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        let report_calls = std::mem::take(&mut *ctrl.issue_report_calls.lock().unwrap());
        assert_eq!(report_calls.len(), 1);
        assert_eq!(report_calls[0]["reported_by_user_id"], "u-alice");
        assert_eq!(report_calls[0]["reported_by_name"], "alice");
        assert!(report_calls[0].get("user_id").is_none());
        assert!(report_calls[0].get("role").is_none());
        assert!(report_calls[0].get("is_admin").is_none());

        {
            let mut owners = ctrl.issue_owners.lock().unwrap();
            owners.insert("iss-1".to_string(), "u-alice".to_string());
            owners.insert("iss-2".to_string(), "u-bob".to_string());
        }

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v1/issues/iss-1/comments")
                    .header(header::COOKIE, "monarr_session=valid-requester")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "body": "Still broken",
                            "user_id": "u-victim",
                            "author_name": "victim",
                            "role": "admin",
                            "is_admin": true
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(ctrl.issue_comment_calls.lock().unwrap().is_empty());
        let own_calls = std::mem::take(&mut *ctrl.own_issue_comment_calls.lock().unwrap());
        assert_eq!(own_calls.len(), 1);
        assert_eq!(own_calls[0].0, "iss-1");
        assert_eq!(own_calls[0].1, "u-alice");
        assert_eq!(own_calls[0].2["user_id"], "u-alice");
        assert_eq!(own_calls[0].2["author_name"], "alice");
        assert!(own_calls[0].2.get("role").is_none());
        assert!(own_calls[0].2.get("is_admin").is_none());

        // Ordinary requester cannot comment on another user's issue via scoped path.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v1/issues/iss-2/comments")
                    .header(header::COOKIE, "monarr_session=valid-requester")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(json!({ "body": "Cross-user" }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        assert!(ctrl.issue_comment_calls.lock().unwrap().is_empty());
        let own_calls = std::mem::take(&mut *ctrl.own_issue_comment_calls.lock().unwrap());
        assert_eq!(own_calls.len(), 1);
        assert_eq!(own_calls[0].0, "iss-2");
        assert_eq!(own_calls[0].1, "u-alice");

        // Manager/admin comment submissions preserve unscoped privileged path.
        for tok in ["valid-manager", "valid-admin"] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri("/api/v1/issues/iss-2/comments")
                        .header(header::COOKIE, format!("monarr_session={tok}"))
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(json!({ "body": "Mod note" }).to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "{tok}");
            assert!(ctrl.own_issue_comment_calls.lock().unwrap().is_empty());
            let comment_calls = std::mem::take(&mut *ctrl.issue_comment_calls.lock().unwrap());
            assert_eq!(comment_calls.len(), 1, "{tok}");
            assert_eq!(comment_calls[0].0, "iss-2");
        }
    }

    #[tokio::test]
    async fn p08_auth_principal_helper_sanity() {
        let p = AuthPrincipal::admin_token();
        assert!(p.is_admin);
    }

    #[tokio::test]
    async fn p15a_admin_session_mints_renews_and_revokes_scoped_playback_ticket() {
        let ctrl = Arc::new(MockPersonalControl::default());
        let tickets = Arc::new(PlaybackTickets::default());
        let st = WebAppState {
            cfg: WebConfig {
                auth_token: Some(SecretString::new("admin-secret".to_string())),
                ..Default::default()
            },
            control: ctrl,
            mcp: None,
            events: EventBus::default(),
        };
        let app = Router::new()
            .route(
                "/media/Videos/{id}/media-info",
                axum::routing::get(|| async { (StatusCode::OK, "info") }),
            )
            .route(
                "/media/Videos/{id}/stream",
                axum::routing::get(|| async { (StatusCode::OK, "stream") }),
            )
            .route(
                "/media/Videos/{id}/subtitles/{idx}",
                axum::routing::get(|| async { (StatusCode::OK, "vtt") }),
            )
            .route(
                "/media/Videos/{id}/hls/{seg}",
                axum::routing::get(|| async { (StatusCode::OK, "hls") }),
            )
            .layer(axum::middleware::from_fn_with_state(
                st,
                session_rbac_middleware,
            ))
            .layer(axum::Extension(tickets));

        // Non-admin session cannot mint a playback cookie.
        let non_admin = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/media/Videos/mov:1/media-info")
                    .header(header::COOKIE, "monarr_session=valid-requester")
                    .header("x-monarr-playback", "1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(non_admin.status(), StatusCode::FORBIDDEN);
        assert!(non_admin.headers().get(header::SET_COOKIE).is_none());

        // Admin session mints a scoped monarr_play cookie on media-info renewal.
        let grant = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/media/Videos/mov:1/media-info")
                    .header(header::COOKIE, "monarr_session=valid-admin")
                    .header("x-monarr-playback", "1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(grant.status(), StatusCode::OK);
        let play_cookie = grant
            .headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_string();

        // Active admin session + scoped monarr_play permits stream, subtitle, and fMP4 init.m4s reads.
        for path in [
            "/media/Videos/mov:1/stream?mode=transcode&start=10",
            "/media/Videos/mov:1/subtitles/0?rev=abc",
            "/media/Videos/mov:1/hls/init.m4s?rev=abc",
        ] {
            let ok = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(path)
                        .header(
                            header::COOKIE,
                            format!("monarr_session=valid-admin; {play_cookie}"),
                        )
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(ok.status(), StatusCode::OK, "{path}");
        }

        // Revoked session cookie OR standalone replay of session-scoped monarr_play fails closed.
        for cookie_hdr in [
            format!("monarr_session=revoked-admin; {play_cookie}"),
            play_cookie,
        ] {
            let denied = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/media/Videos/mov:1/stream")
                        .header(header::COOKIE, cookie_hdr)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
        }
    }

    #[tokio::test]
    async fn p15a_playback_granted_requester_plays_scoped_routes_and_fails_closed_on_revocation_or_spoof(
    ) {
        let resume_uri = |user: &str| ["/media/Users", user, "Items/Resume"].join("/");
        let ctrl = Arc::new(MockPersonalControl::default());
        ctrl.session_overrides.lock().unwrap().insert(
            "granted-playback".to_string(),
            json!({
                "valid": true,
                "user": {
                    "id": "uid-pb-alice",
                    "username": "pb-alice",
                    "role": "requester",
                    "permissions": 1 << 8,
                    "enabled": true
                }
            }),
        );
        let tickets = Arc::new(PlaybackTickets::default());
        let st = WebAppState {
            cfg: WebConfig {
                auth_token: Some(SecretString::new("admin-secret".to_string())),
                ..Default::default()
            },
            control: ctrl.clone(),
            mcp: None,
            events: EventBus::default(),
        };
        let app = Router::new()
            .route(
                "/media/Videos/{id}/media-info",
                axum::routing::get(|| async { (StatusCode::OK, "info") }),
            )
            .route(
                "/media/Videos/{id}/stream",
                axum::routing::get(|headers: axum::http::HeaderMap| async move {
                    let uid = headers
                        .get("x-monarr-user")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    (StatusCode::OK, uid)
                }),
            )
            .route(
                &resume_uri("{uid}"),
                axum::routing::get(|| async { (StatusCode::OK, "resume") }),
            )
            .route(
                "/media/test.mkv",
                axum::routing::get(|| async { (StatusCode::OK, "raw") }),
            )
            .layer(axum::middleware::from_fn_with_state(
                st,
                session_rbac_middleware,
            ))
            .layer(axum::Extension(tickets));

        // 1) Baseline ungranted requester (`valid-requester`) remains 403 FORBIDDEN on `/media/*`.
        let deny_ungranted = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/media/Videos/mov:1/stream")
                    .header(header::COOKIE, "monarr_session=valid-requester")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(deny_ungranted.status(), StatusCode::FORBIDDEN);

        // 2) Playback-granted requester succeeds on viewer playback + own resume routes,
        //    mints a scoped monarr_play cookie, and receives canonical `x-monarr-user = uid-pb-alice`.
        let grant_info = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/media/Videos/mov:9/media-info")
                    .header(header::COOKIE, "monarr_session=granted-playback")
                    .header("x-monarr-playback", "1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(grant_info.status(), StatusCode::OK);
        let play_cookie = grant_info
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .find(|s| s.starts_with("monarr_play="))
            .map(|s| s.split(';').next().unwrap().to_string())
            .expect("playback-granted requester mints monarr_play cookie");

        let play_stream = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/media/Videos/mov:9/stream")
                    .header(
                        header::COOKIE,
                        format!("monarr_session=granted-playback; {play_cookie}"),
                    )
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(play_stream.status(), StatusCode::OK);
        let body_bytes = to_bytes(play_stream.into_body(), 1024).await.unwrap();
        assert_eq!(&body_bytes[..], b"uid-pb-alice");

        let own_resume = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(resume_uri("uid-pb-alice"))
                    .header(header::COOKIE, "monarr_session=granted-playback")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(own_resume.status(), StatusCode::OK);

        // 3) Rejects non-playback `/media/test.mkv`, foreign resume routes,
        //    and spoofed `x-monarr-user` header.
        for bad_uri in ["/media/test.mkv", &resume_uri("uid-other")] {
            let r = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(bad_uri)
                        .header(header::COOKIE, "monarr_session=granted-playback")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                r.status(),
                StatusCode::FORBIDDEN,
                "{bad_uri} must deny requester"
            );
        }
        let spoof = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/media/Videos/mov:9/stream")
                    .header(header::COOKIE, "monarr_session=granted-playback")
                    .header("x-monarr-user", "uid-victim")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(spoof.status(), StatusCode::FORBIDDEN);

        // 4) Removing playback permission fails closed immediately EVEN WITH valid session + monarr_play.
        ctrl.session_overrides.lock().unwrap().insert(
            "granted-playback".to_string(),
            json!({
                "valid": true,
                "user": {
                    "id": "uid-pb-alice",
                    "username": "pb-alice",
                    "role": "requester",
                    "permissions": 16,
                    "enabled": true
                }
            }),
        );
        let stripped = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/media/Videos/mov:9/stream")
                    .header(
                        header::COOKIE,
                        format!("monarr_session=granted-playback; {play_cookie}"),
                    )
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(stripped.status(), StatusCode::FORBIDDEN);

        // 5) Revoking the session fails closed immediately on both session and scoped playback ticket.
        ctrl.session_overrides
            .lock()
            .unwrap()
            .insert("granted-playback".to_string(), json!({ "valid": false }));
        let revoked_ticket = app
            .oneshot(
                Request::builder()
                    .uri("/media/Videos/mov:9/stream")
                    .header(header::COOKIE, &play_cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(revoked_ticket.status(), StatusCode::UNAUTHORIZED);
    }
}

#[cfg(test)]
mod tests {
    use crate::{build_router, WebAppState};
    use async_trait::async_trait;
    use axum::body::{to_bytes, Body};
    use axum::http::{header, Method, Request, StatusCode};
    use monarr_core::config::WebConfig;
    use monarr_core::{
        EventBus, MediaKind, ModuleDescriptor, ModuleId, ModuleState, MonarrError, Result,
        SecretString,
    };
    use monarr_kernel::ControlPlane;
    use serde_json::{json, Value};
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};
    use tower::ServiceExt;

    struct NativeRequestsMockControl {
        requests: Mutex<Vec<Value>>,
        rules: Mutex<(u64, Vec<Value>)>,
        blocklist: Mutex<(u64, Vec<Value>)>,
        watchlists: Mutex<HashMap<String, Vec<Value>>>,
        watchlist_adds: Mutex<Vec<(String, Value)>>,
        issues: Mutex<Vec<Value>>,
        comments: Mutex<HashMap<String, Value>>,
        settings_updates: Mutex<Vec<(String, String, Value, bool)>>,
    }

    impl NativeRequestsMockControl {
        fn new() -> Self {
            let mut comments = HashMap::new();
            comments.insert(
                "cmt-alice".to_string(),
                json!({
                    "id": "cmt-alice",
                    "issue_id": "iss-alice",
                    "user_id": "u-alice",
                    "author_name": "alice",
                    "body": "Initial comment",
                    "created_at": "2026-12-13T00:00:00Z"
                }),
            );
            Self {
                requests: Mutex::new(vec![
                    json!({
                        "id": "req-alice",
                        "kind": "tv",
                        "title": "Severance",
                        "tmdb_id": 95396,
                        "user_id": "u-alice",
                        "requested_by": "alice",
                        "email": "alice@example.test",
                        "status": "pending",
                        "media_status": "pending",
                        "season_numbers": [1],
                        "is_4k": false
                    }),
                    json!({
                        "id": "req-bob",
                        "kind": "movie",
                        "title": "Dune",
                        "tmdb_id": 438631,
                        "user_id": "u-bob",
                        "requested_by": "bob",
                        "email": "bob@example.test",
                        "status": "pending",
                        "media_status": "pending",
                        "is_4k": false
                    }),
                    json!({
                        "id": "req-fulfilled",
                        "kind": "movie",
                        "title": "Fight Club",
                        "tmdb_id": 550,
                        "user_id": "u-alice",
                        "requested_by": "alice",
                        "status": "approved",
                        "media_status": "available",
                        "is_4k": false
                    }),
                    json!({
                        "id": "req-failed",
                        "kind": "movie",
                        "title": "Arrival",
                        "tmdb_id": 329865,
                        "user_id": "u-alice",
                        "requested_by": "alice",
                        "status": "failed",
                        "media_status": "failed",
                        "is_4k": false
                    }),
                ]),
                rules: Mutex::new((0, Vec::new())),
                blocklist: Mutex::new((0, Vec::new())),
                watchlists: Mutex::new(HashMap::new()),
                watchlist_adds: Mutex::new(Vec::new()),
                issues: Mutex::new(vec![
                    json!({
                        "id": "iss-alice",
                        "reported_by_user_id": "u-alice",
                        "kind": "movie",
                        "title": "Fight Club",
                        "status": "open",
                        "message": "audio sync"
                    }),
                    json!({
                        "id": "iss-bob",
                        "reported_by_user_id": "u-bob",
                        "kind": "tv",
                        "title": "Severance",
                        "status": "open",
                        "message": "subtitles missing"
                    }),
                ]),
                comments: Mutex::new(comments),
                settings_updates: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl ControlPlane for NativeRequestsMockControl {
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({ "ok": true }))
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            vec![ModuleDescriptor {
                id: ModuleId::Requests,
                display_name: "Requests".into(),
                description: "Requests".into(),
                compiled: true,
                enabled: true,
                state: ModuleState::Running,
                last_error: None,
            }]
        }
        async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
            Ok(ModuleDescriptor {
                id,
                display_name: "Requests".into(),
                description: "Requests".into(),
                compiled: true,
                enabled,
                state: ModuleState::Running,
                last_error: None,
            })
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn patch_config(&self, patch: Value) -> Result<Value> {
            Ok(patch)
        }
        async fn seerr_validate_session(&self, token: &str) -> Result<Value> {
            match token {
                "valid-alice" => Ok(json!({
                    "valid": true,
                    "user": {
                        "id": "u-alice",
                        "username": "alice",
                        "role": "requester",
                        "permissions": 1,
                        "allow_4k_requests": false
                    }
                })),
                "valid-bob" => Ok(json!({
                    "valid": true,
                    "user": {
                        "id": "u-bob",
                        "username": "bob",
                        "role": "requester",
                        "permissions": 1,
                        "allow_4k_requests": false
                    }
                })),
                "valid-manager" => Ok(json!({
                    "valid": true,
                    "user": {
                        "id": "u-mgr",
                        "username": "mgr",
                        "role": "manager",
                        "permissions": 49
                    }
                })),
                _ => Ok(json!({ "valid": false })),
            }
        }
        async fn list_requests(&self) -> Result<Value> {
            Ok(Value::Array(self.requests.lock().unwrap().clone()))
        }
        async fn seerr_edit_request(&self, request_id: &str, patch: Value) -> Result<Value> {
            let mut guard = self.requests.lock().unwrap();
            let Some(row) = guard
                .iter_mut()
                .find(|r| r.get("id").and_then(Value::as_str) == Some(request_id))
            else {
                return Err(MonarrError::NotFound("request not found".into()));
            };
            if let Some(seasons) = patch.get("seasons") {
                row["season_numbers"] = seasons.clone();
            }
            Ok(row.clone())
        }
        async fn seerr_retry_request(&self, request_id: &str, _opts: Value) -> Result<Value> {
            let mut guard = self.requests.lock().unwrap();
            let Some(row) = guard
                .iter_mut()
                .find(|r| r.get("id").and_then(Value::as_str) == Some(request_id))
            else {
                return Err(MonarrError::NotFound("request not found".into()));
            };
            if row["status"].as_str() != Some("failed") {
                return Err(MonarrError::Policy(
                    "only failed requests can be retried".into(),
                ));
            }
            row["status"] = json!("approved");
            row["media_status"] = json!("processing");
            Ok(row.clone())
        }
        async fn seerr_override_rules_list(&self) -> Result<Value> {
            Ok(Value::Array(self.rules.lock().unwrap().1.clone()))
        }
        async fn seerr_override_rule_create(&self, mut rule: Value) -> Result<Value> {
            let mut g = self.rules.lock().unwrap();
            g.0 += 1;
            rule["id"] = json!(g.0);
            g.1.push(rule.clone());
            Ok(rule)
        }
        async fn seerr_override_rule_update(&self, rule_id: u64, mut rule: Value) -> Result<Value> {
            let mut g = self.rules.lock().unwrap();
            let Some(slot) = g.1.iter_mut().find(|r| r["id"].as_u64() == Some(rule_id)) else {
                return Err(MonarrError::NotFound("rule not found".into()));
            };
            rule["id"] = json!(rule_id);
            *slot = rule.clone();
            Ok(rule)
        }
        async fn seerr_override_rule_delete(&self, rule_id: u64) -> Result<bool> {
            let mut g = self.rules.lock().unwrap();
            let before = g.1.len();
            g.1.retain(|r| r["id"].as_u64() != Some(rule_id));
            Ok(g.1.len() < before)
        }
        async fn seerr_blocklist_list(&self) -> Result<Value> {
            Ok(Value::Array(self.blocklist.lock().unwrap().1.clone()))
        }
        async fn seerr_blocklist_add(&self, mut entry: Value) -> Result<Value> {
            let mut g = self.blocklist.lock().unwrap();
            g.0 += 1;
            entry["id"] = json!(g.0);
            g.1.push(entry.clone());
            Ok(entry)
        }
        async fn seerr_blocklist_remove(
            &self,
            tmdb_id: u64,
            _kind: Option<MediaKind>,
        ) -> Result<bool> {
            let mut g = self.blocklist.lock().unwrap();
            let before = g.1.len();
            g.1.retain(|e| e["tmdbId"].as_u64() != Some(tmdb_id));
            Ok(g.1.len() < before)
        }
        async fn seerr_watchlist_list(&self, user_id: &str) -> Result<Value> {
            Ok(Value::Array(
                self.watchlists
                    .lock()
                    .unwrap()
                    .get(user_id)
                    .cloned()
                    .unwrap_or_default(),
            ))
        }
        async fn seerr_watchlist_add(&self, user_id: &str, item: Value) -> Result<Value> {
            self.watchlist_adds
                .lock()
                .unwrap()
                .push((user_id.to_string(), item.clone()));
            self.watchlists
                .lock()
                .unwrap()
                .entry(user_id.to_string())
                .or_default()
                .push(item.clone());
            Ok(item)
        }
        async fn seerr_watchlist_remove(
            &self,
            user_id: &str,
            tmdb_id: u64,
            kind: Option<MediaKind>,
        ) -> Result<bool> {
            let mut g = self.watchlists.lock().unwrap();
            let Some(list) = g.get_mut(user_id) else {
                return Ok(false);
            };
            let before = list.len();
            list.retain(|i| {
                i["tmdbId"].as_u64() != Some(tmdb_id)
                    || kind.is_some_and(|k| i["mediaType"] != k.as_str())
            });
            Ok(list.len() < before)
        }
        async fn seerr_list_issues(&self, filter: Value) -> Result<Value> {
            let uid_filter = filter.get("reported_by_user_id").and_then(Value::as_str);
            let rows: Vec<Value> = self
                .issues
                .lock()
                .unwrap()
                .iter()
                .filter(|i| {
                    uid_filter.is_none_or(|u| {
                        i.get("reported_by_user_id").and_then(Value::as_str) == Some(u)
                    })
                })
                .cloned()
                .collect();
            Ok(Value::Array(rows))
        }
        async fn seerr_get_issue(&self, issue_id: &str) -> Result<Value> {
            self.issues
                .lock()
                .unwrap()
                .iter()
                .find(|row| row["id"].as_str() == Some(issue_id))
                .cloned()
                .ok_or_else(|| MonarrError::NotFound("issue not found".into()))
        }
        async fn seerr_delete_issue(&self, issue_id: &str) -> Result<bool> {
            let mut g = self.issues.lock().unwrap();
            let before = g.len();
            g.retain(|i| i["id"].as_str() != Some(issue_id));
            Ok(g.len() < before)
        }
        async fn seerr_get_issue_comment(
            &self,
            comment_id: &str,
            actor_user_id: Option<&str>,
            is_privileged: bool,
        ) -> Result<Option<Value>> {
            let g = self.comments.lock().unwrap();
            let Some(c) = g.get(comment_id).cloned() else {
                return Ok(None);
            };
            if !is_privileged && c.get("user_id").and_then(Value::as_str) != actor_user_id {
                return Err(MonarrError::Policy(
                    "forbidden: comment belongs to another user".into(),
                ));
            }
            Ok(Some(c))
        }
        async fn seerr_update_issue_comment(
            &self,
            comment_id: &str,
            body: &str,
            actor_user_id: Option<&str>,
            is_privileged: bool,
        ) -> Result<Value> {
            let mut g = self.comments.lock().unwrap();
            let Some(c) = g.get_mut(comment_id) else {
                return Err(MonarrError::NotFound("comment not found".into()));
            };
            if !is_privileged && c.get("user_id").and_then(Value::as_str) != actor_user_id {
                return Err(MonarrError::Policy(
                    "forbidden: only the comment author or an admin may edit this comment".into(),
                ));
            }
            c["body"] = json!(body);
            Ok(c.clone())
        }
        async fn seerr_delete_issue_comment(
            &self,
            comment_id: &str,
            actor_user_id: Option<&str>,
            is_privileged: bool,
        ) -> Result<bool> {
            let mut g = self.comments.lock().unwrap();
            let Some(c) = g.get(comment_id) else {
                return Ok(false);
            };
            if !is_privileged && c.get("user_id").and_then(Value::as_str) != actor_user_id {
                return Err(MonarrError::Policy(
                    "forbidden: only the comment author or an admin may delete this comment".into(),
                ));
            }
            Ok(g.remove(comment_id).is_some())
        }
        async fn seerr_user_quota(&self, user_id: &str) -> Result<Value> {
            Ok(json!({ "user_id": user_id, "movie_remaining": 4, "tv_remaining": 3 }))
        }
        async fn seerr_user_settings_get(&self, user_id: &str, section: &str) -> Result<Value> {
            Ok(json!({ "user_id": user_id, "section": section, "locale": "en" }))
        }
        async fn seerr_user_settings_update(
            &self,
            user_id: &str,
            section: &str,
            patch: Value,
            is_privileged: bool,
        ) -> Result<Value> {
            self.settings_updates.lock().unwrap().push((
                user_id.to_string(),
                section.to_string(),
                patch.clone(),
                is_privileged,
            ));
            Ok(json!({ "user_id": user_id, "section": section, "updated": true, "patch": patch }))
        }
    }

    async fn send_json(
        app: &axum::Router,
        method: Method,
        uri: &str,
        auth_hdr: Option<(&str, &str)>,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut builder = Request::builder().method(method).uri(uri);
        if let Some((k, v)) = auth_hdr {
            builder = builder.header(k, v);
        }
        let req = if let Some(b) = body {
            builder
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(b.to_string()))
                .unwrap()
        } else {
            builder.body(Body::empty()).unwrap()
        };
        let resp = app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let val = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, val)
    }

    #[tokio::test]
    async fn native_requests_workflows_work_with_seerr_compat_disabled() {
        let ctrl = Arc::new(NativeRequestsMockControl::new());
        let cfg = WebConfig {
            auth_token: Some(SecretString::new("admin-tok")),
            enable_seerr_compat: false,
            enable_requests_portal: true,
            ..Default::default()
        };
        let app = build_router(
            WebAppState {
                cfg,
                control: ctrl.clone(),
                mcp: None,
                events: EventBus::new(8),
            },
            None,
        );

        let admin = Some((header::AUTHORIZATION.as_str(), "Bearer admin-tok"));
        let alice = Some((header::COOKIE.as_str(), "monarr_session=valid-alice"));
        let bob = Some((header::COOKIE.as_str(), "monarr_session=valid-bob"));
        let mgr = Some((header::COOKIE.as_str(), "monarr_session=valid-manager"));

        // 1. Optional Seerr compat shim stays completely disabled (404).
        let (s, _) = send_json(&app, Method::GET, "/seerr/api/v1/request", admin, None).await;
        assert_eq!(s, StatusCode::NOT_FOUND);

        // 2. Native single GET redacts foreign PII; PATCH/PUT enforces ownership, 4K, and 409 fulfilled.
        let (s, bob_req) =
            send_json(&app, Method::GET, "/api/v1/requests/req-bob", alice, None).await;
        assert_eq!(s, StatusCode::OK, "{bob_req}");
        assert!(bob_req.get("email").is_none());
        assert!(bob_req.get("user_id").is_none());

        let (s, _) = send_json(
            &app,
            Method::PATCH,
            "/api/v1/requests/req-bob",
            alice,
            Some(json!({ "seasons": [1] })),
        )
        .await;
        assert_eq!(s, StatusCode::FORBIDDEN);

        let (s, _) = send_json(
            &app,
            Method::PUT,
            "/api/v1/requests/req-alice",
            alice,
            Some(json!({ "is4k": true })),
        )
        .await;
        assert_eq!(s, StatusCode::FORBIDDEN);

        let (s, _) = send_json(
            &app,
            Method::PUT,
            "/api/v1/requests/req-alice",
            alice,
            Some(json!({ "rootFolder": "/media/tv" })),
        )
        .await;
        assert_eq!(s, StatusCode::FORBIDDEN);

        let (s, edited) = send_json(
            &app,
            Method::PATCH,
            "/api/v1/requests/req-alice",
            alice,
            Some(json!({ "seasons": [1, 2] })),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{edited}");
        assert_eq!(edited["season_numbers"], json!([1, 2]));

        let (s, _) = send_json(
            &app,
            Method::PUT,
            "/api/v1/request/req-fulfilled",
            admin,
            Some(json!({ "profileId": 5 })),
        )
        .await;
        assert_eq!(s, StatusCode::CONFLICT);

        // 3. Request count & retry.
        let (s, counts) = send_json(&app, Method::GET, "/api/v1/requests/count", alice, None).await;
        assert_eq!(s, StatusCode::OK, "{counts}");
        assert_eq!(counts["total"], json!(3));
        assert_eq!(counts["failed"], json!(1));

        let (s, _) = send_json(
            &app,
            Method::POST,
            "/api/v1/requests/req-failed/retry",
            alice,
            None,
        )
        .await;
        assert_eq!(s, StatusCode::FORBIDDEN);

        let (s, retried) = send_json(
            &app,
            Method::POST,
            "/api/v1/requests/req-failed/retry",
            mgr,
            None,
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{retried}");
        assert_eq!(retried["status"], json!("approved"));

        // 4. Rules CRUD (manager/admin only).
        let (s, _) = send_json(&app, Method::GET, "/api/v1/requests/rules", alice, None).await;
        assert_eq!(s, StatusCode::FORBIDDEN);

        let (s, created_rule) = send_json(
            &app,
            Method::POST,
            "/api/v1/requests/rules",
            mgr,
            Some(json!({ "profileId": 7, "rootFolder": "/media/movies" })),
        )
        .await;
        assert_eq!(s, StatusCode::CREATED, "{created_rule}");
        let rule_id = created_rule["id"].as_u64().unwrap();

        let (s, updated_rule) = send_json(
            &app,
            Method::PUT,
            &format!("/api/v1/requests/rules/{rule_id}"),
            mgr,
            Some(json!({ "profileId": 9 })),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{updated_rule}");
        assert_eq!(updated_rule["profileId"], json!(9));

        let (s, _) = send_json(
            &app,
            Method::DELETE,
            &format!("/api/v1/requests/rules/{rule_id}"),
            mgr,
            None,
        )
        .await;
        assert_eq!(s, StatusCode::NO_CONTENT);

        // 5. Blocklist CRUD (GET authenticated, POST/DELETE manager/admin).
        let (s, _) = send_json(
            &app,
            Method::POST,
            "/api/v1/requests/blocklist",
            alice,
            Some(json!({ "tmdbId": 550, "mediaType": "movie" })),
        )
        .await;
        assert_eq!(s, StatusCode::FORBIDDEN);

        let (s, bl_added) = send_json(
            &app,
            Method::POST,
            "/api/v1/requests/blocklist",
            mgr,
            Some(json!({ "tmdbId": 550, "mediaType": "movie" })),
        )
        .await;
        assert_eq!(s, StatusCode::CREATED, "{bl_added}");

        let (s, bl_list) =
            send_json(&app, Method::GET, "/api/v1/requests/blocklist", alice, None).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(bl_list.as_array().unwrap().len(), 1);

        let (s, _) = send_json(
            &app,
            Method::DELETE,
            "/api/v1/requests/blocklist/550",
            mgr,
            None,
        )
        .await;
        assert_eq!(s, StatusCode::NO_CONTENT);

        // 6. Watchlist CRUD + auto_request forwarding + cross-user denial.
        let (s, wl_add) = send_json(
            &app,
            Method::POST,
            "/api/v1/watchlist",
            alice,
            Some(json!({
                "tmdbId": 603,
                "mediaType": "movie",
                "title": "The Matrix",
                "auto_request": true
            })),
        )
        .await;
        assert_eq!(s, StatusCode::CREATED, "{wl_add}");
        {
            let adds = ctrl.watchlist_adds.lock().unwrap();
            assert_eq!(adds.len(), 1);
            assert_eq!(adds[0].0, "u-alice");
            assert_eq!(adds[0].1["auto_request"], json!(true));
            assert_eq!(adds[0].1["autoRequest"], json!(true));
        }

        let (s, own_wl) = send_json(
            &app,
            Method::GET,
            "/api/v1/users/u-alice/watchlist",
            alice,
            None,
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(own_wl.as_array().unwrap().len(), 1);

        let (s, _) = send_json(
            &app,
            Method::GET,
            "/api/v1/users/u-bob/watchlist",
            alice,
            None,
        )
        .await;
        assert_eq!(s, StatusCode::FORBIDDEN);

        let (s, _) = send_json(&app, Method::DELETE, "/api/v1/watchlist/603", alice, None).await;
        assert_eq!(s, StatusCode::NO_CONTENT);

        // 7. Issues & issue comments CRUD + ownership checks.
        let (s, iss_own) =
            send_json(&app, Method::GET, "/api/v1/issues/iss-alice", alice, None).await;
        assert_eq!(s, StatusCode::OK, "{iss_own}");

        let (s, _) = send_json(&app, Method::GET, "/api/v1/issues/iss-bob", alice, None).await;
        assert_eq!(s, StatusCode::NOT_FOUND);

        let (s, _) = send_json(
            &app,
            Method::DELETE,
            "/api/v1/issues/iss-alice",
            alice,
            None,
        )
        .await;
        assert_eq!(s, StatusCode::FORBIDDEN);

        let (s, cmt_own) = send_json(
            &app,
            Method::PATCH,
            "/api/v1/issues/comments/cmt-alice",
            alice,
            Some(json!({ "body": "Updated by author" })),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{cmt_own}");
        assert_eq!(cmt_own["body"], json!("Updated by author"));

        let (s, _) = send_json(
            &app,
            Method::PATCH,
            "/api/v1/issues/comments/cmt-alice",
            bob,
            Some(json!({ "body": "Hijack" })),
        )
        .await;
        assert_eq!(s, StatusCode::FORBIDDEN);

        let (s, _) = send_json(
            &app,
            Method::DELETE,
            "/api/v1/issues/comments/cmt-alice",
            mgr,
            None,
        )
        .await;
        assert_eq!(s, StatusCode::NO_CONTENT);

        let (s, _) = send_json(&app, Method::DELETE, "/api/v1/issues/iss-alice", mgr, None).await;
        assert_eq!(s, StatusCode::NO_CONTENT);

        // 8. User quota & settings RBAC (self vs admin; GET /api/v1/users stays admin-only).
        let (s, _) = send_json(&app, Method::GET, "/api/v1/users", alice, None).await;
        assert_eq!(s, StatusCode::FORBIDDEN);

        let (s, own_q) = send_json(
            &app,
            Method::GET,
            "/api/v1/users/u-alice/quota",
            alice,
            None,
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(own_q["movie_remaining"], json!(4));

        let (s, _) = send_json(&app, Method::GET, "/api/v1/users/u-bob/quota", alice, None).await;
        assert_eq!(s, StatusCode::FORBIDDEN);

        let (s, _) = send_json(
            &app,
            Method::PUT,
            "/api/v1/users/u-alice/settings/permissions",
            alice,
            Some(json!({ "permissions": 255 })),
        )
        .await;
        assert_eq!(s, StatusCode::FORBIDDEN);

        let (s, _) = send_json(
            &app,
            Method::PATCH,
            "/api/v1/users/u-alice/settings/main",
            alice,
            Some(json!({ "movieQuotaLimit": 999 })),
        )
        .await;
        assert_eq!(s, StatusCode::FORBIDDEN);

        let (s, own_main) = send_json(
            &app,
            Method::PATCH,
            "/api/v1/users/u-alice/settings/main",
            alice,
            Some(json!({ "locale": "fr" })),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{own_main}");

        let (s, admin_perm) = send_json(
            &app,
            Method::PUT,
            "/api/v1/users/u-alice/settings/permissions",
            admin,
            Some(json!({ "permissions": 3 })),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{admin_perm}");
        {
            let upds = ctrl.settings_updates.lock().unwrap();
            assert_eq!(upds.len(), 2);
            assert!(!upds[0].3); // alice non-privileged
            assert!(upds[1].3); // admin bearer token privileged
        }
    }

    #[tokio::test]
    async fn w1_security_regressions_pin_sentinel_fail_closed_and_media_jellyfin() {
        use super::{
            is_requester_playback_route, session_rbac_middleware, INTERNAL_SESSION_AUTH_HEADER,
        };
        use axum::extract::ConnectInfo;
        use axum::routing::get;
        use axum::Router;
        use std::net::SocketAddr;

        struct UnavailAuthControl;
        #[async_trait::async_trait]
        impl monarr_kernel::ControlPlane for UnavailAuthControl {
            async fn status_json(&self) -> Result<Value> {
                Ok(json!({ "ok": true }))
            }
            async fn list_modules(&self) -> Vec<monarr_core::ModuleDescriptor> {
                Vec::new()
            }
            async fn toggle_module(
                &self,
                id: monarr_core::ModuleId,
                _enabled: bool,
            ) -> Result<monarr_core::ModuleDescriptor> {
                Err(MonarrError::ModuleNotCompiled(id))
            }
            async fn get_redacted_config(&self) -> Result<Value> {
                Ok(json!({}))
            }
            async fn patch_config(&self, _patch: Value) -> Result<Value> {
                Ok(json!({}))
            }
            async fn seerr_auth_check(&self) -> Result<Value> {
                Err(MonarrError::ModuleNotCompiled(
                    monarr_core::ModuleId::Requests,
                ))
            }
            async fn seerr_authenticate_local(&self, _u: &str, _p: &str) -> Result<Value> {
                panic!("__plex_pin__ must be rejected before calling seerr_authenticate_local");
            }
            async fn plex_auth_pin_check(
                &self,
                _pin_id: u64,
                apply: bool,
                _server_url: Option<String>,
            ) -> Result<Value> {
                assert!(!apply, "GET pin check must never apply mutations");
                Ok(json!({ "authenticated": false, "servers": [] }))
            }
            async fn plex_auth_pin_create(&self) -> Result<Value> {
                Ok(json!({ "id": 555, "code": "ABCD" }))
            }
        }

        // 1. WEB-P0-07: ModuleNotCompiled with unset auth_token must fail closed (401), never grant admin.
        let unauth_app = crate::build_router(
            WebAppState {
                cfg: crate::WebConfig {
                    auth_token: None,
                    ..Default::default()
                },
                control: Arc::new(UnavailAuthControl),
                mcp: None,
                events: crate::EventBus::default(),
            },
            None,
        );
        let resp = unauth_app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/config")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        // 2. WEB-P0-01: public local login rejects __plex_pin__ sentinel without invoking control plane.
        let login_resp = unauth_app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v1/auth/login")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "username": "__plex_pin__",
                            "password": "{\"auth_token\":\"evil\"}"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(login_resp.status(), StatusCode::UNAUTHORIZED);

        // 3. WEB-P1-03: 40x poll on GET /api/v1/auth/plex/pin/{id} succeeds without hitting 10-req AuthIpLimiter.
        let peer = SocketAddr::from(([203, 0, 113, 55], 5000));
        let mut req = Request::builder()
            .method(Method::POST)
            .uri("/api/v1/auth/plex/pin")
            .body(Body::empty())
            .unwrap();
        req.extensions_mut().insert(ConnectInfo(peer));
        let created = unauth_app.clone().oneshot(req).await.unwrap();
        let created: Value =
            serde_json::from_slice(&to_bytes(created.into_body(), 65536).await.unwrap()).unwrap();
        let nonce = created["pin_nonce"].as_str().unwrap();
        for i in 0..40 {
            let mut req = Request::builder()
                .uri("/api/v1/auth/plex/pin/555")
                .header(super::PLEX_PIN_NONCE_HEADER, nonce)
                .body(Body::empty())
                .unwrap();
            req.extensions_mut().insert(ConnectInfo(peer));
            let r = unauth_app.clone().oneshot(req).await.unwrap();
            assert_eq!(r.status(), StatusCode::OK, "poll {i} must not 429");
        }

        // 4. MSV-02 / LTV-07: Jellyfin public info, X-Emby-Token pass-through (no internal bypass), and admin reader header.
        let media_router = Router::new()
            .route(
                "/System/Info/Public",
                get(|req: axum::extract::Request| async move {
                    if req.headers().contains_key(INTERNAL_SESSION_AUTH_HEADER) {
                        StatusCode::INTERNAL_SERVER_ERROR
                    } else {
                        StatusCode::OK
                    }
                }),
            )
            .route(
                "/Items",
                get(|req: axum::extract::Request| async move {
                    if req.headers().contains_key(INTERNAL_SESSION_AUTH_HEADER) {
                        StatusCode::INTERNAL_SERVER_ERROR
                    } else if req
                        .headers()
                        .get("x-emby-token")
                        .and_then(|v| v.to_str().ok())
                        == Some("jf-valid")
                    {
                        StatusCode::OK
                    } else {
                        StatusCode::UNAUTHORIZED
                    }
                }),
            )
            .route(
                "/reader/items/1/manifest",
                get(|req: axum::extract::Request| async move {
                    if req
                        .headers()
                        .get("x-monarr-user")
                        .and_then(|v| v.to_str().ok())
                        == Some("admin-token")
                    {
                        StatusCode::OK
                    } else {
                        StatusCode::UNAUTHORIZED
                    }
                }),
            );
        let media_app =
            Router::new()
                .nest("/media", media_router)
                .layer(axum::middleware::from_fn_with_state(
                    WebAppState {
                        cfg: crate::WebConfig {
                            auth_token: Some(SecretString::new("adm-secret")),
                            ..Default::default()
                        },
                        control: Arc::new(UnavailAuthControl),
                        mcp: None,
                        events: crate::EventBus::default(),
                    },
                    session_rbac_middleware,
                ));

        let pub_info = media_app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/media/System/Info/Public")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(pub_info.status(), StatusCode::OK);

        let jf_ok = media_app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/media/Items")
                    .header("x-emby-token", "jf-valid")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(jf_ok.status(), StatusCode::OK);

        let jf_bad = media_app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/media/Items")
                    .header("x-emby-token", "jf-wrong")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(jf_bad.status(), StatusCode::UNAUTHORIZED);

        let reader_ok = media_app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/media/reader/items/1/manifest")
                    .header(header::AUTHORIZATION, "Bearer adm-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(reader_ok.status(), StatusCode::OK);

        // PLX-02: GET /api/v1/plex/auth/pin/{id}?apply=true returns 405 without mutating.
        let pin_app = crate::build_router(
            WebAppState {
                cfg: crate::WebConfig {
                    auth_token: Some(SecretString::new("adm-secret")),
                    ..Default::default()
                },
                control: Arc::new(UnavailAuthControl),
                mcp: None,
                events: crate::EventBus::default(),
            },
            None,
        );
        let get_apply = pin_app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/plex/auth/pin/42?apply=true")
                    .header(header::AUTHORIZATION, "Bearer adm-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(get_apply.status(), StatusCode::METHOD_NOT_ALLOWED);

        // MSV-02: non-admin playback requester may GET /media/resume.
        assert!(is_requester_playback_route(
            &Method::GET,
            "/media/resume",
            Some("u-1")
        ));
    }

    #[tokio::test]
    async fn seam1_tokenless_fresh_install_blocks_forwarded_proxy_headers() {
        use axum::extract::ConnectInfo;
        use std::net::SocketAddr;

        struct ZeroUsersControl;
        #[async_trait::async_trait]
        impl monarr_kernel::ControlPlane for ZeroUsersControl {
            async fn status_json(&self) -> Result<Value> {
                Ok(json!({ "ok": true }))
            }
            async fn list_modules(&self) -> Vec<monarr_core::ModuleDescriptor> {
                Vec::new()
            }
            async fn toggle_module(
                &self,
                id: monarr_core::ModuleId,
                _enabled: bool,
            ) -> Result<monarr_core::ModuleDescriptor> {
                Err(MonarrError::ModuleNotCompiled(id))
            }
            async fn get_redacted_config(&self) -> Result<Value> {
                Ok(json!({ "redacted": true }))
            }
            async fn patch_config(&self, _patch: Value) -> Result<Value> {
                Ok(json!({}))
            }
            async fn seerr_auth_check(&self) -> Result<Value> {
                Ok(json!({ "users_total": 0, "admins_total": 0, "setup_required": true }))
            }
        }

        let app = crate::build_router(
            WebAppState {
                cfg: crate::WebConfig {
                    auth_token: None,
                    auth_bypass_local_lan: false,
                    ..Default::default()
                },
                control: Arc::new(ZeroUsersControl),
                mcp: None,
                events: crate::EventBus::default(),
            },
            None,
        );
        let loopback = SocketAddr::from(([127, 0, 0, 1], 49152));

        // Direct loopback with zero proxy headers still permits local bootstrap inspection when no token exists.
        let mut direct_req = Request::builder()
            .uri("/api/v1/status")
            .body(Body::empty())
            .unwrap();
        direct_req.extensions_mut().insert(ConnectInfo(loopback));
        let direct_resp = app.clone().oneshot(direct_req).await.unwrap();
        assert_eq!(direct_resp.status(), StatusCode::OK);

        // Any reverse-proxy or tunnel forwarding header over loopback MUST fail closed (401 Unauthorized).
        for (hdr, val) in [
            ("forwarded", "for=198.51.100.7;proto=https"),
            ("x-forwarded-for", "198.51.100.7"),
            ("x-real-ip", "198.51.100.7"),
            ("x-forwarded-host", "monarr.example.com"),
            ("x-forwarded-proto", "https"),
            ("cf-connecting-ip", "198.51.100.7"),
            ("true-client-ip", "198.51.100.7"),
        ] {
            for path in ["/api/v1/status", "/api/v1/config"] {
                let mut proxied = Request::builder()
                    .uri(path)
                    .header(hdr, val)
                    .body(Body::empty())
                    .unwrap();
                proxied.extensions_mut().insert(ConnectInfo(loopback));
                let resp = app.clone().oneshot(proxied).await.unwrap();
                assert_eq!(
                    resp.status(),
                    StatusCode::UNAUTHORIZED,
                    "Seam 1: proxied header '{hdr}' on {path} must deny tokenless loopback admin bypass"
                );
            }
        }
    }

    #[tokio::test]
    async fn self_delete_demote_and_disable_return_403() {
        use crate::auth::{
            api_users_delete, api_users_update, refuse_self_demote_or_disable, AuthPrincipal,
        };
        use axum::body::Body;
        use axum::extract::Extension;
        use axum::http::{header, Request, StatusCode};
        use axum::routing::patch;
        use axum::Router;
        use tower::ServiceExt;

        struct NoopControl;
        #[async_trait::async_trait]
        impl monarr_kernel::ControlPlane for NoopControl {
            async fn status_json(&self) -> Result<Value> {
                Ok(json!({ "ok": true }))
            }
            async fn list_modules(&self) -> Vec<monarr_core::ModuleDescriptor> {
                Vec::new()
            }
            async fn toggle_module(
                &self,
                id: monarr_core::ModuleId,
                _enabled: bool,
            ) -> Result<monarr_core::ModuleDescriptor> {
                Err(MonarrError::ModuleNotCompiled(id))
            }
            async fn get_redacted_config(&self) -> Result<Value> {
                Ok(json!({ "redacted": true }))
            }
            async fn patch_config(&self, _patch: Value) -> Result<Value> {
                Ok(json!({}))
            }
        }

        let state = WebAppState {
            cfg: crate::WebConfig {
                auth_token: None,
                auth_bypass_local_lan: false,
                ..Default::default()
            },
            control: Arc::new(NoopControl),
            mcp: None,
            events: crate::EventBus::default(),
        };
        let self_admin = AuthPrincipal {
            kind: "session".into(),
            user_id: Some("u-self".into()),
            username: "boss".into(),
            role: "admin".into(),
            is_admin: true,
            movie_quota_limit: None,
            tv_quota_limit: None,
            raw_user: Some(json!({ "id": "u-self", "role": "admin", "enabled": true })),
        };
        let router = Router::new()
            .route(
                "/api/v1/auth/users/{id}",
                patch(api_users_update).delete(api_users_delete),
            )
            .layer(Extension(Some(self_admin.clone())))
            .with_state(state);

        let del_resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri("/api/v1/auth/users/u-self")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(del_resp.status(), StatusCode::FORBIDDEN);
        let del_body = axum::body::to_bytes(del_resp.into_body(), 4096)
            .await
            .unwrap();
        assert!(String::from_utf8_lossy(&del_body)
            .contains("cannot delete or demote your own admin account"));

        for payload in [
            json!({ "role": "manager" }),
            json!({ "role": "requester" }),
            json!({ "enabled": false }),
        ] {
            let resp = router
                .clone()
                .oneshot(
                    Request::builder()
                        .method("PATCH")
                        .uri("/api/v1/auth/users/u-self")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(payload.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::FORBIDDEN);
            let bytes = axum::body::to_bytes(resp.into_body(), 4096).await.unwrap();
            assert!(String::from_utf8_lossy(&bytes)
                .contains("cannot delete or demote your own admin account"));
        }

        assert!(refuse_self_demote_or_disable(
            Some(&self_admin),
            "u-self",
            &json!({ "role": "admin", "display_name": "Boss" }),
        )
        .is_ok());
        assert!(refuse_self_demote_or_disable(
            Some(&self_admin),
            "u-other",
            &json!({ "role": "requester", "enabled": false }),
        )
        .is_ok());
    }

    #[tokio::test]
    async fn day0_loopback_bootstrap_and_household_playback_rbac_end_to_end() {
        use axum::body::{to_bytes, Body};
        use axum::extract::ConnectInfo;
        use axum::http::{header, Request, StatusCode};
        use std::net::SocketAddr;
        use std::sync::Mutex;
        use tower::ServiceExt;

        #[derive(Default)]
        struct Day0AndPortalControl {
            users_created: Mutex<Vec<Value>>,
        }

        #[async_trait::async_trait]
        impl monarr_kernel::ControlPlane for Day0AndPortalControl {
            async fn status_json(&self) -> Result<Value> {
                Ok(json!({ "ok": true }))
            }
            async fn list_modules(&self) -> Vec<monarr_core::ModuleDescriptor> {
                Vec::new()
            }
            async fn toggle_module(
                &self,
                id: monarr_core::ModuleId,
                _enabled: bool,
            ) -> Result<monarr_core::ModuleDescriptor> {
                Err(MonarrError::ModuleNotCompiled(id))
            }
            async fn get_redacted_config(&self) -> Result<Value> {
                Ok(json!({ "secret": "admin-only" }))
            }
            async fn patch_config(&self, _patch: Value) -> Result<Value> {
                Ok(json!({}))
            }
            async fn seerr_auth_check(&self) -> Result<Value> {
                let n = self.users_created.lock().unwrap().len() as u64;
                Ok(json!({
                    "users_total": n,
                    "admins_total": n,
                    "setup_required": n == 0,
                }))
            }
            async fn seerr_create_user(&self, req: Value) -> Result<Value> {
                let mut g = self.users_created.lock().unwrap();
                let u = json!({
                    "id": "u-admin-1",
                    "username": req["username"],
                    "role": req["role"],
                    "enabled": true,
                });
                g.push(u.clone());
                Ok(u)
            }
            async fn seerr_authenticate_local(
                &self,
                username: &str,
                _password: &str,
            ) -> Result<Value> {
                Ok(json!({
                    "token": "sess-admin-1",
                    "user": {
                        "id": "u-admin-1",
                        "username": username,
                        "role": "admin",
                        "enabled": true,
                    }
                }))
            }
            async fn seerr_validate_session(&self, token: &str) -> Result<Value> {
                match token {
                    "sess-admin-1" => Ok(json!({
                        "valid": true,
                        "user": { "id": "u-admin-1", "username": "operator", "role": "admin", "enabled": true }
                    })),
                    "sess-family-play" => Ok(json!({
                        "valid": true,
                        "user": {
                            "id": "u-fam",
                            "username": "maya",
                            "role": "requester",
                            "enabled": true,
                            "allow_playback": true,
                        }
                    })),
                    "sess-family-noplay" => Ok(json!({
                        "valid": true,
                        "user": {
                            "id": "u-guest",
                            "username": "guest",
                            "role": "requester",
                            "enabled": true,
                            "allow_playback": false,
                        }
                    })),
                    _ => Ok(json!({ "valid": false })),
                }
            }
            async fn seerr_user_quota(&self, _user_id: &str) -> Result<Value> {
                Ok(json!({ "can_request": true, "unlimited": true }))
            }
            async fn require_module_enabled(&self, _id: monarr_core::ModuleId) -> Result<()> {
                Ok(())
            }
            async fn seerr_compat_user_request_snapshot(&self, user_id: &str) -> Result<Value> {
                Ok(json!([{
                    "id": "req-1",
                    "user_id": user_id,
                    "title": "Spirited Away",
                    "kind": "movie",
                    "status": "available",
                    "media_status": "available",
                    "catalog_item_id": "cat-movie-1",
                }]))
            }
            async fn request_tracking(&self) -> Result<Option<Value>> {
                Ok(Some(json!({
                    "items": [{
                        "title": "Spirited Away",
                        "kind": "movie",
                        "stage": "Available",
                        "visible": true,
                        "catalog_item_id": "cat-movie-1",
                    }]
                })))
            }
            async fn library_item_provenance(&self, item_id: &str) -> Result<Value> {
                Ok(json!({
                    "item": { "id": item_id, "title": "Spirited Away", "kind": "movie" },
                    "overall_safety": { "safe_to_delete_file": false, "hnr_locked": true },
                    "transfers": [{ "info_hash": "deadbeef", "tracker": "https://private.tracker/announce?passkey=secret" }],
                    "files": [{
                        "media_file_id": "mf-77",
                        "path": "/mnt/nas/private_root/Movies/Spirited Away (2001)/Spirited.Away.2001.mkv",
                    }]
                }))
            }
        }

        let ctrl: Arc<dyn monarr_kernel::ControlPlane> = Arc::new(Day0AndPortalControl::default());
        let media_stub = axum::Router::new()
            .route(
                "/Videos/{id}/media-info",
                axum::routing::get(|| async { axum::Json(json!({ "ok": true })) }),
            )
            .route(
                "/Videos/{id}/hls/start",
                axum::routing::post(|| async {
                    axum::Json(json!({ "session_id": "s1", "actual_start_secs": 8.0 }))
                }),
            )
            .route(
                "/hls/sessions/{sid}/seek",
                axum::routing::post(|| async {
                    axum::Json(json!({ "session_id": "s1", "actual_start_secs": 16.0 }))
                }),
            )
            .route(
                "/progress/{id}",
                axum::routing::post(|| async { axum::Json(json!({ "ok": true })) }),
            )
            .route(
                "/reader/items/{id}/manifest",
                axum::routing::get(|| async {
                    axum::Json(json!({ "revision": "r1", "page_count": 12 }))
                }),
            )
            .route(
                "/reader/items/{id}/pages/{page}",
                axum::routing::get(|| async { "page-bytes" }),
            )
            .route(
                "/reader/items/{id}/progress",
                axum::routing::post(|| async { axum::Json(json!({ "ok": true })) }),
            );
        let app = crate::build_router(
            WebAppState {
                cfg: crate::WebConfig {
                    auth_token: Some(SecretString::new("boot-secret-token")),
                    auth_bypass_local_lan: false,
                    ..Default::default()
                },
                control: Arc::clone(&ctrl),
                mcp: None,
                events: crate::EventBus::default(),
            },
            Some(media_stub),
        );

        let loopback = SocketAddr::from(([127, 0, 0, 1], 51234));
        let lan_peer = SocketAddr::from(([192, 168, 1, 44], 51234));

        // 1. Day-0 /api/v1/auth/me advertises loopback_onboarding=true ONLY on direct non-proxied loopback.
        let mut me_loop = Request::builder()
            .uri("/api/v1/auth/me")
            .body(Body::empty())
            .unwrap();
        me_loop.extensions_mut().insert(ConnectInfo(loopback));
        let me_loop_resp = app.clone().oneshot(me_loop).await.unwrap();
        let me_loop_json: Value =
            serde_json::from_slice(&to_bytes(me_loop_resp.into_body(), 8192).await.unwrap())
                .unwrap();
        assert_eq!(me_loop_json["setup_required"], json!(true));
        assert_eq!(me_loop_json["loopback_onboarding"], json!(true));

        let mut me_lan = Request::builder()
            .uri("/api/v1/auth/me")
            .body(Body::empty())
            .unwrap();
        me_lan.extensions_mut().insert(ConnectInfo(lan_peer));
        let me_lan_resp = app.clone().oneshot(me_lan).await.unwrap();
        let me_lan_json: Value =
            serde_json::from_slice(&to_bytes(me_lan_resp.into_body(), 8192).await.unwrap())
                .unwrap();
        assert_eq!(me_lan_json["setup_required"], json!(true));
        assert_eq!(me_lan_json["loopback_onboarding"], json!(false));

        // 2. Non-loopback LAN and proxied loopback reject tokenless bootstrap (401); cross-origin CSRF rejected (403).
        let mut lan_boot = Request::builder()
            .method("POST")
            .uri("/api/v1/auth/bootstrap")
            .header(header::HOST, "192.168.1.10:8787")
            .header(header::ORIGIN, "http://192.168.1.10:8787")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({ "username": "operator", "password": "strong-password" }).to_string(),
            ))
            .unwrap();
        lan_boot.extensions_mut().insert(ConnectInfo(lan_peer));
        assert_eq!(
            app.clone().oneshot(lan_boot).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );

        let mut proxied_boot = Request::builder()
            .method("POST")
            .uri("/api/v1/auth/bootstrap")
            .header(header::HOST, "127.0.0.1:8787")
            .header(header::ORIGIN, "http://127.0.0.1:8787")
            .header("x-forwarded-for", "198.51.100.7")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({ "username": "operator", "password": "strong-password" }).to_string(),
            ))
            .unwrap();
        proxied_boot.extensions_mut().insert(ConnectInfo(loopback));
        assert_eq!(
            app.clone().oneshot(proxied_boot).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );

        let mut csrf_boot = Request::builder()
            .method("POST")
            .uri("/api/v1/auth/bootstrap")
            .header(header::HOST, "127.0.0.1:8787")
            .header(header::ORIGIN, "https://evil.example")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({ "username": "operator", "password": "strong-password" }).to_string(),
            ))
            .unwrap();
        csrf_boot.extensions_mut().insert(ConnectInfo(loopback));
        assert_eq!(
            app.clone().oneshot(csrf_boot).await.unwrap().status(),
            StatusCode::FORBIDDEN
        );

        // 3. Direct loopback Day-0 bootstrap succeeds without token, creates admin, and sets monarr_session cookie;
        //    any subsequent bootstrap attempt returns 409 Conflict.
        let mut ok_boot = Request::builder()
            .method("POST")
            .uri("/api/v1/auth/bootstrap")
            .header(header::HOST, "127.0.0.1:8787")
            .header(header::ORIGIN, "http://127.0.0.1:8787")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({ "username": "operator", "password": "strong-password" }).to_string(),
            ))
            .unwrap();
        ok_boot.extensions_mut().insert(ConnectInfo(loopback));
        let ok_resp = app.clone().oneshot(ok_boot).await.unwrap();
        assert_eq!(ok_resp.status(), StatusCode::CREATED);
        assert!(ok_resp
            .headers()
            .get(header::SET_COOKIE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|c| c.starts_with("monarr_session=sess-admin-1;")));

        let mut replay_boot = Request::builder()
            .method("POST")
            .uri("/api/v1/auth/bootstrap")
            .header(header::HOST, "127.0.0.1:8787")
            .header(header::ORIGIN, "http://127.0.0.1:8787")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({
                    "username": "second",
                    "password": "strong-password",
                    "bootstrap_token": "boot-secret-token"
                })
                .to_string(),
            ))
            .unwrap();
        replay_boot.extensions_mut().insert(ConnectInfo(loopback));
        assert_eq!(
            app.clone().oneshot(replay_boot).await.unwrap().status(),
            StatusCode::CONFLICT
        );

        // 4. Household requester with allow_playback=true gets playback/HLS/reader/scoped-provenance access,
        //    while admin/config/modules/transfers/secrets routes remain strictly 403 Forbidden.
        let family_req = |method: &str, uri: &str, cookie: &str, body: Option<&str>| {
            let mut b = Request::builder()
                .method(method)
                .uri(uri)
                .header(header::HOST, "127.0.0.1:8787")
                .header(header::COOKIE, format!("monarr_session={cookie}"));
            if method != "GET" && method != "HEAD" {
                b = b
                    .header(header::ORIGIN, "http://127.0.0.1:8787")
                    .header(header::CONTENT_TYPE, "application/json");
            }
            b.body(Body::from(body.unwrap_or("").to_string())).unwrap()
        };

        let fam_me = app
            .clone()
            .oneshot(family_req(
                "GET",
                "/api/v1/auth/me",
                "sess-family-play",
                None,
            ))
            .await
            .unwrap();
        let fam_me_json: Value =
            serde_json::from_slice(&to_bytes(fam_me.into_body(), 8192).await.unwrap()).unwrap();
        assert_eq!(fam_me_json["allow_playback"], json!(true));
        assert_eq!(fam_me_json["is_admin"], json!(false));

        for (method, uri, body) in [
            ("GET", "/media/Videos/mf-77/media-info", None),
            ("POST", "/media/Videos/mf-77/hls/start", Some("{}")),
            ("POST", "/media/hls/sessions/s1/seek", Some("{}")),
            ("POST", "/media/progress/mf-77", Some("{}")),
            ("GET", "/media/reader/items/cbz-1/manifest", None),
            ("GET", "/media/reader/items/cbz-1/pages/1", None),
            ("POST", "/media/reader/items/cbz-1/progress", Some("{}")),
        ] {
            let resp = app
                .clone()
                .oneshot(family_req(method, uri, "sess-family-play", body))
                .await
                .unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::OK,
                "expected 200 on {method} {uri}"
            );
            let denied = app
                .clone()
                .oneshot(family_req(method, uri, "sess-family-noplay", body))
                .await
                .unwrap();
            assert_eq!(
                denied.status(),
                StatusCode::FORBIDDEN,
                "expected 403 without allow_playback on {method} {uri}"
            );
        }

        // Scoped provenance returns basename only (never host directory paths or tracker secrets) and 403s when allow_playback=false.
        let prov_ok = app
            .clone()
            .oneshot(family_req(
                "GET",
                "/api/v1/library/cat-movie-1/provenance",
                "sess-family-play",
                None,
            ))
            .await
            .unwrap();
        assert_eq!(prov_ok.status(), StatusCode::OK);
        let prov_bytes = to_bytes(prov_ok.into_body(), 16 * 1024).await.unwrap();
        let prov_str = std::str::from_utf8(&prov_bytes).unwrap();
        assert!(!prov_str.contains("/mnt/nas/private_root"));
        assert!(!prov_str.contains("passkey=secret"));
        assert!(!prov_str.contains("deadbeef"));
        let prov_json: Value = serde_json::from_slice(&prov_bytes).unwrap();
        assert_eq!(
            prov_json["files"][0]["path"],
            json!("Spirited.Away.2001.mkv")
        );
        assert_eq!(prov_json["files"][0]["media_file_id"], json!("mf-77"));

        let prov_denied = app
            .clone()
            .oneshot(family_req(
                "GET",
                "/api/v1/library/cat-movie-1/provenance",
                "sess-family-noplay",
                None,
            ))
            .await
            .unwrap();
        assert_eq!(prov_denied.status(), StatusCode::FORBIDDEN);

        // Tracking & personal requests expose catalog_item_id only to allow_playback=true sessions.
        let mine_play = app
            .clone()
            .oneshot(family_req(
                "GET",
                "/api/v1/requests/mine",
                "sess-family-play",
                None,
            ))
            .await
            .unwrap();
        let mine_play_json: Value =
            serde_json::from_slice(&to_bytes(mine_play.into_body(), 8192).await.unwrap()).unwrap();
        assert_eq!(mine_play_json[0]["catalog_item_id"], json!("cat-movie-1"));

        let track_play = app
            .clone()
            .oneshot(family_req(
                "GET",
                "/api/v1/requests/tracking",
                "sess-family-play",
                None,
            ))
            .await
            .unwrap();
        let track_play_json: Value =
            serde_json::from_slice(&to_bytes(track_play.into_body(), 8192).await.unwrap()).unwrap();
        assert_eq!(
            track_play_json["items"][0]["catalog_item_id"],
            json!("cat-movie-1")
        );

        let track_noplay = app
            .clone()
            .oneshot(family_req(
                "GET",
                "/api/v1/requests/tracking",
                "sess-family-noplay",
                None,
            ))
            .await
            .unwrap();
        let track_noplay_json: Value =
            serde_json::from_slice(&to_bytes(track_noplay.into_body(), 8192).await.unwrap())
                .unwrap();
        assert!(track_noplay_json["items"][0]
            .get("catalog_item_id")
            .is_none());

        // Admin/config/modules/transfers/transition/library-list routes remain strictly 403 Forbidden even with allow_playback=true.
        for (method, admin_uri) in [
            ("GET", "/api/v1/config"),
            ("PATCH", "/api/v1/config"),
            ("GET", "/api/v1/status"),
            ("GET", "/api/v1/modules"),
            ("GET", "/api/v1/transfers"),
            ("GET", "/api/v1/library"),
            ("POST", "/api/v1/library/cat-movie-1/search"),
        ] {
            let forbidden = app
                .clone()
                .oneshot(family_req(
                    method,
                    admin_uri,
                    "sess-family-play",
                    (method != "GET").then_some("{}"),
                ))
                .await
                .unwrap();
            assert_eq!(
                forbidden.status(),
                StatusCode::FORBIDDEN,
                "admin route {method} {admin_uri} must stay 403 for playback requester"
            );
        }
    }

    #[tokio::test]
    async fn jellyfin_prelogin_passthrough_token_auth_and_rate_limiting_end_to_end() {
        use crate::auth::INTERNAL_SESSION_AUTH_HEADER;
        use axum::body::{to_bytes, Body};
        use axum::extract::ConnectInfo;
        use axum::http::{header, HeaderMap, Request, StatusCode};
        use axum::response::IntoResponse;
        use std::net::SocketAddr;
        use tower::ServiceExt;

        #[derive(Default)]
        struct JellyfinGateControl;

        #[async_trait::async_trait]
        impl monarr_kernel::ControlPlane for JellyfinGateControl {
            async fn status_json(&self) -> Result<Value> {
                Ok(json!({ "ok": true }))
            }
            async fn list_modules(&self) -> Vec<monarr_core::ModuleDescriptor> {
                Vec::new()
            }
            async fn toggle_module(
                &self,
                id: monarr_core::ModuleId,
                _enabled: bool,
            ) -> Result<monarr_core::ModuleDescriptor> {
                Err(MonarrError::ModuleNotCompiled(id))
            }
            async fn get_redacted_config(&self) -> Result<Value> {
                Ok(json!({}))
            }
            async fn patch_config(&self, _patch: Value) -> Result<Value> {
                Ok(json!({}))
            }
            async fn seerr_auth_check(&self) -> Result<Value> {
                Ok(json!({
                    "enabled": true,
                    "setup_required": false,
                    "users_total": 1,
                }))
            }
            async fn require_module_enabled(&self, _id: monarr_core::ModuleId) -> Result<()> {
                Ok(())
            }
        }

        fn has_valid_jf_token(headers: &HeaderMap, query: Option<&str>) -> bool {
            for h in ["x-emby-token", "x-mediabrowser-token"] {
                if headers
                    .get(h)
                    .and_then(|v| v.to_str().ok())
                    .is_some_and(|s| s.trim() == "jf-tok-123")
                {
                    return true;
                }
            }
            for h in ["authorization", "x-emby-authorization"] {
                if headers
                    .get(h)
                    .and_then(|v| v.to_str().ok())
                    .is_some_and(|s| s.contains("Token=\"jf-tok-123\""))
                {
                    return true;
                }
            }
            query.is_some_and(|q| {
                url::form_urlencoded::parse(q.as_bytes())
                    .any(|(k, v)| k.eq_ignore_ascii_case("api_key") && v == "jf-tok-123")
            })
        }

        let ctrl: Arc<dyn monarr_kernel::ControlPlane> = Arc::new(JellyfinGateControl);
        let media_stub = axum::Router::new()
            .route(
                "/System/Ping",
                axum::routing::get(|headers: HeaderMap| async move {
                    assert!(
                        !headers.contains_key(INTERNAL_SESSION_AUTH_HEADER),
                        "pre-login Ping must not receive INTERNAL_SESSION_AUTH_HEADER"
                    );
                    "\"Monarr\""
                })
                .post(|headers: HeaderMap| async move {
                    assert!(!headers.contains_key(INTERNAL_SESSION_AUTH_HEADER));
                    "\"Monarr\""
                }),
            )
            .route(
                "/Users/Public",
                axum::routing::get(|headers: HeaderMap| async move {
                    assert!(!headers.contains_key(INTERNAL_SESSION_AUTH_HEADER));
                    axum::Json(json!([]))
                }),
            )
            .route(
                "/Users/AuthenticateByName",
                axum::routing::post(
                    |headers: HeaderMap, axum::Json(body): axum::Json<Value>| async move {
                        assert!(
                            !headers.contains_key(INTERNAL_SESSION_AUTH_HEADER),
                            "AuthenticateByName must be authenticated by MediaServerEngine itself"
                        );
                        if body["Username"] == json!("maya") && body["Pw"] == json!("correct-horse")
                        {
                            axum::Json(json!({
                                "AccessToken": "jf-tok-123",
                                "User": { "Id": "u-fam", "Name": "maya" }
                            }))
                            .into_response()
                        } else {
                            (StatusCode::UNAUTHORIZED, "invalid credentials").into_response()
                        }
                    },
                ),
            )
            .route(
                "/Users/Me",
                axum::routing::get(|headers: HeaderMap, uri: axum::http::Uri| async move {
                    assert!(!headers.contains_key(INTERNAL_SESSION_AUTH_HEADER));
                    if has_valid_jf_token(&headers, uri.query()) {
                        axum::Json(json!({ "Id": "u-fam", "Name": "maya" })).into_response()
                    } else {
                        (StatusCode::UNAUTHORIZED, "invalid token").into_response()
                    }
                }),
            );

        let app = crate::build_router(
            WebAppState {
                cfg: crate::WebConfig {
                    auth_token: Some(SecretString::new("admin-boot-secret")),
                    auth_bypass_local_lan: false,
                    auth_max_failures: 3,
                    auth_ban_secs: 120,
                    ..Default::default()
                },
                control: ctrl,
                mcp: None,
                events: crate::EventBus::default(),
            },
            Some(media_stub),
        );

        let client_ok = SocketAddr::from(([192, 168, 1, 70], 54000));
        let client_brute = SocketAddr::from(([198, 51, 100, 88], 54001));
        let jf_prelogin_hdr =
            "MediaBrowser Client=\"Swiftfin\", Device=\"AppleTV\", DeviceId=\"tv-1\", Version=\"1.2\"";

        // 1. Pre-login GET/POST /media/System/Ping & GET /media/Users/Public pass through when web.auth_token is configured.
        for (method, uri) in [
            ("GET", "/media/System/Ping"),
            ("POST", "/media/System/Ping"),
            ("GET", "/media/Users/Public"),
        ] {
            let mut req = Request::builder()
                .method(method)
                .uri(uri)
                .header(header::AUTHORIZATION, jf_prelogin_hdr)
                .body(Body::empty())
                .unwrap();
            req.extensions_mut().insert(ConnectInfo(client_ok));
            let resp = app.clone().oneshot(req).await.unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::OK,
                "{method} {uri} must return 200"
            );
        }

        // Protected Jellyfin routes without Token= remain blocked at 401 by session_rbac_middleware.
        let mut unauth_me = Request::builder()
            .uri("/media/Users/Me")
            .header(header::AUTHORIZATION, jf_prelogin_hdr)
            .body(Body::empty())
            .unwrap();
        unauth_me.extensions_mut().insert(ConnectInfo(client_ok));
        assert_eq!(
            app.clone().oneshot(unauth_me).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );

        // 2. POST /media/Users/AuthenticateByName succeeds (200) and subsequent X-Emby-Token, MediaBrowser Token=, and ?api_key= calls pass.
        let mut login_ok = Request::builder()
            .method("POST")
            .uri("/media/Users/AuthenticateByName")
            .header(header::AUTHORIZATION, jf_prelogin_hdr)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({ "Username": "maya", "Pw": "correct-horse" }).to_string(),
            ))
            .unwrap();
        login_ok.extensions_mut().insert(ConnectInfo(client_ok));
        let login_resp = app.clone().oneshot(login_ok).await.unwrap();
        assert_eq!(login_resp.status(), StatusCode::OK);
        let login_json: Value =
            serde_json::from_slice(&to_bytes(login_resp.into_body(), 8192).await.unwrap()).unwrap();
        assert_eq!(login_json["AccessToken"], json!("jf-tok-123"));

        for (hdr_name, hdr_val, uri) in [
            (Some("x-emby-token"), Some("jf-tok-123"), "/media/Users/Me"),
            (
                Some("x-mediabrowser-token"),
                Some("jf-tok-123"),
                "/media/Users/Me",
            ),
            (
                Some("authorization"),
                Some("MediaBrowser Client=\"Swiftfin\", Device=\"AppleTV\", DeviceId=\"tv-1\", Version=\"1.2\", Token=\"jf-tok-123\""),
                "/media/Users/Me",
            ),
            (
                Some("x-emby-authorization"),
                Some("MediaBrowser Client=\"Swiftfin\", Device=\"AppleTV\", DeviceId=\"tv-1\", Version=\"1.2\", Token=\"jf-tok-123\""),
                "/media/Users/Me",
            ),
            (None, None, "/media/Users/Me?api_key=jf-tok-123"),
        ] {
            let mut b = Request::builder().uri(uri);
            if let (Some(k), Some(v)) = (hdr_name, hdr_val) {
                b = b.header(k, v);
            }
            let mut req = b.body(Body::empty()).unwrap();
            req.extensions_mut().insert(ConnectInfo(client_ok));
            let resp = app.clone().oneshot(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "expected 200 for {uri} ({hdr_name:?})");
        }

        // 3. Brute-force 401 rate-limiting covers AuthenticateByName (even without Authorization header)
        // and X-Emby-Token failures, and pre-login Ping 200 does NOT reset the failure counter.
        for attempt in 0..2 {
            let mut bad_login = Request::builder()
                .method("POST")
                .uri("/media/Users/AuthenticateByName")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "Username": "maya", "Pw": format!("wrong-{attempt}") }).to_string(),
                ))
                .unwrap();
            bad_login.extensions_mut().insert(ConnectInfo(client_brute));
            assert_eq!(
                app.clone().oneshot(bad_login).await.unwrap().status(),
                StatusCode::UNAUTHORIZED
            );
        }
        let mut mid_ping = Request::builder()
            .uri("/media/System/Ping")
            .header("x-emby-authorization", jf_prelogin_hdr)
            .body(Body::empty())
            .unwrap();
        mid_ping.extensions_mut().insert(ConnectInfo(client_brute));
        assert_eq!(
            app.clone().oneshot(mid_ping).await.unwrap().status(),
            StatusCode::OK
        );

        let mut bad_tok = Request::builder()
            .uri("/media/Users/Me")
            .header("x-emby-token", "forged-token")
            .body(Body::empty())
            .unwrap();
        bad_tok.extensions_mut().insert(ConnectInfo(client_brute));
        assert_eq!(
            app.clone().oneshot(bad_tok).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );

        // 4th attempt from client_brute is now locked out with 429 Too Many Requests + Retry-After.
        let mut locked = Request::builder()
            .method("POST")
            .uri("/media/Users/AuthenticateByName")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({ "Username": "maya", "Pw": "correct-horse" }).to_string(),
            ))
            .unwrap();
        locked.extensions_mut().insert(ConnectInfo(client_brute));
        let locked_resp = app.clone().oneshot(locked).await.unwrap();
        assert_eq!(locked_resp.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!(locked_resp.headers().contains_key(header::RETRY_AFTER));
    }
}
