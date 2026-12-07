#![forbid(unsafe_code)]

//! Reusable qBittorrent WebAPI v2.11.2 (qBittorrent v5.0+) compatibility router,
//! decoupled from any specific application runtime via [`QbitCompatBackend`] and
//! [`QbitCompatBridge`].

use async_trait::async_trait;
use axum::body::Bytes;
use axum::extract::{ConnectInfo, DefaultBodyLimit, Extension, Request as AxumRequest, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use monarr_core::{
    redact_embedded_urls, redact_url_secrets, AddTransferRequest, DeletePolicy, MonarrError,
    Result, SecretString, TransferAction, TransferContentLayout, TransferInfo, TransferSource,
    TransferState,
};
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::redirect::Policy as RedirectPolicy;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};
use url::{Host, Url};

const MAX_QBIT_SESSIONS: usize = 256;
const QBIT_SESSION_TTL: Duration = Duration::from_secs(12 * 3600);
const MAX_MAINDATA_DIFF_SESSIONS: usize = 32;
const MAINDATA_DIFF_TTL: Duration = Duration::from_secs(60);
const MAX_LOGIN_FAILURES: u32 = 5;
const LOGIN_LOCKOUT_DURATION: Duration = Duration::from_secs(60);
const MAX_TRACKED_LOGIN_IPS: usize = 4096;
const MAX_OVERLAY_PREFERENCES: usize = 256;
const MAX_CONNEC_PER_TORRENT: u64 = 500;
const MAX_TORRENT_URL_BYTES: usize = 16 * 1024 * 1024;
const MAX_TORRENT_URLS_PER_ADD: usize = 32;
const MAX_TOTAL_FETCHED_ADD_BYTES: usize = 32 * 1024 * 1024;
const MAX_TORRENT_URL_REDIRECTS: usize = 5;
const DISK_SPACE_CACHE_TTL: Duration = Duration::from_secs(15);
const MAX_DISK_SPACE_CACHE_ENTRIES: usize = 64;
const MAX_INSPECT_ENRICH_COUNT: usize = 32;
const QBIT_ETA_INFINITY: u64 = 8_640_000;
const BTN_BLOCKED_DOMAINS: &[&str] = &["broadcasthe.net", "landof.tv"];

const QUEUE_PREF_KEYS: &[&str] = &[
    "queueing_enabled",
    "max_active_downloads",
    "max_active_uploads",
    "max_active_torrents",
    "dont_count_slow_torrents",
    "max_ratio_enabled",
    "max_ratio",
    "max_seeding_time_enabled",
    "max_seeding_time",
    "max_inactive_seeding_time_enabled",
    "max_inactive_seeding_time",
    "auto_tmm_enabled",
    "torrent_content_layout",
];

const BACKEND_MANAGED_PREF_KEYS: &[&str] = &[
    "save_path",
    "dl_limit",
    "up_limit",
    "dht",
    "pex",
    "lsd",
    "max_connec_per_torrent",
    "listen_port",
];

fn is_backend_managed_pref_key(key: &str) -> bool {
    BACKEND_MANAGED_PREF_KEYS.contains(&key) || QUEUE_PREF_KEYS.contains(&key)
}

/// Authentication and cookie configuration for the qBittorrent WebAPI v2 router.
#[derive(Debug, Clone)]
pub struct QbitCompatConfig {
    /// Accepted login usernames for `/api/v2/auth/login`.
    pub accepted_usernames: Vec<String>,
    /// Whether username matching is ASCII case-insensitive.
    pub case_insensitive_username: bool,
    /// Expected login password (and bearer secret unless overridden by backend).
    pub password: Option<SecretString>,
    /// Permit unauthenticated access when `password` is unset or empty.
    /// Standalone daemons must set this to `false` (fail-closed).
    pub allow_anonymous: bool,
    /// Always attach `; Secure` to minted `SID` cookies (otherwise auto-upgraded on forwarded HTTPS).
    pub cookie_secure: bool,
    /// `Path=` attribute on minted `SID` cookies.
    pub cookie_path: String,
}

impl Default for QbitCompatConfig {
    fn default() -> Self {
        Self {
            accepted_usernames: vec!["admin".to_string()],
            case_insensitive_username: false,
            password: None,
            allow_anonymous: false,
            cookie_secure: false,
            cookie_path: "/".to_string(),
        }
    }
}

/// Runtime BitTorrent and storage settings surfaced via `app/preferences`,
/// `app/defaultSavePath`, and save-path containment validation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QbitRuntimeSettings {
    pub download_dir: String,
    pub download_roots: Vec<PathBuf>,
    pub listen_port: u16,
    pub max_global_peers: u64,
    pub max_peers_per_torrent: u64,
    pub dht_enabled: bool,
    pub pex_enabled: bool,
    pub lsd_enabled: bool,
}

impl Default for QbitRuntimeSettings {
    fn default() -> Self {
        Self {
            download_dir: "./monarr-data/downloads".to_string(),
            download_roots: Vec::new(),
            listen_port: 6881,
            max_global_peers: 200,
            max_peers_per_torrent: 50,
            dht_enabled: false,
            pex_enabled: false,
            lsd_enabled: false,
        }
    }
}

/// Typed patch emitted by `/api/v2/app/setPreferences` for backend BT settings.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct QbitBtPrefsPatch {
    pub download_dir: Option<String>,
    pub enable_dht_public: Option<bool>,
    pub enable_pex_public: Option<bool>,
    pub enable_lsd_public: Option<bool>,
    pub max_peers_per_torrent: Option<u64>,
}

impl QbitBtPrefsPatch {
    pub fn is_empty(&self) -> bool {
        self.download_dir.is_none()
            && self.enable_dht_public.is_none()
            && self.enable_pex_public.is_none()
            && self.enable_lsd_public.is_none()
            && self.max_peers_per_torrent.is_none()
    }
}

/// Backend operations required by the qBittorrent WebAPI v2 router.
#[async_trait]
pub trait QbitCompatBackend: Send + Sync {
    /// Return `true` when the request carries valid non-cookie authentication
    /// (e.g., `Authorization: Bearer <token>`, internal session nonce, or explicit LAN bypass).
    async fn check_preauthenticated_request(&self, headers: &HeaderMap) -> bool;

    /// Return current BT runtime settings and canonical download roots.
    async fn runtime_settings(&self) -> Result<QbitRuntimeSettings>;

    /// Apply a `setPreferences` patch to BT settings; implementations may reject forbidden flags
    /// (such as enabling DHT/PEX/LSD on private-only daemons) with `MonarrError::Policy`.
    async fn patch_bt_preferences(&self, patch: QbitBtPrefsPatch) -> Result<()>;

    /// Validate a remote `.torrent` download URL against tracker/daemon policy before fetching
    /// (invoked prior to the initial request and before each 3xx redirect hop).
    async fn check_download_url_policy(&self, _url: &str) -> Result<()> {
        Ok(())
    }

    /// Number of trusted reverse-proxy hops immediately in front of this server when reading
    /// `X-Forwarded-For` on loopback sockets. Defaults to `0` (ignore forwarded IP headers).
    fn trusted_proxy_hops(&self) -> usize {
        0
    }

    /// Return the live active password for `/api/v2/auth/login` and SID session invalidation,
    /// overriding static [`QbitCompatConfig::password`] when `Some`.
    async fn effective_password(&self) -> Option<SecretString> {
        None
    }

    /// Optional backend-delegated remote `.torrent` URL fetcher. When `None` is returned,
    /// the router falls back to its built-in SSRF-guarded HTTP fetcher.
    async fn fetch_remote_torrent_url(
        &self,
        _url: &str,
        _max_bytes: usize,
    ) -> Option<std::result::Result<Vec<u8>, (StatusCode, String)>> {
        None
    }

    async fn list_transfers_cached(&self) -> Result<Arc<Vec<TransferInfo>>>;
    async fn invalidate_transfers_cache(&self);
    async fn add_transfer(&self, req: AddTransferRequest) -> Result<TransferInfo>;
    async fn control_transfer(
        &self,
        info_hash: &str,
        action: TransferAction,
        delete_policy: DeletePolicy,
    ) -> Result<()>;
    async fn inspect_transfer(&self, info_hash: &str) -> Result<Value>;
    async fn tune_transfer(&self, info_hash: &str, patch: Value) -> Result<Value>;
    async fn set_transfer_location(&self, info_hash: &str, path: &str) -> Result<Value>;
    async fn set_transfer_file_priority(
        &self,
        info_hash: &str,
        file_ids: Vec<usize>,
        priority: u8,
    ) -> Result<Value>;
    async fn edit_transfer_trackers(&self, info_hash: &str, req: Value) -> Result<Value>;
    async fn ban_transfer_peers(&self, peers: Vec<String>) -> Result<Value>;
    async fn transfer_global_limits(&self, update: Option<Value>) -> Result<Value>;
    async fn bt_native_telemetry(&self) -> Result<Value>;
    async fn bt_queue_prefs_get(&self) -> Result<Value>;
    async fn bt_queue_prefs_save(&self, prefs: Value) -> Result<Value>;
}

/// Category metadata returned by `/api/v2/torrents/categories` and managed via [`QbitCompatBridge`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct QbitCategoryDto {
    pub name: String,
    pub save_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub download_path: Option<String>,
}

/// Queue priority operation mapped from `/api/v2/torrents/{topPrio,bottomPrio,increasePrio,decreasePrio}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QbitQueueOp {
    Top,
    Bottom,
    Increase,
    Decrease,
}

/// Optional runtime bridge for native BitTorrent categories, tags, queue priority, export, and renames.
#[async_trait]
pub trait QbitCompatBridge: Send + Sync {
    async fn export_torrent(&self, info_hash: &str) -> Result<Vec<u8>>;
    async fn reannounce_transfer(&self, info_hash: &str) -> Result<()>;
    async fn piece_states(&self, info_hash: &str) -> Result<Vec<u8>>;
    async fn list_categories(&self) -> Result<Vec<QbitCategoryDto>>;
    async fn upsert_category(&self, category: QbitCategoryDto) -> Result<()>;
    async fn remove_categories(&self, names: Vec<String>) -> Result<()>;
    async fn list_tags(&self) -> Result<Vec<String>>;
    async fn create_tags(&self, tags: Vec<String>) -> Result<()>;
    async fn delete_tags(&self, tags: Vec<String>) -> Result<()>;
    async fn set_queue_priority(&self, hashes: Vec<String>, op: QbitQueueOp) -> Result<()>;
    async fn rename_file(&self, info_hash: &str, old_path: &str, new_path: &str) -> Result<()>;
    async fn rename_folder(&self, info_hash: &str, old_path: &str, new_path: &str) -> Result<()>;
}

/// Read-only handle exposing live qBittorrent compatibility session metrics.
#[derive(Clone, Default)]
pub struct QbitCompatStatsHandle {
    sessions: Arc<QbitSessionStore>,
}

impl QbitCompatStatsHandle {
    /// Count currently valid (non-expired) `SID` sessions.
    pub fn active_sessions(&self) -> usize {
        self.sessions.active_count()
    }
}

#[derive(Default)]
struct QbitBridgeHolder(Option<Arc<dyn QbitCompatBridge>>);

#[derive(Default)]
struct QbitCompatOverlayStore {
    categories: Mutex<BTreeMap<String, QbitCategoryDto>>,
    tags: Mutex<BTreeSet<String>>,
    preferences: Mutex<serde_json::Map<String, Value>>,
}

#[derive(Clone)]
struct QbitRouterState {
    backend: Arc<dyn QbitCompatBackend>,
    cfg: Arc<QbitCompatConfig>,
    sessions: Arc<QbitSessionStore>,
    maindata: Arc<MaindataDiffStore>,
    overlay: Arc<QbitCompatOverlayStore>,
    bridge: Arc<QbitBridgeHolder>,
    login_throttle: Arc<QbitLoginThrottle>,
    fetch_policy: Arc<TorrentFetchPolicy>,
}

/// Compare two secret strings in constant time by hashing both with SHA-256 first,
/// preventing early-exit length oracles.
pub fn constant_time_secret_eq(a: &str, b: &str) -> bool {
    let da = Sha256::digest(a.as_bytes());
    let db = Sha256::digest(b.as_bytes());
    #[allow(deprecated)]
    let eq = ring::constant_time::verify_slices_are_equal(da.as_slice(), db.as_slice()).is_ok();
    eq
}

fn verify_username(presented: &str, cfg: &QbitCompatConfig) -> bool {
    if cfg.accepted_usernames.is_empty() {
        return false;
    }
    let norm_presented = if cfg.case_insensitive_username {
        presented.trim().to_ascii_lowercase()
    } else {
        presented.trim().to_string()
    };
    let mut matched = false;
    for allowed in &cfg.accepted_usernames {
        let norm_allowed = if cfg.case_insensitive_username {
            allowed.trim().to_ascii_lowercase()
        } else {
            allowed.trim().to_string()
        };
        matched |= constant_time_secret_eq(&norm_presented, &norm_allowed);
    }
    matched
}

fn err_status(e: &MonarrError) -> StatusCode {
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

fn json_err(status: StatusCode, msg: impl Into<String>) -> Response {
    let msg = redact_embedded_urls(&msg.into());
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

fn monarr_err_response(e: &MonarrError) -> Response {
    let safe_msg = redact_embedded_urls(&e.to_string());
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
            "error": safe_msg,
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
    json_err(err_status(e), safe_msg)
}

fn hash_json_value_into(hasher: &mut Sha256, v: &Value) {
    match v {
        Value::Null => hasher.update([0x00]),
        Value::Bool(b) => hasher.update([0x01, u8::from(*b)]),
        Value::Number(n) => {
            hasher.update([0x02]);
            let s = n.to_string();
            hasher.update((s.len() as u64).to_be_bytes());
            hasher.update(s.as_bytes());
        }
        Value::String(s) => {
            hasher.update([0x03]);
            hasher.update((s.len() as u64).to_be_bytes());
            hasher.update(s.as_bytes());
        }
        Value::Array(arr) => {
            hasher.update([0x04]);
            hasher.update((arr.len() as u64).to_be_bytes());
            for item in arr {
                hash_json_value_into(hasher, item);
            }
        }
        Value::Object(map) => {
            hasher.update([0x05]);
            hasher.update((map.len() as u64).to_be_bytes());
            for (k, val) in map {
                hasher.update((k.len() as u64).to_be_bytes());
                hasher.update(k.as_bytes());
                hash_json_value_into(hasher, val);
            }
        }
    }
}

fn fingerprint_json_value(v: &Value) -> [u8; 16] {
    let mut hasher = Sha256::new();
    hash_json_value_into(&mut hasher, v);
    let digest = hasher.finalize();
    let mut out = [0u8; 16];
    out.copy_from_slice(&digest[..16]);
    out
}

fn sha256_hex_parts(parts: &[&[u8]]) -> String {
    let mut hasher = Sha256::new();
    for p in parts {
        hasher.update((p.len() as u64).to_be_bytes());
        hasher.update(p);
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

fn maindata_session_key(headers: &HeaderMap) -> String {
    if let Some(sid) = extract_sid_cookie(headers) {
        return format!("sid:{sid}");
    }
    let cred = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            headers
                .get("x-api-key")
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("");
    let ua = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .unwrap_or("");
    format!(
        "tok:{}",
        sha256_hex_parts(&[cred.as_bytes(), ua.as_bytes()])
    )
}

struct MaindataSnapshot {
    rid: u64,
    last_seen: Instant,
    torrent_hashes: HashMap<String, [u8; 16]>,
    category_hashes: BTreeMap<String, [u8; 16]>,
    tags: BTreeSet<String>,
    server_field_hashes: BTreeMap<String, [u8; 16]>,
}

#[derive(Default)]
struct MaindataDiffStore {
    snapshots: Mutex<HashMap<String, MaindataSnapshot>>,
}

impl MaindataDiffStore {
    fn new() -> Self {
        Self::default()
    }

    fn compute(
        &self,
        session_key: &str,
        requested_rid: Option<u64>,
        mut torrents: HashMap<String, Value>,
        mut categories: BTreeMap<String, Value>,
        tags: BTreeSet<String>,
        mut server_state: Value,
    ) -> Value {
        let cur_torrent_hashes: HashMap<String, [u8; 16]> = torrents
            .iter()
            .map(|(k, v)| (k.clone(), fingerprint_json_value(v)))
            .collect();
        let cur_category_hashes: BTreeMap<String, [u8; 16]> = categories
            .iter()
            .map(|(k, v)| (k.clone(), fingerprint_json_value(v)))
            .collect();
        let cur_server_field_hashes: BTreeMap<String, [u8; 16]> = server_state
            .as_object()
            .map(|obj| {
                obj.iter()
                    .map(|(k, v)| (k.clone(), fingerprint_json_value(v)))
                    .collect()
            })
            .unwrap_or_default();

        enum DiffPlan {
            Delta {
                next_rid: u64,
                changed_torrents: Vec<String>,
                removed_torrents: Vec<String>,
                changed_categories: Vec<String>,
                removed_categories: Vec<String>,
                added_tags: Vec<String>,
                removed_tags: Vec<String>,
                changed_server_fields: Vec<String>,
            },
            Full {
                next_rid: u64,
            },
        }

        let now = Instant::now();
        let req_rid = requested_rid.unwrap_or(0);

        let plan = {
            let mut guard = self.snapshots.lock().unwrap_or_else(|e| e.into_inner());
            guard.retain(|_, snap| now.duration_since(snap.last_seen) <= MAINDATA_DIFF_TTL);

            let (next_rid, plan) = match guard.get(session_key) {
                Some(prev_snap) if req_rid > 0 && req_rid == prev_snap.rid => {
                    let next_rid = prev_snap.rid.saturating_add(1);
                    let changed_torrents: Vec<String> = cur_torrent_hashes
                        .iter()
                        .filter(|(k, fp)| prev_snap.torrent_hashes.get(*k) != Some(*fp))
                        .map(|(k, _)| k.clone())
                        .collect();
                    let removed_torrents: Vec<String> = prev_snap
                        .torrent_hashes
                        .keys()
                        .filter(|k| !cur_torrent_hashes.contains_key(*k))
                        .cloned()
                        .collect();
                    let changed_categories: Vec<String> = cur_category_hashes
                        .iter()
                        .filter(|(k, fp)| prev_snap.category_hashes.get(*k) != Some(*fp))
                        .map(|(k, _)| k.clone())
                        .collect();
                    let removed_categories: Vec<String> = prev_snap
                        .category_hashes
                        .keys()
                        .filter(|k| !cur_category_hashes.contains_key(*k))
                        .cloned()
                        .collect();
                    let added_tags: Vec<String> =
                        tags.difference(&prev_snap.tags).cloned().collect();
                    let removed_tags: Vec<String> =
                        prev_snap.tags.difference(&tags).cloned().collect();
                    let changed_server_fields: Vec<String> = cur_server_field_hashes
                        .iter()
                        .filter(|(k, fp)| prev_snap.server_field_hashes.get(*k) != Some(*fp))
                        .map(|(k, _)| k.clone())
                        .collect();
                    (
                        next_rid,
                        DiffPlan::Delta {
                            next_rid,
                            changed_torrents,
                            removed_torrents,
                            changed_categories,
                            removed_categories,
                            added_tags,
                            removed_tags,
                            changed_server_fields,
                        },
                    )
                }
                _ => {
                    let next_rid = req_rid.saturating_add(1).max(1);
                    (next_rid, DiffPlan::Full { next_rid })
                }
            };

            while guard.len() >= MAX_MAINDATA_DIFF_SESSIONS && !guard.contains_key(session_key) {
                if let Some(oldest) = guard
                    .iter()
                    .min_by_key(|(_, snap)| snap.last_seen)
                    .map(|(k, _)| k.clone())
                {
                    guard.remove(&oldest);
                } else {
                    break;
                }
            }
            guard.insert(
                session_key.to_string(),
                MaindataSnapshot {
                    rid: next_rid,
                    last_seen: now,
                    torrent_hashes: cur_torrent_hashes,
                    category_hashes: cur_category_hashes,
                    tags: tags.clone(),
                    server_field_hashes: cur_server_field_hashes,
                },
            );
            plan
        };

        match plan {
            DiffPlan::Delta {
                next_rid,
                changed_torrents,
                removed_torrents,
                changed_categories,
                removed_categories,
                added_tags,
                removed_tags,
                changed_server_fields,
            } => {
                let mut body = serde_json::Map::new();
                body.insert("rid".into(), json!(next_rid));
                body.insert("full_update".into(), json!(false));
                if !changed_torrents.is_empty() {
                    let mut diff_torrents = serde_json::Map::with_capacity(changed_torrents.len());
                    for k in changed_torrents {
                        if let Some(v) = torrents.remove(&k) {
                            diff_torrents.insert(k, v);
                        }
                    }
                    body.insert("torrents".into(), Value::Object(diff_torrents));
                }
                if !removed_torrents.is_empty() {
                    body.insert("torrents_removed".into(), json!(removed_torrents));
                }
                if !changed_categories.is_empty() {
                    let mut diff_cats = serde_json::Map::with_capacity(changed_categories.len());
                    for k in changed_categories {
                        if let Some(v) = categories.remove(&k) {
                            diff_cats.insert(k, v);
                        }
                    }
                    body.insert("categories".into(), Value::Object(diff_cats));
                }
                if !removed_categories.is_empty() {
                    body.insert("categories_removed".into(), json!(removed_categories));
                }
                if !added_tags.is_empty() {
                    body.insert("tags".into(), json!(added_tags));
                }
                if !removed_tags.is_empty() {
                    body.insert("tags_removed".into(), json!(removed_tags));
                }
                if !changed_server_fields.is_empty() {
                    if let Some(cur_obj) = server_state.as_object_mut() {
                        let mut diff_server =
                            serde_json::Map::with_capacity(changed_server_fields.len());
                        for k in changed_server_fields {
                            if let Some(v) = cur_obj.remove(&k) {
                                diff_server.insert(k, v);
                            }
                        }
                        if !diff_server.is_empty() {
                            body.insert("server_state".into(), Value::Object(diff_server));
                        }
                    }
                }
                Value::Object(body)
            }
            DiffPlan::Full { next_rid } => {
                let mut torrents_map = serde_json::Map::with_capacity(torrents.len());
                for (k, v) in torrents {
                    torrents_map.insert(k, v);
                }
                let mut cats_map = serde_json::Map::with_capacity(categories.len());
                for (k, v) in categories {
                    cats_map.insert(k, v);
                }
                json!({
                    "rid": next_rid,
                    "full_update": true,
                    "torrents": torrents_map,
                    "categories": cats_map,
                    "tags": tags.into_iter().collect::<Vec<_>>(),
                    "server_state": server_state,
                })
            }
        }
    }
}

struct LoginFailureState {
    failures: u32,
    last_failure: Instant,
    locked_until: Option<Instant>,
}

#[derive(Default)]
struct QbitLoginThrottle {
    buckets: Mutex<HashMap<String, LoginFailureState>>,
}

impl QbitLoginThrottle {
    fn new() -> Self {
        Self::default()
    }

    fn check_locked(&self, ip_key: &str) -> Option<u64> {
        let now = Instant::now();
        let mut guard = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = guard.get(ip_key) {
            if let Some(until) = entry.locked_until {
                if until > now {
                    return Some(until.duration_since(now).as_secs().max(1));
                }
                guard.remove(ip_key);
            }
        }
        None
    }

    fn record_failure(&self, ip_key: &str) {
        let now = Instant::now();
        let mut guard = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        if guard.len() >= MAX_TRACKED_LOGIN_IPS && !guard.contains_key(ip_key) {
            guard.retain(|_, st| {
                st.locked_until.is_some_and(|u| u > now)
                    || now.duration_since(st.last_failure) < LOGIN_LOCKOUT_DURATION * 2
            });
            while guard.len() >= MAX_TRACKED_LOGIN_IPS {
                if let Some(oldest) = guard
                    .iter()
                    .min_by_key(|(_, st)| st.last_failure)
                    .map(|(k, _)| k.clone())
                {
                    guard.remove(&oldest);
                } else {
                    break;
                }
            }
        }
        let entry = guard
            .entry(ip_key.to_string())
            .or_insert(LoginFailureState {
                failures: 0,
                last_failure: now,
                locked_until: None,
            });
        if now.duration_since(entry.last_failure) >= LOGIN_LOCKOUT_DURATION * 2 {
            entry.failures = 0;
            entry.locked_until = None;
        }
        entry.last_failure = now;
        entry.failures = entry.failures.saturating_add(1);
        if entry.failures >= MAX_LOGIN_FAILURES {
            entry.locked_until = Some(now + LOGIN_LOCKOUT_DURATION);
        }
    }

    fn record_success(&self, ip_key: &str) {
        let mut guard = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        guard.remove(ip_key);
    }
}

#[derive(Default)]
struct DiskSpaceCache {
    entries: Mutex<HashMap<PathBuf, (Instant, u64)>>,
}

static QBIT_DISK_SPACE_CACHE: LazyLock<DiskSpaceCache> = LazyLock::new(DiskSpaceCache::default);

fn available_disk_bytes_sync(path: &Path) -> u64 {
    let probe = if path.exists() {
        path
    } else {
        path.ancestors()
            .find(|p| p.exists())
            .unwrap_or(Path::new("/"))
    };
    #[cfg(unix)]
    {
        match rustix::fs::statvfs(probe) {
            #[allow(clippy::unnecessary_cast)]
            Ok(st) => {
                let block_size = if st.f_frsize > 0 {
                    st.f_frsize as u64
                } else {
                    st.f_bsize as u64
                };
                (st.f_bavail as u64).saturating_mul(block_size)
            }
            Err(_) => 0,
        }
    }
    #[cfg(not(unix))]
    {
        let _ = probe;
        0
    }
}

async fn available_disk_bytes_cached(path: PathBuf) -> u64 {
    let now = Instant::now();
    {
        let guard = QBIT_DISK_SPACE_CACHE
            .entries
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some((at, bytes)) = guard.get(&path) {
            if now.duration_since(*at) < DISK_SPACE_CACHE_TTL {
                return *bytes;
            }
        }
    }
    let probe_path = path.clone();
    let bytes = tokio::task::spawn_blocking(move || available_disk_bytes_sync(&probe_path))
        .await
        .unwrap_or(0);
    if bytes > 0 {
        let mut guard = QBIT_DISK_SPACE_CACHE
            .entries
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if guard.len() >= MAX_DISK_SPACE_CACHE_ENTRIES && !guard.contains_key(&path) {
            guard.retain(|_, (at, _)| now.duration_since(*at) < DISK_SPACE_CACHE_TTL);
            if guard.len() >= MAX_DISK_SPACE_CACHE_ENTRIES {
                if let Some(oldest) = guard
                    .iter()
                    .min_by_key(|(_, (at, _))| *at)
                    .map(|(k, _)| k.clone())
                {
                    guard.remove(&oldest);
                }
            }
        }
        guard.insert(path, (now, bytes));
    }
    bytes
}

#[derive(Debug, Clone, Default)]
struct TorrentFetchPolicy {
    #[cfg(test)]
    allowed_test_addr: Option<SocketAddr>,
}

impl TorrentFetchPolicy {
    fn is_test_addr_allowed(&self, ip: IpAddr, port: Option<u16>) -> bool {
        #[cfg(test)]
        {
            if let Some(allowed) = self.allowed_test_addr {
                return canonical_ip(ip) == canonical_ip(allowed.ip())
                    && port.is_none_or(|p| p == allowed.port());
            }
        }
        #[cfg(not(test))]
        {
            let _ = (ip, port);
        }
        false
    }
}

fn is_btn_domain(host: &str) -> bool {
    let norm = host.trim().trim_end_matches('.').to_ascii_lowercase();
    BTN_BLOCKED_DOMAINS
        .iter()
        .any(|d| norm == *d || norm.ends_with(&format!(".{d}")))
}

fn canonical_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(v6),
        },
        v4 => v4,
    }
}

fn is_blocked_ssrf_v4(v4: Ipv4Addr) -> bool {
    let o = v4.octets();
    let is_cgnat = o[0] == 100 && (o[1] & 0xc0) == 64;
    let is_ietf_protocol = o[0] == 192 && o[1] == 0 && o[2] == 0;
    let is_benchmark = o[0] == 198 && (o[1] & 0xfe) == 18;
    let is_doc = (o[0] == 192 && o[1] == 0 && o[2] == 2)
        || (o[0] == 198 && o[1] == 51 && o[2] == 100)
        || (o[0] == 203 && o[1] == 0 && o[2] == 113);
    let is_this_net = o[0] == 0;
    let is_reserved = o[0] >= 240;
    v4.is_loopback()
        || v4.is_private()
        || v4.is_link_local()
        || v4.is_unspecified()
        || v4.is_broadcast()
        || v4.is_multicast()
        || is_cgnat
        || is_ietf_protocol
        || is_benchmark
        || is_doc
        || is_this_net
        || is_reserved
}

fn is_blocked_ssrf_ip(ip: IpAddr) -> bool {
    match canonical_ip(ip) {
        IpAddr::V4(v4) => is_blocked_ssrf_v4(v4),
        IpAddr::V6(v6) => {
            let seg = v6.segments();
            let is_unique_local = (seg[0] & 0xfe00) == 0xfc00;
            let is_link_local = (seg[0] & 0xffc0) == 0xfe80;
            let is_site_local = (seg[0] & 0xffc0) == 0xfec0;
            let is_doc = seg[0] == 0x2001 && seg[1] == 0x0db8;
            let is_nat64_wk = seg[0] == 0x0064
                && seg[1] == 0xff9b
                && seg[2] == 0
                && seg[3] == 0
                && seg[4] == 0
                && seg[5] == 0;
            let is_nat64_local = seg[0] == 0x0064 && seg[1] == 0xff9b && seg[2] == 0x0001;
            let is_6to4 = seg[0] == 0x2002;
            let is_teredo = seg[0] == 0x2001 && seg[1] == 0x0000;
            let is_discard = seg[0] == 0x0100 && seg[1] == 0 && seg[2] == 0 && seg[3] == 0;
            let is_deprecated_v4_compat = seg[0] == 0
                && seg[1] == 0
                && seg[2] == 0
                && seg[3] == 0
                && seg[4] == 0
                && seg[5] == 0;
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || is_unique_local
                || is_link_local
                || is_site_local
                || is_doc
                || is_nat64_wk
                || is_nat64_local
                || is_6to4
                || is_teredo
                || is_discard
                || is_deprecated_v4_compat
        }
    }
}

fn validate_torrent_fetch_url(
    raw_url: &str,
    policy: &TorrentFetchPolicy,
) -> std::result::Result<Url, (StatusCode, String)> {
    let parsed = Url::parse(raw_url.trim())
        .map_err(|e| (StatusCode::BAD_REQUEST, format!("invalid torrent URL: {e}")))?;
    match parsed.scheme() {
        "http" | "https" => {}
        other => {
            return Err((
                StatusCode::BAD_REQUEST,
                format!("unsupported torrent URL scheme '{other}'"),
            ));
        }
    }
    if parsed.port() == Some(0) {
        return Err((
            StatusCode::FORBIDDEN,
            "rejected port 0 in torrent URL".into(),
        ));
    }
    let host = parsed
        .host()
        .ok_or_else(|| (StatusCode::BAD_REQUEST, "torrent URL missing host".into()))?;
    let port = parsed.port_or_known_default();

    match host {
        Host::Ipv4(v4) => {
            let ip = IpAddr::V4(v4);
            if !policy.is_test_addr_allowed(ip, port) && is_blocked_ssrf_ip(ip) {
                return Err((
                    StatusCode::FORBIDDEN,
                    format!("SSRF guard blocked private/loopback/reserved IPv4 host {v4}"),
                ));
            }
        }
        Host::Ipv6(v6) => {
            let ip = IpAddr::V6(v6);
            if !policy.is_test_addr_allowed(ip, port) && is_blocked_ssrf_ip(ip) {
                return Err((
                    StatusCode::FORBIDDEN,
                    format!("SSRF guard blocked private/loopback/reserved IPv6 host {v6}"),
                ));
            }
        }
        Host::Domain(dom) => {
            if is_btn_domain(dom) {
                return Err((
                    StatusCode::FORBIDDEN,
                    "BTN domain is blocked for HTTP torrent fetch".into(),
                ));
            }
            let lower = dom.trim().trim_end_matches('.').to_ascii_lowercase();
            if lower == "localhost"
                || lower.ends_with(".localhost")
                || lower.ends_with(".local")
                || lower == "ip6-localhost"
                || lower == "metadata.google.internal"
                || lower == "metadata.goog"
            {
                return Err((
                    StatusCode::FORBIDDEN,
                    format!("SSRF guard blocked local/metadata hostname '{dom}'"),
                ));
            }
            if let Ok(ip) = lower.parse::<IpAddr>() {
                if !policy.is_test_addr_allowed(ip, port) && is_blocked_ssrf_ip(ip) {
                    return Err((
                        StatusCode::FORBIDDEN,
                        format!("SSRF guard blocked IP literal host '{dom}'"),
                    ));
                }
            }
        }
    }

    Ok(parsed)
}

#[derive(Debug)]
struct SsrfSafeTorrentResolver {
    policy: TorrentFetchPolicy,
}

impl Resolve for SsrfSafeTorrentResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let policy = self.policy.clone();
        Box::pin(async move {
            let host = name.as_str().to_string();
            if is_btn_domain(&host) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "BTN domain is blocked for HTTP torrent fetch",
                )
                .into());
            }
            let resolved = tokio::net::lookup_host((host.as_str(), 0)).await?;
            let mut safe: Vec<SocketAddr> = resolved
                .filter(|addr| {
                    policy.is_test_addr_allowed(addr.ip(), None) || !is_blocked_ssrf_ip(addr.ip())
                })
                .collect();
            if safe.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("SSRF guard blocked all resolved IPs for '{host}'"),
                )
                .into());
            }
            safe.sort_by_key(|a| if a.is_ipv4() { 0u8 } else { 1u8 });
            let iter: Addrs = Box::new(safe.into_iter());
            Ok(iter)
        })
    }
}

async fn fetch_torrent_url_bytes(
    raw_url: &str,
    policy: &TorrentFetchPolicy,
    backend: &dyn QbitCompatBackend,
    max_bytes: usize,
) -> std::result::Result<Vec<u8>, (StatusCode, String)> {
    let effective_max_bytes = max_bytes.min(MAX_TORRENT_URL_BYTES);
    // Manual redirect handling guarantees both SSRF checks and async tracker/daemon URL
    // policy enforcement execute before every hop without blocking the runtime.
    let client = reqwest::Client::builder()
        .no_proxy()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(30))
        .dns_resolver(Arc::new(SsrfSafeTorrentResolver {
            policy: policy.clone(),
        }))
        .redirect(RedirectPolicy::none())
        .build()
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("failed to build HTTP client: {e}"),
            )
        })?;

    let mut current_url = raw_url.trim().to_string();
    let mut final_resp = None;

    for hop in 0..=MAX_TORRENT_URL_REDIRECTS {
        let validated = validate_torrent_fetch_url(&current_url, policy)?;
        backend
            .check_download_url_policy(validated.as_str())
            .await
            .map_err(|e| (err_status(&e), redact_embedded_urls(&e.to_string())))?;

        let resp = client.get(validated.clone()).send().await.map_err(|e| {
            let mut chain = vec![e.to_string()];
            let mut cur: Option<&(dyn std::error::Error + 'static)> = std::error::Error::source(&e);
            while let Some(src) = cur {
                chain.push(src.to_string());
                cur = src.source();
            }
            let full = redact_embedded_urls(&chain.join(": "));
            if full.contains("SSRF guard") || full.contains("BTN domain") {
                (StatusCode::FORBIDDEN, full)
            } else {
                (
                    StatusCode::BAD_GATEWAY,
                    format!("failed to fetch torrent URL: {full}"),
                )
            }
        })?;

        if resp.status().is_redirection() {
            if hop >= MAX_TORRENT_URL_REDIRECTS {
                return Err((
                    StatusCode::BAD_GATEWAY,
                    "too many HTTP redirects while fetching torrent".into(),
                ));
            }
            let loc = resp
                .headers()
                .get(header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    (
                        StatusCode::BAD_GATEWAY,
                        "torrent URL redirect missing Location header".into(),
                    )
                })?;
            let next_url = validated.join(loc).map_err(|e| {
                (
                    StatusCode::BAD_REQUEST,
                    format!(
                        "invalid torrent redirect URL: {}",
                        redact_embedded_urls(&e.to_string())
                    ),
                )
            })?;
            current_url = next_url.to_string();
            continue;
        }

        final_resp = Some(resp);
        break;
    }

    let mut resp = final_resp.ok_or_else(|| {
        (
            StatusCode::BAD_GATEWAY,
            "too many HTTP redirects while fetching torrent".into(),
        )
    })?;

    if !resp.status().is_success() {
        return Err((
            StatusCode::BAD_GATEWAY,
            format!("torrent URL returned HTTP {}", resp.status().as_u16()),
        ));
    }

    if let Some(len) = resp.content_length() {
        if len > effective_max_bytes as u64 {
            return Err((
                StatusCode::PAYLOAD_TOO_LARGE,
                format!("torrent payload exceeds {effective_max_bytes} byte limit"),
            ));
        }
    }

    let mut buf = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| {
        (
            StatusCode::BAD_GATEWAY,
            format!(
                "failed reading torrent response body: {}",
                redact_embedded_urls(&e.to_string())
            ),
        )
    })? {
        if buf.len().saturating_add(chunk.len()) > effective_max_bytes {
            return Err((
                StatusCode::PAYLOAD_TOO_LARGE,
                format!("torrent payload exceeds {effective_max_bytes} byte limit"),
            ));
        }
        buf.extend_from_slice(&chunk);
    }

    if buf.is_empty() {
        return Err((
            StatusCode::BAD_GATEWAY,
            "torrent URL returned an empty body".into(),
        ));
    }

    Ok(buf)
}

struct QbitSessionEntry {
    expires_at: Instant,
    secret_digest: [u8; 32],
}

#[derive(Default)]
struct QbitSessionStore {
    sessions: Mutex<HashMap<String, QbitSessionEntry>>,
}

impl QbitSessionStore {
    fn new() -> Self {
        Self::default()
    }

    fn mint(&self, secret_digest: [u8; 32]) -> String {
        let now = Instant::now();
        let sid = format!("qbit-{}", uuid::Uuid::new_v4().simple());
        let mut guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|_, entry| entry.expires_at > now);
        while guard.len() >= MAX_QBIT_SESSIONS {
            if let Some(oldest) = guard
                .iter()
                .min_by_key(|(_, entry)| entry.expires_at)
                .map(|(k, _)| k.clone())
            {
                guard.remove(&oldest);
            } else {
                break;
            }
        }
        guard.insert(
            sid.clone(),
            QbitSessionEntry {
                expires_at: now + QBIT_SESSION_TTL,
                secret_digest,
            },
        );
        sid
    }

    fn validate(&self, sid: &str, expected_secret_digest: &[u8; 32]) -> bool {
        let now = Instant::now();
        let mut guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = guard.get(sid) {
            let not_expired = entry.expires_at > now;
            #[allow(deprecated)]
            let digest_ok = ring::constant_time::verify_slices_are_equal(
                &entry.secret_digest,
                expected_secret_digest,
            )
            .is_ok();
            if not_expired && digest_ok {
                return true;
            }
            guard.remove(sid);
        }
        false
    }

    fn revoke(&self, sid: &str) {
        let mut guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        guard.remove(sid);
    }

    fn active_count(&self) -> usize {
        let now = Instant::now();
        let mut guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|_, entry| entry.expires_at > now);
        guard.len()
    }
}

#[derive(Debug)]
struct QbitInfoQuery {
    category: Option<String>,
    tag: Option<String>,
    hashes: Option<String>,
    filter: Option<String>,
    sort: Option<String>,
    reverse: Option<bool>,
    limit: Option<usize>,
    offset: Option<i64>,
}

impl QbitInfoQuery {
    fn from_params(map: &HashMap<String, String>) -> std::result::Result<Self, Response> {
        Ok(Self {
            category: map.get("category").cloned(),
            tag: map.get("tag").cloned(),
            hashes: map.get("hashes").cloned(),
            filter: map.get("filter").cloned(),
            sort: map.get("sort").cloned(),
            reverse: parse_opt_bool_param(map, "reverse")?,
            limit: parse_opt_int_param(map, "limit")?,
            offset: parse_opt_int_param(map, "offset")?,
        })
    }
}

/// Build the qBittorrent WebAPI v2 router with an explicit body limit for `/api/v2/torrents/add`.
pub fn router(
    backend: Arc<dyn QbitCompatBackend>,
    cfg: QbitCompatConfig,
    bridge: Option<Arc<dyn QbitCompatBridge>>,
    add_body_limit: usize,
) -> Router {
    router_with_stats(backend, cfg, bridge, add_body_limit).0
}

/// Build the qBittorrent WebAPI v2 router along with a handle exposing active session counts.
pub fn router_with_stats(
    backend: Arc<dyn QbitCompatBackend>,
    cfg: QbitCompatConfig,
    bridge: Option<Arc<dyn QbitCompatBridge>>,
    add_body_limit: usize,
) -> (Router, QbitCompatStatsHandle) {
    build_router_inner(
        backend,
        cfg,
        bridge,
        add_body_limit,
        TorrentFetchPolicy::default(),
    )
}

fn build_router_inner(
    backend: Arc<dyn QbitCompatBackend>,
    cfg: QbitCompatConfig,
    bridge: Option<Arc<dyn QbitCompatBridge>>,
    add_body_limit: usize,
    fetch_policy: TorrentFetchPolicy,
) -> (Router, QbitCompatStatsHandle) {
    let sessions = Arc::new(QbitSessionStore::new());
    let stats = QbitCompatStatsHandle {
        sessions: Arc::clone(&sessions),
    };
    let state = QbitRouterState {
        backend,
        cfg: Arc::new(cfg),
        sessions,
        maindata: Arc::new(MaindataDiffStore::new()),
        overlay: Arc::new(QbitCompatOverlayStore::default()),
        bridge: Arc::new(QbitBridgeHolder(bridge)),
        login_throttle: Arc::new(QbitLoginThrottle::new()),
        fetch_policy: Arc::new(fetch_policy),
    };

    let protected = Router::new()
        .route(
            "/api/v2/app/version",
            get(qbit_app_version).post(qbit_app_version),
        )
        .route(
            "/api/v2/app/webapiVersion",
            get(qbit_webapi_version).post(qbit_webapi_version),
        )
        .route(
            "/api/v2/app/buildInfo",
            get(qbit_app_build_info).post(qbit_app_build_info),
        )
        .route(
            "/api/v2/app/defaultSavePath",
            get(qbit_app_default_save_path).post(qbit_app_default_save_path),
        )
        .route(
            "/api/v2/app/preferences",
            get(qbit_app_preferences).post(qbit_app_preferences),
        )
        .route("/api/v2/app/setPreferences", post(qbit_app_set_preferences))
        .route(
            "/api/v2/sync/maindata",
            get(qbit_sync_maindata).post(qbit_sync_maindata),
        )
        .route(
            "/api/v2/sync/torrentPeers",
            get(qbit_sync_torrent_peers).post(qbit_sync_torrent_peers),
        )
        .route(
            "/api/v2/transfer/info",
            get(qbit_transfer_info).post(qbit_transfer_info),
        )
        .route(
            "/api/v2/transfer/downloadLimit",
            get(qbit_transfer_download_limit).post(qbit_transfer_download_limit),
        )
        .route(
            "/api/v2/transfer/uploadLimit",
            get(qbit_transfer_upload_limit).post(qbit_transfer_upload_limit),
        )
        .route(
            "/api/v2/transfer/speedLimitsMode",
            get(qbit_transfer_speed_limits_mode).post(qbit_transfer_speed_limits_mode),
        )
        .route(
            "/api/v2/transfer/setDownloadLimit",
            post(qbit_transfer_set_download_limit),
        )
        .route(
            "/api/v2/transfer/setUploadLimit",
            post(qbit_transfer_set_upload_limit),
        )
        .route(
            "/api/v2/transfer/toggleSpeedLimitsMode",
            post(qbit_transfer_toggle_speed_limits_mode),
        )
        .route("/api/v2/transfer/banPeers", post(qbit_transfer_ban_peers))
        .route(
            "/api/v2/torrents/info",
            get(qbit_torrents_info).post(qbit_torrents_info),
        )
        .route(
            "/api/v2/torrents/files",
            get(qbit_torrents_files).post(qbit_torrents_files),
        )
        .route(
            "/api/v2/torrents/trackers",
            get(qbit_torrents_trackers).post(qbit_torrents_trackers),
        )
        .route(
            "/api/v2/torrents/webseeds",
            get(qbit_torrents_webseeds).post(qbit_torrents_webseeds),
        )
        .route(
            "/api/v2/torrents/properties",
            get(qbit_torrents_properties).post(qbit_torrents_properties),
        )
        .route(
            "/api/v2/torrents/pieceStates",
            get(qbit_torrents_piece_states).post(qbit_torrents_piece_states),
        )
        .route(
            "/api/v2/torrents/export",
            get(qbit_torrents_export).post(qbit_torrents_export),
        )
        .route(
            "/api/v2/torrents/add",
            post(qbit_torrents_add).layer(DefaultBodyLimit::max(add_body_limit)),
        )
        .route("/api/v2/torrents/pause", post(qbit_torrents_pause))
        .route("/api/v2/torrents/stop", post(qbit_torrents_pause))
        .route("/api/v2/torrents/resume", post(qbit_torrents_resume))
        .route("/api/v2/torrents/start", post(qbit_torrents_resume))
        .route("/api/v2/torrents/recheck", post(qbit_torrents_recheck))
        .route(
            "/api/v2/torrents/reannounce",
            post(qbit_torrents_reannounce),
        )
        .route("/api/v2/torrents/delete", post(qbit_torrents_delete))
        .route(
            "/api/v2/torrents/setCategory",
            post(qbit_torrents_set_category),
        )
        .route("/api/v2/torrents/addTags", post(qbit_torrents_add_tags))
        .route(
            "/api/v2/torrents/removeTags",
            post(qbit_torrents_remove_tags),
        )
        .route(
            "/api/v2/torrents/categories",
            get(qbit_torrents_categories).post(qbit_torrents_categories),
        )
        .route(
            "/api/v2/torrents/createCategory",
            post(qbit_torrents_create_category),
        )
        .route(
            "/api/v2/torrents/editCategory",
            post(qbit_torrents_edit_category),
        )
        .route(
            "/api/v2/torrents/removeCategories",
            post(qbit_torrents_remove_categories),
        )
        .route(
            "/api/v2/torrents/tags",
            get(qbit_torrents_tags).post(qbit_torrents_tags),
        )
        .route(
            "/api/v2/torrents/createTags",
            post(qbit_torrents_create_tags),
        )
        .route(
            "/api/v2/torrents/deleteTags",
            post(qbit_torrents_delete_tags),
        )
        .route("/api/v2/torrents/filePrio", post(qbit_torrents_file_prio))
        .route(
            "/api/v2/torrents/toggleSequentialDownload",
            post(qbit_torrents_toggle_sequential),
        )
        .route(
            "/api/v2/torrents/toggleFirstLastPiecePrio",
            post(qbit_torrents_toggle_first_last),
        )
        .route(
            "/api/v2/torrents/setForceStart",
            post(qbit_torrents_set_force_start),
        )
        .route(
            "/api/v2/torrents/setSuperSeeding",
            post(qbit_torrents_set_super_seeding),
        )
        .route(
            "/api/v2/torrents/setAutoManagement",
            post(qbit_torrents_set_auto_management),
        )
        .route(
            "/api/v2/torrents/setLocation",
            post(qbit_torrents_set_location),
        )
        .route(
            "/api/v2/torrents/setShareLimits",
            post(qbit_torrents_set_share_limits),
        )
        .route(
            "/api/v2/torrents/setDownloadLimit",
            post(qbit_torrents_set_download_limit),
        )
        .route(
            "/api/v2/torrents/setUploadLimit",
            post(qbit_torrents_set_upload_limit),
        )
        .route(
            "/api/v2/torrents/addTrackers",
            post(qbit_torrents_add_trackers),
        )
        .route(
            "/api/v2/torrents/removeTrackers",
            post(qbit_torrents_remove_trackers),
        )
        .route(
            "/api/v2/torrents/editTracker",
            post(qbit_torrents_edit_tracker),
        )
        .route("/api/v2/torrents/topPrio", post(qbit_torrents_top_prio))
        .route(
            "/api/v2/torrents/bottomPrio",
            post(qbit_torrents_bottom_prio),
        )
        .route(
            "/api/v2/torrents/increasePrio",
            post(qbit_torrents_increase_prio),
        )
        .route(
            "/api/v2/torrents/decreasePrio",
            post(qbit_torrents_decrease_prio),
        )
        .route(
            "/api/v2/torrents/renameFile",
            post(qbit_torrents_rename_file),
        )
        .route(
            "/api/v2/torrents/renameFolder",
            post(qbit_torrents_rename_folder),
        )
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            qbit_auth_middleware,
        ));

    let router = Router::new()
        .route("/api/v2/auth/login", post(qbit_login))
        .route("/api/v2/auth/logout", post(qbit_logout).get(qbit_logout))
        .merge(protected)
        .layer(middleware::from_fn(qbit_csrf_middleware))
        .with_state(state);

    (router, stats)
}

fn has_explicit_token_auth(headers: &HeaderMap) -> bool {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|s| !s.trim().is_empty())
        || headers
            .get("x-api-key")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|s| !s.trim().is_empty())
}

fn origin_matches_host(raw_url: &str, host_header: &str) -> bool {
    let Ok(parsed) = Url::parse(raw_url.trim()) else {
        return false;
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return false;
    }
    let Some(origin_host) = parsed.host_str() else {
        return false;
    };
    let Some(origin_port) = parsed.port_or_known_default() else {
        return false;
    };
    let host_trimmed = host_header.trim();
    if host_trimmed.is_empty()
        || host_trimmed.contains('/')
        || host_trimmed.contains('@')
        || host_trimmed.contains('?')
        || host_trimmed.contains('#')
    {
        return false;
    }
    let Ok(host_url) = Url::parse(&format!("{}://{host_trimmed}", parsed.scheme())) else {
        return false;
    };
    if !host_url.username().is_empty()
        || host_url.password().is_some()
        || host_url.query().is_some()
        || host_url.fragment().is_some()
        || (!host_url.path().is_empty() && host_url.path() != "/")
    {
        return false;
    }
    let Some(req_host) = host_url.host_str() else {
        return false;
    };
    let Some(req_port) = host_url.port_or_known_default() else {
        return false;
    };
    origin_host.eq_ignore_ascii_case(req_host) && origin_port == req_port
}

fn check_qbit_csrf(method: &Method, headers: &HeaderMap) -> bool {
    if matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS) {
        return true;
    }
    if has_explicit_token_auth(headers) {
        return true;
    }
    let origin = headers.get(header::ORIGIN);
    let referer = headers.get(header::REFERER);
    if origin.is_none() && referer.is_none() {
        return true;
    }
    let Some(host_hdr) = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return false;
    };
    if let Some(orig) = origin {
        let Ok(orig_str) = orig.to_str() else {
            return false;
        };
        if !origin_matches_host(orig_str, host_hdr) {
            return false;
        }
    }
    if let Some(ref_hdr) = referer {
        let Ok(ref_str) = ref_hdr.to_str() else {
            return false;
        };
        if !origin_matches_host(ref_str, host_hdr) {
            return false;
        }
    }
    true
}

async fn qbit_csrf_middleware(req: AxumRequest, next: Next) -> Response {
    if !check_qbit_csrf(req.method(), req.headers()) {
        return (StatusCode::FORBIDDEN, "Forbidden").into_response();
    }
    next.run(req).await
}

fn is_request_secure(headers: &HeaderMap, cfg: &QbitCompatConfig) -> bool {
    cfg.cookie_secure
        || headers
            .get("x-forwarded-proto")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|p| {
                p.split(',')
                    .next()
                    .is_some_and(|first| first.trim().eq_ignore_ascii_case("https"))
            })
        || headers
            .get("forwarded")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|f| f.to_ascii_lowercase().contains("proto=https"))
}

fn parse_xff_right_to_left(headers: &HeaderMap, trusted_proxy_hops: usize) -> Option<IpAddr> {
    let target_idx = trusted_proxy_hops.checked_sub(1)?;
    let mut idx = 0usize;
    for hv in headers.get_all("x-forwarded-for").iter().rev() {
        let raw = hv.to_str().ok()?;
        for part in raw.rsplit(',') {
            if idx == target_idx {
                return part.trim().parse::<IpAddr>().ok().map(canonical_ip);
            }
            idx += 1;
        }
    }
    None
}

fn extract_client_ip_key(
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: &HeaderMap,
    trusted_proxy_hops: usize,
) -> String {
    let Some(ConnectInfo(sa)) = connect_info else {
        return "loopback".to_string();
    };
    let peer_ip = canonical_ip(sa.ip());
    if trusted_proxy_hops > 0 && peer_ip.is_loopback() {
        if let Some(fwd) = parse_xff_right_to_left(headers, trusted_proxy_hops) {
            return fwd.to_string();
        }
    }
    peer_ip.to_string()
}

fn extract_sid_cookie(headers: &HeaderMap) -> Option<String> {
    let cookie_hdr = headers.get(header::COOKIE).and_then(|v| v.to_str().ok())?;
    for pair in cookie_hdr.split(';') {
        if let Some((k, v)) = pair.trim().split_once('=') {
            if k.trim() == "SID" {
                let sid = v.trim();
                if !sid.is_empty() {
                    return Some(sid.to_string());
                }
            }
        }
    }
    None
}

async fn resolve_expected_password(st: &QbitRouterState) -> Option<SecretString> {
    let raw = match st.backend.effective_password().await {
        Some(pw) => Some(pw),
        None => st.cfg.password.clone(),
    };
    raw.filter(|t| !t.expose_secret().trim().is_empty())
}

fn password_generation_digest(expected: Option<&SecretString>) -> [u8; 32] {
    let mut hasher = Sha256::new();
    match expected {
        Some(pw) => {
            hasher.update(b"pw:");
            hasher.update(pw.expose_secret().as_bytes());
        }
        None => {
            hasher.update(b"anon:");
        }
    }
    hasher.finalize().into()
}

fn too_many_requests_response(retry_after: u64) -> Response {
    let mut resp_headers = HeaderMap::new();
    if let Ok(val) = retry_after.to_string().parse() {
        resp_headers.insert(header::RETRY_AFTER, val);
    }
    (
        StatusCode::TOO_MANY_REQUESTS,
        resp_headers,
        "Too many failed login attempts. Try again later.",
    )
        .into_response()
}

async fn check_qbit_auth(
    st: &QbitRouterState,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: &HeaderMap,
) -> std::result::Result<(), Response> {
    let expected_pw = resolve_expected_password(st).await;
    let auth_enabled = !st.cfg.allow_anonymous || expected_pw.is_some();

    if has_explicit_token_auth(headers) {
        if !auth_enabled {
            return Ok(());
        }
        let client_ip =
            extract_client_ip_key(connect_info, headers, st.backend.trusted_proxy_hops());
        if let Some(retry_after) = st.login_throttle.check_locked(&client_ip) {
            return Err(too_many_requests_response(retry_after));
        }
        if st.backend.check_preauthenticated_request(headers).await {
            st.login_throttle.record_success(&client_ip);
            return Ok(());
        }
        st.login_throttle.record_failure(&client_ip);
        return Err((StatusCode::FORBIDDEN, "Forbidden").into_response());
    }

    if st.backend.check_preauthenticated_request(headers).await {
        return Ok(());
    }
    if expected_pw.is_none() && st.cfg.allow_anonymous {
        return Ok(());
    }
    if let Some(sid) = extract_sid_cookie(headers) {
        let digest = password_generation_digest(expected_pw.as_ref());
        if st.sessions.validate(&sid, &digest) {
            return Ok(());
        }
    }
    Err((StatusCode::FORBIDDEN, "Forbidden").into_response())
}

async fn qbit_auth_middleware(
    State(st): State<QbitRouterState>,
    req: AxumRequest,
    next: Next,
) -> Response {
    let connect_info = req.extensions().get::<ConnectInfo<SocketAddr>>().cloned();
    if let Err(resp) = check_qbit_auth(&st, connect_info, req.headers()).await {
        return resp;
    }
    next.run(req).await
}

fn effective_cookie_path(cfg: &QbitCompatConfig) -> &str {
    let p = cfg.cookie_path.trim();
    if p.is_empty() || !p.starts_with('/') {
        "/"
    } else {
        p
    }
}

async fn qbit_login(
    State(st): State<QbitRouterState>,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let mut username = String::new();
    let mut password = String::new();
    for (k, v) in url::form_urlencoded::parse(&body) {
        if k == "username" {
            username = v.into_owned();
        } else if k == "password" {
            password = v.into_owned();
        }
    }

    let expected_pw = resolve_expected_password(&st).await;
    let auth_enabled = !st.cfg.allow_anonymous || expected_pw.is_some();
    let client_ip = extract_client_ip_key(
        connect_info.map(|Extension(ci)| ci),
        &headers,
        st.backend.trusted_proxy_hops(),
    );

    if auth_enabled {
        if let Some(retry_after) = st.login_throttle.check_locked(&client_ip) {
            return too_many_requests_response(retry_after);
        }
    }

    if let Some(ref expected) = expected_pw {
        let user_ok = verify_username(&username, &st.cfg);
        let pass_ok = constant_time_secret_eq(&password, expected.expose_secret());
        if !(user_ok & pass_ok) {
            st.login_throttle.record_failure(&client_ip);
            return (StatusCode::OK, "Fails.").into_response();
        }
    } else if !st.cfg.allow_anonymous {
        st.login_throttle.record_failure(&client_ip);
        return (StatusCode::OK, "Fails.").into_response();
    }

    if auth_enabled {
        st.login_throttle.record_success(&client_ip);
    }

    let digest = password_generation_digest(expected_pw.as_ref());
    let sid = st.sessions.mint(digest);
    let secure_attr = if is_request_secure(&headers, &st.cfg) {
        "; Secure"
    } else {
        ""
    };
    let cookie_path = effective_cookie_path(&st.cfg);

    let mut resp_headers = HeaderMap::new();
    if let Ok(val) =
        format!("SID={sid}; Path={cookie_path}; HttpOnly; SameSite=Strict{secure_attr}").parse()
    {
        resp_headers.insert(header::SET_COOKIE, val);
    }
    (StatusCode::OK, resp_headers, "Ok.").into_response()
}

async fn qbit_logout(State(st): State<QbitRouterState>, headers: HeaderMap) -> Response {
    if let Some(sid) = extract_sid_cookie(&headers) {
        st.sessions.revoke(&sid);
    }
    let secure_attr = if is_request_secure(&headers, &st.cfg) {
        "; Secure"
    } else {
        ""
    };
    let cookie_path = effective_cookie_path(&st.cfg);
    let mut resp_headers = HeaderMap::new();
    if let Ok(val) =
        format!("SID=; Path={cookie_path}; HttpOnly; SameSite=Strict; Max-Age=0{secure_attr}")
            .parse()
    {
        resp_headers.insert(header::SET_COOKIE, val);
    }
    (StatusCode::OK, resp_headers, "Ok.").into_response()
}

async fn qbit_app_version() -> Response {
    (StatusCode::OK, "v5.0.0").into_response()
}

async fn qbit_webapi_version() -> Response {
    (StatusCode::OK, "2.11.2").into_response()
}

async fn qbit_app_build_info() -> Response {
    Json(json!({
        "qt": "6.7.0",
        "libtorrent": "2.0.11.0",
        "boost": "1.86.0",
        "openssl": "3.0.15",
        "zlib": "1.3.1",
        "bitness": 64,
        "platform": std::env::consts::OS,
    }))
    .into_response()
}

async fn qbit_app_default_save_path(State(st): State<QbitRouterState>) -> Response {
    let settings = st.backend.runtime_settings().await.unwrap_or_default();
    (StatusCode::OK, settings.download_dir).into_response()
}

fn map_qbit_state(t: &TransferInfo) -> String {
    if let Some(ref raw) = t.client_state {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            // Align WebAPI 2.11.2 (qBit v5.0+) state names even if a legacy backend emits v4 names.
            return match trimmed {
                "pausedUP" => "stoppedUP".to_string(),
                "pausedDL" => "stoppedDL".to_string(),
                other => other.to_string(),
            };
        }
    }
    let s = match t.state {
        TransferState::Downloading => "downloading",
        TransferState::FetchingMetadata => "metaDL",
        TransferState::Seeding | TransferState::Completed => "uploading",
        TransferState::Paused => {
            if t.progress >= 1.0 {
                "stoppedUP"
            } else {
                "stoppedDL"
            }
        }
        TransferState::Checking => {
            if t.progress >= 1.0 {
                "checkingUP"
            } else {
                "checkingDL"
            }
        }
        TransferState::Queued => {
            if t.progress >= 1.0 {
                "queuedUP"
            } else {
                "queuedDL"
            }
        }
        TransferState::Error => "error",
    };
    s.to_string()
}

fn compute_content_path(t: &TransferInfo) -> String {
    if t.files.len() == 1 {
        return t.files[0].path.to_string_lossy().to_string();
    }
    t.save_path.join(&t.name).to_string_lossy().to_string()
}

fn compute_eta(amount_left: u64, dl_speed: u64, progress: f64) -> u64 {
    if amount_left == 0 || progress >= 1.0 || dl_speed == 0 {
        return QBIT_ETA_INFINITY;
    }
    (amount_left / dl_speed).min(QBIT_ETA_INFINITY)
}

fn infer_piece_size(total_bytes: u64, pieces_num: u64) -> u64 {
    if total_bytes == 0 || pieces_num == 0 {
        return 0;
    }
    if pieces_num == 1 {
        return total_bytes;
    }
    let min_piece = total_bytes.div_ceil(pieces_num);
    if let Some(pow2) = min_piece.checked_next_power_of_two() {
        if (pieces_num - 1).saturating_mul(pow2) < total_bytes
            && pieces_num.saturating_mul(pow2) >= total_bytes
        {
            return pow2;
        }
    }
    min_piece
}

fn parse_timestamp_opt(v: Option<&Value>) -> Option<i64> {
    match v {
        Some(Value::Number(n)) => n.as_i64(),
        Some(Value::String(s)) => DateTime::parse_from_rfc3339(s.trim())
            .ok()
            .map(|dt| dt.timestamp())
            .or_else(|| s.trim().parse::<i64>().ok()),
        _ => None,
    }
}

fn extract_peer_counts(detail: Option<&Value>, telem: Option<&Value>) -> (u64, u64, u64, u64) {
    let mut connected_seeds: u64 = 0;
    let mut connected_leechs: u64 = 0;
    let mut had_peers_array = false;
    if let Some(peers) = detail
        .and_then(|d| d.get("peers"))
        .and_then(Value::as_array)
    {
        had_peers_array = true;
        for p in peers {
            let prog = p.get("progress").and_then(Value::as_f64).unwrap_or(0.0);
            if prog >= 1.0 {
                connected_seeds = connected_seeds.saturating_add(1);
            } else {
                connected_leechs = connected_leechs.saturating_add(1);
            }
        }
    }
    if !had_peers_array {
        if let Some(cp) = telem
            .and_then(|t| t.get("connected_peers"))
            .and_then(Value::as_u64)
        {
            connected_leechs = cp;
        }
    }

    let mut complete: u64 = 0;
    let mut incomplete: u64 = 0;
    if let Some(trackers) = detail
        .and_then(|d| d.get("trackers"))
        .and_then(Value::as_array)
    {
        for tr in trackers {
            if let Some(s) = tr.get("num_seeds").and_then(Value::as_i64) {
                if s > 0 {
                    complete = complete.max(s as u64);
                }
            }
            if let Some(l) = tr.get("num_leeches").and_then(Value::as_i64) {
                if l > 0 {
                    incomplete = incomplete.max(l as u64);
                }
            }
        }
    }
    if (complete == 0 || incomplete == 0) && telem.is_some() {
        if let Some(announces) = telem
            .and_then(|t| t.get("recent_announces"))
            .and_then(Value::as_array)
        {
            for ann in announces.iter().rev() {
                if complete == 0 {
                    if let Some(s) = ann.get("seeders").and_then(Value::as_u64) {
                        complete = s;
                    }
                }
                if incomplete == 0 {
                    if let Some(l) = ann.get("leechers").and_then(Value::as_u64) {
                        incomplete = l;
                    }
                }
                if complete > 0 && incomplete > 0 {
                    break;
                }
            }
        }
    }
    if complete == 0 {
        complete = connected_seeds;
    }
    if incomplete == 0 {
        incomplete = telem
            .and_then(|t| t.get("candidate_peers"))
            .and_then(Value::as_u64)
            .unwrap_or(0)
            .max(connected_leechs);
    }

    (connected_seeds, connected_leechs, complete, incomplete)
}

fn extract_telemetry_torrents_map(telem: Option<&Value>) -> HashMap<String, Value> {
    let mut map = HashMap::new();
    if let Some(arr) = telem
        .and_then(|v| v.get("torrents"))
        .and_then(Value::as_array)
    {
        for item in arr {
            if let Some(ih) = item.get("info_hash").and_then(Value::as_str) {
                map.insert(ih.to_ascii_lowercase(), item.clone());
            }
        }
    }
    map
}

async fn collect_inspect_details(
    backend: &dyn QbitCompatBackend,
    transfers: &[TransferInfo],
) -> HashMap<String, Value> {
    let mut details = HashMap::new();
    if transfers.len() > MAX_INSPECT_ENRICH_COUNT {
        return details;
    }
    for t in transfers {
        if let Ok(detail) = backend.inspect_transfer(&t.info_hash).await {
            details.insert(t.info_hash.to_ascii_lowercase(), detail);
        }
    }
    details
}

fn to_qbit_torrent_json_enriched(
    t: TransferInfo,
    detail: Option<&Value>,
    telem: Option<&Value>,
) -> Value {
    let state = map_qbit_state(&t);
    let save_path_str = t.save_path.to_string_lossy().to_string();
    let content_path = detail
        .and_then(|d| d.get("content_path"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| compute_content_path(&t));
    let completed = telem
        .and_then(|v| v.get("verified_bytes"))
        .and_then(Value::as_u64)
        .unwrap_or_else(|| {
            if t.progress >= 1.0 {
                t.total_bytes
            } else {
                t.downloaded_bytes.min(t.total_bytes)
            }
        });
    let amount_left = t.total_bytes.saturating_sub(completed);
    let eta = compute_eta(amount_left, t.download_rate_bps, t.progress);
    let last_activity = detail
        .and_then(|d| parse_timestamp_opt(d.get("last_activity_at")))
        .or_else(|| t.last_activity_at.map(|d| d.timestamp()))
        .unwrap_or_else(|| t.added_at.timestamp());
    let time_active = if let Some(comp) = t.completed_at {
        let dl_secs = (comp.timestamp() - t.added_at.timestamp()).max(0) as u64;
        t.seed_time_secs.max(dl_secs)
    } else if t.state == TransferState::Paused {
        t.seed_time_secs
    } else {
        let elapsed = (Utc::now().timestamp() - t.added_at.timestamp()).max(0) as u64;
        t.seed_time_secs.max(elapsed)
    };
    let ratio_limit = detail
        .and_then(|d| d.get("ratio_limit"))
        .and_then(Value::as_f64)
        .or(t.ratio_limit)
        .unwrap_or(-2.0);
    let seeding_time_limit = detail
        .and_then(|d| d.get("seeding_time_limit_mins"))
        .and_then(Value::as_i64)
        .or(t.seeding_time_limit_mins)
        .unwrap_or(-2);
    let inactive_seeding_time_limit = detail
        .and_then(|d| d.get("inactive_seeding_time_limit_mins"))
        .and_then(Value::as_i64)
        .or(t.inactive_seeding_time_limit_mins)
        .unwrap_or(-2);
    let tracker = t
        .tracker_domain
        .as_ref()
        .map(|d| format!("https://{d}/announce"))
        .unwrap_or_default();
    let dl_limit = detail
        .and_then(|d| d.get("download_limit_bps"))
        .and_then(Value::as_i64)
        .unwrap_or(-1);
    let up_limit = detail
        .and_then(|d| d.get("upload_limit_bps"))
        .and_then(Value::as_i64)
        .unwrap_or(-1);
    let queue_position = detail
        .and_then(|d| d.get("queue_position"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let (num_seeds, num_leechs, num_complete, num_incomplete) = extract_peer_counts(detail, telem);
    let availability = if t.progress >= 1.0 {
        1.0 + (num_seeds as f64)
    } else if num_seeds > 0 {
        (num_seeds as f64) + t.progress
    } else {
        t.progress
    };
    let auto_tmm = detail
        .and_then(|d| d.get("auto_tmm"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let seq_dl = detail
        .and_then(|d| d.get("sequential_download"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let f_l_piece_prio = detail
        .and_then(|d| d.get("first_last_piece_prio"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let force_start = detail
        .and_then(|d| d.get("force_start"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let super_seeding = detail
        .and_then(|d| d.get("super_seeding"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let infohash_v2 = detail
        .and_then(|d| d.get("info_hash_v2"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(if t.info_hash.len() == 64 {
            t.info_hash.as_str()
        } else {
            ""
        });

    let mut obj = serde_json::Map::with_capacity(44);
    obj.insert("hash".into(), json!(t.info_hash));
    obj.insert(
        "infohash_v1".into(),
        json!(if t.info_hash.len() == 40 {
            t.info_hash.as_str()
        } else {
            ""
        }),
    );
    obj.insert("infohash_v2".into(), json!(infohash_v2));
    obj.insert("name".into(), json!(t.name));
    obj.insert("state".into(), json!(state));
    obj.insert("category".into(), json!(t.category.unwrap_or_default()));
    obj.insert("tags".into(), json!(t.tags.join(", ")));
    obj.insert("save_path".into(), json!(save_path_str));
    obj.insert("content_path".into(), json!(content_path));
    obj.insert("size".into(), json!(t.total_bytes));
    obj.insert("total_size".into(), json!(t.total_bytes));
    obj.insert("completed".into(), json!(completed));
    obj.insert("amount_left".into(), json!(amount_left));
    obj.insert("eta".into(), json!(eta));
    obj.insert("time_active".into(), json!(time_active));
    obj.insert("availability".into(), json!(availability));
    obj.insert("downloaded".into(), json!(t.downloaded_bytes));
    obj.insert("uploaded".into(), json!(t.uploaded_bytes));
    obj.insert("dlspeed".into(), json!(t.download_rate_bps));
    obj.insert("upspeed".into(), json!(t.upload_rate_bps));
    obj.insert("progress".into(), json!(t.progress));
    obj.insert("ratio".into(), json!(t.ratio));
    obj.insert("ratio_limit".into(), json!(ratio_limit));
    obj.insert("seeding_time".into(), json!(t.seed_time_secs));
    obj.insert("seeding_time_limit".into(), json!(seeding_time_limit));
    obj.insert(
        "inactive_seeding_time_limit".into(),
        json!(inactive_seeding_time_limit),
    );
    obj.insert("added_on".into(), json!(t.added_at.timestamp()));
    obj.insert(
        "completion_on".into(),
        json!(t.completed_at.map(|d| d.timestamp()).unwrap_or(-1)),
    );
    obj.insert("last_activity".into(), json!(last_activity));
    obj.insert("tracker".into(), json!(tracker));
    obj.insert("dl_limit".into(), json!(dl_limit));
    obj.insert("up_limit".into(), json!(up_limit));
    obj.insert("priority".into(), json!(queue_position));
    obj.insert("num_seeds".into(), json!(num_seeds));
    obj.insert("num_leechs".into(), json!(num_leechs));
    obj.insert("num_complete".into(), json!(num_complete));
    obj.insert("num_incomplete".into(), json!(num_incomplete));
    obj.insert("auto_tmm".into(), json!(auto_tmm));
    obj.insert("seq_dl".into(), json!(seq_dl));
    obj.insert("f_l_piece_prio".into(), json!(f_l_piece_prio));
    obj.insert("force_start".into(), json!(force_start));
    obj.insert("super_seeding".into(), json!(super_seeding));
    Value::Object(obj)
}

async fn qbit_torrents_info(
    State(st): State<QbitRouterState>,
    uri: axum::http::Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let params = match parse_read_params_map(&uri, &headers, &body) {
        Ok(m) => m,
        Err(r) => return r,
    };
    let q = match QbitInfoQuery::from_params(&params) {
        Ok(q) => q,
        Err(r) => return r,
    };
    let cached = match st.backend.list_transfers_cached().await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };

    let wanted_hashes: Option<Vec<String>> = q.hashes.as_ref().and_then(|hashes| {
        if hashes.trim().eq_ignore_ascii_case("all") {
            return None;
        }
        let parsed: Vec<String> = hashes
            .split('|')
            .map(|h| h.trim().to_ascii_lowercase())
            .filter(|h| !h.is_empty())
            .collect();
        if parsed.is_empty() {
            None
        } else {
            Some(parsed)
        }
    });

    let mut filtered: Vec<TransferInfo> = cached
        .iter()
        .filter(|t| {
            if let Some(ref cat) = q.category {
                if cat.is_empty() {
                    if !t
                        .category
                        .as_deref()
                        .map(str::trim)
                        .is_none_or(str::is_empty)
                    {
                        return false;
                    }
                } else if !t
                    .category
                    .as_deref()
                    .is_some_and(|c| c.eq_ignore_ascii_case(cat))
                {
                    return false;
                }
            }
            if let Some(ref tag) = q.tag {
                if tag.is_empty() {
                    if !t.tags.is_empty() {
                        return false;
                    }
                } else if !t.tags.iter().any(|tg| tg.eq_ignore_ascii_case(tag)) {
                    return false;
                }
            }
            if let Some(ref wanted) = wanted_hashes {
                if !wanted.contains(&t.info_hash.to_ascii_lowercase()) {
                    return false;
                }
            }
            if let Some(ref flt) = q.filter {
                match flt.to_ascii_lowercase().as_str() {
                    "downloading" if t.state != TransferState::Downloading => return false,
                    "seeding"
                        if !matches!(
                            t.state,
                            TransferState::Seeding | TransferState::Completed
                        ) =>
                    {
                        return false
                    }
                    "paused" | "stopped" if t.state != TransferState::Paused => return false,
                    "completed" if t.progress < 1.0 => return false,
                    "active" if t.download_rate_bps == 0 && t.upload_rate_bps == 0 => return false,
                    "inactive" if t.download_rate_bps > 0 || t.upload_rate_bps > 0 => return false,
                    "errored" if t.state != TransferState::Error => return false,
                    _ => {}
                }
            }
            true
        })
        .cloned()
        .collect();

    if let Some(ref sort_key) = q.sort {
        match sort_key.as_str() {
            "name" => filtered.sort_by(|a, b| a.name.cmp(&b.name)),
            "size" => filtered.sort_by_key(|t| t.total_bytes),
            "progress" => filtered.sort_by(|a, b| a.progress.total_cmp(&b.progress)),
            "added_on" => filtered.sort_by_key(|t| t.added_at),
            "ratio" => filtered.sort_by(|a, b| a.ratio.total_cmp(&b.ratio)),
            "dlspeed" => filtered.sort_by_key(|t| t.download_rate_bps),
            "upspeed" => filtered.sort_by_key(|t| t.upload_rate_bps),
            "seeding_time" => filtered.sort_by_key(|t| t.seed_time_secs),
            _ => {}
        }
    }
    if q.reverse.unwrap_or(false) {
        filtered.reverse();
    }

    let total = filtered.len();
    let start = match q.offset {
        Some(off) if off < 0 => {
            let abs = usize::try_from(off.unsigned_abs()).unwrap_or(usize::MAX);
            total.saturating_sub(abs)
        }
        Some(off) => usize::try_from(off).unwrap_or(usize::MAX),
        None => 0,
    };
    let paged: Vec<TransferInfo> = match q.limit {
        Some(limit) if limit > 0 => filtered.into_iter().skip(start).take(limit).collect(),
        _ => filtered.into_iter().skip(start).collect(),
    };
    let telem_val = st.backend.bt_native_telemetry().await.ok();
    let telem_map = extract_telemetry_torrents_map(telem_val.as_ref());
    let detail_map = collect_inspect_details(st.backend.as_ref(), &paged).await;
    let out: Vec<Value> = paged
        .into_iter()
        .map(|t| {
            let key = t.info_hash.to_ascii_lowercase();
            to_qbit_torrent_json_enriched(t, detail_map.get(&key), telem_map.get(&key))
        })
        .collect();
    Json(Value::Array(out)).into_response()
}

#[derive(Default, Debug)]
struct ParsedAddPayload {
    torrent_files: Vec<Vec<u8>>,
    urls: Vec<String>,
    category: Option<String>,
    save_path_raw: Option<String>,
    tags: Vec<String>,
    paused: bool,
    skip_hash_check: bool,
    auto_tmm: Option<bool>,
    content_layout: Option<TransferContentLayout>,
    ratio_limit: Option<f64>,
    seeding_time_limit_mins: Option<i64>,
    inactive_seeding_time_limit_mins: Option<i64>,
    dl_limit: Option<i64>,
    up_limit: Option<i64>,
    sequential_download: Option<bool>,
    first_last_piece_prio: Option<bool>,
}

fn parse_bool_flag(raw: &str) -> Option<bool> {
    let s = raw.trim().to_ascii_lowercase();
    match s.as_str() {
        "true" | "1" => Some(true),
        "false" | "0" => Some(false),
        _ => None,
    }
}

impl ParsedAddPayload {
    fn apply_field(&mut self, key: &str, val: &str) {
        let trimmed = val.trim();
        match key {
            "urls" => {
                for u in val.lines().map(str::trim).filter(|u| !u.is_empty()) {
                    self.urls.push(u.to_string());
                }
            }
            "category" if !trimmed.is_empty() => {
                self.category = Some(trimmed.to_string());
            }
            "savepath" if !trimmed.is_empty() => {
                self.save_path_raw = Some(trimmed.to_string());
            }
            "tags" => {
                self.tags.extend(
                    val.split(',')
                        .map(|t| t.trim().to_string())
                        .filter(|t| !t.is_empty()),
                );
            }
            "paused" | "stopped" => {
                if parse_bool_flag(val) == Some(true) {
                    self.paused = true;
                }
            }
            "skip_checking" => {
                if parse_bool_flag(val) == Some(true) {
                    self.skip_hash_check = true;
                }
            }
            "autoTMM" => {
                if let Some(b) = parse_bool_flag(val) {
                    self.auto_tmm = Some(b);
                }
            }
            "contentLayout" => {
                if let Some(layout) = TransferContentLayout::parse(val) {
                    self.content_layout = Some(layout);
                }
            }
            "root_folder" if self.content_layout.is_none() => {
                if let Some(b) = parse_bool_flag(val) {
                    self.content_layout = Some(if b {
                        TransferContentLayout::Subfolder
                    } else {
                        TransferContentLayout::NoSubfolder
                    });
                }
            }
            "ratioLimit" => {
                if let Ok(r) = trimmed.parse::<f64>() {
                    self.ratio_limit = Some(r);
                }
            }
            "seedingTimeLimit" => {
                if let Ok(m) = trimmed.parse::<i64>() {
                    self.seeding_time_limit_mins = Some(m);
                }
            }
            "inactiveSeedingTimeLimit" => {
                if let Ok(m) = trimmed.parse::<i64>() {
                    self.inactive_seeding_time_limit_mins = Some(m);
                }
            }
            "dlLimit" => {
                if let Ok(v) = trimmed.parse::<i64>() {
                    self.dl_limit = Some(v);
                }
            }
            "upLimit" => {
                if let Ok(v) = trimmed.parse::<i64>() {
                    self.up_limit = Some(v);
                }
            }
            "sequentialDownload" => {
                if let Some(b) = parse_bool_flag(val) {
                    self.sequential_download = Some(b);
                }
            }
            "firstLastPiecePrio" => {
                if let Some(b) = parse_bool_flag(val) {
                    self.first_last_piece_prio = Some(b);
                }
            }
            _ => {}
        }
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn split_semicolon_params(raw: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut in_quotes = false;
    let mut escaped = false;
    let mut start = 0usize;
    for (idx, ch) in raw.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_quotes => escaped = true,
            '"' => in_quotes = !in_quotes,
            ';' if !in_quotes => {
                parts.push(&raw[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
    }
    parts.push(&raw[start..]);
    parts
}

fn unquote_param_value(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(inner) = trimmed.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                if let Some(next) = chars.next() {
                    out.push(next);
                }
            } else {
                out.push(c);
            }
        }
        out
    } else {
        trimmed.to_string()
    }
}

fn extract_boundary(content_type: &str) -> Option<String> {
    let parts = split_semicolon_params(content_type);
    let media_type = parts.first()?.trim();
    if !media_type.eq_ignore_ascii_case("multipart/form-data") {
        return None;
    }
    for param in parts.into_iter().skip(1) {
        let Some((k, v)) = param.split_once('=') else {
            continue;
        };
        if k.trim().eq_ignore_ascii_case("boundary") {
            let boundary = unquote_param_value(v);
            if !boundary.is_empty()
                && boundary.len() <= 70
                && !boundary.contains(['\r', '\n', '\0'])
            {
                return Some(boundary);
            }
            return None;
        }
    }
    None
}

fn parse_content_disposition_name(hdr_bytes: &[u8]) -> Option<String> {
    let hdr_str = std::str::from_utf8(hdr_bytes).ok()?;
    for line in hdr_str.split(['\r', '\n']).filter(|l| !l.trim().is_empty()) {
        let Some((hdr_name, hdr_val)) = line.split_once(':') else {
            continue;
        };
        if !hdr_name.trim().eq_ignore_ascii_case("content-disposition") {
            continue;
        }
        let params = split_semicolon_params(hdr_val);
        let disp_type = params.first().map(|s| s.trim()).unwrap_or("");
        if !disp_type.eq_ignore_ascii_case("form-data") {
            continue;
        }
        for p in params.into_iter().skip(1) {
            let Some((pk, pv)) = p.split_once('=') else {
                continue;
            };
            if pk.trim().eq_ignore_ascii_case("name") {
                return Some(unquote_param_value(pv));
            }
        }
    }
    None
}

enum BoundaryKind {
    PartBodyStart(usize),
    CloseDelimiter,
}

fn classify_boundary_tail(after_marker: &[u8], base_offset: usize) -> Option<BoundaryKind> {
    if after_marker.starts_with(b"--") {
        return Some(BoundaryKind::CloseDelimiter);
    }
    let mut skip = 0usize;
    while skip < after_marker.len() && matches!(after_marker[skip], b' ' | b'\t') {
        skip += 1;
    }
    if after_marker[skip..].starts_with(b"\r\n") {
        Some(BoundaryKind::PartBodyStart(base_offset + skip + 2))
    } else if after_marker[skip..].starts_with(b"\n") {
        Some(BoundaryKind::PartBodyStart(base_offset + skip + 1))
    } else {
        None
    }
}

/// Strict RFC 7578 `multipart/form-data` parser preserving binary `.torrent` payloads byte-for-byte.
fn parse_multipart_add(
    body: &[u8],
    boundary: &str,
) -> std::result::Result<ParsedAddPayload, String> {
    if boundary.is_empty() || boundary.contains(['\r', '\n', '\0']) {
        return Err("invalid multipart boundary".into());
    }
    let marker = format!("--{boundary}");
    let marker_bytes = marker.as_bytes();

    let mut cursor = {
        let mut found = None;
        if body.starts_with(marker_bytes) {
            if let Some(kind) =
                classify_boundary_tail(&body[marker_bytes.len()..], marker_bytes.len())
            {
                found = Some(kind);
            }
        }
        if found.is_none() {
            let mut search_from = 0usize;
            while let Some(rel) = find_subslice(&body[search_from..], marker_bytes) {
                let abs = search_from + rel;
                let line_start_ok =
                    abs == 0 || body[..abs].ends_with(b"\r\n") || body[..abs].ends_with(b"\n");
                if line_start_ok {
                    if let Some(kind) = classify_boundary_tail(
                        &body[abs + marker_bytes.len()..],
                        abs + marker_bytes.len(),
                    ) {
                        found = Some(kind);
                        break;
                    }
                }
                search_from = abs + marker_bytes.len();
            }
        }
        match found {
            Some(BoundaryKind::PartBodyStart(off)) => off,
            Some(BoundaryKind::CloseDelimiter) => return Ok(ParsedAddPayload::default()),
            None => return Err("missing initial multipart boundary".into()),
        }
    };

    let mut parsed = ParsedAddPayload::default();
    let mut closed = false;

    while cursor < body.len() {
        let (hdr_end, data_start) = if let Some(rel) = find_subslice(&body[cursor..], b"\r\n\r\n") {
            (cursor + rel, cursor + rel + 4)
        } else if let Some(rel) = find_subslice(&body[cursor..], b"\n\n") {
            (cursor + rel, cursor + rel + 2)
        } else {
            return Err("malformed multipart headers".into());
        };
        let hdr_bytes = &body[cursor..hdr_end];
        let name = parse_content_disposition_name(hdr_bytes).ok_or_else(|| {
            "multipart part missing Content-Disposition form-data name".to_string()
        })?;

        let mut search_from = data_start;
        let mut next_match: Option<(usize, BoundaryKind)> = None;
        while let Some(rel) = find_subslice(&body[search_from..], marker_bytes) {
            let marker_abs = search_from + rel;
            let pre_len =
                if marker_abs >= data_start + 2 && &body[marker_abs - 2..marker_abs] == b"\r\n" {
                    Some(2usize)
                } else if marker_abs > data_start && body[marker_abs - 1] == b'\n' {
                    Some(1usize)
                } else {
                    None
                };
            if let Some(pl) = pre_len {
                let after = marker_abs + marker_bytes.len();
                if let Some(kind) = classify_boundary_tail(&body[after..], after) {
                    next_match = Some((marker_abs - pl, kind));
                    break;
                }
            }
            search_from = marker_abs + marker_bytes.len();
        }

        let (part_end, kind) = next_match
            .ok_or_else(|| "unterminated multipart part (missing boundary)".to_string())?;
        let part_data = &body[data_start..part_end];

        match name.as_str() {
            "torrents" | "torrent" => {
                if !part_data.is_empty() {
                    parsed.torrent_files.push(part_data.to_vec());
                }
            }
            other => {
                let s = String::from_utf8_lossy(part_data);
                parsed.apply_field(other, &s);
            }
        }

        match kind {
            BoundaryKind::PartBodyStart(next_off) => {
                cursor = next_off;
            }
            BoundaryKind::CloseDelimiter => {
                closed = true;
                break;
            }
        }
    }

    if !closed {
        return Err("missing closing multipart boundary".into());
    }
    Ok(parsed)
}

fn parse_urlencoded_add(body: &[u8]) -> ParsedAddPayload {
    let mut parsed = ParsedAddPayload::default();
    for (k, v) in url::form_urlencoded::parse(body) {
        parsed.apply_field(k.as_ref(), v.as_ref());
    }
    parsed
}

fn lexical_normalize(path: &Path) -> std::result::Result<PathBuf, &'static str> {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                return Err("savepath must not contain '..' traversal segments")
            }
            Component::Normal(seg) => out.push(seg),
        }
    }
    Ok(out)
}

/// Resolve an existing ancestor via `symlink_metadata` so broken symlinks are caught and rejected
/// instead of being treated as non-existent path components.
fn canonicalize_with_existing_ancestor(path: &Path) -> std::result::Result<PathBuf, &'static str> {
    let normalized = lexical_normalize(path)?;
    let abs = if normalized.is_absolute() {
        normalized
    } else {
        std::env::current_dir()
            .map_err(|_| "failed to resolve working directory")?
            .join(&normalized)
    };
    let mut existing = abs.as_path();
    let mut suffix: Vec<std::ffi::OsString> = Vec::new();
    loop {
        match std::fs::symlink_metadata(existing) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    let target = std::fs::canonicalize(existing)
                        .map_err(|_| "savepath traverses a broken or unresolvable symlink")?;
                    let mut resolved = target;
                    for seg in suffix.into_iter().rev() {
                        resolved.push(seg);
                    }
                    return Ok(resolved);
                }
                break;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let Some(name) = existing.file_name() else {
                    break;
                };
                suffix.push(name.to_os_string());
                let Some(parent) = existing.parent() else {
                    break;
                };
                existing = parent;
            }
            Err(_) => return Err("savepath traverses an inaccessible or invalid filesystem entry"),
        }
    }
    let mut resolved = match std::fs::symlink_metadata(existing) {
        Ok(_) => std::fs::canonicalize(existing)
            .map_err(|_| "savepath traverses a broken or unresolvable symlink")?,
        Err(_) => existing.to_path_buf(),
    };
    for seg in suffix.into_iter().rev() {
        resolved.push(seg);
    }
    Ok(resolved)
}

/// Verify that `raw` stays strictly contained within one of `download_roots` with zero
/// `..` traversal, control characters, or symlink/broken-symlink escapes.
pub fn validate_and_resolve_savepath(
    raw: &str,
    download_roots: &[PathBuf],
) -> std::result::Result<PathBuf, &'static str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("savepath must not be empty");
    }
    if trimmed.bytes().any(|b| b == 0 || b < 0x20) {
        return Err("savepath contains invalid control or null characters");
    }
    let req_path = Path::new(trimmed);
    let _ = lexical_normalize(req_path)?;

    let mut resolved_roots = Vec::with_capacity(download_roots.len());
    for root in download_roots {
        if let Ok(r) = canonicalize_with_existing_ancestor(root) {
            resolved_roots.push(r);
        }
    }
    if resolved_roots.is_empty() {
        return Err("no configured download directories available");
    }

    if req_path.is_absolute() {
        let candidate = canonicalize_with_existing_ancestor(req_path)?;
        if resolved_roots
            .iter()
            .any(|root| candidate.starts_with(root))
        {
            return Ok(candidate);
        }
        return Err("savepath is outside configured download directories");
    }

    if let Ok(direct) = canonicalize_with_existing_ancestor(req_path) {
        if resolved_roots.iter().any(|root| direct.starts_with(root)) {
            return Ok(direct);
        }
    }
    let anchored = download_roots[0].join(req_path);
    let candidate = canonicalize_with_existing_ancestor(&anchored)?;
    if resolved_roots
        .iter()
        .any(|root| candidate.starts_with(root))
    {
        Ok(candidate)
    } else {
        Err("savepath is outside configured download directories")
    }
}

async fn qbit_torrents_add(
    State(st): State<QbitRouterState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");

    let parsed = if content_type
        .split(';')
        .next()
        .is_some_and(|m| m.trim().eq_ignore_ascii_case("multipart/form-data"))
    {
        let Some(boundary) = extract_boundary(content_type) else {
            return (StatusCode::BAD_REQUEST, "Invalid multipart boundary").into_response();
        };
        match parse_multipart_add(&body, &boundary) {
            Ok(p) => p,
            Err(e) => return (StatusCode::BAD_REQUEST, e).into_response(),
        }
    } else {
        parse_urlencoded_add(&body)
    };

    if parsed.torrent_files.is_empty() && parsed.urls.is_empty() {
        return (StatusCode::BAD_REQUEST, "No torrents or urls provided").into_response();
    }
    if parsed.urls.len() > MAX_TORRENT_URLS_PER_ADD {
        return json_err(
            StatusCode::BAD_REQUEST,
            format!("too many torrent URLs (max {MAX_TORRENT_URLS_PER_ADD})"),
        );
    }

    let settings = match st.backend.runtime_settings().await {
        Ok(s) => s,
        Err(e) => return monarr_err_response(&e),
    };
    let roots = settings.download_roots;

    let mut validated_save_path = if let Some(ref raw_save) = parsed.save_path_raw {
        match validate_and_resolve_savepath(raw_save, &roots) {
            Ok(p) => Some(p),
            Err(msg) => return json_err(StatusCode::BAD_REQUEST, msg),
        }
    } else {
        None
    };

    if validated_save_path.is_none() {
        if let Some(ref cat_name) = parsed.category {
            let cat_path = if let Some(ref b) = st.bridge.0 {
                b.list_categories()
                    .await
                    .ok()
                    .and_then(|cats| cats.into_iter().find(|c| c.name == *cat_name))
                    .map(|c| c.save_path)
            } else {
                st.overlay
                    .categories
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(cat_name)
                    .map(|c| c.save_path.clone())
            };
            if let Some(raw_cat_save) = cat_path.filter(|s| !s.trim().is_empty()) {
                match validate_and_resolve_savepath(&raw_cat_save, &roots) {
                    Ok(p) => validated_save_path = Some(p),
                    Err(msg) => return json_err(StatusCode::BAD_REQUEST, msg),
                }
            }
        }
    }

    let mut post_tune = serde_json::Map::new();
    if let Some(m) = parsed.inactive_seeding_time_limit_mins {
        post_tune.insert("inactive_seeding_time_limit_mins".into(), json!(m));
    }
    if let Some(v) = parsed.dl_limit {
        post_tune.insert("download_limit_bps".into(), json!(v));
    }
    if let Some(v) = parsed.up_limit {
        post_tune.insert("upload_limit_bps".into(), json!(v));
    }
    if let Some(b) = parsed.sequential_download {
        post_tune.insert("sequential_download".into(), json!(b));
    }
    if let Some(b) = parsed.first_last_piece_prio {
        post_tune.insert("first_last_piece_prio".into(), json!(b));
    }

    let mut sources: Vec<TransferSource> = parsed
        .torrent_files
        .into_iter()
        .map(TransferSource::TorrentBytes)
        .collect();

    let mut total_fetched_bytes: usize = 0;
    for raw_url in parsed.urls {
        let lower = raw_url.to_ascii_lowercase();
        if lower.starts_with("http://") || lower.starts_with("https://") {
            let remaining = MAX_TOTAL_FETCHED_ADD_BYTES.saturating_sub(total_fetched_bytes);
            if remaining == 0 {
                return json_err(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    format!("total fetched torrent payload exceeds {MAX_TOTAL_FETCHED_ADD_BYTES} byte limit"),
                );
            }
            let fetched = match st
                .backend
                .fetch_remote_torrent_url(&raw_url, MAX_TORRENT_URL_BYTES)
                .await
            {
                Some(res) => res,
                None => {
                    fetch_torrent_url_bytes(
                        &raw_url,
                        &st.fetch_policy,
                        st.backend.as_ref(),
                        remaining.min(MAX_TORRENT_URL_BYTES),
                    )
                    .await
                }
            };
            match fetched {
                Ok(bytes) => {
                    if bytes.len() > MAX_TORRENT_URL_BYTES
                        || total_fetched_bytes.saturating_add(bytes.len())
                            > MAX_TOTAL_FETCHED_ADD_BYTES
                    {
                        return json_err(
                            StatusCode::PAYLOAD_TOO_LARGE,
                            format!(
                                "total fetched torrent payload exceeds {MAX_TOTAL_FETCHED_ADD_BYTES} byte limit"
                            ),
                        );
                    }
                    total_fetched_bytes = total_fetched_bytes.saturating_add(bytes.len());
                    sources.push(TransferSource::TorrentBytes(bytes));
                }
                Err((status, msg)) => return json_err(status, msg),
            }
        } else if lower.starts_with("magnet:") {
            sources.push(TransferSource::Magnet(raw_url));
        } else {
            return json_err(
                StatusCode::BAD_REQUEST,
                "unsupported URL scheme; expected magnet:, http://, or https://",
            );
        }
    }

    for source in sources {
        let info = match st
            .backend
            .add_transfer(AddTransferRequest {
                source,
                save_path: validated_save_path.clone(),
                category: parsed.category.clone(),
                tags: parsed.tags.clone(),
                paused: parsed.paused,
                skip_hash_check: parsed.skip_hash_check,
                preferred_backend: None,
                tracker_hint: None,
                auto_tmm: parsed.auto_tmm,
                content_layout: parsed.content_layout,
                preferred_backend_name: None,
                initial_file_priorities: None,
                ratio_limit: parsed.ratio_limit,
                seeding_time_limit_mins: parsed.seeding_time_limit_mins,
            })
            .await
        {
            Ok(i) => i,
            Err(e) => return monarr_err_response(&e),
        };

        if !post_tune.is_empty() {
            if let Err(e) = st
                .backend
                .tune_transfer(&info.info_hash, Value::Object(post_tune.clone()))
                .await
            {
                st.backend.invalidate_transfers_cache().await;
                if !e.is_module_unavailable() {
                    return monarr_err_response(&e);
                }
            }
        }
    }

    st.backend.invalidate_transfers_cache().await;
    (StatusCode::OK, "Ok.").into_response()
}

fn parse_form_map(body: &[u8]) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for (k, v) in url::form_urlencoded::parse(body) {
        map.insert(k.into_owned(), v.into_owned());
    }
    map
}

fn parse_read_params_map(
    uri: &axum::http::Uri,
    headers: &HeaderMap,
    body: &[u8],
) -> std::result::Result<HashMap<String, String>, Response> {
    let mut map = HashMap::new();
    if let Some(q) = uri.query() {
        for (k, v) in url::form_urlencoded::parse(q.as_bytes()) {
            map.insert(k.into_owned(), v.into_owned());
        }
    }
    if !body.is_empty() {
        let content_type_ok = headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|ct| {
                ct.split(';').next().is_some_and(|m| {
                    m.trim()
                        .eq_ignore_ascii_case("application/x-www-form-urlencoded")
                })
            })
            .unwrap_or(true);
        if !content_type_ok {
            return Err(json_err(
                StatusCode::BAD_REQUEST,
                "unsupported Content-Type; expected application/x-www-form-urlencoded",
            ));
        }
        for (k, v) in url::form_urlencoded::parse(body) {
            map.insert(k.into_owned(), v.into_owned());
        }
    }
    Ok(map)
}

fn parse_opt_bool_param(
    map: &HashMap<String, String>,
    key: &str,
) -> std::result::Result<Option<bool>, Response> {
    match map.get(key) {
        None => Ok(None),
        Some(raw) => parse_bool_flag(raw)
            .map(Some)
            .ok_or_else(|| json_err(StatusCode::BAD_REQUEST, format!("invalid '{key}' boolean"))),
    }
}

fn parse_opt_int_param<T: std::str::FromStr>(
    map: &HashMap<String, String>,
    key: &str,
) -> std::result::Result<Option<T>, Response> {
    match map.get(key) {
        None => Ok(None),
        Some(raw) => raw
            .trim()
            .parse::<T>()
            .map(Some)
            .map_err(|_| json_err(StatusCode::BAD_REQUEST, format!("invalid '{key}' integer"))),
    }
}

fn is_valid_info_hash_hex(h: &str) -> bool {
    (h.len() == 40 || h.len() == 64) && h.bytes().all(|b| b.is_ascii_hexdigit())
}

async fn resolve_hashes_spec(
    backend: &dyn QbitCompatBackend,
    raw: &str,
) -> std::result::Result<Vec<String>, Response> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(json_err(StatusCode::BAD_REQUEST, "missing 'hashes'"));
    }
    if trimmed.eq_ignore_ascii_case("all") {
        let list = backend
            .list_transfers_cached()
            .await
            .map_err(|e| monarr_err_response(&e))?;
        return Ok(list.iter().map(|t| t.info_hash.clone()).collect());
    }
    let hashes: Vec<String> = trimmed
        .split('|')
        .map(|h| h.trim().to_string())
        .filter(|h| !h.is_empty())
        .collect();
    if hashes.is_empty() {
        return Err(json_err(StatusCode::BAD_REQUEST, "missing 'hashes'"));
    }
    for h in &hashes {
        if !is_valid_info_hash_hex(h) {
            return Err(json_err(
                StatusCode::BAD_REQUEST,
                "invalid 'hashes' parameter; expected 40 or 64 hex characters",
            ));
        }
    }
    Ok(hashes)
}

fn parse_hashes_and_delete_flag(body: &[u8]) -> (String, bool) {
    let mut hashes_raw = String::new();
    let mut delete_files = false;
    for (k, v) in url::form_urlencoded::parse(body) {
        if k == "hashes" {
            hashes_raw = v.into_owned();
        } else if k == "deleteFiles" && parse_bool_flag(&v) == Some(true) {
            delete_files = true;
        }
    }
    (hashes_raw, delete_files)
}

async fn apply_qbit_control(st: &QbitRouterState, body: &[u8], action: TransferAction) -> Response {
    let (hashes_raw, delete_files) = parse_hashes_and_delete_flag(body);
    let hashes = match resolve_hashes_spec(st.backend.as_ref(), &hashes_raw).await {
        Ok(h) => h,
        Err(r) => return r,
    };
    let policy = if action == TransferAction::Remove && delete_files {
        // Protect shared hardlinks even when a legacy *arr client requests deleteFiles=true.
        DeletePolicy::SafeHardlink
    } else {
        DeletePolicy::TorrentOnly
    };
    for h in hashes {
        if let Err(e) = st.backend.control_transfer(&h, action, policy).await {
            return monarr_err_response(&e);
        }
    }
    st.backend.invalidate_transfers_cache().await;
    (StatusCode::OK, "Ok.").into_response()
}

async fn qbit_torrents_pause(State(st): State<QbitRouterState>, body: Bytes) -> Response {
    apply_qbit_control(&st, &body, TransferAction::Pause).await
}

async fn qbit_torrents_resume(State(st): State<QbitRouterState>, body: Bytes) -> Response {
    apply_qbit_control(&st, &body, TransferAction::Resume).await
}

async fn qbit_torrents_recheck(State(st): State<QbitRouterState>, body: Bytes) -> Response {
    apply_qbit_control(&st, &body, TransferAction::Recheck).await
}

async fn qbit_torrents_delete(State(st): State<QbitRouterState>, body: Bytes) -> Response {
    apply_qbit_control(&st, &body, TransferAction::Remove).await
}

fn require_hash_param(raw: Option<&str>) -> std::result::Result<String, Response> {
    let hash = raw
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| json_err(StatusCode::BAD_REQUEST, "missing 'hash' parameter"))?;
    if !is_valid_info_hash_hex(hash) {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "invalid 'hash' parameter; expected 40 or 64 hex characters",
        ));
    }
    Ok(hash.to_string())
}

fn map_qbit_tracker_status(raw: &str) -> i64 {
    let lower = raw.trim().to_ascii_lowercase();
    if lower.contains("working") || lower.contains("ok") || lower.contains("active") {
        2
    } else if lower.contains("updating") || lower.contains("contact") {
        3
    } else if lower.contains("error") || lower.contains("fail") || lower.contains("unregistered") {
        4
    } else if lower.contains("disabled") {
        0
    } else {
        1
    }
}

fn priority_from_json_value(v: Option<&Value>) -> u64 {
    match v {
        Some(Value::Number(n)) => n.as_u64().unwrap_or(1),
        Some(Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
            "do_not_download" | "skip" | "0" => 0,
            "high" | "6" => 6,
            "maximal" | "maximum" | "7" => 7,
            _ => 1,
        },
        _ => 1,
    }
}

async fn resolve_piece_geometry(
    bridge: &QbitBridgeHolder,
    hash: &str,
    total_size: u64,
    detail: Option<&Value>,
    telem: Option<&Value>,
) -> (u64, u64, u64) {
    let mut pieces_num = detail
        .and_then(|d| d.get("pieces_num"))
        .and_then(Value::as_u64)
        .or_else(|| {
            telem
                .and_then(|t| t.get("total_pieces"))
                .and_then(Value::as_u64)
        })
        .unwrap_or(0);
    let mut pieces_have = detail
        .and_then(|d| d.get("pieces_have"))
        .and_then(Value::as_u64)
        .or_else(|| {
            telem
                .and_then(|t| t.get("pieces_verified"))
                .and_then(Value::as_u64)
        })
        .unwrap_or(0);
    if pieces_num == 0 {
        if let Some(ref b) = bridge.0 {
            if let Ok(states) = b.piece_states(hash).await {
                if !states.is_empty() {
                    pieces_num = states.len() as u64;
                    pieces_have = states.iter().filter(|&&s| s == 2).count() as u64;
                }
            }
        }
    }
    let piece_size = detail
        .and_then(|d| d.get("piece_size"))
        .and_then(Value::as_u64)
        .filter(|&n| n > 0)
        .or_else(|| {
            telem
                .and_then(|t| t.get("piece_size"))
                .and_then(Value::as_u64)
                .filter(|&n| n > 0)
        })
        .unwrap_or_else(|| infer_piece_size(total_size, pieces_num));
    (piece_size, pieces_have, pieces_num)
}

fn compute_file_piece_range(
    byte_offset: u64,
    file_size: u64,
    piece_size: u64,
    pieces_num: u64,
) -> [u64; 2] {
    if piece_size == 0 || pieces_num == 0 {
        return [0, 0];
    }
    let last_piece = pieces_num - 1;
    let start = (byte_offset / piece_size).min(last_piece);
    let end = if file_size == 0 {
        start
    } else {
        (byte_offset.saturating_add(file_size - 1) / piece_size).min(last_piece)
    };
    [start, end]
}

async fn qbit_torrents_files(
    State(st): State<QbitRouterState>,
    uri: axum::http::Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let params = match parse_read_params_map(&uri, &headers, &body) {
        Ok(m) => m,
        Err(r) => return r,
    };
    let hash = match require_hash_param(params.get("hash").map(String::as_str)) {
        Ok(h) => h,
        Err(r) => return r,
    };
    let index_filter: Option<BTreeSet<usize>> = params.get("indexes").and_then(|raw| {
        let set: BTreeSet<usize> = raw
            .split('|')
            .filter_map(|s| s.trim().parse::<usize>().ok())
            .collect();
        if set.is_empty() {
            None
        } else {
            Some(set)
        }
    });

    let telem_val = st.backend.bt_native_telemetry().await.ok();
    let telem_map = extract_telemetry_torrents_map(telem_val.as_ref());
    let telem_entry = telem_map.get(&hash.to_ascii_lowercase());

    match st.backend.inspect_transfer(&hash).await {
        Ok(detail) => {
            let save_path = detail
                .pointer("/info/save_path")
                .and_then(Value::as_str)
                .unwrap_or("");
            let total_size = detail
                .pointer("/info/total_bytes")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let (piece_size, _, pieces_num) =
                resolve_piece_geometry(&st.bridge, &hash, total_size, Some(&detail), telem_entry)
                    .await;
            let files = detail
                .pointer("/info/files")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let mut byte_offset: u64 = 0;
            let mut out = Vec::new();
            for (idx, f) in files.into_iter().enumerate() {
                let size = f.get("size_bytes").and_then(Value::as_u64).unwrap_or(0);
                let piece_range = f
                    .get("piece_range")
                    .and_then(Value::as_array)
                    .filter(|arr| arr.len() == 2)
                    .and_then(|arr| Some([arr[0].as_u64()?, arr[1].as_u64()?]))
                    .unwrap_or_else(|| {
                        compute_file_piece_range(byte_offset, size, piece_size, pieces_num)
                    });
                byte_offset = byte_offset.saturating_add(size);

                if index_filter.as_ref().is_some_and(|flt| !flt.contains(&idx)) {
                    continue;
                }
                let raw_path = f.get("path").and_then(Value::as_str).unwrap_or("");
                let rel_name = if !save_path.is_empty() {
                    Path::new(raw_path)
                        .strip_prefix(save_path)
                        .map(|p| p.to_string_lossy().to_string())
                        .unwrap_or_else(|_| raw_path.to_string())
                } else {
                    raw_path.to_string()
                };
                let progress = f.get("progress").and_then(Value::as_f64).unwrap_or(0.0);
                let prio = priority_from_json_value(f.get("priority"));
                out.push(json!({
                    "index": idx,
                    "name": rel_name,
                    "size": size,
                    "progress": progress,
                    "priority": prio,
                    "is_seed": progress >= 1.0,
                    "piece_range": piece_range,
                    "availability": progress,
                }));
            }
            Json(Value::Array(out)).into_response()
        }
        Err(e) if e.is_module_unavailable() => {
            let list = match st.backend.list_transfers_cached().await {
                Ok(v) => v,
                Err(e) => return monarr_err_response(&e),
            };
            let Some(t) = list
                .iter()
                .find(|t| t.info_hash.eq_ignore_ascii_case(&hash))
            else {
                return json_err(StatusCode::NOT_FOUND, format!("torrent '{hash}' not found"));
            };
            let (piece_size, _, pieces_num) =
                resolve_piece_geometry(&st.bridge, &hash, t.total_bytes, None, telem_entry).await;
            let mut byte_offset: u64 = 0;
            let mut out = Vec::new();
            for (idx, f) in t.files.iter().enumerate() {
                let piece_range =
                    compute_file_piece_range(byte_offset, f.size_bytes, piece_size, pieces_num);
                byte_offset = byte_offset.saturating_add(f.size_bytes);
                if index_filter.as_ref().is_some_and(|flt| !flt.contains(&idx)) {
                    continue;
                }
                let name = f
                    .path
                    .strip_prefix(&t.save_path)
                    .unwrap_or(&f.path)
                    .to_string_lossy()
                    .to_string();
                out.push(json!({
                    "index": idx,
                    "name": name,
                    "size": f.size_bytes,
                    "progress": f.progress,
                    "priority": f.priority.as_u8(),
                    "is_seed": f.progress >= 1.0,
                    "piece_range": piece_range,
                    "availability": f.progress,
                }));
            }
            Json(Value::Array(out)).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn qbit_torrents_webseeds(
    State(st): State<QbitRouterState>,
    uri: axum::http::Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let params = match parse_read_params_map(&uri, &headers, &body) {
        Ok(m) => m,
        Err(r) => return r,
    };
    let hash = match require_hash_param(params.get("hash").map(String::as_str)) {
        Ok(h) => h,
        Err(r) => return r,
    };
    let list = match st.backend.list_transfers_cached().await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    if !list.iter().any(|t| t.info_hash.eq_ignore_ascii_case(&hash)) {
        return json_err(StatusCode::NOT_FOUND, format!("torrent '{hash}' not found"));
    }
    Json(Value::Array(Vec::new())).into_response()
}

async fn qbit_torrents_piece_states(
    State(st): State<QbitRouterState>,
    uri: axum::http::Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let params = match parse_read_params_map(&uri, &headers, &body) {
        Ok(m) => m,
        Err(r) => return r,
    };
    let hash = match require_hash_param(params.get("hash").map(String::as_str)) {
        Ok(h) => h,
        Err(r) => return r,
    };
    if let Some(ref b) = st.bridge.0 {
        match b.piece_states(&hash).await {
            Ok(states) => return Json(json!(states)).into_response(),
            Err(e) if e.is_module_unavailable() => {}
            Err(e) => return monarr_err_response(&e),
        }
    }
    let list = match st.backend.list_transfers_cached().await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    if !list.iter().any(|t| t.info_hash.eq_ignore_ascii_case(&hash)) {
        return json_err(StatusCode::NOT_FOUND, format!("torrent '{hash}' not found"));
    }
    Json(Value::Array(Vec::new())).into_response()
}

async fn qbit_torrents_export(
    State(st): State<QbitRouterState>,
    uri: axum::http::Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let params = match parse_read_params_map(&uri, &headers, &body) {
        Ok(m) => m,
        Err(r) => return r,
    };
    let hash = match require_hash_param(params.get("hash").map(String::as_str)) {
        Ok(h) => h,
        Err(r) => return r,
    };
    let Some(ref b) = st.bridge.0 else {
        return json_err(
            StatusCode::SERVICE_UNAVAILABLE,
            "torrent export bridge unavailable",
        );
    };
    match b.export_torrent(&hash).await {
        Ok(bytes) => {
            let safe_name: String = hash
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
                .collect();
            let mut resp_headers = HeaderMap::new();
            if let Ok(v) = "application/x-bittorrent".parse() {
                resp_headers.insert(header::CONTENT_TYPE, v);
            }
            if let Ok(v) = format!("attachment; filename=\"{safe_name}.torrent\"").parse() {
                resp_headers.insert(header::CONTENT_DISPOSITION, v);
            }
            (StatusCode::OK, resp_headers, bytes).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn qbit_torrents_trackers(
    State(st): State<QbitRouterState>,
    uri: axum::http::Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let params = match parse_read_params_map(&uri, &headers, &body) {
        Ok(m) => m,
        Err(r) => return r,
    };
    let hash = match require_hash_param(params.get("hash").map(String::as_str)) {
        Ok(h) => h,
        Err(r) => return r,
    };
    match st.backend.inspect_transfer(&hash).await {
        Ok(detail) => {
            let trackers = detail
                .get("trackers")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let out: Vec<Value> = trackers
                .into_iter()
                .map(|tr| {
                    let raw_url = tr.get("url").and_then(Value::as_str).unwrap_or("");
                    let safe_url = if raw_url.trim().is_empty() {
                        String::new()
                    } else {
                        redact_url_secrets(raw_url.trim())
                    };
                    let status_str = tr.get("status").and_then(Value::as_str).unwrap_or("");
                    json!({
                        "url": safe_url,
                        "status": map_qbit_tracker_status(status_str),
                        "tier": tr.get("tier").and_then(Value::as_i64).unwrap_or(0),
                        "num_peers": tr.get("num_peers").and_then(Value::as_i64).unwrap_or(-1),
                        "num_seeds": tr.get("num_seeds").and_then(Value::as_i64).unwrap_or(-1),
                        "num_leeches": tr.get("num_leeches").and_then(Value::as_i64).unwrap_or(-1),
                        "num_downloaded": 0,
                        "msg": tr.get("msg").and_then(Value::as_str).unwrap_or(""),
                    })
                })
                .collect();
            Json(Value::Array(out)).into_response()
        }
        Err(e) if e.is_module_unavailable() => {
            let list = match st.backend.list_transfers_cached().await {
                Ok(v) => v,
                Err(e) => return monarr_err_response(&e),
            };
            let Some(t) = list
                .iter()
                .find(|t| t.info_hash.eq_ignore_ascii_case(&hash))
            else {
                return json_err(StatusCode::NOT_FOUND, format!("torrent '{hash}' not found"));
            };
            let out = if let Some(ref dom) = t.tracker_domain {
                vec![json!({
                    "url": format!("https://{dom}/announce"),
                    "status": 2,
                    "tier": 0,
                    "num_peers": -1,
                    "num_seeds": -1,
                    "num_leeches": -1,
                    "num_downloaded": 0,
                    "msg": t.tracker_status.as_deref().unwrap_or(""),
                })]
            } else {
                Vec::new()
            };
            Json(Value::Array(out)).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn qbit_torrents_properties(
    State(st): State<QbitRouterState>,
    uri: axum::http::Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let params = match parse_read_params_map(&uri, &headers, &body) {
        Ok(m) => m,
        Err(r) => return r,
    };
    let hash = match require_hash_param(params.get("hash").map(String::as_str)) {
        Ok(h) => h,
        Err(r) => return r,
    };
    let (detail_opt, info_val) = match st.backend.inspect_transfer(&hash).await {
        Ok(detail) => {
            let info = detail.get("info").cloned().unwrap_or(Value::Null);
            (Some(detail), info)
        }
        Err(e) if e.is_module_unavailable() => {
            let list = match st.backend.list_transfers_cached().await {
                Ok(v) => v,
                Err(e) => return monarr_err_response(&e),
            };
            let Some(t) = list
                .iter()
                .find(|t| t.info_hash.eq_ignore_ascii_case(&hash))
            else {
                return json_err(StatusCode::NOT_FOUND, format!("torrent '{hash}' not found"));
            };
            let info = serde_json::to_value(t).unwrap_or(Value::Null);
            (None, info)
        }
        Err(e) => return monarr_err_response(&e),
    };

    let telem_val = st.backend.bt_native_telemetry().await.ok();
    let telem_map = extract_telemetry_torrents_map(telem_val.as_ref());
    let telem_entry = telem_map.get(&hash.to_ascii_lowercase());
    let settings = st.backend.runtime_settings().await.ok();

    let save_path = info_val
        .get("save_path")
        .and_then(Value::as_str)
        .unwrap_or("");
    let total_size = info_val
        .get("total_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let total_dl = info_val
        .get("downloaded_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let total_ul = info_val
        .get("uploaded_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let dl_speed = info_val
        .get("download_rate_bps")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let up_speed = info_val
        .get("upload_rate_bps")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let progress = info_val
        .get("progress")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let ratio = info_val.get("ratio").and_then(Value::as_f64).unwrap_or(0.0);
    let seeding_time = info_val
        .get("seed_time_secs")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let is_private = info_val
        .get("is_private")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let dl_limit = detail_opt
        .as_ref()
        .and_then(|d| d.get("download_limit_bps"))
        .and_then(Value::as_i64)
        .unwrap_or(-1);
    let up_limit = detail_opt
        .as_ref()
        .and_then(|d| d.get("upload_limit_bps"))
        .and_then(Value::as_i64)
        .unwrap_or(-1);

    let addition_date = parse_timestamp_opt(info_val.get("added_at")).unwrap_or(0);
    let completion_date = parse_timestamp_opt(info_val.get("completed_at")).unwrap_or(-1);
    let last_seen = detail_opt
        .as_ref()
        .and_then(|d| parse_timestamp_opt(d.get("last_activity_at")))
        .or_else(|| parse_timestamp_opt(info_val.get("last_activity_at")))
        .unwrap_or(-1);

    let time_elapsed = if addition_date > 0 {
        let since_add = (Utc::now().timestamp() - addition_date).max(0) as u64;
        since_add.max(seeding_time)
    } else {
        seeding_time
    };
    let completed_bytes = telem_entry
        .and_then(|v| v.get("verified_bytes"))
        .and_then(Value::as_u64)
        .unwrap_or_else(|| {
            if progress >= 1.0 {
                total_size
            } else {
                total_dl.min(total_size)
            }
        });
    let amount_left = total_size.saturating_sub(completed_bytes);
    let eta = compute_eta(amount_left, dl_speed, progress);

    let (piece_size, pieces_have, pieces_num) = resolve_piece_geometry(
        &st.bridge,
        &hash,
        total_size,
        detail_opt.as_ref(),
        telem_entry,
    )
    .await;

    let (seeds, leechs, seeds_total, peers_total) =
        extract_peer_counts(detail_opt.as_ref(), telem_entry);
    let nb_connections = detail_opt
        .as_ref()
        .and_then(|d| d.get("peers"))
        .and_then(Value::as_array)
        .map(|a| a.len() as u64)
        .or_else(|| {
            telem_entry
                .and_then(|t| t.get("connected_peers"))
                .and_then(Value::as_u64)
        })
        .unwrap_or(seeds.saturating_add(leechs));
    let nb_connections_limit = settings.map(|s| s.max_peers_per_torrent).unwrap_or(100);
    let total_wasted = telem_entry
        .and_then(|t| t.get("duplicate_block_bytes"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let total_dl_session = telem_entry
        .and_then(|t| t.get("session_downloaded"))
        .and_then(Value::as_u64)
        .unwrap_or(total_dl);
    let total_ul_session = telem_entry
        .and_then(|t| t.get("session_uploaded"))
        .and_then(Value::as_u64)
        .unwrap_or(total_ul);
    let reannounce = telem_entry
        .and_then(|t| t.get("interval_secs"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let dl_speed_avg = if time_elapsed > 0 && total_dl > 0 {
        total_dl / time_elapsed
    } else {
        dl_speed
    };
    let up_speed_avg = if time_elapsed > 0 && total_ul > 0 {
        total_ul / time_elapsed
    } else {
        up_speed
    };

    let mut obj = serde_json::Map::with_capacity(36);
    obj.insert("save_path".into(), json!(save_path));
    obj.insert("creation_date".into(), json!(-1));
    obj.insert("piece_size".into(), json!(piece_size));
    obj.insert("comment".into(), json!(""));
    obj.insert("total_wasted".into(), json!(total_wasted));
    obj.insert("total_uploaded".into(), json!(total_ul));
    obj.insert("total_uploaded_session".into(), json!(total_ul_session));
    obj.insert("total_downloaded".into(), json!(total_dl));
    obj.insert("total_downloaded_session".into(), json!(total_dl_session));
    obj.insert("up_limit".into(), json!(up_limit));
    obj.insert("dl_limit".into(), json!(dl_limit));
    obj.insert("time_elapsed".into(), json!(time_elapsed));
    obj.insert("seeding_time".into(), json!(seeding_time));
    obj.insert("nb_connections".into(), json!(nb_connections));
    obj.insert("nb_connections_limit".into(), json!(nb_connections_limit));
    obj.insert("share_ratio".into(), json!(ratio));
    obj.insert("addition_date".into(), json!(addition_date));
    obj.insert("completion_date".into(), json!(completion_date));
    obj.insert("created_by".into(), json!(""));
    obj.insert("dl_speed_avg".into(), json!(dl_speed_avg));
    obj.insert("dl_speed".into(), json!(dl_speed));
    obj.insert("eta".into(), json!(eta));
    obj.insert("last_seen".into(), json!(last_seen));
    obj.insert("peers".into(), json!(leechs));
    obj.insert("peers_total".into(), json!(peers_total));
    obj.insert("pieces_have".into(), json!(pieces_have));
    obj.insert("pieces_num".into(), json!(pieces_num));
    obj.insert("reannounce".into(), json!(reannounce));
    obj.insert("seeds".into(), json!(seeds));
    obj.insert("seeds_total".into(), json!(seeds_total));
    obj.insert("total_size".into(), json!(total_size));
    obj.insert("up_speed_avg".into(), json!(up_speed_avg));
    obj.insert("up_speed".into(), json!(up_speed));
    obj.insert("is_private".into(), json!(is_private));
    Json(Value::Object(obj)).into_response()
}

async fn tune_hashes_with_patch(
    backend: &dyn QbitCompatBackend,
    hashes: &[String],
    patch: Value,
) -> Response {
    for h in hashes {
        if let Err(e) = backend.tune_transfer(h, patch.clone()).await {
            return monarr_err_response(&e);
        }
    }
    backend.invalidate_transfers_cache().await;
    (StatusCode::OK, "Ok.").into_response()
}

async fn qbit_torrents_reannounce(State(st): State<QbitRouterState>, body: Bytes) -> Response {
    let form = parse_form_map(&body);
    let raw = form.get("hashes").map(String::as_str).unwrap_or("");
    let hashes = match resolve_hashes_spec(st.backend.as_ref(), raw).await {
        Ok(h) => h,
        Err(r) => return r,
    };
    if let Some(ref b) = st.bridge.0 {
        for h in &hashes {
            if let Err(e) = b.reannounce_transfer(h).await {
                if !e.is_module_unavailable() {
                    return monarr_err_response(&e);
                }
            }
        }
    } else {
        let list = match st.backend.list_transfers_cached().await {
            Ok(v) => v,
            Err(e) => return monarr_err_response(&e),
        };
        for h in &hashes {
            if !list.iter().any(|t| t.info_hash.eq_ignore_ascii_case(h)) {
                return json_err(StatusCode::NOT_FOUND, format!("torrent '{h}' not found"));
            }
        }
    }
    (StatusCode::OK, "Ok.").into_response()
}

async fn qbit_torrents_set_category(State(st): State<QbitRouterState>, body: Bytes) -> Response {
    let form = parse_form_map(&body);
    let raw = form.get("hashes").map(String::as_str).unwrap_or("");
    let hashes = match resolve_hashes_spec(st.backend.as_ref(), raw).await {
        Ok(h) => h,
        Err(r) => return r,
    };
    let category = form.get("category").map(|s| s.trim()).unwrap_or("");
    tune_hashes_with_patch(
        st.backend.as_ref(),
        &hashes,
        json!({ "category": category }),
    )
    .await
}

async fn qbit_torrents_add_tags(State(st): State<QbitRouterState>, body: Bytes) -> Response {
    let form = parse_form_map(&body);
    let raw = form.get("hashes").map(String::as_str).unwrap_or("");
    let hashes = match resolve_hashes_spec(st.backend.as_ref(), raw).await {
        Ok(h) => h,
        Err(r) => return r,
    };
    let tags: Vec<String> = form
        .get("tags")
        .map(String::as_str)
        .unwrap_or("")
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if tags.is_empty() {
        return json_err(StatusCode::BAD_REQUEST, "missing 'tags'");
    }
    if let Some(ref b) = st.bridge.0 {
        let _ = b.create_tags(tags.clone()).await;
    }
    {
        let mut guard = st.overlay.tags.lock().unwrap_or_else(|e| e.into_inner());
        for tg in &tags {
            guard.insert(tg.clone());
        }
    }
    tune_hashes_with_patch(st.backend.as_ref(), &hashes, json!({ "add_tags": tags })).await
}

async fn qbit_torrents_remove_tags(State(st): State<QbitRouterState>, body: Bytes) -> Response {
    let form = parse_form_map(&body);
    let raw = form.get("hashes").map(String::as_str).unwrap_or("");
    let hashes = match resolve_hashes_spec(st.backend.as_ref(), raw).await {
        Ok(h) => h,
        Err(r) => return r,
    };
    let tags: Vec<String> = form
        .get("tags")
        .map(String::as_str)
        .unwrap_or("")
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if tags.is_empty() {
        return json_err(StatusCode::BAD_REQUEST, "missing 'tags'");
    }
    tune_hashes_with_patch(st.backend.as_ref(), &hashes, json!({ "remove_tags": tags })).await
}

async fn collect_categories_map(
    transfers: &[TransferInfo],
    overlay: &QbitCompatOverlayStore,
    bridge: &QbitBridgeHolder,
) -> BTreeMap<String, Value> {
    let mut map: BTreeMap<String, Value> = BTreeMap::new();
    if let Some(ref b) = bridge.0 {
        if let Ok(cats) = b.list_categories().await {
            for c in cats {
                let mut obj = serde_json::Map::new();
                obj.insert("name".into(), json!(c.name));
                obj.insert("savePath".into(), json!(c.save_path));
                if let Some(dp) = c.download_path {
                    obj.insert("download_path".into(), json!(dp));
                }
                map.insert(c.name, Value::Object(obj));
            }
        }
    }
    {
        let guard = overlay.categories.lock().unwrap_or_else(|e| e.into_inner());
        for (name, c) in guard.iter() {
            let mut obj = serde_json::Map::new();
            obj.insert("name".into(), json!(c.name));
            obj.insert("savePath".into(), json!(c.save_path));
            if let Some(ref dp) = c.download_path {
                obj.insert("download_path".into(), json!(dp));
            }
            map.entry(name.clone())
                .or_insert_with(|| Value::Object(obj));
        }
    }
    for t in transfers {
        if let Some(ref cat) = t.category {
            if !cat.trim().is_empty() {
                map.entry(cat.clone()).or_insert_with(|| {
                    json!({
                        "name": cat,
                        "savePath": t.save_path.to_string_lossy(),
                    })
                });
            }
        }
    }
    map
}

async fn collect_tags_set(
    transfers: &[TransferInfo],
    overlay: &QbitCompatOverlayStore,
    bridge: &QbitBridgeHolder,
) -> BTreeSet<String> {
    let mut set: BTreeSet<String> = BTreeSet::new();
    if let Some(ref b) = bridge.0 {
        if let Ok(tags) = b.list_tags().await {
            set.extend(tags.into_iter().filter(|s| !s.trim().is_empty()));
        }
    }
    {
        let guard = overlay.tags.lock().unwrap_or_else(|e| e.into_inner());
        set.extend(guard.iter().cloned());
    }
    for t in transfers {
        for tg in &t.tags {
            if !tg.trim().is_empty() {
                set.insert(tg.clone());
            }
        }
    }
    set
}

async fn qbit_torrents_categories(State(st): State<QbitRouterState>) -> Response {
    let transfers = st.backend.list_transfers_cached().await.unwrap_or_default();
    let cats = collect_categories_map(&transfers, &st.overlay, &st.bridge).await;
    Json(cats).into_response()
}

async fn upsert_category_common(st: &QbitRouterState, body: &[u8]) -> Response {
    let form = parse_form_map(body);
    let name = form
        .get("category")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    if name.is_empty() {
        return json_err(StatusCode::BAD_REQUEST, "missing 'category'");
    }
    let raw_save = form
        .get("savePath")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let roots = match st.backend.runtime_settings().await {
        Ok(s) => s.download_roots,
        Err(e) => return monarr_err_response(&e),
    };
    let save_path = if raw_save.is_empty() {
        String::new()
    } else {
        match validate_and_resolve_savepath(&raw_save, &roots) {
            Ok(p) => p.to_string_lossy().to_string(),
            Err(msg) => return json_err(StatusCode::BAD_REQUEST, msg),
        }
    };
    let download_path = form
        .get("downloadPath")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    if let Some(ref dp) = download_path {
        if let Err(msg) = validate_and_resolve_savepath(dp, &roots) {
            return json_err(StatusCode::BAD_REQUEST, msg);
        }
    }

    let dto = QbitCategoryDto {
        name: name.clone(),
        save_path,
        download_path,
    };
    if let Some(ref b) = st.bridge.0 {
        if let Err(e) = b.upsert_category(dto.clone()).await {
            if !e.is_module_unavailable() {
                return monarr_err_response(&e);
            }
        }
    }
    st.overlay
        .categories
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(name, dto);
    (StatusCode::OK, "Ok.").into_response()
}

async fn qbit_torrents_create_category(State(st): State<QbitRouterState>, body: Bytes) -> Response {
    upsert_category_common(&st, &body).await
}

async fn qbit_torrents_edit_category(State(st): State<QbitRouterState>, body: Bytes) -> Response {
    upsert_category_common(&st, &body).await
}

async fn qbit_torrents_remove_categories(
    State(st): State<QbitRouterState>,
    body: Bytes,
) -> Response {
    let form = parse_form_map(&body);
    let names: Vec<String> = form
        .get("categories")
        .map(String::as_str)
        .unwrap_or("")
        .lines()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if names.is_empty() {
        return json_err(StatusCode::BAD_REQUEST, "missing 'categories'");
    }
    if let Some(ref b) = st.bridge.0 {
        if let Err(e) = b.remove_categories(names.clone()).await {
            if !e.is_module_unavailable() {
                return monarr_err_response(&e);
            }
        }
    }
    {
        let mut guard = st
            .overlay
            .categories
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for name in &names {
            guard.remove(name);
        }
    }
    (StatusCode::OK, "Ok.").into_response()
}

async fn qbit_torrents_tags(State(st): State<QbitRouterState>) -> Response {
    let transfers = st.backend.list_transfers_cached().await.unwrap_or_default();
    let tags = collect_tags_set(&transfers, &st.overlay, &st.bridge).await;
    Json(tags.into_iter().collect::<Vec<_>>()).into_response()
}

async fn qbit_torrents_create_tags(State(st): State<QbitRouterState>, body: Bytes) -> Response {
    let form = parse_form_map(&body);
    let tags: Vec<String> = form
        .get("tags")
        .map(String::as_str)
        .unwrap_or("")
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if tags.is_empty() {
        return json_err(StatusCode::BAD_REQUEST, "missing 'tags'");
    }
    if let Some(ref b) = st.bridge.0 {
        if let Err(e) = b.create_tags(tags.clone()).await {
            if !e.is_module_unavailable() {
                return monarr_err_response(&e);
            }
        }
    }
    {
        let mut guard = st.overlay.tags.lock().unwrap_or_else(|e| e.into_inner());
        for tg in tags {
            guard.insert(tg);
        }
    }
    (StatusCode::OK, "Ok.").into_response()
}

async fn qbit_torrents_delete_tags(State(st): State<QbitRouterState>, body: Bytes) -> Response {
    let form = parse_form_map(&body);
    let tags: Vec<String> = form
        .get("tags")
        .map(String::as_str)
        .unwrap_or("")
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if tags.is_empty() {
        return json_err(StatusCode::BAD_REQUEST, "missing 'tags'");
    }
    if let Some(ref b) = st.bridge.0 {
        if let Err(e) = b.delete_tags(tags.clone()).await {
            if !e.is_module_unavailable() {
                return monarr_err_response(&e);
            }
        }
    }
    {
        let mut guard = st.overlay.tags.lock().unwrap_or_else(|e| e.into_inner());
        for tg in &tags {
            guard.remove(tg);
        }
    }
    if let Ok(list) = st.backend.list_transfers_cached().await {
        for t in list.iter() {
            if t.tags.iter().any(|existing| tags.contains(existing)) {
                let _ = st
                    .backend
                    .tune_transfer(&t.info_hash, json!({ "remove_tags": tags }))
                    .await;
            }
        }
    }
    st.backend.invalidate_transfers_cache().await;
    (StatusCode::OK, "Ok.").into_response()
}

async fn qbit_torrents_file_prio(State(st): State<QbitRouterState>, body: Bytes) -> Response {
    let form = parse_form_map(&body);
    let hash = match require_hash_param(form.get("hash").map(String::as_str)) {
        Ok(h) => h,
        Err(r) => return r,
    };
    let ids: Vec<usize> = form
        .get("id")
        .map(String::as_str)
        .unwrap_or("")
        .split('|')
        .filter_map(|s| s.trim().parse::<usize>().ok())
        .collect();
    if ids.is_empty() {
        return json_err(StatusCode::BAD_REQUEST, "missing or invalid 'id'");
    }
    let Some(raw_prio) = form
        .get("priority")
        .and_then(|s| s.trim().parse::<u8>().ok())
    else {
        return json_err(StatusCode::BAD_REQUEST, "missing or invalid 'priority'");
    };
    let normalized_prio = match raw_prio {
        0 => 0,
        1 => 1,
        2..=6 => 6,
        7 => 7,
        _ => return json_err(StatusCode::BAD_REQUEST, "invalid file priority"),
    };
    match st
        .backend
        .set_transfer_file_priority(&hash, ids, normalized_prio)
        .await
    {
        Ok(_) => {
            st.backend.invalidate_transfers_cache().await;
            (StatusCode::OK, "Ok.").into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn toggle_bool_field(st: &QbitRouterState, body: &[u8], field_key: &str) -> Response {
    let form = parse_form_map(body);
    let raw = form.get("hashes").map(String::as_str).unwrap_or("");
    let hashes = match resolve_hashes_spec(st.backend.as_ref(), raw).await {
        Ok(h) => h,
        Err(r) => return r,
    };
    for h in hashes {
        let cur = st
            .backend
            .inspect_transfer(&h)
            .await
            .ok()
            .and_then(|v| v.get(field_key).and_then(Value::as_bool))
            .unwrap_or(false);
        let mut obj = serde_json::Map::new();
        obj.insert(field_key.to_string(), json!(!cur));
        if let Err(e) = st.backend.tune_transfer(&h, Value::Object(obj)).await {
            return monarr_err_response(&e);
        }
    }
    st.backend.invalidate_transfers_cache().await;
    (StatusCode::OK, "Ok.").into_response()
}

async fn qbit_torrents_toggle_sequential(
    State(st): State<QbitRouterState>,
    body: Bytes,
) -> Response {
    toggle_bool_field(&st, &body, "sequential_download").await
}

async fn qbit_torrents_toggle_first_last(
    State(st): State<QbitRouterState>,
    body: Bytes,
) -> Response {
    toggle_bool_field(&st, &body, "first_last_piece_prio").await
}

async fn set_bool_field(
    st: &QbitRouterState,
    body: &[u8],
    form_key: &str,
    patch_key: &str,
) -> Response {
    let form = parse_form_map(body);
    let raw = form.get("hashes").map(String::as_str).unwrap_or("");
    let hashes = match resolve_hashes_spec(st.backend.as_ref(), raw).await {
        Ok(h) => h,
        Err(r) => return r,
    };
    let Some(val) = form.get(form_key).and_then(|v| parse_bool_flag(v)) else {
        return json_err(StatusCode::BAD_REQUEST, format!("missing '{form_key}'"));
    };
    let mut obj = serde_json::Map::new();
    obj.insert(patch_key.to_string(), json!(val));
    tune_hashes_with_patch(st.backend.as_ref(), &hashes, Value::Object(obj)).await
}

async fn qbit_torrents_set_force_start(State(st): State<QbitRouterState>, body: Bytes) -> Response {
    set_bool_field(&st, &body, "value", "force_start").await
}

async fn qbit_torrents_set_super_seeding(
    State(st): State<QbitRouterState>,
    body: Bytes,
) -> Response {
    set_bool_field(&st, &body, "value", "super_seeding").await
}

async fn qbit_torrents_set_auto_management(
    State(st): State<QbitRouterState>,
    body: Bytes,
) -> Response {
    set_bool_field(&st, &body, "enable", "auto_tmm").await
}

async fn qbit_torrents_set_location(State(st): State<QbitRouterState>, body: Bytes) -> Response {
    let form = parse_form_map(&body);
    let raw = form.get("hashes").map(String::as_str).unwrap_or("");
    let hashes = match resolve_hashes_spec(st.backend.as_ref(), raw).await {
        Ok(h) => h,
        Err(r) => return r,
    };
    let raw_loc = form
        .get("location")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty());
    let Some(loc) = raw_loc else {
        return json_err(StatusCode::BAD_REQUEST, "missing 'location'");
    };
    let roots = match st.backend.runtime_settings().await {
        Ok(s) => s.download_roots,
        Err(e) => return monarr_err_response(&e),
    };
    let resolved = match validate_and_resolve_savepath(loc, &roots) {
        Ok(p) => p.to_string_lossy().to_string(),
        Err(msg) => return json_err(StatusCode::BAD_REQUEST, msg),
    };
    for h in hashes {
        if let Err(e) = st.backend.set_transfer_location(&h, &resolved).await {
            return monarr_err_response(&e);
        }
    }
    st.backend.invalidate_transfers_cache().await;
    (StatusCode::OK, "Ok.").into_response()
}

async fn qbit_torrents_set_share_limits(
    State(st): State<QbitRouterState>,
    body: Bytes,
) -> Response {
    let form = parse_form_map(&body);
    let raw = form.get("hashes").map(String::as_str).unwrap_or("");
    let hashes = match resolve_hashes_spec(st.backend.as_ref(), raw).await {
        Ok(h) => h,
        Err(r) => return r,
    };
    let mut patch = serde_json::Map::new();
    if let Some(r) = form
        .get("ratioLimit")
        .and_then(|v| v.trim().parse::<f64>().ok())
    {
        patch.insert("ratio_limit".into(), json!(r));
    }
    if let Some(m) = form
        .get("seedingTimeLimit")
        .and_then(|v| v.trim().parse::<i64>().ok())
    {
        patch.insert("seeding_time_limit_mins".into(), json!(m));
    }
    if let Some(m) = form
        .get("inactiveSeedingTimeLimit")
        .and_then(|v| v.trim().parse::<i64>().ok())
    {
        patch.insert("inactive_seeding_time_limit_mins".into(), json!(m));
    }
    if patch.is_empty() {
        return json_err(StatusCode::BAD_REQUEST, "missing share limit parameters");
    }
    tune_hashes_with_patch(st.backend.as_ref(), &hashes, Value::Object(patch)).await
}

async fn qbit_torrents_set_rate_limit(
    st: &QbitRouterState,
    body: &[u8],
    patch_key: &str,
) -> Response {
    let form = parse_form_map(body);
    let raw = form.get("hashes").map(String::as_str).unwrap_or("");
    let hashes = match resolve_hashes_spec(st.backend.as_ref(), raw).await {
        Ok(h) => h,
        Err(r) => return r,
    };
    let Some(limit) = form.get("limit").and_then(|v| v.trim().parse::<i64>().ok()) else {
        return json_err(StatusCode::BAD_REQUEST, "missing or invalid 'limit'");
    };
    let mut patch = serde_json::Map::new();
    patch.insert(patch_key.to_string(), json!(limit));
    tune_hashes_with_patch(st.backend.as_ref(), &hashes, Value::Object(patch)).await
}

async fn qbit_torrents_set_download_limit(
    State(st): State<QbitRouterState>,
    body: Bytes,
) -> Response {
    qbit_torrents_set_rate_limit(&st, &body, "download_limit_bps").await
}

async fn qbit_torrents_set_upload_limit(
    State(st): State<QbitRouterState>,
    body: Bytes,
) -> Response {
    qbit_torrents_set_rate_limit(&st, &body, "upload_limit_bps").await
}

async fn qbit_torrents_add_trackers(State(st): State<QbitRouterState>, body: Bytes) -> Response {
    let form = parse_form_map(&body);
    let hash = match require_hash_param(form.get("hash").map(String::as_str)) {
        Ok(h) => h,
        Err(r) => return r,
    };
    let urls: Vec<String> = form
        .get("urls")
        .map(String::as_str)
        .unwrap_or("")
        .lines()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if urls.is_empty() {
        return json_err(StatusCode::BAD_REQUEST, "missing 'urls'");
    }
    match st
        .backend
        .edit_transfer_trackers(&hash, json!({ "add": urls }))
        .await
    {
        Ok(_) => {
            st.backend.invalidate_transfers_cache().await;
            (StatusCode::OK, "Ok.").into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn qbit_torrents_remove_trackers(State(st): State<QbitRouterState>, body: Bytes) -> Response {
    let form = parse_form_map(&body);
    let hash = match require_hash_param(form.get("hash").map(String::as_str)) {
        Ok(h) => h,
        Err(r) => return r,
    };
    let urls: Vec<String> = form
        .get("urls")
        .map(String::as_str)
        .unwrap_or("")
        .split('|')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if urls.is_empty() {
        return json_err(StatusCode::BAD_REQUEST, "missing 'urls'");
    }
    match st
        .backend
        .edit_transfer_trackers(&hash, json!({ "remove": urls }))
        .await
    {
        Ok(_) => {
            st.backend.invalidate_transfers_cache().await;
            (StatusCode::OK, "Ok.").into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn qbit_torrents_edit_tracker(State(st): State<QbitRouterState>, body: Bytes) -> Response {
    let form = parse_form_map(&body);
    let hash = match require_hash_param(form.get("hash").map(String::as_str)) {
        Ok(h) => h,
        Err(r) => return r,
    };
    let orig = form
        .get("origUrl")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let new_u = form
        .get("newUrl")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    if orig.is_empty() || new_u.is_empty() {
        return json_err(StatusCode::BAD_REQUEST, "missing 'origUrl' or 'newUrl'");
    }
    match st
        .backend
        .edit_transfer_trackers(&hash, json!({ "replace": { "orig": orig, "new": new_u } }))
        .await
    {
        Ok(_) => {
            st.backend.invalidate_transfers_cache().await;
            (StatusCode::OK, "Ok.").into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn apply_queue_op(st: &QbitRouterState, body: &[u8], op: QbitQueueOp) -> Response {
    let form = parse_form_map(body);
    let raw = form.get("hashes").map(String::as_str).unwrap_or("");
    let hashes = match resolve_hashes_spec(st.backend.as_ref(), raw).await {
        Ok(h) => h,
        Err(r) => return r,
    };
    if let Some(ref b) = st.bridge.0 {
        if let Err(e) = b.set_queue_priority(hashes, op).await {
            if !e.is_module_unavailable() {
                return monarr_err_response(&e);
            }
        }
    }
    st.backend.invalidate_transfers_cache().await;
    (StatusCode::OK, "Ok.").into_response()
}

async fn qbit_torrents_top_prio(State(st): State<QbitRouterState>, body: Bytes) -> Response {
    apply_queue_op(&st, &body, QbitQueueOp::Top).await
}

async fn qbit_torrents_bottom_prio(State(st): State<QbitRouterState>, body: Bytes) -> Response {
    apply_queue_op(&st, &body, QbitQueueOp::Bottom).await
}

async fn qbit_torrents_increase_prio(State(st): State<QbitRouterState>, body: Bytes) -> Response {
    apply_queue_op(&st, &body, QbitQueueOp::Increase).await
}

async fn qbit_torrents_decrease_prio(State(st): State<QbitRouterState>, body: Bytes) -> Response {
    apply_queue_op(&st, &body, QbitQueueOp::Decrease).await
}

fn validate_rel_rename_path(raw: &str) -> std::result::Result<String, &'static str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("rename path must not be empty");
    }
    if trimmed.bytes().any(|b| b == 0 || b < 0x20) {
        return Err("rename path contains invalid characters");
    }
    let p = Path::new(trimmed);
    if p.is_absolute() {
        return Err("rename path must be relative");
    }
    let mut normalized = PathBuf::new();
    for comp in p.components() {
        match comp {
            Component::Normal(s) => normalized.push(s),
            Component::CurDir => {}
            _ => return Err("rename path must not contain traversal segments"),
        }
    }
    if normalized.as_os_str().is_empty() {
        return Err("rename path must not be empty");
    }
    Ok(normalized.to_string_lossy().to_string())
}

async fn rename_entry_common(st: &QbitRouterState, body: &[u8], is_folder: bool) -> Response {
    let form = parse_form_map(body);
    let hash = match require_hash_param(form.get("hash").map(String::as_str)) {
        Ok(h) => h,
        Err(r) => return r,
    };
    let old_path = match form
        .get("oldPath")
        .map(|s| validate_rel_rename_path(s))
        .transpose()
    {
        Ok(Some(p)) => p,
        Ok(None) => return json_err(StatusCode::BAD_REQUEST, "missing 'oldPath'"),
        Err(msg) => return json_err(StatusCode::BAD_REQUEST, msg),
    };
    let new_path = match form
        .get("newPath")
        .map(|s| validate_rel_rename_path(s))
        .transpose()
    {
        Ok(Some(p)) => p,
        Ok(None) => return json_err(StatusCode::BAD_REQUEST, "missing 'newPath'"),
        Err(msg) => return json_err(StatusCode::BAD_REQUEST, msg),
    };
    if let Some(ref b) = st.bridge.0 {
        let res = if is_folder {
            b.rename_folder(&hash, &old_path, &new_path).await
        } else {
            b.rename_file(&hash, &old_path, &new_path).await
        };
        if let Err(e) = res {
            if !e.is_module_unavailable() {
                return monarr_err_response(&e);
            }
        }
    }
    st.backend.invalidate_transfers_cache().await;
    (StatusCode::OK, "Ok.").into_response()
}

async fn qbit_torrents_rename_file(State(st): State<QbitRouterState>, body: Bytes) -> Response {
    rename_entry_common(&st, &body, false).await
}

async fn qbit_torrents_rename_folder(State(st): State<QbitRouterState>, body: Bytes) -> Response {
    rename_entry_common(&st, &body, true).await
}

async fn qbit_sync_maindata(
    State(st): State<QbitRouterState>,
    uri: axum::http::Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let params = match parse_read_params_map(&uri, &headers, &body) {
        Ok(m) => m,
        Err(r) => return r,
    };
    let req_rid = match parse_opt_int_param::<u64>(&params, "rid") {
        Ok(r) => r,
        Err(r) => return r,
    };
    let list = match st.backend.list_transfers_cached().await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    let limits = st
        .backend
        .transfer_global_limits(None)
        .await
        .unwrap_or(Value::Null);
    let settings = st.backend.runtime_settings().await.unwrap_or_default();
    let download_dir = PathBuf::from(settings.download_dir);
    let free_space_on_disk = available_disk_bytes_cached(download_dir).await;
    let telem_val = st.backend.bt_native_telemetry().await.ok();
    let telem_map = extract_telemetry_torrents_map(telem_val.as_ref());
    let detail_map = collect_inspect_details(st.backend.as_ref(), &list).await;
    let dht_nodes = telem_val
        .as_ref()
        .and_then(|v| {
            v.pointer("/counters/dht_nodes")
                .or_else(|| v.get("dht_nodes"))
        })
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let mut torrents_map: HashMap<String, Value> = HashMap::with_capacity(list.len());
    let mut dl_speed_sum: u64 = 0;
    let mut up_speed_sum: u64 = 0;

    for t in list.iter() {
        dl_speed_sum = dl_speed_sum.saturating_add(t.download_rate_bps);
        up_speed_sum = up_speed_sum.saturating_add(t.upload_rate_bps);
        let key = t.info_hash.to_ascii_lowercase();
        torrents_map.insert(
            t.info_hash.clone(),
            to_qbit_torrent_json_enriched(t.clone(), detail_map.get(&key), telem_map.get(&key)),
        );
    }

    let categories_map = collect_categories_map(&list, &st.overlay, &st.bridge).await;
    let tags_set = collect_tags_set(&list, &st.overlay, &st.bridge).await;
    let server_state = json!({
        "dl_info_speed": limits.get("current_dl_rate_bps").and_then(Value::as_u64).unwrap_or(dl_speed_sum),
        "up_info_speed": limits.get("current_ul_rate_bps").and_then(Value::as_u64).unwrap_or(up_speed_sum),
        "dl_rate_limit": limits.get("download_limit_bps").and_then(Value::as_u64).unwrap_or(0),
        "up_rate_limit": limits.get("upload_limit_bps").and_then(Value::as_u64).unwrap_or(0),
        "use_alt_speed_limits": limits.get("alt_speed_enabled").and_then(Value::as_bool).unwrap_or(false),
        "connection_status": "connected",
        "dht_nodes": dht_nodes,
        "free_space_on_disk": free_space_on_disk,
    });

    let session_key = maindata_session_key(&headers);
    let payload = st.maindata.compute(
        &session_key,
        req_rid,
        torrents_map,
        categories_map,
        tags_set,
        server_state,
    );
    Json(payload).into_response()
}

async fn qbit_sync_torrent_peers(
    State(st): State<QbitRouterState>,
    uri: axum::http::Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let params = match parse_read_params_map(&uri, &headers, &body) {
        Ok(m) => m,
        Err(r) => return r,
    };
    let hash = match require_hash_param(params.get("hash").map(String::as_str)) {
        Ok(h) => h,
        Err(r) => return r,
    };
    let req_rid = match parse_opt_int_param::<u64>(&params, "rid") {
        Ok(r) => r,
        Err(r) => return r,
    };
    let mut peers_map = serde_json::Map::new();
    match st.backend.inspect_transfer(&hash).await {
        Ok(detail) => {
            if let Some(arr) = detail.get("peers").and_then(Value::as_array) {
                for (idx, p) in arr.iter().enumerate() {
                    let ip = p.get("ip").and_then(Value::as_str).unwrap_or("0.0.0.0");
                    let port = p.get("port").and_then(Value::as_u64).unwrap_or(0);
                    let key = if port > 0 {
                        format!("{ip}:{port}")
                    } else {
                        format!("{ip}:{idx}")
                    };
                    peers_map.insert(key, p.clone());
                }
            }
        }
        Err(e) if e.is_module_unavailable() => {}
        Err(e) => return monarr_err_response(&e),
    }
    let rid = req_rid.unwrap_or(0).saturating_add(1);
    Json(json!({
        "full_update": true,
        "peers": peers_map,
        "rid": rid,
        "show_flags": true,
    }))
    .into_response()
}

async fn qbit_transfer_info(State(st): State<QbitRouterState>) -> Response {
    let limits = st
        .backend
        .transfer_global_limits(None)
        .await
        .unwrap_or(Value::Null);
    let list = st.backend.list_transfers_cached().await.unwrap_or_default();
    let dl_sum: u64 = list.iter().map(|t| t.download_rate_bps).sum();
    let ul_sum: u64 = list.iter().map(|t| t.upload_rate_bps).sum();
    let dl_data: u64 = list.iter().map(|t| t.downloaded_bytes).sum();
    let ul_data: u64 = list.iter().map(|t| t.uploaded_bytes).sum();
    Json(json!({
        "dl_info_speed": limits.get("current_dl_rate_bps").and_then(Value::as_u64).unwrap_or(dl_sum),
        "dl_info_data": dl_data,
        "up_info_speed": limits.get("current_ul_rate_bps").and_then(Value::as_u64).unwrap_or(ul_sum),
        "up_info_data": ul_data,
        "dl_rate_limit": limits.get("download_limit_bps").and_then(Value::as_u64).unwrap_or(0),
        "up_rate_limit": limits.get("upload_limit_bps").and_then(Value::as_u64).unwrap_or(0),
        "dht_nodes": 0,
        "connection_status": "connected",
    }))
    .into_response()
}

async fn qbit_transfer_download_limit(State(st): State<QbitRouterState>) -> Response {
    let limits = st
        .backend
        .transfer_global_limits(None)
        .await
        .unwrap_or(Value::Null);
    let v = limits
        .get("download_limit_bps")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    (StatusCode::OK, v.to_string()).into_response()
}

async fn qbit_transfer_upload_limit(State(st): State<QbitRouterState>) -> Response {
    let limits = st
        .backend
        .transfer_global_limits(None)
        .await
        .unwrap_or(Value::Null);
    let v = limits
        .get("upload_limit_bps")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    (StatusCode::OK, v.to_string()).into_response()
}

async fn qbit_transfer_speed_limits_mode(State(st): State<QbitRouterState>) -> Response {
    let limits = st
        .backend
        .transfer_global_limits(None)
        .await
        .unwrap_or(Value::Null);
    let alt = limits
        .get("alt_speed_enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    (StatusCode::OK, if alt { "1" } else { "0" }).into_response()
}

async fn qbit_transfer_set_download_limit(
    State(st): State<QbitRouterState>,
    body: Bytes,
) -> Response {
    let form = parse_form_map(&body);
    let Some(limit) = form.get("limit").and_then(|v| v.trim().parse::<u64>().ok()) else {
        return json_err(StatusCode::BAD_REQUEST, "missing or invalid 'limit'");
    };
    match st
        .backend
        .transfer_global_limits(Some(json!({ "download_limit_bps": limit })))
        .await
    {
        Ok(_) => (StatusCode::OK, "Ok.").into_response(),
        Err(e) if e.is_module_unavailable() => (StatusCode::OK, "Ok.").into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn qbit_transfer_set_upload_limit(
    State(st): State<QbitRouterState>,
    body: Bytes,
) -> Response {
    let form = parse_form_map(&body);
    let Some(limit) = form.get("limit").and_then(|v| v.trim().parse::<u64>().ok()) else {
        return json_err(StatusCode::BAD_REQUEST, "missing or invalid 'limit'");
    };
    match st
        .backend
        .transfer_global_limits(Some(json!({ "upload_limit_bps": limit })))
        .await
    {
        Ok(_) => (StatusCode::OK, "Ok.").into_response(),
        Err(e) if e.is_module_unavailable() => (StatusCode::OK, "Ok.").into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn qbit_transfer_toggle_speed_limits_mode(State(st): State<QbitRouterState>) -> Response {
    let cur = st
        .backend
        .transfer_global_limits(None)
        .await
        .ok()
        .and_then(|v| v.get("alt_speed_enabled").and_then(Value::as_bool))
        .unwrap_or(false);
    match st
        .backend
        .transfer_global_limits(Some(json!({ "alt_speed_enabled": !cur })))
        .await
    {
        Ok(_) => (StatusCode::OK, "Ok.").into_response(),
        Err(e) if e.is_module_unavailable() => (StatusCode::OK, "Ok.").into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn qbit_transfer_ban_peers(State(st): State<QbitRouterState>, body: Bytes) -> Response {
    let form = parse_form_map(&body);
    let peers: Vec<String> = form
        .get("peers")
        .map(String::as_str)
        .unwrap_or("")
        .split('|')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if peers.is_empty() {
        return json_err(StatusCode::BAD_REQUEST, "missing 'peers'");
    }
    match st.backend.ban_transfer_peers(peers).await {
        Ok(_) => (StatusCode::OK, "Ok.").into_response(),
        Err(e) if e.is_module_unavailable() => (StatusCode::OK, "Ok.").into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

fn content_layout_to_qbit(raw: Option<&str>) -> &'static str {
    match raw.map(str::trim).unwrap_or("") {
        "subfolder" | "Subfolder" => "Subfolder",
        "no_subfolder" | "NoSubfolder" => "NoSubfolder",
        _ => "Original",
    }
}

async fn qbit_app_preferences(State(st): State<QbitRouterState>) -> Response {
    let settings = st.backend.runtime_settings().await.unwrap_or_default();
    let limits = st
        .backend
        .transfer_global_limits(None)
        .await
        .unwrap_or(Value::Null);
    let queue_prefs = st.backend.bt_queue_prefs_get().await.unwrap_or(Value::Null);

    let queueing_enabled = queue_prefs
        .get("queueing_enabled")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let max_active_downloads = queue_prefs
        .get("max_active_downloads")
        .and_then(Value::as_u64)
        .unwrap_or(3);
    let max_active_uploads = queue_prefs
        .get("max_active_uploads")
        .and_then(Value::as_u64)
        .unwrap_or(3);
    let max_active_torrents = queue_prefs
        .get("max_active_torrents")
        .and_then(Value::as_u64)
        .unwrap_or(5);
    let dont_count_slow_torrents = queue_prefs
        .get("dont_count_slow_torrents")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let slow_dl_thresh = queue_prefs
        .get("slow_torrent_dl_rate_threshold_kib")
        .and_then(Value::as_u64)
        .unwrap_or(2);
    let slow_ul_thresh = queue_prefs
        .get("slow_torrent_ul_rate_threshold_kib")
        .and_then(Value::as_u64)
        .unwrap_or(2);
    let slow_inactive_timer = queue_prefs
        .get("slow_torrent_inactive_timer_secs")
        .and_then(Value::as_u64)
        .unwrap_or(60);
    let max_ratio_enabled = queue_prefs
        .get("max_ratio_enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let max_ratio = queue_prefs
        .get("max_ratio")
        .and_then(Value::as_f64)
        .unwrap_or(-1.0);
    let max_seeding_time_enabled = queue_prefs
        .get("max_seeding_time_enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let max_seeding_time = queue_prefs
        .get("max_seeding_time")
        .and_then(Value::as_i64)
        .unwrap_or(-1);
    let max_inactive_seeding_time_enabled = queue_prefs
        .get("max_inactive_seeding_time_enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let max_inactive_seeding_time = queue_prefs
        .get("max_inactive_seeding_time")
        .and_then(Value::as_i64)
        .unwrap_or(-1);
    let auto_tmm_enabled = queue_prefs
        .get("auto_tmm_enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let torrent_content_layout = content_layout_to_qbit(
        queue_prefs
            .get("torrent_content_layout")
            .and_then(Value::as_str),
    );
    let alt_dl_limit = queue_prefs
        .get("alt_dl_limit_bps")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let alt_up_limit = queue_prefs
        .get("alt_up_limit_bps")
        .and_then(Value::as_u64)
        .unwrap_or(0);

    let mut obj = serde_json::Map::with_capacity(40);
    obj.insert("save_path".into(), json!(settings.download_dir));
    obj.insert("temp_path_enabled".into(), json!(false));
    obj.insert("listen_port".into(), json!(settings.listen_port));
    obj.insert("dht".into(), json!(settings.dht_enabled));
    obj.insert("pex".into(), json!(settings.pex_enabled));
    obj.insert("lsd".into(), json!(settings.lsd_enabled));
    obj.insert(
        "dl_limit".into(),
        json!(limits
            .get("download_limit_bps")
            .and_then(Value::as_u64)
            .unwrap_or(0)),
    );
    obj.insert(
        "up_limit".into(),
        json!(limits
            .get("upload_limit_bps")
            .and_then(Value::as_u64)
            .unwrap_or(0)),
    );
    obj.insert("alt_dl_limit".into(), json!(alt_dl_limit));
    obj.insert("alt_up_limit".into(), json!(alt_up_limit));
    obj.insert("max_connec".into(), json!(settings.max_global_peers));
    obj.insert(
        "max_connec_per_torrent".into(),
        json!(settings.max_peers_per_torrent),
    );
    obj.insert(
        "create_subfolder_enabled".into(),
        json!(torrent_content_layout != "NoSubfolder"),
    );
    obj.insert(
        "torrent_content_layout".into(),
        json!(torrent_content_layout),
    );
    obj.insert("auto_tmm_enabled".into(), json!(auto_tmm_enabled));
    obj.insert("category_changed_tmm_enabled".into(), json!(false));
    obj.insert("save_path_changed_tmm_enabled".into(), json!(true));
    obj.insert("preallocate_all".into(), json!(false));
    obj.insert("incomplete_files_ext".into(), json!(false));
    obj.insert("autorun_enabled".into(), json!(false));
    obj.insert("max_ratio_enabled".into(), json!(max_ratio_enabled));
    obj.insert("max_ratio".into(), json!(max_ratio));
    obj.insert(
        "max_seeding_time_enabled".into(),
        json!(max_seeding_time_enabled),
    );
    obj.insert("max_seeding_time".into(), json!(max_seeding_time));
    obj.insert(
        "max_inactive_seeding_time_enabled".into(),
        json!(max_inactive_seeding_time_enabled),
    );
    obj.insert(
        "max_inactive_seeding_time".into(),
        json!(max_inactive_seeding_time),
    );
    obj.insert("queueing_enabled".into(), json!(queueing_enabled));
    obj.insert("max_active_downloads".into(), json!(max_active_downloads));
    obj.insert("max_active_uploads".into(), json!(max_active_uploads));
    obj.insert("max_active_torrents".into(), json!(max_active_torrents));
    obj.insert(
        "dont_count_slow_torrents".into(),
        json!(dont_count_slow_torrents),
    );
    obj.insert(
        "slow_torrent_dl_rate_threshold".into(),
        json!(slow_dl_thresh),
    );
    obj.insert(
        "slow_torrent_ul_rate_threshold".into(),
        json!(slow_ul_thresh),
    );
    obj.insert(
        "slow_torrent_inactive_timer".into(),
        json!(slow_inactive_timer),
    );

    {
        let ov = st
            .overlay
            .preferences
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for (k, v) in ov.iter() {
            if !is_backend_managed_pref_key(k) {
                obj.insert(k.clone(), v.clone());
            }
        }
    }

    Json(Value::Object(obj)).into_response()
}

async fn qbit_app_set_preferences(State(st): State<QbitRouterState>, body: Bytes) -> Response {
    let parsed_json: Value = if let Ok(v) = serde_json::from_slice::<Value>(&body) {
        v
    } else {
        let form = parse_form_map(&body);
        let Some(raw) = form.get("json") else {
            return json_err(StatusCode::BAD_REQUEST, "missing 'json' payload");
        };
        match serde_json::from_str::<Value>(raw) {
            Ok(v) => v,
            Err(_) => return json_err(StatusCode::BAD_REQUEST, "invalid JSON preferences"),
        }
    };
    let Some(obj) = parsed_json.as_object() else {
        return json_err(StatusCode::BAD_REQUEST, "preferences must be a JSON object");
    };

    {
        let guard = st
            .overlay
            .preferences
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let new_keys = obj
            .keys()
            .filter(|k| !is_backend_managed_pref_key(k) && !guard.contains_key(k.as_str()))
            .count();
        if guard.len().saturating_add(new_keys) > MAX_OVERLAY_PREFERENCES {
            return json_err(
                StatusCode::BAD_REQUEST,
                format!("preferences overlay exceeds {MAX_OVERLAY_PREFERENCES} key limit"),
            );
        }
    }

    let settings = match st.backend.runtime_settings().await {
        Ok(s) => s,
        Err(e) => return monarr_err_response(&e),
    };
    let roots = settings.download_roots;
    let mut bt_patch = QbitBtPrefsPatch::default();
    let mut limit_patch = serde_json::Map::new();

    if let Some(sp) = obj.get("save_path").and_then(Value::as_str) {
        match validate_and_resolve_savepath(sp, &roots) {
            Ok(p) => {
                bt_patch.download_dir = Some(p.to_string_lossy().to_string());
            }
            Err(msg) => return json_err(StatusCode::BAD_REQUEST, msg),
        }
    }
    for (key, slot) in [
        ("dht", &mut bt_patch.enable_dht_public),
        ("pex", &mut bt_patch.enable_pex_public),
        ("lsd", &mut bt_patch.enable_lsd_public),
    ] {
        if let Some(val) = obj.get(key) {
            let Some(b) = val.as_bool() else {
                return json_err(
                    StatusCode::BAD_REQUEST,
                    format!("preference '{key}' must be a boolean"),
                );
            };
            *slot = Some(b);
        }
    }
    if let Some(n) = obj.get("max_connec_per_torrent").and_then(Value::as_u64) {
        bt_patch.max_peers_per_torrent = Some(n.clamp(1, MAX_CONNEC_PER_TORRENT));
    }
    if !bt_patch.is_empty() {
        if let Err(e) = st.backend.patch_bt_preferences(bt_patch).await {
            return monarr_err_response(&e);
        }
    }

    if let Some(dl) = obj.get("dl_limit").and_then(Value::as_u64) {
        limit_patch.insert("download_limit_bps".into(), json!(dl));
    }
    if let Some(ul) = obj.get("up_limit").and_then(Value::as_u64) {
        limit_patch.insert("upload_limit_bps".into(), json!(ul));
    }
    if !limit_patch.is_empty() {
        if let Err(e) = st
            .backend
            .transfer_global_limits(Some(Value::Object(limit_patch)))
            .await
        {
            if !e.is_module_unavailable() {
                return monarr_err_response(&e);
            }
        }
    }

    if QUEUE_PREF_KEYS.iter().any(|k| obj.contains_key(*k)) {
        if let Ok(mut live_q) = st.backend.bt_queue_prefs_get().await {
            if let Some(q_obj) = live_q.as_object_mut() {
                for &k in QUEUE_PREF_KEYS {
                    if let Some(v) = obj.get(k) {
                        if k == "torrent_content_layout" {
                            if let Some(layout) = v.as_str().and_then(TransferContentLayout::parse)
                            {
                                if let Ok(lv) = serde_json::to_value(layout) {
                                    q_obj.insert(k.into(), lv);
                                }
                            }
                        } else {
                            q_obj.insert(k.into(), v.clone());
                        }
                    }
                }
                if let Err(e) = st.backend.bt_queue_prefs_save(live_q).await {
                    if !e.is_module_unavailable() {
                        return monarr_err_response(&e);
                    }
                }
            }
        }
    }

    {
        let mut guard = st
            .overlay
            .preferences
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for (k, v) in obj {
            if is_backend_managed_pref_key(k) {
                continue;
            }
            if !guard.contains_key(k) && guard.len() >= MAX_OVERLAY_PREFERENCES {
                return json_err(
                    StatusCode::BAD_REQUEST,
                    format!("preferences overlay exceeds {MAX_OVERLAY_PREFERENCES} key limit"),
                );
            }
            guard.insert(k.clone(), v.clone());
        }
    }
    (StatusCode::OK, "Ok.").into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use chrono::Utc;
    use monarr_core::{ModuleId, TransferBackendKind, TransferFile, TransferFilePriority};
    use std::sync::atomic::{AtomicBool, Ordering};
    use tower::ServiceExt;

    #[test]
    fn rfc7578_extract_boundary_and_parse_binary_and_quoted_filenames() {
        assert_eq!(
            extract_boundary("multipart/form-data; charset=utf-8; boundary=\"----B\\\"123\""),
            Some("----B\"123".to_string())
        );
        assert!(extract_boundary("application/x-www-form-urlencoded; boundary=abc").is_none());

        let boundary = "----MonarrStrictBoundary";
        let mut binary_payload = vec![0x00, 0xff, b'\r', b'\n'];
        binary_payload.extend_from_slice(format!("--{boundary}not-a-delimiter\r\n").as_bytes());
        binary_payload.extend_from_slice(b"d4:infod4:name4:teste4:testi1eee\r\n");

        let mut body = Vec::new();
        body.extend_from_slice(b"preamble ignored\r\n");
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(
            b"Content-Disposition: form-data; filename=\"My \\\"Movie\\\"; name=\\\"fake\\\".torrent\"; name=\"torrents\"\r\n",
        );
        body.extend_from_slice(b"Content-Type: application/x-bittorrent\r\n\r\n");
        body.extend_from_slice(&binary_payload);
        body.extend_from_slice(format!("\r\n--{boundary}\r\n").as_bytes());
        body.extend_from_slice(b"content-disposition: form-data; name=category\r\n\r\nmovies\r\n");
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(
            b"Content-Disposition: form-data; name=\"savepath\"\r\n\r\n/data/downloads/movies\r\n",
        );
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(b"Content-Disposition: form-data; name=\"autoTMM\"\r\n\r\ntrue\r\n");
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(
            b"Content-Disposition: form-data; name=\"contentLayout\"\r\n\r\nNoSubfolder\r\n",
        );
        body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());

        let parsed = parse_multipart_add(&body, boundary).expect("valid multipart");
        assert_eq!(parsed.torrent_files.len(), 1);
        assert_eq!(parsed.torrent_files[0], binary_payload);
        assert_eq!(parsed.category.as_deref(), Some("movies"));
        assert_eq!(
            parsed.save_path_raw.as_deref(),
            Some("/data/downloads/movies")
        );
        assert_eq!(parsed.auto_tmm, Some(true));
        assert_eq!(
            parsed.content_layout,
            Some(TransferContentLayout::NoSubfolder)
        );
    }

    #[test]
    fn rfc7578_rejects_malformed_multipart() {
        let boundary = "abc";
        let truncated = b"--abc\r\nContent-Disposition: form-data; name=\"torrents\"\r\n\r\ndata";
        assert!(parse_multipart_add(truncated, boundary).is_err());

        let missing_disp = b"--abc\r\nContent-Type: text/plain\r\n\r\ndata\r\n--abc--\r\n";
        assert!(parse_multipart_add(missing_disp, boundary).is_err());
    }

    #[test]
    fn savepath_containment_blocks_traversal_null_and_broken_symlinks() {
        let base = std::env::temp_dir().join(format!("monarr-qbit-test-{}", uuid::Uuid::new_v4()));
        let allowed = base.join("downloads");
        std::fs::create_dir_all(&allowed).unwrap();
        let outside = base.join("etc");
        std::fs::create_dir_all(&outside).unwrap();
        let roots = vec![allowed.clone()];

        assert!(validate_and_resolve_savepath("../etc", &roots).is_err());
        assert!(validate_and_resolve_savepath("/tmp/foo\0bar", &roots).is_err());
        assert!(validate_and_resolve_savepath(outside.to_str().unwrap(), &roots).is_err());

        let sub = allowed.join("tv");
        let ok_abs = validate_and_resolve_savepath(sub.to_str().unwrap(), &roots).unwrap();
        assert!(ok_abs.starts_with(std::fs::canonicalize(&allowed).unwrap()));

        let ok_rel = validate_and_resolve_savepath("movies/hd", &roots).unwrap();
        assert!(ok_rel.starts_with(std::fs::canonicalize(&allowed).unwrap()));

        #[cfg(unix)]
        {
            let link = allowed.join("escape_link");
            std::os::unix::fs::symlink(&outside, &link).unwrap();
            assert!(validate_and_resolve_savepath(link.to_str().unwrap(), &roots).is_err());

            let broken = allowed.join("broken_escape");
            std::os::unix::fs::symlink(outside.join("missing_target"), &broken).unwrap();
            assert!(validate_and_resolve_savepath(broken.to_str().unwrap(), &roots).is_err());
            assert!(
                validate_and_resolve_savepath(broken.join("nested").to_str().unwrap(), &roots)
                    .is_err()
            );
        }

        let _ = std::fs::remove_dir_all(&base);
    }

    type RemoteFetchFn = Box<
        dyn Fn(&str, usize) -> Option<std::result::Result<Vec<u8>, (StatusCode, String)>> + Send,
    >;

    struct MockQbitBackend {
        root_dir: PathBuf,
        expected_password: Option<SecretString>,
        live_password: Mutex<Option<SecretString>>,
        trusted_proxy_hops: std::sync::atomic::AtomicUsize,
        remote_fetch_handler: Mutex<Option<RemoteFetchFn>>,
        remote_fetch_calls: Mutex<Vec<(String, usize)>>,
        runtime_settings_override: Mutex<Option<QbitRuntimeSettings>>,
        transfers: Mutex<Vec<TransferInfo>>,
        last_add: Mutex<Option<AddTransferRequest>>,
        last_delete: Mutex<Option<(String, DeletePolicy)>>,
        last_location: Mutex<Option<(String, String)>>,
        last_file_prio: Mutex<Option<(String, Vec<usize>, u8)>>,
        last_bt_patch: Mutex<Option<QbitBtPrefsPatch>>,
        blocked_url_hosts: Mutex<Vec<String>>,
        checked_download_urls: Mutex<Vec<String>>,
        tunes: Mutex<Vec<(String, Value)>>,
        global_limits: Mutex<Value>,
        queue_prefs: Mutex<Value>,
        telemetry: Mutex<Option<Value>>,
        seq_dl: AtomicBool,
        fail_patch_config: AtomicBool,
        fail_tune_transfer: AtomicBool,
    }

    impl MockQbitBackend {
        fn new(root_dir: PathBuf, password: Option<&str>) -> Self {
            let hash = "0123456789abcdef0123456789abcdef01234567".to_string();
            Self {
                transfers: Mutex::new(vec![TransferInfo {
                    id: hash.clone(),
                    info_hash: hash,
                    name: "Show.S01E01".to_string(),
                    backend: TransferBackendKind::NativeBt,
                    state: TransferState::Seeding,
                    is_private: true,
                    tracker_domain: Some("tracker.example.org".to_string()),
                    tracker_status: Some("working".to_string()),
                    category: Some("tv".to_string()),
                    tags: vec!["hd".to_string()],
                    save_path: root_dir.join("tv"),
                    total_bytes: 1_000_000,
                    downloaded_bytes: 1_000_000,
                    uploaded_bytes: 2_500_000,
                    download_rate_bps: 0,
                    upload_rate_bps: 50_000,
                    progress: 1.0,
                    ratio: 2.5,
                    seed_time_secs: 3600,
                    added_at: Utc::now(),
                    completed_at: Some(Utc::now()),
                    files: vec![TransferFile {
                        path: root_dir.join("tv/Show.S01E01.mkv"),
                        size_bytes: 1_000_000,
                        progress: 1.0,
                        priority: TransferFilePriority::Normal,
                        ..Default::default()
                    }],
                    last_activity_at: Some(Utc::now()),
                    ratio_limit: Some(2.0),
                    seeding_time_limit_mins: Some(1440),
                    inactive_seeding_time_limit_mins: Some(-1),
                    client_state: Some("uploading".to_string()),
                }]),
                root_dir,
                expected_password: password.map(SecretString::new),
                live_password: Mutex::new(None),
                trusted_proxy_hops: std::sync::atomic::AtomicUsize::new(0),
                remote_fetch_handler: Mutex::new(None),
                remote_fetch_calls: Mutex::new(Vec::new()),
                runtime_settings_override: Mutex::new(None),
                last_add: Mutex::new(None),
                last_delete: Mutex::new(None),
                last_location: Mutex::new(None),
                last_file_prio: Mutex::new(None),
                last_bt_patch: Mutex::new(None),
                blocked_url_hosts: Mutex::new(Vec::new()),
                checked_download_urls: Mutex::new(Vec::new()),
                tunes: Mutex::new(Vec::new()),
                global_limits: Mutex::new(json!({
                    "download_limit_bps": 102400,
                    "upload_limit_bps": 51200,
                    "alt_speed_enabled": false,
                })),
                queue_prefs: Mutex::new(json!({
                    "queueing_enabled": false,
                    "max_active_downloads": 7,
                    "max_active_uploads": 9,
                    "max_active_torrents": 12,
                    "dont_count_slow_torrents": true,
                    "slow_torrent_dl_rate_threshold_kib": 10,
                    "slow_torrent_ul_rate_threshold_kib": 15,
                    "slow_torrent_inactive_timer_secs": 120,
                    "max_ratio_enabled": true,
                    "max_ratio": 2.5,
                    "max_seeding_time_enabled": true,
                    "max_seeding_time": 4320,
                    "max_inactive_seeding_time_enabled": false,
                    "max_inactive_seeding_time": -1,
                    "auto_tmm_enabled": true,
                    "torrent_content_layout": "subfolder",
                    "alt_dl_limit_bps": 10000,
                    "alt_up_limit_bps": 5000,
                })),
                telemetry: Mutex::new(None),
                seq_dl: AtomicBool::new(false),
                fail_patch_config: AtomicBool::new(false),
                fail_tune_transfer: AtomicBool::new(false),
            }
        }
    }

    #[async_trait]
    impl QbitCompatBackend for MockQbitBackend {
        fn trusted_proxy_hops(&self) -> usize {
            self.trusted_proxy_hops.load(Ordering::SeqCst)
        }

        async fn effective_password(&self) -> Option<SecretString> {
            self.live_password.lock().unwrap().clone()
        }

        async fn fetch_remote_torrent_url(
            &self,
            url: &str,
            max_bytes: usize,
        ) -> Option<std::result::Result<Vec<u8>, (StatusCode, String)>> {
            self.remote_fetch_calls
                .lock()
                .unwrap()
                .push((url.to_string(), max_bytes));
            let guard = self.remote_fetch_handler.lock().unwrap();
            guard.as_ref().and_then(|f| f(url, max_bytes))
        }

        async fn check_preauthenticated_request(&self, headers: &HeaderMap) -> bool {
            let live = self.live_password.lock().unwrap().clone();
            let Some(expected) = live.or_else(|| self.expected_password.clone()) else {
                return false;
            };
            let Some(auth) = headers
                .get(header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
            else {
                return false;
            };
            auth.strip_prefix("Bearer ")
                .is_some_and(|tok| constant_time_secret_eq(tok.trim(), expected.expose_secret()))
        }

        async fn runtime_settings(&self) -> Result<QbitRuntimeSettings> {
            if let Some(ov) = self.runtime_settings_override.lock().unwrap().clone() {
                return Ok(ov);
            }
            Ok(QbitRuntimeSettings {
                download_dir: self.root_dir.to_string_lossy().to_string(),
                download_roots: vec![self.root_dir.clone()],
                listen_port: 6881,
                max_global_peers: 350,
                max_peers_per_torrent: 80,
                dht_enabled: false,
                pex_enabled: false,
                lsd_enabled: false,
            })
        }

        async fn patch_bt_preferences(&self, patch: QbitBtPrefsPatch) -> Result<()> {
            if self.fail_patch_config.load(Ordering::SeqCst) {
                return Err(MonarrError::Policy("config mutations locked".into()));
            }
            *self.last_bt_patch.lock().unwrap() = Some(patch);
            Ok(())
        }

        async fn check_download_url_policy(&self, raw_url: &str) -> Result<()> {
            self.checked_download_urls
                .lock()
                .unwrap()
                .push(raw_url.to_string());
            let blocked = self.blocked_url_hosts.lock().unwrap().clone();
            if let Ok(parsed) = Url::parse(raw_url) {
                if let Some(host) = parsed.host_str() {
                    if blocked.iter().any(|b| host.eq_ignore_ascii_case(b)) {
                        return Err(MonarrError::Policy(format!(
                            "blocked download URL host '{host}' ({raw_url})"
                        )));
                    }
                }
            }
            Ok(())
        }

        async fn list_transfers_cached(&self) -> Result<Arc<Vec<TransferInfo>>> {
            Ok(Arc::new(self.transfers.lock().unwrap().clone()))
        }

        async fn invalidate_transfers_cache(&self) {}

        async fn add_transfer(&self, req: AddTransferRequest) -> Result<TransferInfo> {
            *self.last_add.lock().unwrap() = Some(req);
            Ok(self.transfers.lock().unwrap()[0].clone())
        }

        async fn control_transfer(
            &self,
            info_hash: &str,
            action: TransferAction,
            policy: DeletePolicy,
        ) -> Result<()> {
            if action == TransferAction::Remove {
                *self.last_delete.lock().unwrap() = Some((info_hash.to_string(), policy));
                self.transfers
                    .lock()
                    .unwrap()
                    .retain(|t| t.info_hash != info_hash);
            }
            Ok(())
        }

        async fn inspect_transfer(&self, info_hash: &str) -> Result<Value> {
            let list = self.transfers.lock().unwrap();
            let t = list
                .iter()
                .find(|t| t.info_hash.eq_ignore_ascii_case(info_hash))
                .ok_or_else(|| MonarrError::NotFound("not found".into()))?;
            Ok(json!({
                "info": t,
                "trackers": [{
                    "url": "https://tracker.example.org/announce?passkey=secret",
                    "status": "working",
                    "num_seeds": 14,
                    "num_leeches": 3,
                    "num_peers": 17,
                }],
                "peers": [
                    { "ip": "10.0.0.2", "port": 51413, "client": "qBittorrent/5.0", "progress": 1.0 },
                    { "ip": "10.0.0.3", "port": 51414, "client": "Monarr/0.1", "progress": 0.45 },
                ],
                "download_limit_bps": 250_000,
                "upload_limit_bps": 125_000,
                "queue_position": 4,
                "auto_tmm": true,
                "force_start": true,
                "super_seeding": false,
                "sequential_download": self.seq_dl.load(Ordering::SeqCst),
                "first_last_piece_prio": true,
            }))
        }

        async fn tune_transfer(&self, info_hash: &str, patch: Value) -> Result<Value> {
            if self.fail_tune_transfer.load(Ordering::SeqCst) {
                return Err(MonarrError::Policy(
                    "tune rejected for https://tracker.example.org/announce?passkey=TOPSECRET"
                        .into(),
                ));
            }
            if let Some(b) = patch.get("sequential_download").and_then(Value::as_bool) {
                self.seq_dl.store(b, Ordering::SeqCst);
            }
            self.tunes
                .lock()
                .unwrap()
                .push((info_hash.to_string(), patch));
            Ok(json!({ "ok": true }))
        }

        async fn set_transfer_location(&self, info_hash: &str, path: &str) -> Result<Value> {
            *self.last_location.lock().unwrap() = Some((info_hash.to_string(), path.to_string()));
            Ok(json!({ "ok": true }))
        }

        async fn set_transfer_file_priority(
            &self,
            info_hash: &str,
            file_ids: Vec<usize>,
            priority: u8,
        ) -> Result<Value> {
            *self.last_file_prio.lock().unwrap() =
                Some((info_hash.to_string(), file_ids, priority));
            Ok(json!({ "ok": true }))
        }

        async fn edit_transfer_trackers(&self, _info_hash: &str, _req: Value) -> Result<Value> {
            Ok(json!({ "ok": true }))
        }

        async fn ban_transfer_peers(&self, _peers: Vec<String>) -> Result<Value> {
            Ok(json!({ "ok": true }))
        }

        async fn transfer_global_limits(&self, update: Option<Value>) -> Result<Value> {
            if let Some(u) = update {
                let mut g = self.global_limits.lock().unwrap();
                if let Some(dl) = u.get("download_limit_bps") {
                    g["download_limit_bps"] = dl.clone();
                }
                if let Some(ul) = u.get("upload_limit_bps") {
                    g["upload_limit_bps"] = ul.clone();
                }
                if let Some(alt) = u.get("alt_speed_enabled") {
                    g["alt_speed_enabled"] = alt.clone();
                }
            }
            Ok(self.global_limits.lock().unwrap().clone())
        }

        async fn bt_native_telemetry(&self) -> Result<Value> {
            if let Some(v) = self.telemetry.lock().unwrap().clone() {
                Ok(v)
            } else {
                Err(MonarrError::ModuleDisabled(ModuleId::BtNative))
            }
        }

        async fn bt_queue_prefs_get(&self) -> Result<Value> {
            Ok(self.queue_prefs.lock().unwrap().clone())
        }

        async fn bt_queue_prefs_save(&self, prefs: Value) -> Result<Value> {
            *self.queue_prefs.lock().unwrap() = prefs.clone();
            Ok(prefs)
        }
    }

    type RenameLog = Arc<Mutex<Vec<(String, String, String, bool)>>>;

    struct MockQbitBridge {
        reannounced: Arc<Mutex<Vec<String>>>,
        renamed: RenameLog,
        cats: Mutex<Vec<QbitCategoryDto>>,
        tags: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl QbitCompatBridge for MockQbitBridge {
        async fn export_torrent(&self, _info_hash: &str) -> Result<Vec<u8>> {
            Ok(b"d4:infod4:name4:teste4:testi1ee".to_vec())
        }
        async fn reannounce_transfer(&self, info_hash: &str) -> Result<()> {
            self.reannounced.lock().unwrap().push(info_hash.to_string());
            Ok(())
        }
        async fn piece_states(&self, _info_hash: &str) -> Result<Vec<u8>> {
            Ok(vec![2, 1, 0])
        }
        async fn list_categories(&self) -> Result<Vec<QbitCategoryDto>> {
            Ok(self.cats.lock().unwrap().clone())
        }
        async fn upsert_category(&self, category: QbitCategoryDto) -> Result<()> {
            let mut guard = self.cats.lock().unwrap();
            guard.retain(|c| c.name != category.name);
            guard.push(category);
            Ok(())
        }
        async fn remove_categories(&self, names: Vec<String>) -> Result<()> {
            self.cats
                .lock()
                .unwrap()
                .retain(|c| !names.contains(&c.name));
            Ok(())
        }
        async fn list_tags(&self) -> Result<Vec<String>> {
            Ok(self.tags.lock().unwrap().clone())
        }
        async fn create_tags(&self, tags: Vec<String>) -> Result<()> {
            let mut guard = self.tags.lock().unwrap();
            for t in tags {
                if !guard.contains(&t) {
                    guard.push(t);
                }
            }
            Ok(())
        }
        async fn delete_tags(&self, tags: Vec<String>) -> Result<()> {
            self.tags.lock().unwrap().retain(|t| !tags.contains(t));
            Ok(())
        }
        async fn set_queue_priority(&self, _hashes: Vec<String>, _op: QbitQueueOp) -> Result<()> {
            Ok(())
        }
        async fn rename_file(&self, info_hash: &str, old_path: &str, new_path: &str) -> Result<()> {
            self.renamed.lock().unwrap().push((
                info_hash.to_string(),
                old_path.to_string(),
                new_path.to_string(),
                false,
            ));
            Ok(())
        }
        async fn rename_folder(
            &self,
            info_hash: &str,
            old_path: &str,
            new_path: &str,
        ) -> Result<()> {
            self.renamed.lock().unwrap().push((
                info_hash.to_string(),
                old_path.to_string(),
                new_path.to_string(),
                true,
            ));
            Ok(())
        }
    }

    fn build_test_app(
        backend: Arc<MockQbitBackend>,
        bridge: Option<Arc<dyn QbitCompatBridge>>,
    ) -> (Router, QbitCompatStatsHandle) {
        build_test_app_with_policy(backend, bridge, TorrentFetchPolicy::default())
    }

    fn build_test_app_with_policy(
        backend: Arc<MockQbitBackend>,
        bridge: Option<Arc<dyn QbitCompatBridge>>,
        fetch_policy: TorrentFetchPolicy,
    ) -> (Router, QbitCompatStatsHandle) {
        let cfg = QbitCompatConfig {
            accepted_usernames: vec!["admin".to_string(), "monarr".to_string()],
            case_insensitive_username: true,
            password: backend.expected_password.clone(),
            allow_anonymous: false,
            cookie_secure: false,
            cookie_path: "/".to_string(),
        };
        build_router_inner(
            backend,
            cfg,
            bridge,
            16 * 1024 * 1024 + 256 * 1024,
            fetch_policy,
        )
    }

    #[tokio::test]
    async fn qbit_compat_full_v5_api_and_delta_sync_and_safety_gates() {
        let base = std::env::temp_dir().join(format!("monarr-qbit-api-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&base).unwrap();
        let backend = Arc::new(MockQbitBackend::new(base.clone(), Some("secret-pw")));
        let reannounced = Arc::new(Mutex::new(Vec::new()));
        let renamed = Arc::new(Mutex::new(Vec::new()));
        let bridge = Arc::new(MockQbitBridge {
            reannounced: Arc::clone(&reannounced),
            renamed: Arc::clone(&renamed),
            cats: Mutex::new(Vec::new()),
            tags: Mutex::new(Vec::new()),
        });
        let (app, stats) = build_test_app(Arc::clone(&backend), Some(bridge));
        assert_eq!(stats.active_sessions(), 0);

        // 1. Login -> SID cookie works; logout revokes SID.
        let login_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v2/auth/login")
                    .body(Body::from("username=admin&password=secret-pw"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(login_res.status(), StatusCode::OK);
        assert_eq!(stats.active_sessions(), 1);
        let set_cookie = login_res
            .headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        let sid_cookie = set_cookie.split(';').next().unwrap().to_string();

        let webapi = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v2/app/webapiVersion")
                    .header(header::COOKIE, &sid_cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(webapi.status(), StatusCode::OK);
        let webapi_bytes = axum::body::to_bytes(webapi.into_body(), 1024)
            .await
            .unwrap();
        assert_eq!(&webapi_bytes[..], b"2.11.2");

        // 2. Delta sync maindata: rid=0 gives full_update=true, subsequent rid=1 gives diff, removal yields torrents_removed.
        let md0 = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v2/sync/maindata?rid=0")
                    .header(header::COOKIE, &sid_cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let md0_json: Value =
            serde_json::from_slice(&axum::body::to_bytes(md0.into_body(), 64_000).await.unwrap())
                .unwrap();
        assert_eq!(md0_json["full_update"], true);
        let rid1 = md0_json["rid"].as_u64().unwrap();
        assert!(md0_json["torrents"]["0123456789abcdef0123456789abcdef01234567"].is_object());

        let md1 = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/api/v2/sync/maindata?rid={rid1}"))
                    .header(header::COOKIE, &sid_cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let md1_json: Value =
            serde_json::from_slice(&axum::body::to_bytes(md1.into_body(), 64_000).await.unwrap())
                .unwrap();
        assert_eq!(md1_json["full_update"], false);
        assert!(md1_json.get("torrents").is_none());

        // 3. Add with autoTMM, contentLayout, stopped, ratioLimit, seedingTimeLimit, sequentialDownload.
        let add_body = url::form_urlencoded::Serializer::new(String::new())
            .append_pair(
                "urls",
                "magnet:?xt=urn:btih:abcdef0123456789abcdef0123456789abcdef01",
            )
            .append_pair("stopped", "true")
            .append_pair("autoTMM", "true")
            .append_pair("contentLayout", "Subfolder")
            .append_pair("ratioLimit", "1.5")
            .append_pair("seedingTimeLimit", "720")
            .append_pair("sequentialDownload", "true")
            .finish();
        let add_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v2/torrents/add")
                    .header(header::COOKIE, &sid_cookie)
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(add_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(add_res.status(), StatusCode::OK);
        let added = backend.last_add.lock().unwrap().take().unwrap();
        assert!(added.paused);
        assert_eq!(added.auto_tmm, Some(true));
        assert_eq!(added.content_layout, Some(TransferContentLayout::Subfolder));
        assert_eq!(added.ratio_limit, Some(1.5));
        assert_eq!(added.seeding_time_limit_mins, Some(720));
        assert!(backend.seq_dl.load(Ordering::SeqCst));

        // 4. filePrio, pieceStates, export, reannounce, renameFile, setShareLimits, categories & tags CRUD.
        let prio_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v2/torrents/filePrio")
                    .header(header::COOKIE, &sid_cookie)
                    .body(Body::from(
                        "hash=0123456789abcdef0123456789abcdef01234567&id=0|1&priority=0",
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(prio_res.status(), StatusCode::OK);
        assert_eq!(
            backend.last_file_prio.lock().unwrap().as_ref().unwrap().2,
            0
        );

        let states_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v2/torrents/pieceStates?hash=0123456789abcdef0123456789abcdef01234567")
                    .header(header::COOKIE, &sid_cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(states_res.status(), StatusCode::OK);
        let states_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(states_res.into_body(), 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(states_json, json!([2, 1, 0]));

        let export_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v2/torrents/export?hash=0123456789abcdef0123456789abcdef01234567")
                    .header(header::COOKIE, &sid_cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(export_res.status(), StatusCode::OK);
        assert_eq!(
            axum::body::to_bytes(export_res.into_body(), 1024)
                .await
                .unwrap(),
            &b"d4:infod4:name4:teste4:testi1ee"[..]
        );

        let reann_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v2/torrents/reannounce")
                    .header(header::COOKIE, &sid_cookie)
                    .body(Body::from(
                        "hashes=0123456789abcdef0123456789abcdef01234567",
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(reann_res.status(), StatusCode::OK);
        assert_eq!(reannounced.lock().unwrap().len(), 1);

        let ren_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v2/torrents/renameFile")
                    .header(header::COOKIE, &sid_cookie)
                    .body(Body::from(
                        "hash=0123456789abcdef0123456789abcdef01234567&oldPath=a.mkv&newPath=b.mkv",
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ren_res.status(), StatusCode::OK);
        assert_eq!(renamed.lock().unwrap().len(), 1);

        let seq_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v2/torrents/toggleSequentialDownload")
                    .header(header::COOKIE, &sid_cookie)
                    .body(Body::from("hashes=all"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(seq_res.status(), StatusCode::OK);
        assert!(!backend.seq_dl.load(Ordering::SeqCst));

        let share_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v2/torrents/setShareLimits")
                    .header(header::COOKIE, &sid_cookie)
                    .body(Body::from(
                        "hashes=all&ratioLimit=2.5&seedingTimeLimit=1440&inactiveSeedingTimeLimit=60",
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(share_res.status(), StatusCode::OK);

        let bad_loc = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v2/torrents/setLocation")
                    .header(header::COOKIE, &sid_cookie)
                    .body(Body::from("hashes=all&location=/etc/escape"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_loc.status(), StatusCode::BAD_REQUEST);

        let good_loc = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v2/torrents/setLocation")
                    .header(header::COOKIE, &sid_cookie)
                    .body(Body::from("hashes=all&location=moved"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(good_loc.status(), StatusCode::OK);
        assert!(backend.last_location.lock().unwrap().is_some());

        let cat_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v2/torrents/createCategory")
                    .header(header::COOKIE, &sid_cookie)
                    .body(Body::from("category=anime&savePath=anime"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cat_res.status(), StatusCode::OK);
        let cats_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v2/torrents/categories")
                    .header(header::COOKIE, &sid_cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let cats_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(cats_res.into_body(), 4096)
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(cats_json["anime"]["savePath"].is_string());

        let del_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v2/torrents/delete")
                    .header(header::COOKIE, &sid_cookie)
                    .body(Body::from("hashes=all&deleteFiles=true"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(del_res.status(), StatusCode::OK);
        assert_eq!(
            backend.last_delete.lock().unwrap().as_ref().unwrap().1,
            DeletePolicy::SafeHardlink
        );

        let rid2 = md1_json["rid"].as_u64().unwrap();
        let md2 = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/api/v2/sync/maindata?rid={rid2}"))
                    .header(header::COOKIE, &sid_cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let md2_json: Value =
            serde_json::from_slice(&axum::body::to_bytes(md2.into_body(), 64_000).await.unwrap())
                .unwrap();
        assert_eq!(
            md2_json["torrents_removed"],
            json!(["0123456789abcdef0123456789abcdef01234567"])
        );

        let logout_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v2/auth/logout")
                    .header(header::COOKIE, &sid_cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(logout_res.status(), StatusCode::OK);
        assert_eq!(stats.active_sessions(), 0);
        let post_logout = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v2/app/version")
                    .header(header::COOKIE, &sid_cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(post_logout.status(), StatusCode::FORBIDDEN);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn qbit_torrents_add_http_url_fetch_ssrf_btn_and_redirect_policy_blocks() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let base = std::env::temp_dir().join(format!("monarr-qbit-http-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&base).unwrap();
        let backend = Arc::new(MockQbitBackend::new(base.clone(), Some("secret-pw")));

        let (strict_app, _) = build_test_app(Arc::clone(&backend), None);

        for blocked_url in [
            "http://169.254.169.254/latest/meta-data/",
            "http://127.0.0.1:9999/secret.torrent",
            "http://10.0.0.1/internal.torrent",
            "http://[::ffff:169.254.169.254]/imds.torrent",
            "http://[64:ff9b::169.254.169.254]/nat64.torrent",
            "http://localhost/local.torrent",
            "https://broadcasthe.net/torrents.php?action=download&id=42",
            "https://landof.tv./torrents.php?action=download&id=42",
            "https://api.broadcasthe.net./download.torrent",
        ] {
            let body = url::form_urlencoded::Serializer::new(String::new())
                .append_pair("urls", blocked_url)
                .finish();
            let res = strict_app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/api/v2/torrents/add")
                        .header(header::AUTHORIZATION, "Bearer secret-pw")
                        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                res.status(),
                StatusCode::FORBIDDEN,
                "expected 403 for blocked URL {blocked_url}"
            );
            assert!(backend.last_add.lock().unwrap().is_none());
        }

        let file_body = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("urls", "file:///etc/passwd")
            .finish();
        let file_res = strict_app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v2/torrents/add")
                    .header(header::AUTHORIZATION, "Bearer secret-pw")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(file_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(file_res.status(), StatusCode::BAD_REQUEST);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let sample_torrent = b"d8:announce28:https://tracker.test/ann4:infod4:name4:test12:piece lengthi16384e6:pieces20:01234567890123456789ee".to_vec();
        let sample_clone = sample_torrent.clone();
        let srv = tokio::spawn(async move {
            for _ in 0..4 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut req_buf = [0u8; 2048];
                let n = sock.read(&mut req_buf).await.unwrap_or(0);
                let req_str = String::from_utf8_lossy(&req_buf[..n]);
                let first_line = req_str.lines().next().unwrap_or("");
                if first_line.contains("GET /ok.torrent") {
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/x-bittorrent\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        sample_clone.len()
                    );
                    let _ = sock.write_all(hdr.as_bytes()).await;
                    let _ = sock.write_all(&sample_clone).await;
                } else if first_line.contains("GET /redir-imds") {
                    let resp = "HTTP/1.1 302 Found\r\nLocation: http://169.254.169.254/latest/meta-data/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = sock.write_all(resp.as_bytes()).await;
                } else if first_line.contains("GET /redir-btn") {
                    let resp = "HTTP/1.1 302 Found\r\nLocation: https://landof.tv./torrents.php?id=99\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = sock.write_all(resp.as_bytes()).await;
                } else if first_line.contains("GET /redir-blocked-domain") {
                    let resp = "HTTP/1.1 302 Found\r\nLocation: https://blocked.tracker.example/dl.torrent?passkey=sekret\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = sock.write_all(resp.as_bytes()).await;
                }
            }
        });

        backend
            .blocked_url_hosts
            .lock()
            .unwrap()
            .push("blocked.tracker.example".to_string());

        let (test_app, _) = build_test_app_with_policy(
            Arc::clone(&backend),
            None,
            TorrentFetchPolicy {
                allowed_test_addr: Some(addr),
            },
        );

        let ok_body = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("urls", &format!("http://{addr}/ok.torrent"))
            .finish();
        let ok_res = test_app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v2/torrents/add")
                    .header(header::AUTHORIZATION, "Bearer secret-pw")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(ok_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok_res.status(), StatusCode::OK);
        let added = backend.last_add.lock().unwrap().take().unwrap();
        match added.source {
            TransferSource::TorrentBytes(bytes) => assert_eq!(bytes, sample_torrent),
            other => panic!("expected TransferSource::TorrentBytes, got {other:?}"),
        }

        for redir_path in ["/redir-imds", "/redir-btn", "/redir-blocked-domain"] {
            let body = url::form_urlencoded::Serializer::new(String::new())
                .append_pair("urls", &format!("http://{addr}{redir_path}"))
                .finish();
            let res = test_app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/api/v2/torrents/add")
                        .header(header::AUTHORIZATION, "Bearer secret-pw")
                        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                res.status(),
                StatusCode::FORBIDDEN,
                "redirect {redir_path} must be blocked with 403"
            );
            let err_bytes = axum::body::to_bytes(res.into_body(), 8192).await.unwrap();
            let err_str = String::from_utf8_lossy(&err_bytes);
            assert!(
                !err_str.contains("sekret"),
                "passkey must be redacted from error response: {err_str}"
            );
            assert!(backend.last_add.lock().unwrap().is_none());
        }

        assert!(backend
            .checked_download_urls
            .lock()
            .unwrap()
            .iter()
            .any(|u| u.contains("blocked.tracker.example")));

        srv.abort();
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn qbit_real_metadata_free_space_queue_prefs_v5_parity_and_error_redaction() {
        let base = std::env::temp_dir().join(format!("monarr-qbit-meta-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&base).unwrap();
        let backend = Arc::new(MockQbitBackend::new(base.clone(), Some("secret-pw")));
        let hash = "0123456789abcdef0123456789abcdef01234567";
        let paused_dl_hash = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let paused_up_hash = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        {
            let mut list = backend.transfers.lock().unwrap();
            list[0].files = vec![
                TransferFile {
                    index: 0,
                    path: base.join("tv/part1.mkv"),
                    size_bytes: 300_000,
                    verified_bytes: 300_000,
                    progress: 1.0,
                    priority: TransferFilePriority::Normal,
                },
                TransferFile {
                    index: 1,
                    path: base.join("tv/part2.mkv"),
                    size_bytes: 700_000,
                    verified_bytes: 700_000,
                    progress: 1.0,
                    priority: TransferFilePriority::High,
                },
            ];
            list.push(TransferInfo {
                id: paused_dl_hash.into(),
                info_hash: paused_dl_hash.into(),
                name: "Paused.DL".into(),
                backend: TransferBackendKind::NativeBt,
                state: TransferState::Paused,
                is_private: true,
                tracker_domain: Some("tracker.example.org".into()),
                tracker_status: Some("working".into()),
                category: Some("tv".into()),
                tags: vec![],
                save_path: base.join("tv"),
                total_bytes: 1_048_576,
                downloaded_bytes: 524_288,
                uploaded_bytes: 0,
                download_rate_bps: 131_072,
                upload_rate_bps: 0,
                progress: 0.5,
                ratio: 0.0,
                seed_time_secs: 0,
                added_at: Utc::now() - chrono::Duration::seconds(120),
                completed_at: None,
                files: vec![],
                last_activity_at: Some(Utc::now()),
                ratio_limit: None,
                seeding_time_limit_mins: None,
                inactive_seeding_time_limit_mins: None,
                client_state: None,
            });
            list.push(TransferInfo {
                id: paused_up_hash.into(),
                info_hash: paused_up_hash.into(),
                name: "Paused.UP".into(),
                backend: TransferBackendKind::NativeBt,
                state: TransferState::Paused,
                is_private: true,
                tracker_domain: Some("tracker.example.org".into()),
                tracker_status: Some("working".into()),
                category: Some("tv".into()),
                tags: vec![],
                save_path: base.join("tv"),
                total_bytes: 1_048_576,
                downloaded_bytes: 1_048_576,
                uploaded_bytes: 2_097_152,
                download_rate_bps: 0,
                upload_rate_bps: 0,
                progress: 1.0,
                ratio: 2.0,
                seed_time_secs: 600,
                added_at: Utc::now() - chrono::Duration::seconds(900),
                completed_at: Some(Utc::now() - chrono::Duration::seconds(600)),
                files: vec![],
                last_activity_at: Some(Utc::now()),
                ratio_limit: None,
                seeding_time_limit_mins: None,
                inactive_seeding_time_limit_mins: None,
                client_state: Some("pausedUP".into()),
            });
        }
        *backend.telemetry.lock().unwrap() = Some(json!({
            "torrents": [
                {
                    "info_hash": hash,
                    "verified_bytes": 1_000_000,
                    "pieces_verified": 4,
                    "total_pieces": 4,
                    "connected_peers": 2,
                    "candidate_peers": 9,
                    "duplicate_block_bytes": 16384,
                    "session_downloaded": 500_000,
                    "session_uploaded": 750_000,
                    "interval_secs": 1800,
                }
            ]
        }));

        let (app, _) = build_test_app(Arc::clone(&backend), None);

        let ver_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v2/app/version")
                    .header(header::AUTHORIZATION, "Bearer secret-pw")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ver_res.status(), StatusCode::OK);
        let ver_bytes = axum::body::to_bytes(ver_res.into_body(), 1024)
            .await
            .unwrap();
        assert_eq!(&ver_bytes[..], b"v5.0.0");

        let md_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v2/sync/maindata?rid=0")
                    .header(header::AUTHORIZATION, "Bearer secret-pw")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(md_res.status(), StatusCode::OK);
        let md_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(md_res.into_body(), 128_000)
                .await
                .unwrap(),
        )
        .unwrap();
        #[cfg(unix)]
        assert!(
            md_json["server_state"]["free_space_on_disk"]
                .as_u64()
                .unwrap_or(0)
                > 0
        );

        for flt in ["paused", "stopped"] {
            let flt_res = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(format!("/api/v2/torrents/info?filter={flt}"))
                        .header(header::AUTHORIZATION, "Bearer secret-pw")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(flt_res.status(), StatusCode::OK);
            let arr: Vec<Value> = serde_json::from_slice(
                &axum::body::to_bytes(flt_res.into_body(), 64_000)
                    .await
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(arr.len(), 2);
            let dl_item = arr.iter().find(|t| t["hash"] == paused_dl_hash).unwrap();
            assert_eq!(dl_item["state"], "stoppedDL");
            assert_eq!(dl_item["eta"], 4);
            assert_eq!(dl_item["completed"], 524_288);
            let up_item = arr.iter().find(|t| t["hash"] == paused_up_hash).unwrap();
            assert_eq!(up_item["state"], "stoppedUP");
        }

        let info_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/api/v2/torrents/info?hashes={hash}"))
                    .header(header::AUTHORIZATION, "Bearer secret-pw")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let info_arr: Vec<Value> = serde_json::from_slice(
            &axum::body::to_bytes(info_res.into_body(), 64_000)
                .await
                .unwrap(),
        )
        .unwrap();
        let t0 = &info_arr[0];
        assert_eq!(t0["dl_limit"], 250_000);
        assert_eq!(t0["up_limit"], 125_000);
        assert_eq!(t0["priority"], 4);
        assert_eq!(t0["num_seeds"], 1);
        assert_eq!(t0["num_leechs"], 1);
        assert_eq!(t0["num_complete"], 14);
        assert_eq!(t0["num_incomplete"], 3);
        assert_eq!(t0["auto_tmm"], true);
        assert_eq!(t0["force_start"], true);
        assert_eq!(t0["f_l_piece_prio"], true);
        assert_eq!(t0["completed"], 1_000_000);

        let props_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/api/v2/torrents/properties?hash={hash}"))
                    .header(header::AUTHORIZATION, "Bearer secret-pw")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let props: Value = serde_json::from_slice(
            &axum::body::to_bytes(props_res.into_body(), 64_000)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(props["pieces_num"], 4);
        assert_eq!(props["pieces_have"], 4);
        assert_eq!(props["piece_size"], 262_144);
        assert_eq!(props["seeds"], 1);
        assert_eq!(props["seeds_total"], 14);
        assert_eq!(props["total_wasted"], 16384);
        assert_eq!(props["reannounce"], 1800);

        let files_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/api/v2/torrents/files?hash={hash}"))
                    .header(header::AUTHORIZATION, "Bearer secret-pw")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let files: Vec<Value> = serde_json::from_slice(
            &axum::body::to_bytes(files_res.into_body(), 64_000)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(files.len(), 2);
        assert_eq!(files[0]["piece_range"], json!([0, 1]));
        assert_eq!(files[1]["piece_range"], json!([1, 3]));

        let prefs_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v2/app/preferences")
                    .header(header::AUTHORIZATION, "Bearer secret-pw")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let prefs: Value = serde_json::from_slice(
            &axum::body::to_bytes(prefs_res.into_body(), 64_000)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(prefs["queueing_enabled"], false);
        assert_eq!(prefs["max_active_downloads"], 7);
        assert_eq!(prefs["max_active_uploads"], 9);
        assert_eq!(prefs["max_active_torrents"], 12);
        assert_eq!(prefs["max_ratio_enabled"], true);
        assert_eq!(prefs["max_ratio"], 2.5);
        assert_eq!(prefs["auto_tmm_enabled"], true);
        assert_eq!(prefs["torrent_content_layout"], "Subfolder");

        let clamp_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v2/app/setPreferences")
                    .header(header::AUTHORIZATION, "Bearer secret-pw")
                    .body(Body::from(r#"{"max_connec_per_torrent": 99999}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(clamp_res.status(), StatusCode::OK);
        let bt_patch = backend.last_bt_patch.lock().unwrap().take().unwrap();
        assert_eq!(bt_patch.max_peers_per_torrent, Some(MAX_CONNEC_PER_TORRENT));

        backend.fail_patch_config.store(true, Ordering::SeqCst);
        let fail_pref = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v2/app/setPreferences")
                    .header(header::AUTHORIZATION, "Bearer secret-pw")
                    .body(Body::from(r#"{"dht": true, "should_not_persist": "nope"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(fail_pref.status(), StatusCode::FORBIDDEN);
        backend.fail_patch_config.store(false, Ordering::SeqCst);

        let prefs_after_fail = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v2/app/preferences")
                    .header(header::AUTHORIZATION, "Bearer secret-pw")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let prefs_after_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(prefs_after_fail.into_body(), 64_000)
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(prefs_after_json.get("should_not_persist").is_none());

        let mut big_map = serde_json::Map::new();
        for i in 0..=MAX_OVERLAY_PREFERENCES {
            big_map.insert(format!("custom_key_{i}"), json!(i));
        }
        let over_cap = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v2/app/setPreferences")
                    .header(header::AUTHORIZATION, "Bearer secret-pw")
                    .body(Body::from(Value::Object(big_map).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(over_cap.status(), StatusCode::BAD_REQUEST);

        backend.fail_tune_transfer.store(true, Ordering::SeqCst);
        let add_tune_fail = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v2/torrents/add")
                    .header(header::AUTHORIZATION, "Bearer secret-pw")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(
                        "urls=magnet%3A%3Fxt%3Durn%3Abtih%3Aabcdef0123456789abcdef0123456789abcdef01&sequentialDownload=true",
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(add_tune_fail.status(), StatusCode::FORBIDDEN);
        let err_bytes = axum::body::to_bytes(add_tune_fail.into_body(), 8192)
            .await
            .unwrap();
        let err_str = String::from_utf8_lossy(&err_bytes);
        assert!(
            !err_str.contains("TOPSECRET"),
            "passkey must be redacted from monarr_err_response: {err_str}"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn qbit_csrf_cross_port_login_csrf_lockout_secure_cookie_and_concurrent_maindata() {
        let base = std::env::temp_dir().join(format!("monarr-qbit-sec-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&base).unwrap();
        let backend = Arc::new(MockQbitBackend::new(base.clone(), Some("secret-pw")));
        let (app, _) = build_test_app(Arc::clone(&backend), None);

        // Cross-origin POST /api/v2/auth/login without SID cookie is blocked by CSRF guard!
        let login_csrf_mismatch = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v2/auth/login")
                    .header(header::HOST, "nas.local:8790")
                    .header(header::ORIGIN, "http://evil.example")
                    .body(Body::from("username=admin&password=secret-pw"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(login_csrf_mismatch.status(), StatusCode::FORBIDDEN);
        assert!(login_csrf_mismatch
            .headers()
            .get(header::SET_COOKIE)
            .is_none());

        // Same-origin login succeeds; X-Forwarded-Proto: https sets `; Secure`.
        let https_login = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v2/auth/login")
                    .header(header::HOST, "nas.local:8790")
                    .header(header::ORIGIN, "http://nas.local:8790")
                    .header("x-forwarded-proto", "https")
                    .header("x-real-ip", "203.0.113.10")
                    .body(Body::from("username=admin&password=secret-pw"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(https_login.status(), StatusCode::OK);
        let https_cookie = https_login
            .headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        assert!(https_cookie.contains("; Secure"));
        let sid_cookie = https_cookie.split(';').next().unwrap().to_string();

        let http_login = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v2/auth/login")
                    .header("x-real-ip", "203.0.113.11")
                    .body(Body::from("username=admin&password=secret-pw"))
                    .unwrap(),
            )
            .await
            .unwrap();
        let http_cookie = http_login
            .headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        assert!(!http_cookie.contains("; Secure"));

        let csrf_mismatch = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v2/torrents/delete")
                    .header(header::COOKIE, &sid_cookie)
                    .header(header::HOST, "nas.local:8787")
                    .header(header::ORIGIN, "http://nas.local:3000")
                    .body(Body::from("hashes=all&deleteFiles=true"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(csrf_mismatch.status(), StatusCode::FORBIDDEN);
        assert!(backend.last_delete.lock().unwrap().is_none());

        let csrf_no_host = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v2/torrents/delete")
                    .header(header::COOKIE, &sid_cookie)
                    .header(header::ORIGIN, "http://nas.local:3000")
                    .body(Body::from("hashes=all&deleteFiles=true"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(csrf_no_host.status(), StatusCode::FORBIDDEN);

        let csrf_referer_mismatch = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v2/torrents/pause")
                    .header(header::COOKIE, &sid_cookie)
                    .header(header::HOST, "nas.local:8787")
                    .header(header::REFERER, "http://nas.local:3000/dashboard")
                    .body(Body::from("hashes=all"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(csrf_referer_mismatch.status(), StatusCode::FORBIDDEN);

        let csrf_same_port = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v2/torrents/pause")
                    .header(header::COOKIE, &sid_cookie)
                    .header(header::HOST, "nas.local:8787")
                    .header(header::ORIGIN, "http://nas.local:8787")
                    .body(Body::from("hashes=all"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(csrf_same_port.status(), StatusCode::OK);

        let headless_post = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v2/torrents/pause")
                    .header(header::COOKIE, &sid_cookie)
                    .body(Body::from("hashes=all"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(headless_post.status(), StatusCode::OK);

        let attacker_addr = SocketAddr::from(([198, 51, 100, 77], 43210));
        for attempt in 1..=MAX_LOGIN_FAILURES {
            let mut req = Request::builder()
                .method("POST")
                .uri("/api/v2/auth/login")
                .body(Body::from("username=admin&password=wrong-password"))
                .unwrap();
            req.extensions_mut().insert(ConnectInfo(attacker_addr));
            let res = app.clone().oneshot(req).await.unwrap();
            assert_eq!(
                res.status(),
                StatusCode::OK,
                "failure #{attempt} should return 200 Fails."
            );
        }
        let mut locked_req = Request::builder()
            .method("POST")
            .uri("/api/v2/auth/login")
            .body(Body::from("username=admin&password=secret-pw"))
            .unwrap();
        locked_req
            .extensions_mut()
            .insert(ConnectInfo(attacker_addr));
        let locked_res = app.clone().oneshot(locked_req).await.unwrap();
        assert_eq!(locked_res.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!(locked_res.headers().get(header::RETRY_AFTER).is_some());

        let mut other_req = Request::builder()
            .method("POST")
            .uri("/api/v2/auth/login")
            .body(Body::from("username=admin&password=secret-pw"))
            .unwrap();
        other_req
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([198, 51, 100, 88], 43211))));
        let other_res = app.clone().oneshot(other_req).await.unwrap();
        assert_eq!(other_res.status(), StatusCode::OK);

        let poller_a_0 = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v2/sync/maindata?rid=0")
                    .header(header::AUTHORIZATION, "Bearer secret-pw")
                    .header(header::USER_AGENT, "Sonarr/4.0")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let a0: Value = serde_json::from_slice(
            &axum::body::to_bytes(poller_a_0.into_body(), 64_000)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(a0["full_update"], true);
        let a_rid1 = a0["rid"].as_u64().unwrap();

        let poller_b_0 = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v2/sync/maindata?rid=0")
                    .header(header::AUTHORIZATION, "Bearer secret-pw")
                    .header(header::USER_AGENT, "cross-seed/6.0")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let b0: Value = serde_json::from_slice(
            &axum::body::to_bytes(poller_b_0.into_body(), 64_000)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(b0["full_update"], true);
        let b_rid1 = b0["rid"].as_u64().unwrap();

        let poller_a_1 = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/api/v2/sync/maindata?rid={a_rid1}"))
                    .header(header::AUTHORIZATION, "Bearer secret-pw")
                    .header(header::USER_AGENT, "Sonarr/4.0")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let a1: Value = serde_json::from_slice(
            &axum::body::to_bytes(poller_a_1.into_body(), 64_000)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(a1["full_update"], false);
        assert_eq!(a1["rid"].as_u64().unwrap(), a_rid1 + 1);

        let poller_b_1 = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/api/v2/sync/maindata?rid={b_rid1}"))
                    .header(header::AUTHORIZATION, "Bearer secret-pw")
                    .header(header::USER_AGENT, "cross-seed/6.0")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let b1: Value = serde_json::from_slice(
            &axum::body::to_bytes(poller_b_1.into_body(), 64_000)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(b1["full_update"], false);
        assert_eq!(b1["rid"].as_u64().unwrap(), b_rid1 + 1);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn qbit_bearer_and_api_key_lockout_and_trusted_proxy_hops() {
        let base = std::env::temp_dir().join(format!("monarr-qbit-lock-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&base).unwrap();
        let backend = Arc::new(MockQbitBackend::new(base.clone(), Some("secret-pw")));
        let (app, _) = build_test_app(Arc::clone(&backend), None);

        // #4: When trusted_proxy_hops == 0 (default), X-Forwarded-For / X-Real-Ip are NEVER
        // trusted even on loopback sockets, so rotating spoofed headers still hits 127.0.0.1.
        let loopback_addr = SocketAddr::from(([127, 0, 0, 1], 45001));
        for attempt in 1..=MAX_LOGIN_FAILURES {
            let mut req = Request::builder()
                .uri("/api/v2/app/version")
                .header(header::AUTHORIZATION, "Bearer wrong-pw")
                .header("x-forwarded-for", format!("198.51.100.{attempt}"))
                .header("x-real-ip", format!("203.0.113.{attempt}"))
                .body(Body::empty())
                .unwrap();
            req.extensions_mut().insert(ConnectInfo(loopback_addr));
            let res = app.clone().oneshot(req).await.unwrap();
            assert_eq!(res.status(), StatusCode::FORBIDDEN);
        }
        // #3: Even with valid Bearer token and a brand new spoofed X-Forwarded-For, 127.0.0.1 is locked (429).
        let mut locked_bearer = Request::builder()
            .uri("/api/v2/app/version")
            .header(header::AUTHORIZATION, "Bearer secret-pw")
            .header("x-forwarded-for", "198.51.100.250")
            .body(Body::empty())
            .unwrap();
        locked_bearer
            .extensions_mut()
            .insert(ConnectInfo(loopback_addr));
        let locked_res = app.clone().oneshot(locked_bearer).await.unwrap();
        assert_eq!(locked_res.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!(locked_res.headers().get(header::RETRY_AFTER).is_some());

        // Missing ConnectInfo falls back to "loopback" and ignores X-Forwarded-For / X-Real-Ip.
        for attempt in 1..=MAX_LOGIN_FAILURES {
            let req = Request::builder()
                .uri("/api/v2/app/version")
                .header("x-api-key", format!("wrong-key-{attempt}"))
                .header("x-forwarded-for", format!("192.0.2.{attempt}"))
                .header("x-real-ip", format!("192.0.2.{}", attempt + 100))
                .body(Body::empty())
                .unwrap();
            let res = app.clone().oneshot(req).await.unwrap();
            assert_eq!(res.status(), StatusCode::FORBIDDEN);
        }
        let locked_apikey = Request::builder()
            .uri("/api/v2/app/version")
            .header("x-api-key", "still-wrong")
            .header("x-forwarded-for", "192.0.2.250")
            .body(Body::empty())
            .unwrap();
        let locked_apikey_res = app.clone().oneshot(locked_apikey).await.unwrap();
        assert_eq!(locked_apikey_res.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!(locked_apikey_res
            .headers()
            .get(header::RETRY_AFTER)
            .is_some());

        // Valid Bearer resets failure count on an unthrottled IP.
        let good_ip = SocketAddr::from(([198, 51, 100, 33], 55555));
        for _ in 0..(MAX_LOGIN_FAILURES - 1) {
            let mut req = Request::builder()
                .uri("/api/v2/app/version")
                .header(header::AUTHORIZATION, "Bearer bad")
                .body(Body::empty())
                .unwrap();
            req.extensions_mut().insert(ConnectInfo(good_ip));
            assert_eq!(
                app.clone().oneshot(req).await.unwrap().status(),
                StatusCode::FORBIDDEN
            );
        }
        let mut ok_req = Request::builder()
            .uri("/api/v2/app/version")
            .header(header::AUTHORIZATION, "Bearer secret-pw")
            .body(Body::empty())
            .unwrap();
        ok_req.extensions_mut().insert(ConnectInfo(good_ip));
        assert_eq!(
            app.clone().oneshot(ok_req).await.unwrap().status(),
            StatusCode::OK
        );
        // Should take another full MAX_LOGIN_FAILURES failures to lock out.
        let mut post_reset = Request::builder()
            .uri("/api/v2/app/version")
            .header(header::AUTHORIZATION, "Bearer bad")
            .body(Body::empty())
            .unwrap();
        post_reset.extensions_mut().insert(ConnectInfo(good_ip));
        assert_eq!(
            app.clone().oneshot(post_reset).await.unwrap().status(),
            StatusCode::FORBIDDEN
        );

        // With trusted_proxy_hops = 1 on loopback, right-to-left X-Forwarded-For extracts real client
        // IP and ignores spoofed leftmost entries.
        let mut hdrs = HeaderMap::new();
        hdrs.insert(
            "x-forwarded-for",
            HeaderValue::from_static("9.9.9.9, 198.51.100.10"),
        );
        assert_eq!(
            extract_client_ip_key(Some(ConnectInfo(loopback_addr)), &hdrs, 0),
            "127.0.0.1"
        );
        assert_eq!(
            extract_client_ip_key(Some(ConnectInfo(loopback_addr)), &hdrs, 1),
            "198.51.100.10"
        );
        assert_eq!(
            extract_client_ip_key(Some(ConnectInfo(loopback_addr)), &hdrs, 2),
            "9.9.9.9"
        );
        assert_eq!(
            extract_client_ip_key(Some(ConnectInfo(loopback_addr)), &hdrs, 3),
            "127.0.0.1"
        );
        assert_eq!(
            extract_client_ip_key(Some(ConnectInfo(good_ip)), &hdrs, 1),
            "198.51.100.33"
        );
        let mut invalid_hdrs = HeaderMap::new();
        invalid_hdrs.insert(
            "x-forwarded-for",
            HeaderValue::from_static("not-an-ip, 10.0.0.2"),
        );
        assert_eq!(
            extract_client_ip_key(Some(ConnectInfo(loopback_addr)), &invalid_hdrs, 2),
            "127.0.0.1"
        );

        // End-to-end trusted_proxy_hops = 1 lockout via router.
        let proxied_backend = Arc::new(MockQbitBackend::new(base.clone(), Some("secret-pw")));
        proxied_backend
            .trusted_proxy_hops
            .store(1, Ordering::SeqCst);
        let (proxied_app, _) = build_test_app(Arc::clone(&proxied_backend), None);
        for attempt in 1..=MAX_LOGIN_FAILURES {
            let mut req = Request::builder()
                .uri("/api/v2/app/version")
                .header(header::AUTHORIZATION, "Bearer wrong")
                .header(
                    "x-forwarded-for",
                    format!("192.0.2.{attempt}, 203.0.113.55"),
                )
                .body(Body::empty())
                .unwrap();
            req.extensions_mut().insert(ConnectInfo(loopback_addr));
            assert_eq!(
                proxied_app.clone().oneshot(req).await.unwrap().status(),
                StatusCode::FORBIDDEN
            );
        }
        let mut locked_proxied = Request::builder()
            .uri("/api/v2/app/version")
            .header(header::AUTHORIZATION, "Bearer secret-pw")
            .header("x-forwarded-for", "192.0.2.200, 203.0.113.55")
            .body(Body::empty())
            .unwrap();
        locked_proxied
            .extensions_mut()
            .insert(ConnectInfo(loopback_addr));
        assert_eq!(
            proxied_app
                .clone()
                .oneshot(locked_proxied)
                .await
                .unwrap()
                .status(),
            StatusCode::TOO_MANY_REQUESTS
        );
        let mut other_proxied = Request::builder()
            .uri("/api/v2/app/version")
            .header(header::AUTHORIZATION, "Bearer secret-pw")
            .header("x-forwarded-for", "192.0.2.200, 203.0.113.56")
            .body(Body::empty())
            .unwrap();
        other_proxied
            .extensions_mut()
            .insert(ConnectInfo(loopback_addr));
        assert_eq!(
            proxied_app
                .clone()
                .oneshot(other_proxied)
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn qbit_live_password_rotation_invalidates_and_evicts_existing_sids() {
        let base = std::env::temp_dir().join(format!("monarr-qbit-rot-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&base).unwrap();
        let backend = Arc::new(MockQbitBackend::new(base.clone(), Some("pw-v1")));
        *backend.live_password.lock().unwrap() = Some(SecretString::new("pw-v1"));
        let (app, stats) = build_test_app(Arc::clone(&backend), None);

        let login1 = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v2/auth/login")
                    .body(Body::from("username=admin&password=pw-v1"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(login1.status(), StatusCode::OK);
        let sid1 = login1
            .headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_string();
        assert_eq!(stats.active_sessions(), 1);

        let ok1 = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v2/app/version")
                    .header(header::COOKIE, &sid1)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok1.status(), StatusCode::OK);

        // Rotate live password -> old SID is rejected (403) and evicted immediately.
        *backend.live_password.lock().unwrap() = Some(SecretString::new("pw-v2"));
        let stale = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v2/app/version")
                    .header(header::COOKIE, &sid1)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(stale.status(), StatusCode::FORBIDDEN);
        assert_eq!(stats.active_sessions(), 0);

        // Even if rotated back, evicted SID cannot be reused.
        *backend.live_password.lock().unwrap() = Some(SecretString::new("pw-v1"));
        let replay = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v2/app/version")
                    .header(header::COOKIE, &sid1)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(replay.status(), StatusCode::FORBIDDEN);

        // Rotate to pw-v2: old password fails login, new password succeeds.
        *backend.live_password.lock().unwrap() = Some(SecretString::new("pw-v2"));
        let old_login = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v2/auth/login")
                    .body(Body::from("username=admin&password=pw-v1"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            axum::body::to_bytes(old_login.into_body(), 1024)
                .await
                .unwrap(),
            &b"Fails."[..]
        );

        let login2 = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v2/auth/login")
                    .body(Body::from("username=admin&password=pw-v2"))
                    .unwrap(),
            )
            .await
            .unwrap();
        let sid2 = login2
            .headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_string();
        assert_eq!(stats.active_sessions(), 1);
        let ok2 = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v2/app/version")
                    .header(header::COOKIE, &sid2)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok2.status(), StatusCode::OK);

        // Anonymous-to-password live rotation disables unauthenticated access immediately.
        let anon_backend = Arc::new(MockQbitBackend::new(base.clone(), None));
        let anon_cfg = QbitCompatConfig {
            accepted_usernames: vec!["admin".to_string()],
            case_insensitive_username: false,
            password: None,
            allow_anonymous: true,
            cookie_secure: false,
            cookie_path: "/".to_string(),
        };
        let anon_app = router(Arc::clone(&anon_backend) as _, anon_cfg, None, 1024 * 1024);
        let anon_ok = anon_app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v2/app/version")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(anon_ok.status(), StatusCode::OK);

        *anon_backend.live_password.lock().unwrap() = Some(SecretString::new("pw-v3"));
        let now_locked = anon_app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v2/app/version")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(now_locked.status(), StatusCode::FORBIDDEN);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn qbit_strict_hex_hash_validation_rejects_traversal_and_accepts_v1_v2() {
        let base = std::env::temp_dir().join(format!("monarr-qbit-hex-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&base).unwrap();
        let backend = Arc::new(MockQbitBackend::new(base.clone(), Some("secret-pw")));
        let v2_hash = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        backend.transfers.lock().unwrap().push(TransferInfo {
            id: v2_hash.to_string(),
            info_hash: v2_hash.to_string(),
            name: "V2.Release".to_string(),
            backend: TransferBackendKind::NativeBt,
            state: TransferState::Seeding,
            is_private: true,
            tracker_domain: None,
            tracker_status: None,
            category: None,
            tags: Vec::new(),
            save_path: base.clone(),
            total_bytes: 1024,
            downloaded_bytes: 1024,
            uploaded_bytes: 0,
            download_rate_bps: 0,
            upload_rate_bps: 0,
            progress: 1.0,
            ratio: 0.0,
            seed_time_secs: 0,
            added_at: Utc::now(),
            completed_at: Some(Utc::now()),
            files: Vec::new(),
            last_activity_at: None,
            ratio_limit: None,
            seeding_time_limit_mins: None,
            inactive_seeding_time_limit_mins: None,
            client_state: None,
        });
        let bridge = Arc::new(MockQbitBridge {
            reannounced: Arc::new(Mutex::new(Vec::new())),
            renamed: Arc::new(Mutex::new(Vec::new())),
            cats: Mutex::new(Vec::new()),
            tags: Mutex::new(Vec::new()),
        });
        let (app, _) = build_test_app(Arc::clone(&backend), Some(bridge));

        for bad in [
            "../../etc/passwd",
            "/etc/passwd",
            "short",
            "0123456789abcdef0123456789abcdef0123456g",
            "0123456789abcdef0123456789abcdef012345678",
        ] {
            let encoded = url::form_urlencoded::Serializer::new(String::new())
                .append_pair("hash", bad)
                .finish();
            for ep in [
                "/api/v2/torrents/export",
                "/api/v2/torrents/properties",
                "/api/v2/torrents/files",
                "/api/v2/torrents/trackers",
                "/api/v2/torrents/webseeds",
                "/api/v2/torrents/pieceStates",
                "/api/v2/sync/torrentPeers",
            ] {
                let res = app
                    .clone()
                    .oneshot(
                        Request::builder()
                            .uri(format!("{ep}?{encoded}"))
                            .header(header::AUTHORIZATION, "Bearer secret-pw")
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(
                    res.status(),
                    StatusCode::BAD_REQUEST,
                    "expected 400 on {ep} for hash '{bad}'"
                );
            }

            let multi_body = url::form_urlencoded::Serializer::new(String::new())
                .append_pair(
                    "hashes",
                    &format!("0123456789abcdef0123456789abcdef01234567|{bad}"),
                )
                .finish();
            let pause_res = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/api/v2/torrents/pause")
                        .header(header::AUTHORIZATION, "Bearer secret-pw")
                        .body(Body::from(multi_body))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(pause_res.status(), StatusCode::BAD_REQUEST);

            for (post_ep, extra) in [
                ("/api/v2/torrents/filePrio", "&id=0&priority=1"),
                (
                    "/api/v2/torrents/addTrackers",
                    "&urls=https://t.example/ann",
                ),
                (
                    "/api/v2/torrents/removeTrackers",
                    "&urls=https://t.example/ann",
                ),
                (
                    "/api/v2/torrents/editTracker",
                    "&origUrl=https://a.test/ann&newUrl=https://b.test/ann",
                ),
                ("/api/v2/torrents/renameFile", "&oldPath=a&newPath=b"),
                ("/api/v2/torrents/renameFolder", "&oldPath=a&newPath=b"),
            ] {
                let res = app
                    .clone()
                    .oneshot(
                        Request::builder()
                            .method("POST")
                            .uri(post_ep)
                            .header(header::AUTHORIZATION, "Bearer secret-pw")
                            .body(Body::from(format!("{encoded}{extra}")))
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(
                    res.status(),
                    StatusCode::BAD_REQUEST,
                    "expected 400 on {post_ep} for hash '{bad}'"
                );
            }
        }

        // Valid 64-char v2 hex hash works on export/properties/pause.
        let v2_export = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/api/v2/torrents/export?hash={v2_hash}"))
                    .header(header::AUTHORIZATION, "Bearer secret-pw")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(v2_export.status(), StatusCode::OK);
        let v2_pause = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v2/torrents/pause")
                    .header(header::AUTHORIZATION, "Bearer secret-pw")
                    .body(Body::from(format!("hashes={v2_hash}")))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(v2_pause.status(), StatusCode::OK);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn qbit_post_supported_on_all_read_endpoints_with_urlencoded_bodies() {
        let base = std::env::temp_dir().join(format!("monarr-qbit-post-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&base).unwrap();
        let backend = Arc::new(MockQbitBackend::new(base.clone(), Some("secret-pw")));
        let bridge = Arc::new(MockQbitBridge {
            reannounced: Arc::new(Mutex::new(Vec::new())),
            renamed: Arc::new(Mutex::new(Vec::new())),
            cats: Mutex::new(Vec::new()),
            tags: Mutex::new(Vec::new()),
        });
        let (app, _) = build_test_app(Arc::clone(&backend), Some(bridge));
        let hash = "0123456789abcdef0123456789abcdef01234567";

        for no_param_read in [
            "/api/v2/app/version",
            "/api/v2/app/webapiVersion",
            "/api/v2/app/buildInfo",
            "/api/v2/app/defaultSavePath",
            "/api/v2/app/preferences",
            "/api/v2/transfer/info",
            "/api/v2/transfer/downloadLimit",
            "/api/v2/transfer/uploadLimit",
            "/api/v2/transfer/speedLimitsMode",
            "/api/v2/torrents/categories",
            "/api/v2/torrents/tags",
        ] {
            let res = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(no_param_read)
                        .header(header::AUTHORIZATION, "Bearer secret-pw")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                res.status(),
                StatusCode::OK,
                "POST failed on {no_param_read}"
            );
        }

        for (ep, body_str) in [
            ("/api/v2/sync/maindata", "rid=0".to_string()),
            ("/api/v2/sync/torrentPeers", format!("hash={hash}&rid=1")),
            ("/api/v2/torrents/info", "category=tv&limit=1".to_string()),
            ("/api/v2/torrents/files", format!("hash={hash}&indexes=0")),
            ("/api/v2/torrents/trackers", format!("hash={hash}")),
            ("/api/v2/torrents/webseeds", format!("hash={hash}")),
            ("/api/v2/torrents/properties", format!("hash={hash}")),
            ("/api/v2/torrents/pieceStates", format!("hash={hash}")),
            ("/api/v2/torrents/export", format!("hash={hash}")),
        ] {
            let res = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(ep)
                        .header(header::AUTHORIZATION, "Bearer secret-pw")
                        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                        .body(Body::from(body_str))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::OK, "POST form failed on {ep}");
        }

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn qbit_torrents_add_bounds_and_delegated_remote_fetch() {
        let base =
            std::env::temp_dir().join(format!("monarr-qbit-addlim-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&base).unwrap();
        let backend = Arc::new(MockQbitBackend::new(base.clone(), Some("secret-pw")));
        let (app, _) = build_test_app(Arc::clone(&backend), None);

        // 1. Exceeding MAX_TORRENT_URLS_PER_ADD (32) fails with 400.
        let too_many_urls: String = (0..=MAX_TORRENT_URLS_PER_ADD)
            .map(|i| format!("magnet:?xt=urn:btih:{i:040x}"))
            .collect::<Vec<_>>()
            .join("\n");
        let many_body = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("urls", &too_many_urls)
            .finish();
        let many_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v2/torrents/add")
                    .header(header::AUTHORIZATION, "Bearer secret-pw")
                    .body(Body::from(many_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(many_res.status(), StatusCode::BAD_REQUEST);
        assert!(backend.last_add.lock().unwrap().is_none());

        // 2. Delegated fetch_remote_torrent_url takes precedence over built-in HTTP fetcher.
        let delegated_torrent = b"d4:infod4:name9:delegatede4:testi1ee".to_vec();
        let delegated_clone = delegated_torrent.clone();
        *backend.remote_fetch_handler.lock().unwrap() = Some(Box::new(move |url, max_bytes| {
            assert_eq!(max_bytes, MAX_TORRENT_URL_BYTES);
            if url.contains("delegated.example") {
                Some(Ok(delegated_clone.clone()))
            } else if url.contains("denied.example") {
                Some(Err((
                    StatusCode::FORBIDDEN,
                    "delegated proxy blocked".into(),
                )))
            } else if url.contains("bigchunk.example") {
                Some(Ok(vec![b'a'; 12 * 1024 * 1024]))
            } else {
                None
            }
        }));
        let del_body = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("urls", "https://delegated.example/a.torrent")
            .finish();
        let del_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v2/torrents/add")
                    .header(header::AUTHORIZATION, "Bearer secret-pw")
                    .body(Body::from(del_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(del_res.status(), StatusCode::OK);
        assert_eq!(backend.remote_fetch_calls.lock().unwrap().len(), 1);
        match backend.last_add.lock().unwrap().take().unwrap().source {
            TransferSource::TorrentBytes(b) => assert_eq!(b, delegated_torrent),
            other => panic!("expected TorrentBytes, got {other:?}"),
        }

        // 3. Cumulative total > MAX_TOTAL_FETCHED_ADD_BYTES (3 x 12 MiB = 36 MiB > 32 MiB) -> 413.
        let over_total_body = url::form_urlencoded::Serializer::new(String::new())
            .append_pair(
                "urls",
                "https://bigchunk.example/1.torrent\nhttps://bigchunk.example/2.torrent\nhttps://bigchunk.example/3.torrent",
            )
            .finish();
        let over_total_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v2/torrents/add")
                    .header(header::AUTHORIZATION, "Bearer secret-pw")
                    .body(Body::from(over_total_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(over_total_res.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert!(backend.last_add.lock().unwrap().is_none());

        // 4. Delegated fetch error propagates without falling back.
        let denied_body = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("urls", "https://denied.example/a.torrent")
            .finish();
        let denied_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v2/torrents/add")
                    .header(header::AUTHORIZATION, "Bearer secret-pw")
                    .body(Body::from(denied_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(denied_res.status(), StatusCode::FORBIDDEN);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn qbit_info_pagination_empty_filters_and_preferences_overlay_isolation() {
        let base = std::env::temp_dir().join(format!("monarr-qbit-p19-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&base).unwrap();
        let backend = Arc::new(MockQbitBackend::new(base.clone(), Some("secret-pw")));
        {
            let mut list = backend.transfers.lock().unwrap();
            list[0].name = "A_Categorized_Tagged".into();
            for (idx, (cat, tags)) in [
                (None, vec![]),
                (Some("   ".to_string()), vec!["4k".to_string()]),
                (Some("movies".to_string()), vec![]),
            ]
            .into_iter()
            .enumerate()
            {
                let h = format!("{:040x}", idx + 2);
                list.push(TransferInfo {
                    id: h.clone(),
                    info_hash: h,
                    name: format!("Item_{idx}"),
                    backend: TransferBackendKind::NativeBt,
                    state: TransferState::Seeding,
                    is_private: true,
                    tracker_domain: None,
                    tracker_status: None,
                    category: cat,
                    tags,
                    save_path: base.clone(),
                    total_bytes: 1000,
                    downloaded_bytes: 1000,
                    uploaded_bytes: 0,
                    download_rate_bps: 0,
                    upload_rate_bps: 0,
                    progress: 1.0,
                    ratio: 0.0,
                    seed_time_secs: 0,
                    added_at: Utc::now(),
                    completed_at: Some(Utc::now()),
                    files: Vec::new(),
                    last_activity_at: None,
                    ratio_limit: None,
                    seeding_time_limit_mins: None,
                    inactive_seeding_time_limit_mins: None,
                    client_state: None,
                });
            }
        }
        let (app, _) = build_test_app(Arc::clone(&backend), None);

        // limit=0 means unlimited (all 4 items).
        let lim0_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v2/torrents/info?sort=name&limit=0")
                    .header(header::AUTHORIZATION, "Bearer secret-pw")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let lim0: Vec<Value> = serde_json::from_slice(
            &axum::body::to_bytes(lim0_res.into_body(), 64_000)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(lim0.len(), 4);

        // Negative offset indexes from the end.
        let neg_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v2/torrents/info")
                    .header(header::AUTHORIZATION, "Bearer secret-pw")
                    .body(Body::from("sort=name&offset=-2&limit=1"))
                    .unwrap(),
            )
            .await
            .unwrap();
        let neg_arr: Vec<Value> = serde_json::from_slice(
            &axum::body::to_bytes(neg_res.into_body(), 64_000)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(neg_arr.len(), 1);
        assert_eq!(neg_arr[0]["name"], "Item_1");

        // category="" matches uncategorized only (Item_0, Item_1).
        let uncat_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v2/torrents/info?sort=name&category=")
                    .header(header::AUTHORIZATION, "Bearer secret-pw")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let uncat: Vec<Value> = serde_json::from_slice(
            &axum::body::to_bytes(uncat_res.into_body(), 64_000)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(uncat.len(), 2);
        assert_eq!(uncat[0]["name"], "Item_0");
        assert_eq!(uncat[1]["name"], "Item_1");

        // tag="" matches untagged only (Item_0, Item_2).
        let untag_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v2/torrents/info?sort=name&tag=")
                    .header(header::AUTHORIZATION, "Bearer secret-pw")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let untag: Vec<Value> = serde_json::from_slice(
            &axum::body::to_bytes(untag_res.into_body(), 64_000)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(untag.len(), 2);
        assert_eq!(untag[0]["name"], "Item_0");
        assert_eq!(untag[1]["name"], "Item_2");

        // setPreferences rejects non-boolean dht/pex/lsd with 400 Bad Request.
        for bad_pref in [r#"{"dht":"true"}"#, r#"{"pex":1}"#, r#"{"lsd":null}"#] {
            let bad_res = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/api/v2/app/setPreferences")
                        .header(header::AUTHORIZATION, "Bearer secret-pw")
                        .body(Body::from(bad_pref))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(bad_res.status(), StatusCode::BAD_REQUEST);
        }

        // Backend-managed keys must NOT shadow live backend state in overlay preferences.
        let custom_save = base.join("tv");
        std::fs::create_dir_all(&custom_save).unwrap();
        let set_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v2/app/setPreferences")
                    .header(header::AUTHORIZATION, "Bearer secret-pw")
                    .body(Body::from(
                        json!({
                            "save_path": custom_save,
                            "listen_port": 9999,
                            "dht": false,
                            "max_connec_per_torrent": 42,
                            "dl_limit": 1234,
                            "max_active_downloads": 2,
                            "locale": "en_US",
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(set_res.status(), StatusCode::OK);

        // Simulate backend live state update independently from overlay.
        *backend.runtime_settings_override.lock().unwrap() = Some(QbitRuntimeSettings {
            download_dir: base.join("live-updated").to_string_lossy().to_string(),
            download_roots: vec![base.clone()],
            listen_port: 51413,
            max_global_peers: 350,
            max_peers_per_torrent: 77,
            dht_enabled: true,
            pex_enabled: false,
            lsd_enabled: false,
        });
        let prefs_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v2/app/preferences")
                    .header(header::AUTHORIZATION, "Bearer secret-pw")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let prefs_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(prefs_res.into_body(), 64_000)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            prefs_json["save_path"],
            base.join("live-updated").to_string_lossy().to_string()
        );
        assert_eq!(prefs_json["listen_port"], 51413);
        assert_eq!(prefs_json["dht"], true);
        assert_eq!(prefs_json["max_connec_per_torrent"], 77);
        assert_eq!(prefs_json["locale"], "en_US");

        let _ = std::fs::remove_dir_all(&base);
    }
}
