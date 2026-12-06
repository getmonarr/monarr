pub mod migrate;
mod qbit_control;
mod qbit_sync;

use async_trait::async_trait;
use base64::Engine as _;
use chrono::{DateTime, Utc};
use futures::stream::{self, StreamExt};
use monarr_core::config::{ExternalClientsConfig, QbittorrentConfig, TransmissionConfig};
use monarr_core::{
    AddTransferRequest, ClientVersionInfo, DeletePolicy, EventBus, GlobalSpeedLimits, Module,
    ModuleId, MonarrError, MonarrEvent, Result, TorrentPeerBatch, TransferAction, TransferBackend,
    TransferBackendKind, TransferDeltaCompletion, TransferDetailView, TransferFile,
    TransferFilePriority, TransferInfo, TransferMigrationReport, TransferMigrationRequest,
    TransferSource, TransferState, TransferTuningPatch,
};
use monarr_metainfo::metainfo::TorrentMetainfo;
use reqwest::{Client, StatusCode};
use serde::Deserialize;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering as AtomicOrdering};
use std::sync::{Arc, RwLock as StdRwLock};
use std::time::{Duration, Instant};
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

pub use migrate::migrate_transfers;

const VERSION_CACHE_TTL: Duration = Duration::from_secs(300);
const QBIT_TRANSFERS_FRESH_TTL: Duration = Duration::from_secs(15);
const QBIT_STALE_MAX_AGE: Duration = Duration::from_secs(300);
const QBIT_FAILURE_COOLDOWN: Duration = Duration::from_secs(15);
const QBIT_FAILURE_COOLDOWN_MAX: Duration = Duration::from_secs(120);
const QBIT_TRANSFERS_FETCH_TIMEOUT: Duration = Duration::from_millis(850);
const QBIT_VERSION_FETCH_TIMEOUT: Duration = Duration::from_millis(850);
const QBIT_CONNECT_TIMEOUT: Duration = Duration::from_millis(1200);
const QBIT_GET_REQUEST_TIMEOUT: Duration = Duration::from_secs(8);
const QBIT_POOL_IDLE_TIMEOUT: Duration = Duration::from_secs(4);

fn qbit_backoff_cooldown(consecutive_failures: u32) -> Duration {
    let shift = consecutive_failures.saturating_sub(1).min(4);
    let secs = QBIT_FAILURE_COOLDOWN
        .as_secs()
        .saturating_mul(1u64 << shift)
        .min(QBIT_FAILURE_COOLDOWN_MAX.as_secs());
    Duration::from_secs(secs)
}

/// Strict-whitelist private trackers where `native_bt` is blocked by default unless explicitly
/// staff-approved, and external clients must pass exact version validation.
pub const STRICT_WHITELIST_TRACKERS: &[&str] =
    &["broadcasthe.net", "landof.tv", "passthepopcorn.me"];

pub fn is_strict_whitelist_tracker_domain(domain: &str) -> bool {
    let d = domain
        .trim()
        .to_ascii_lowercase()
        .trim_end_matches('.')
        .to_string();
    STRICT_WHITELIST_TRACKERS
        .iter()
        .any(|r| d == *r || d.ends_with(&format!(".{r}")))
}

pub fn domain_matches_allowlist(domain: &str, allowlist: &[String]) -> bool {
    let norm = domain
        .trim()
        .to_ascii_lowercase()
        .trim_end_matches('.')
        .to_string();
    if norm.is_empty() {
        return false;
    }
    allowlist.iter().any(|entry| {
        let lowered = entry.trim().to_ascii_lowercase();
        let pat = lowered.trim_start_matches('.').trim_end_matches('.');
        !pat.is_empty() && (norm == pat || norm.ends_with(&format!(".{pat}")))
    })
}

#[derive(Debug, Clone, serde::Serialize, Deserialize)]
pub struct ClientPrivacyAudit {
    pub backend: TransferBackendKind,
    pub client_name: String,
    pub dht_enabled: Option<bool>,
    pub pex_enabled: Option<bool>,
    pub lsd_enabled: Option<bool>,
    pub connectable: Option<bool>,
    pub warnings: Vec<String>,
}

/// Validate an external BitTorrent client + version against BTN's published Client Whitelist
/// (`rules.php?p=clients`) and explicitly denied client list (`threadid=19520`).
pub fn validate_btn_external_client(client_name: &str, version: &str) -> Result<()> {
    let name_low = client_name.trim().to_ascii_lowercase();
    let ver_clean = version
        .trim()
        .trim_start_matches('v')
        .split([' ', '('])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();

    for denied in [
        "anacrolix",
        "aria2",
        "atorrent",
        "azureus",
        "vuze",
        "bitspirit",
        "cutetorrent",
        "jstorrent",
        "tixati",
        "transmission-qt",
    ] {
        if name_low.contains(denied) {
            return Err(MonarrError::Policy(format!(
                "client '{client_name}' is explicitly denied on BTN whitelist (threadid=19520)"
            )));
        }
    }

    if ver_clean.is_empty() || ver_clean == "unknown" {
        return Ok(());
    }

    let nums: Vec<u32> = ver_clean
        .split('.')
        .take(3)
        .filter_map(|p| {
            let digits: String = p.chars().take_while(|c| c.is_ascii_digit()).collect();
            digits.parse::<u32>().ok()
        })
        .collect();
    if nums.len() < 2 {
        return Err(MonarrError::Policy(format!(
            "unrecognized client version '{client_name} {version}' for BTN whitelist"
        )));
    }
    let (maj, min, patch) = (nums[0], nums[1], nums.get(2).copied().unwrap_or(0));

    let allowed = if name_low.contains("qbittorrent") {
        matches!(
            (maj, min),
            (2, 3..=9) | (3, 0..=3) | (4, 0..=4) | (4, 6) | (5, 0..=3)
        ) || (maj == 4 && min == 5 && (2..=5).contains(&patch))
    } else if name_low.contains("transmission") {
        (maj == 1
            && ((min == 5 && patch == 4)
                || (6..=8).contains(&min)
                || (min == 9 && (patch == 2 || patch == 3))))
            || matches!(maj, 2 | 3)
            || (maj == 4 && min == 0)
            || (maj == 4 && min == 1 && patch <= 4)
    } else if name_low.contains("deluge") {
        (maj == 1 && (min == 21 || min == 22 || min == 3 || (min == 2 && patch == 3)))
            || (maj == 2 && min <= 2)
    } else if name_low.contains("rtorrent") || name_low.contains("libtorrent") {
        maj == 0 && (10..=16).contains(&min)
    } else {
        false
    };

    if !allowed {
        return Err(MonarrError::Policy(format!(
            "client '{client_name} {version}' is NOT on BTN's approved client whitelist (rules.php?p=clients)"
        )));
    }
    Ok(())
}

type QbitFileCache = Arc<RwLock<HashMap<(String, PathBuf), Vec<TransferFile>>>>;
type QbitVersionCache = Arc<RwLock<Option<(Instant, ClientVersionInfo)>>>;
type QbitPeersCache = Arc<tokio::sync::Mutex<Option<(Instant, Vec<TorrentPeerBatch>)>>>;
type RouterVersionCache = Arc<RwLock<Option<(Instant, Vec<ClientVersionInfo>)>>>;
type QbitTransferSnapshotCache = Arc<RwLock<Option<(Instant, Vec<TransferInfo>)>>>;
type QbitGlobalLimitsCache = Arc<RwLock<Option<(Instant, GlobalSpeedLimits)>>>;

struct ResetBoolOnDrop(Arc<AtomicBool>);

impl Drop for ResetBoolOnDrop {
    fn drop(&mut self) {
        self.0.store(false, AtomicOrdering::SeqCst);
    }
}

// ---- qBittorrent WebUI API v2 Adapter ----

#[derive(Clone)]
pub struct QbittorrentBackend {
    backend_name: String,
    cfg: Arc<StdRwLock<QbittorrentConfig>>,
    authenticated: Arc<AtomicBool>,
    http: Client,
    http_fresh: Client,
    file_cache: QbitFileCache,
    version_cache: QbitVersionCache,
    version_refresh_cooldown: Arc<RwLock<Option<Instant>>>,
    version_consecutive_failures: Arc<AtomicU32>,
    version_refresh_inflight: Arc<AtomicBool>,
    last_known_transfers: QbitTransferSnapshotCache,
    transfer_refresh_cooldown: Arc<RwLock<Option<Instant>>>,
    transfer_consecutive_failures: Arc<AtomicU32>,
    transfer_refresh_inflight: Arc<AtomicBool>,
    globe_peers_cache: QbitPeersCache,
    global_limits_cache: QbitGlobalLimitsCache,
    sync_state: Arc<RwLock<qbit_sync::QbitSyncState>>,
}

#[derive(Debug, Default, Clone, Deserialize)]
pub(crate) struct QbitTorrentJson {
    hash: String,
    name: String,
    state: String,
    #[serde(default)]
    category: String,
    #[serde(default)]
    tags: String,
    #[serde(default)]
    save_path: String,
    #[serde(default)]
    content_path: String,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    downloaded: u64,
    #[serde(default)]
    uploaded: u64,
    #[serde(default)]
    dlspeed: u64,
    #[serde(default)]
    upspeed: u64,
    #[serde(default)]
    progress: f64,
    #[serde(default)]
    ratio: f64,
    #[serde(default)]
    seeding_time: u64,
    #[serde(default)]
    added_on: i64,
    #[serde(default)]
    completion_on: i64,
    #[serde(default)]
    tracker: String,
    #[serde(default, rename = "private")]
    is_private: Option<bool>,
    #[serde(default)]
    last_activity: i64,
    #[serde(default)]
    ratio_limit: Option<f64>,
    #[serde(default)]
    seeding_time_limit: Option<i64>,
    #[serde(default)]
    inactive_seeding_time_limit: Option<i64>,
    #[serde(default)]
    infohash_v2: Option<String>,
}

fn default_file_prio() -> u8 {
    1
}

#[derive(Debug, Deserialize)]
pub(crate) struct QbitFileJson {
    #[serde(default)]
    index: Option<usize>,
    name: String,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    progress: f64,
    #[serde(default = "default_file_prio")]
    priority: u8,
}

#[derive(Debug, Deserialize)]
pub(crate) struct QbitTrackerJson {
    #[serde(default)]
    url: String,
    #[serde(default)]
    status: i64,
    #[serde(default)]
    tier: serde_json::Value,
    #[serde(default)]
    num_peers: Option<i64>,
    #[serde(default)]
    num_seeds: Option<i64>,
    #[serde(default)]
    num_leeches: Option<i64>,
    #[serde(default)]
    msg: String,
}

#[derive(Debug, Deserialize)]
struct QbitBuildInfoJson {
    #[serde(default)]
    libtorrent: Option<String>,
}

pub(crate) fn parse_tracker_tier(val: &serde_json::Value) -> Option<i64> {
    if let Some(n) = val.as_i64() {
        Some(n)
    } else if let Some(s) = val.as_str() {
        s.trim().parse::<i64>().ok()
    } else {
        None
    }
}

fn is_transient_qbit_transport_error(err: &reqwest::Error) -> bool {
    err.is_request() || err.is_connect() || err.is_body() || err.is_timeout()
}

fn format_qbit_reqwest_error(err: &reqwest::Error) -> String {
    use std::error::Error as _;
    let mut msg = err.to_string();
    let mut source = err.source();
    while let Some(cause) = source {
        let detail = cause.to_string();
        if !detail.is_empty() && !msg.contains(&detail) {
            msg.push_str(": ");
            msg.push_str(&detail);
        }
        source = cause.source();
    }
    msg
}

impl QbittorrentBackend {
    pub fn new(cfg: QbittorrentConfig) -> Result<Self> {
        let cookie_jar = Arc::new(reqwest::cookie::Jar::default());
        let http = Client::builder()
            .cookie_provider(Arc::clone(&cookie_jar))
            .pool_max_idle_per_host(cfg.audit_concurrency.clamp(1, 8))
            .pool_idle_timeout(Some(QBIT_POOL_IDLE_TIMEOUT))
            .connect_timeout(QBIT_CONNECT_TIMEOUT)
            .timeout(Duration::from_secs(20))
            .user_agent("Monarr/0.1.0")
            .build()
            .map_err(|e| MonarrError::Network(e.to_string()))?;
        let http_fresh = Client::builder()
            .cookie_provider(cookie_jar)
            .pool_max_idle_per_host(0)
            .connect_timeout(QBIT_CONNECT_TIMEOUT)
            .timeout(Duration::from_secs(20))
            .user_agent("Monarr/0.1.0")
            .build()
            .map_err(|e| MonarrError::Network(e.to_string()))?;
        let backend_name = cfg
            .id
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("qbittorrent")
            .to_string();
        Ok(Self {
            backend_name,
            cfg: Arc::new(StdRwLock::new(cfg)),
            authenticated: Arc::new(AtomicBool::new(false)),
            http,
            http_fresh,
            file_cache: Arc::new(RwLock::new(HashMap::new())),
            version_cache: Arc::new(RwLock::new(None)),
            version_refresh_cooldown: Arc::new(RwLock::new(None)),
            version_consecutive_failures: Arc::new(AtomicU32::new(0)),
            version_refresh_inflight: Arc::new(AtomicBool::new(false)),
            last_known_transfers: Arc::new(RwLock::new(None)),
            transfer_refresh_cooldown: Arc::new(RwLock::new(None)),
            transfer_consecutive_failures: Arc::new(AtomicU32::new(0)),
            transfer_refresh_inflight: Arc::new(AtomicBool::new(false)),
            globe_peers_cache: Arc::new(tokio::sync::Mutex::new(None)),
            global_limits_cache: Arc::new(RwLock::new(None)),
            sync_state: Arc::new(RwLock::new(qbit_sync::QbitSyncState::default())),
        })
    }

    pub(crate) fn cfg(&self) -> QbittorrentConfig {
        self.cfg.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn update_config(&self, next: QbittorrentConfig) {
        let mut g = self.cfg.write().unwrap_or_else(|e| e.into_inner());
        if g.url != next.url
            || g.username != next.username
            || g.password.expose_secret() != next.password.expose_secret()
        {
            self.authenticated.store(false, AtomicOrdering::SeqCst);
            if let Ok(mut vc) = self.version_cache.try_write() {
                *vc = None;
            }
            if let Ok(mut cd) = self.version_refresh_cooldown.try_write() {
                *cd = None;
            }
            self.version_consecutive_failures
                .store(0, AtomicOrdering::Relaxed);
            if let Ok(mut snap) = self.last_known_transfers.try_write() {
                *snap = None;
            }
            if let Ok(mut cd) = self.transfer_refresh_cooldown.try_write() {
                *cd = None;
            }
            if let Ok(mut glc) = self.global_limits_cache.try_write() {
                *glc = None;
            }
            self.transfer_consecutive_failures
                .store(0, AtomicOrdering::Relaxed);
        }
        *g = next;
    }

    pub(crate) async fn ensure_hash_mutation_allowed(&self, info_hash: &str) -> Result<()> {
        let cfg = self.cfg();
        if !cfg.read_only {
            return Ok(());
        }
        if cfg.allowed_write_categories.is_empty() {
            return Err(MonarrError::Policy(
                "backend is configured read_only; mutation refused".into(),
            ));
        }
        if let Ok(Some(t)) = self.get_transfer(info_hash).await {
            if t.category.as_deref().is_some_and(|cat| {
                cfg.allowed_write_categories
                    .iter()
                    .any(|allowed| allowed.eq_ignore_ascii_case(cat))
            }) {
                return Ok(());
            }
        }
        Err(MonarrError::Policy(
            "backend is configured read_only; mutation refused".into(),
        ))
    }

    fn endpoint(&self, path: &str) -> String {
        format!("{}{path}", self.cfg().url.trim_end_matches('/'))
    }

    async fn ensure_auth(&self) -> Result<()> {
        self.ensure_auth_with_timeout(QBIT_GET_REQUEST_TIMEOUT)
            .await
    }

    async fn ensure_auth_with_timeout(&self, request_timeout: Duration) -> Result<()> {
        let cfg = self.cfg();
        if cfg.username.is_empty() && cfg.password.is_empty() {
            return Ok(());
        }
        if self.authenticated.load(AtomicOrdering::SeqCst) {
            return Ok(());
        }
        self.login_with_timeout(request_timeout).await
    }

    async fn get_json_or_text_with_retry(&self, path: &str) -> Result<String> {
        self.get_json_or_text_with_retry_timeout(path, QBIT_GET_REQUEST_TIMEOUT)
            .await
    }

    async fn get_json_or_text_with_retry_timeout(
        &self,
        path: &str,
        request_timeout: Duration,
    ) -> Result<String> {
        let url = self.endpoint(path);
        let mut auth_retried = false;
        let mut transport_retried = false;

        loop {
            let client = if transport_retried {
                &self.http_fresh
            } else {
                &self.http
            };
            let mut req = client.get(&url).timeout(request_timeout);
            if transport_retried {
                req = req.header(reqwest::header::CONNECTION, "close");
            }

            let resp = match req.send().await {
                Ok(resp) => resp,
                Err(e) => {
                    if !transport_retried && is_transient_qbit_transport_error(&e) {
                        transport_retried = true;
                        debug!(
                            backend = %self.backend_name,
                            path = %path,
                            error = %format_qbit_reqwest_error(&e),
                            "qBittorrent GET transient transport error; retrying once on fresh connection"
                        );
                        continue;
                    }
                    return Err(MonarrError::Transfer {
                        backend: "qbittorrent".into(),
                        message: format_qbit_reqwest_error(&e),
                    });
                }
            };
            if resp.status() == StatusCode::FORBIDDEN && !auth_retried {
                auth_retried = true;
                self.authenticated.store(false, AtomicOrdering::SeqCst);
                self.login().await?;
                continue;
            }
            if !resp.status().is_success() {
                return Err(MonarrError::Transfer {
                    backend: "qbittorrent".into(),
                    message: format!("{path} HTTP {}", resp.status()),
                });
            }
            match resp.text().await {
                Ok(text) => return Ok(text),
                Err(e) => {
                    if !transport_retried && is_transient_qbit_transport_error(&e) {
                        transport_retried = true;
                        debug!(
                            backend = %self.backend_name,
                            path = %path,
                            error = %format_qbit_reqwest_error(&e),
                            "qBittorrent GET body read failed; retrying once on fresh connection"
                        );
                        continue;
                    }
                    return Err(MonarrError::Transfer {
                        backend: "qbittorrent".into(),
                        message: format!(
                            "{path} body read failed: {}",
                            format_qbit_reqwest_error(&e)
                        ),
                    });
                }
            }
        }
    }

    async fn fetch_client_version(&self) -> Result<ClientVersionInfo> {
        self.ensure_auth_with_timeout(QBIT_VERSION_FETCH_TIMEOUT)
            .await?;
        let app_version = self
            .get_json_or_text_with_retry_timeout("/api/v2/app/version", QBIT_VERSION_FETCH_TIMEOUT)
            .await?
            .trim()
            .to_string();
        let api_version = self
            .get_json_or_text_with_retry_timeout(
                "/api/v2/app/webapiVersion",
                QBIT_VERSION_FETCH_TIMEOUT,
            )
            .await
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let engine_version = match self
            .get_json_or_text_with_retry_timeout(
                "/api/v2/app/buildInfo",
                QBIT_VERSION_FETCH_TIMEOUT,
            )
            .await
        {
            Ok(body) => serde_json::from_str::<QbitBuildInfoJson>(&body)
                .ok()
                .and_then(|b| b.libtorrent)
                .map(|lt| lt.trim().to_string())
                .filter(|lt| !lt.is_empty())
                .map(|lt| format!("libtorrent {lt}")),
            Err(_) => None,
        };
        let cfg = self.cfg();
        let client_name = match &cfg.id {
            Some(id) if !id.trim().is_empty() => format!("qBittorrent ({})", id.trim()),
            _ => "qBittorrent".to_string(),
        };
        Ok(ClientVersionInfo {
            backend: TransferBackendKind::Qbittorrent,
            client_name,
            app_version: if app_version.is_empty() {
                "unknown".into()
            } else {
                app_version
            },
            api_version,
            engine_version,
            read_only: cfg.read_only,
            reachable: true,
            error: None,
        })
    }

    async fn login(&self) -> Result<()> {
        self.login_with_timeout(QBIT_GET_REQUEST_TIMEOUT).await
    }

    async fn login_with_timeout(&self, request_timeout: Duration) -> Result<()> {
        self.authenticated.store(false, AtomicOrdering::SeqCst);
        let cfg = self.cfg();
        for attempt in 0..2 {
            let client = if attempt == 0 {
                &self.http
            } else {
                &self.http_fresh
            };
            let mut req = client
                .post(self.endpoint("/api/v2/auth/login"))
                .timeout(request_timeout)
                .form(&[
                    ("username", cfg.username.as_str()),
                    ("password", cfg.password.expose_secret()),
                ]);
            if attempt > 0 {
                req = req.header(reqwest::header::CONNECTION, "close");
            }
            let resp = match req.send().await {
                Ok(resp) => resp,
                Err(e) if attempt == 0 && is_transient_qbit_transport_error(&e) => {
                    debug!(
                        backend = %self.backend_name,
                        error = %format_qbit_reqwest_error(&e),
                        "qBittorrent login transient transport error; retrying once on fresh connection"
                    );
                    continue;
                }
                Err(e) => {
                    return Err(MonarrError::Transfer {
                        backend: "qbittorrent".into(),
                        message: format!("login request failed: {}", format_qbit_reqwest_error(&e)),
                    });
                }
            };
            if !resp.status().is_success() {
                return Err(MonarrError::Transfer {
                    backend: "qbittorrent".into(),
                    message: format!("login HTTP {}", resp.status()),
                });
            }
            let body = resp.text().await.unwrap_or_default();
            if body.trim().eq_ignore_ascii_case("Fails.") {
                return Err(MonarrError::Transfer {
                    backend: "qbittorrent".into(),
                    message: "invalid qBittorrent credentials".into(),
                });
            }
            self.authenticated.store(true, AtomicOrdering::SeqCst);
            return Ok(());
        }
        Err(MonarrError::Transfer {
            backend: "qbittorrent".into(),
            message: "login failed after transient transport retry".into(),
        })
    }

    pub(crate) fn map_state(s: &str) -> TransferState {
        match s {
            "downloading" | "metaDL" | "forcedDL" | "stalledDL" => TransferState::Downloading,
            "uploading" | "forcedUP" | "stalledUP" => TransferState::Seeding,
            "pausedDL" | "pausedUP" | "stoppedDL" | "stoppedUP" => TransferState::Paused,
            "checkingDL" | "checkingUP" | "checkingResumeData" => TransferState::Checking,
            "error" | "missingFiles" => TransferState::Error,
            _ => TransferState::Queued,
        }
    }

    fn to_transfer_info(q: QbitTorrentJson) -> TransferInfo {
        let tracker_domain = url::Url::parse(&q.tracker)
            .ok()
            .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()));
        let tags = q
            .tags
            .split(',')
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
            .collect();
        let files = if q.content_path.is_empty() {
            Vec::new()
        } else {
            vec![TransferFile {
                path: PathBuf::from(&q.content_path),
                size_bytes: q.size,
                verified_bytes: ((q.size as f64) * q.progress.clamp(0.0, 1.0)).round() as u64,
                progress: q.progress,
                ..Default::default()
            }]
        };
        TransferInfo {
            id: q.hash.to_ascii_lowercase(),
            info_hash: q.hash.to_ascii_lowercase(),
            name: q.name,
            backend: TransferBackendKind::Qbittorrent,
            state: Self::map_state(&q.state),
            is_private: q.is_private.unwrap_or_else(|| {
                tracker_domain
                    .as_deref()
                    .is_some_and(is_strict_whitelist_tracker_domain)
            }),
            tracker_domain,
            tracker_status: None,
            category: if q.category.is_empty() {
                None
            } else {
                Some(q.category)
            },
            tags,
            save_path: PathBuf::from(q.save_path),
            total_bytes: q.size,
            downloaded_bytes: q.downloaded,
            uploaded_bytes: q.uploaded,
            download_rate_bps: q.dlspeed,
            upload_rate_bps: q.upspeed,
            progress: q.progress,
            ratio: q.ratio,
            seed_time_secs: q.seeding_time,
            added_at: DateTime::from_timestamp(q.added_on, 0).unwrap_or_else(Utc::now),
            completed_at: if q.completion_on > 0 {
                DateTime::from_timestamp(q.completion_on, 0)
            } else {
                None
            },
            files,
            last_activity_at: (q.last_activity > 0)
                .then(|| DateTime::from_timestamp(q.last_activity, 0))
                .flatten(),
            ratio_limit: q.ratio_limit.filter(|&v| v >= -1.0),
            seeding_time_limit_mins: q.seeding_time_limit.filter(|&v| v >= -1),
            inactive_seeding_time_limit_mins: q.inactive_seeding_time_limit.filter(|&v| v >= -1),
            client_state: Some(q.state),
        }
    }

    async fn fetch_and_cache_files(
        &self,
        info_hash: &str,
        save_path: &std::path::Path,
        progress: f64,
    ) -> Option<Vec<TransferFile>> {
        let path = format!("/api/v2/torrents/files?hash={info_hash}");
        let body = match self.get_json_or_text_with_retry(&path).await {
            Ok(body) => body,
            Err(e) => {
                warn!(hash = %info_hash, error = %e, "qBittorrent /torrents/files failed (isolated)");
                return None;
            }
        };
        let rows: Vec<QbitFileJson> = match serde_json::from_str(&body) {
            Ok(rows) => rows,
            Err(e) => {
                warn!(hash = %info_hash, error = %e, "qBittorrent /torrents/files invalid JSON (isolated)");
                return None;
            }
        };
        let files: Vec<TransferFile> = rows
            .into_iter()
            .enumerate()
            .map(|(i, f)| TransferFile {
                index: f.index.unwrap_or(i),
                path: save_path.join(&f.name),
                size_bytes: f.size,
                verified_bytes: ((f.size as f64) * f.progress.clamp(0.0, 1.0)).round() as u64,
                progress: f.progress,
                priority: TransferFilePriority::from_u8(f.priority)
                    .unwrap_or(TransferFilePriority::Normal),
            })
            .collect();
        if progress >= 1.0 && !files.is_empty() {
            self.file_cache.write().await.insert(
                (info_hash.to_string(), save_path.to_path_buf()),
                files.clone(),
            );
        }
        if files.is_empty() {
            None
        } else {
            Some(files)
        }
    }

    async fn fetch_tracker_details(&self, info_hash: &str) -> (Option<String>, Option<String>) {
        let path = format!("/api/v2/torrents/trackers?hash={info_hash}");
        let body = match self.get_json_or_text_with_retry(&path).await {
            Ok(body) => body,
            Err(e) => {
                warn!(hash = %info_hash, error = %e, "qBittorrent /torrents/trackers failed (isolated)");
                return (None, None);
            }
        };
        let rows: Vec<QbitTrackerJson> = match serde_json::from_str(&body) {
            Ok(rows) => rows,
            Err(e) => {
                warn!(hash = %info_hash, error = %e, "qBittorrent /torrents/trackers invalid JSON (isolated)");
                return (None, None);
            }
        };

        let mut fallback_domain: Option<String> = None;
        let mut non_working_msg: Option<String> = None;
        let mut any_msg: Option<String> = None;

        for tr in rows {
            if tr.url.starts_with("**[")
                || parse_tracker_tier(&tr.tier).is_some_and(|tier| tier < 0)
            {
                continue;
            }
            if fallback_domain.is_none() {
                fallback_domain = url::Url::parse(&tr.url)
                    .ok()
                    .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()));
            }
            let msg = tr.msg.trim();
            if !msg.is_empty() {
                if tr.status != 2 && non_working_msg.is_none() {
                    non_working_msg = Some(msg.to_string());
                }
                if any_msg.is_none() {
                    any_msg = Some(msg.to_string());
                }
            }
        }

        (fallback_domain, non_working_msg.or(any_msg))
    }

    async fn fetch_transfers_live(&self) -> Result<Vec<TransferInfo>> {
        self.ensure_auth_with_timeout(QBIT_TRANSFERS_FETCH_TIMEOUT)
            .await?;
        let body = self
            .get_json_or_text_with_retry_timeout(
                "/api/v2/torrents/info",
                QBIT_TRANSFERS_FETCH_TIMEOUT,
            )
            .await?;
        let rows: Vec<QbitTorrentJson> =
            serde_json::from_str(&body).map_err(|e| MonarrError::Transfer {
                backend: "qbittorrent".into(),
                message: format!("invalid JSON from qBittorrent: {e}"),
            })?;
        Ok(rows.into_iter().map(Self::to_transfer_info).collect())
    }

    fn spawn_transfer_refresh(&self) {
        if self
            .transfer_refresh_inflight
            .compare_exchange(false, true, AtomicOrdering::SeqCst, AtomicOrdering::SeqCst)
            .is_err()
        {
            return;
        }
        let this = self.clone();
        tokio::spawn(async move {
            let _reset = ResetBoolOnDrop(Arc::clone(&this.transfer_refresh_inflight));
            match tokio::time::timeout(QBIT_TRANSFERS_FETCH_TIMEOUT, this.fetch_transfers_live())
                .await
            {
                Ok(Ok(items)) => {
                    *this.last_known_transfers.write().await = Some((Instant::now(), items));
                    *this.transfer_refresh_cooldown.write().await = None;
                    this.transfer_consecutive_failures
                        .store(0, AtomicOrdering::Relaxed);
                }
                Ok(Err(e)) => {
                    let fails = this
                        .transfer_consecutive_failures
                        .fetch_add(1, AtomicOrdering::Relaxed)
                        .saturating_add(1);
                    let cd = qbit_backoff_cooldown(fails);
                    warn!(backend = %this.backend_name, error = %e, cooldown_secs = cd.as_secs(), "qBittorrent background list_transfers failed; tripping cooldown");
                    *this.transfer_refresh_cooldown.write().await = Some(Instant::now());
                }
                Err(_) => {
                    let fails = this
                        .transfer_consecutive_failures
                        .fetch_add(1, AtomicOrdering::Relaxed)
                        .saturating_add(1);
                    let cd = qbit_backoff_cooldown(fails);
                    warn!(backend = %this.backend_name, cooldown_secs = cd.as_secs(), "qBittorrent background list_transfers timed out; tripping cooldown");
                    *this.transfer_refresh_cooldown.write().await = Some(Instant::now());
                }
            }
        });
    }

    fn unreachable_version_info(&self, err_msg: String) -> ClientVersionInfo {
        let cfg = self.cfg();
        let client_name = match &cfg.id {
            Some(id) if !id.trim().is_empty() => format!("qBittorrent ({})", id.trim()),
            _ => "qBittorrent".to_string(),
        };
        ClientVersionInfo {
            backend: TransferBackendKind::Qbittorrent,
            client_name,
            app_version: "unknown".into(),
            api_version: None,
            engine_version: None,
            read_only: cfg.read_only,
            reachable: false,
            error: Some(err_msg),
        }
    }

    async fn fetch_client_version_bounded(&self) -> ClientVersionInfo {
        match tokio::time::timeout(QBIT_VERSION_FETCH_TIMEOUT, self.fetch_client_version()).await {
            Ok(Ok(info)) => {
                *self.version_cache.write().await = Some((Instant::now(), info.clone()));
                *self.version_refresh_cooldown.write().await = None;
                self.version_consecutive_failures
                    .store(0, AtomicOrdering::Relaxed);
                info
            }
            Ok(Err(e)) => {
                let info = self.unreachable_version_info(e.to_string());
                *self.version_cache.write().await = Some((Instant::now(), info.clone()));
                *self.version_refresh_cooldown.write().await = Some(Instant::now());
                self.version_consecutive_failures
                    .fetch_add(1, AtomicOrdering::Relaxed);
                info
            }
            Err(_) => {
                let info =
                    self.unreachable_version_info("qBittorrent client_version timed out".into());
                *self.version_cache.write().await = Some((Instant::now(), info.clone()));
                *self.version_refresh_cooldown.write().await = Some(Instant::now());
                self.version_consecutive_failures
                    .fetch_add(1, AtomicOrdering::Relaxed);
                info
            }
        }
    }

    fn spawn_version_refresh(&self) {
        if self
            .version_refresh_inflight
            .compare_exchange(false, true, AtomicOrdering::SeqCst, AtomicOrdering::SeqCst)
            .is_err()
        {
            return;
        }
        let this = self.clone();
        tokio::spawn(async move {
            let _reset = ResetBoolOnDrop(Arc::clone(&this.version_refresh_inflight));
            let _ = this.fetch_client_version_bounded().await;
        });
    }

    async fn invalidate_transfer_caches(&self) {
        self.sync_state.write().await.last_sync = None;
        *self.last_known_transfers.write().await = None;
        *self.transfer_refresh_cooldown.write().await = None;
    }
}

#[async_trait]
impl TransferBackend for QbittorrentBackend {
    fn kind(&self) -> TransferBackendKind {
        TransferBackendKind::Qbittorrent
    }

    fn name(&self) -> &str {
        &self.backend_name
    }

    async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
        if let Some(cached) = self.cached_transfers(QBIT_TRANSFERS_FRESH_TTL).await {
            return Ok(cached);
        }

        let cooldown_window = qbit_backoff_cooldown(
            self.transfer_consecutive_failures
                .load(AtomicOrdering::Relaxed)
                .max(1),
        );
        let cooldown_at = *self.transfer_refresh_cooldown.read().await;
        let cooldown_active = cooldown_at.is_some_and(|at| at.elapsed() < cooldown_window);

        let stale_snapshot = {
            let guard = self.last_known_transfers.read().await;
            guard.as_ref().and_then(|(at, items)| {
                if at.elapsed() < QBIT_STALE_MAX_AGE || cooldown_active {
                    Some(items.clone())
                } else {
                    None
                }
            })
        };

        if let Some(items) = stale_snapshot {
            if !cooldown_active {
                self.spawn_transfer_refresh();
            }
            return Ok(items);
        }

        if let Some((_, prev)) = self.last_known_transfers.read().await.as_ref() {
            if !cooldown_active {
                self.spawn_transfer_refresh();
            }
            return Ok(prev.clone());
        }

        if cooldown_active {
            return Ok(Vec::new());
        }

        // If a previous cold probe already tripped cooldown and has now expired, refresh
        // asynchronously in the background so repeat HTTP polls stay non-blocking (< 5ms).
        if cooldown_at.is_some() {
            self.spawn_transfer_refresh();
            return Ok(Vec::new());
        }

        match tokio::time::timeout(QBIT_TRANSFERS_FETCH_TIMEOUT, self.fetch_transfers_live()).await
        {
            Ok(Ok(items)) => {
                *self.last_known_transfers.write().await = Some((Instant::now(), items.clone()));
                *self.transfer_refresh_cooldown.write().await = None;
                self.transfer_consecutive_failures
                    .store(0, AtomicOrdering::Relaxed);
                Ok(items)
            }
            Ok(Err(e)) => {
                self.transfer_consecutive_failures
                    .fetch_add(1, AtomicOrdering::Relaxed);
                *self.transfer_refresh_cooldown.write().await = Some(Instant::now());
                if let Some((_, prev)) = self.last_known_transfers.read().await.as_ref() {
                    Ok(prev.clone())
                } else {
                    Err(e)
                }
            }
            Err(_) => {
                self.transfer_consecutive_failures
                    .fetch_add(1, AtomicOrdering::Relaxed);
                *self.transfer_refresh_cooldown.write().await = Some(Instant::now());
                if let Some((_, prev)) = self.last_known_transfers.read().await.as_ref() {
                    Ok(prev.clone())
                } else {
                    Err(MonarrError::Transfer {
                        backend: "qbittorrent".into(),
                        message: "qBittorrent list_transfers timed out".into(),
                    })
                }
            }
        }
    }

    async fn get_transfer(&self, info_hash: &str) -> Result<Option<TransferInfo>> {
        let all = self.list_transfers().await?;
        let needle = info_hash.to_ascii_lowercase();
        Ok(all.into_iter().find(|t| t.info_hash == needle))
    }

    async fn add_transfer(&self, req: AddTransferRequest) -> Result<TransferInfo> {
        let cfg = self.cfg();
        let effective_category = req
            .category
            .clone()
            .or_else(|| cfg.default_category.clone());
        if cfg.read_only {
            let category_allowed = !cfg.allowed_write_categories.is_empty()
                && effective_category.as_deref().is_some_and(|cat| {
                    cfg.allowed_write_categories
                        .iter()
                        .any(|allowed| allowed.eq_ignore_ascii_case(cat))
                });
            if !category_allowed {
                return Err(MonarrError::Policy(
                    "backend is configured read_only; mutation refused".into(),
                ));
            }
        }
        self.ensure_auth().await?;
        let mut form = reqwest::multipart::Form::new();
        let (expected_hash, name_hint, is_private, tracker_domain, total_size) = match &req.source {
            TransferSource::TorrentBytes(raw) => {
                let meta = TorrentMetainfo::from_bytes(raw)?;
                if let Ok(Some(_)) = self.get_transfer(&meta.info_hash_v1_hex).await {
                    return Err(MonarrError::Policy(format!(
                        "info_hash '{}' already exists in qBittorrent; refusing add to prevent duplicate seeding or tracker-merging",
                        meta.info_hash_v1_hex
                    )));
                }
                let eff_domain = meta.tracker_domain().or_else(|| req.tracker_hint.clone());
                if eff_domain
                    .as_deref()
                    .is_some_and(is_strict_whitelist_tracker_domain)
                {
                    if let Ok(ver) = self.fetch_client_version().await {
                        if ver.reachable && ver.app_version != "unknown" {
                            validate_btn_external_client("qBittorrent", &ver.app_version)?;
                        }
                    }
                }
                let part = reqwest::multipart::Part::bytes(raw.clone())
                    .file_name(format!("{}.torrent", meta.info_hash_v1_hex))
                    .mime_str("application/x-bittorrent")
                    .map_err(|e| MonarrError::Internal(e.to_string()))?;
                form = form.part("torrents", part);
                (
                    meta.info_hash_v1_hex.clone(),
                    meta.name.clone(),
                    meta.is_private,
                    meta.tracker_domain(),
                    meta.total_size,
                )
            }
            TransferSource::Magnet(uri) => {
                form = form.text("urls", uri.clone());
                ("pending-magnet".to_string(), uri.clone(), false, None, 0)
            }
            TransferSource::NzbBytes(_) => {
                return Err(MonarrError::Transfer {
                    backend: "qbittorrent".into(),
                    message: "qBittorrent cannot accept NZB files".into(),
                });
            }
        };

        if let Some(save) = &req.save_path {
            form = form.text("savepath", save.to_string_lossy().to_string());
        }
        if let Some(cat) = effective_category.as_ref() {
            form = form.text("category", cat.clone());
        }
        if !req.tags.is_empty() {
            form = form.text("tags", req.tags.join(","));
        }
        if req.paused {
            form = form.text("paused", "true").text("stopped", "true");
        }
        if req.skip_hash_check {
            form = form.text("skip_checking", "true");
        }
        if let Some(auto_tmm) = req.auto_tmm {
            form = form.text("autoTMM", if auto_tmm { "true" } else { "false" });
        } else if req.save_path.is_some() {
            form = form.text("autoTMM", "false");
        }
        if let Some(layout) = req.content_layout {
            form = form.text("contentLayout", layout.as_qbit_str().to_string());
        }
        if let Some(ratio) = req.ratio_limit {
            form = form.text("ratioLimit", ratio.to_string());
        }
        if let Some(seed_mins) = req.seeding_time_limit_mins {
            form = form.text("seedingTimeLimit", seed_mins.to_string());
        }

        let resp = self
            .http
            .post(self.endpoint("/api/v2/torrents/add"))
            .multipart(form)
            .send()
            .await
            .map_err(|e| MonarrError::Transfer {
                backend: "qbittorrent".into(),
                message: e.to_string(),
            })?;
        if !resp.status().is_success() {
            return Err(MonarrError::Transfer {
                backend: "qbittorrent".into(),
                message: format!("torrents/add HTTP {}", resp.status()),
            });
        }
        self.invalidate_transfer_caches().await;

        Ok(TransferInfo {
            id: expected_hash.clone(),
            info_hash: expected_hash,
            name: name_hint,
            backend: TransferBackendKind::Qbittorrent,
            state: if req.paused {
                TransferState::Paused
            } else {
                TransferState::Queued
            },
            is_private,
            tracker_domain,
            tracker_status: None,
            category: effective_category,
            tags: req.tags,
            save_path: req.save_path.unwrap_or_default(),
            total_bytes: total_size,
            downloaded_bytes: 0,
            uploaded_bytes: 0,
            download_rate_bps: 0,
            upload_rate_bps: 0,
            progress: 0.0,
            ratio: 0.0,
            seed_time_secs: 0,
            added_at: Utc::now(),
            completed_at: None,
            files: Vec::new(),
            last_activity_at: None,
            ratio_limit: req.ratio_limit,
            seeding_time_limit_mins: req.seeding_time_limit_mins,
            inactive_seeding_time_limit_mins: None,
            client_state: None,
        })
    }

    async fn control_transfer(
        &self,
        info_hash: &str,
        action: TransferAction,
        delete_policy: DeletePolicy,
    ) -> Result<()> {
        self.ensure_hash_mutation_allowed(info_hash).await?;
        self.ensure_auth().await?;
        match action {
            TransferAction::Pause => {
                self.post_form_with_404_fallback_checked(
                    "/api/v2/torrents/pause",
                    "/api/v2/torrents/stop",
                    &[("hashes", info_hash)],
                )
                .await?;
            }
            TransferAction::Resume => {
                self.post_form_with_404_fallback_checked(
                    "/api/v2/torrents/resume",
                    "/api/v2/torrents/start",
                    &[("hashes", info_hash)],
                )
                .await?;
            }
            TransferAction::Recheck => {
                self.post_form_with_retry_checked(
                    "/api/v2/torrents/recheck",
                    &[("hashes", info_hash)],
                )
                .await?;
            }
            TransferAction::Remove => {
                // SafeHardlink & TorrentOnly never ask qBittorrent to blindly delete files on disk;
                // only explicit ForceDelete sets deleteFiles=true.
                let del_files = match delete_policy {
                    DeletePolicy::ForceDelete => "true",
                    DeletePolicy::SafeHardlink | DeletePolicy::TorrentOnly => "false",
                };
                self.post_form_with_retry_checked(
                    "/api/v2/torrents/delete",
                    &[("hashes", info_hash), ("deleteFiles", del_files)],
                )
                .await?;
            }
        }
        self.invalidate_transfer_caches().await;
        Ok(())
    }

    async fn reannounce_transfer(&self, info_hash: &str) -> Result<()> {
        self.ensure_hash_mutation_allowed(info_hash).await?;
        self.ensure_auth().await?;
        for attempt in 0..2 {
            let resp = self
                .http
                .post(self.endpoint("/api/v2/torrents/reannounce"))
                .form(&[("hashes", info_hash)])
                .send()
                .await
                .map_err(|e| MonarrError::Transfer {
                    backend: "qbittorrent".into(),
                    message: e.to_string(),
                })?;
            if resp.status() == StatusCode::FORBIDDEN && attempt == 0 {
                self.authenticated.store(false, AtomicOrdering::SeqCst);
                self.login().await?;
                continue;
            }
            if !resp.status().is_success() {
                return Err(MonarrError::Transfer {
                    backend: "qbittorrent".into(),
                    message: format!("/api/v2/torrents/reannounce HTTP {}", resp.status()),
                });
            }
            return Ok(());
        }
        Ok(())
    }

    async fn health_check(&self) -> Result<()> {
        self.ensure_auth().await?;
        self.get_json_or_text_with_retry("/api/v2/app/version")
            .await
            .map(|_| ())
    }

    async fn client_version(&self) -> Option<ClientVersionInfo> {
        let failure_cd = qbit_backoff_cooldown(
            self.version_consecutive_failures
                .load(AtomicOrdering::Relaxed)
                .max(1),
        );
        let stale_info = {
            let guard = self.version_cache.read().await;
            if let Some((cached_at, info)) = guard.as_ref() {
                let ttl = if info.reachable {
                    VERSION_CACHE_TTL
                } else {
                    failure_cd
                };
                if cached_at.elapsed() < ttl {
                    return Some(info.clone());
                }
                Some(info.clone())
            } else {
                None
            }
        };

        let cooldown_active = self
            .version_refresh_cooldown
            .read()
            .await
            .is_some_and(|at| at.elapsed() < failure_cd);

        if let Some(info) = stale_info {
            if !cooldown_active {
                self.spawn_version_refresh();
            }
            return Some(info);
        }

        if cooldown_active {
            return Some(
                self.unreachable_version_info("qBittorrent client_version in cooldown".into()),
            );
        }

        Some(self.fetch_client_version_bounded().await)
    }

    async fn hydrate_transfer_details(&self, transfers: &mut [TransferInfo]) -> Result<()> {
        let items: Vec<(usize, String, PathBuf, f64)> = transfers
            .iter()
            .enumerate()
            .filter(|(_, t)| t.backend == TransferBackendKind::Qbittorrent)
            .map(|(idx, t)| (idx, t.info_hash.clone(), t.save_path.clone(), t.progress))
            .collect();
        if items.is_empty() {
            return Ok(());
        }

        self.ensure_auth().await?;

        let concurrency = self.cfg().audit_concurrency.clamp(1, 4);
        let results = stream::iter(items)
            .map(|(idx, info_hash, save_path, progress)| async move {
                let files = if progress >= 1.0 {
                    let cache_key = (info_hash.clone(), save_path.clone());
                    let cached = self.file_cache.read().await.get(&cache_key).cloned();
                    if let Some(files) = cached {
                        Some(files)
                    } else {
                        tokio::time::timeout(
                            Duration::from_secs(3),
                            self.fetch_and_cache_files(&info_hash, &save_path, progress),
                        )
                        .await
                        .ok()
                        .flatten()
                    }
                } else {
                    tokio::time::timeout(
                        Duration::from_secs(3),
                        self.fetch_and_cache_files(&info_hash, &save_path, progress),
                    )
                    .await
                    .ok()
                    .flatten()
                };
                let (fallback_domain, tracker_status) = tokio::time::timeout(
                    Duration::from_secs(3),
                    self.fetch_tracker_details(&info_hash),
                )
                .await
                .unwrap_or((None, None));
                (idx, files, fallback_domain, tracker_status)
            })
            .buffer_unordered(concurrency)
            .collect::<Vec<_>>()
            .await;

        for (idx, files, fallback_domain, tracker_status) in results {
            let t = &mut transfers[idx];
            if let Some(files) = files {
                t.files = files;
            }
            if t.tracker_domain.is_none() {
                if let Some(domain) = fallback_domain {
                    t.tracker_domain = Some(domain);
                }
            }
            if let Some(status) = tracker_status {
                t.tracker_status = Some(status);
            }
        }
        let active_hashes: HashSet<&str> = transfers
            .iter()
            .filter(|t| t.backend == TransferBackendKind::Qbittorrent)
            .map(|t| t.info_hash.as_str())
            .collect();
        self.file_cache
            .write()
            .await
            .retain(|(h, _), _| active_hashes.contains(h.as_str()));
        Ok(())
    }

    async fn export_torrent(&self, info_hash: &str) -> Result<Vec<u8>> {
        self.export_torrent_impl(info_hash).await
    }

    async fn inspect_transfer(&self, info_hash: &str) -> Result<TransferDetailView> {
        self.inspect_transfer_impl(info_hash).await
    }

    async fn disable_default_share_limits(&self) -> Result<()> {
        self.disable_default_share_limits_impl().await
    }

    async fn tune_transfer(&self, info_hash: &str, patch: &TransferTuningPatch) -> Result<()> {
        self.tune_transfer_impl(info_hash, patch).await?;
        self.invalidate_transfer_caches().await;
        Ok(())
    }

    async fn set_location(&self, info_hash: &str, new_path: &Path) -> Result<()> {
        self.set_location_impl(info_hash, new_path).await?;
        self.invalidate_transfer_caches().await;
        Ok(())
    }

    async fn set_file_priority(
        &self,
        info_hash: &str,
        file_ids: &[usize],
        priority: TransferFilePriority,
    ) -> Result<()> {
        self.set_file_priority_impl(info_hash, file_ids, priority)
            .await
    }

    async fn edit_trackers(
        &self,
        info_hash: &str,
        add: &[String],
        remove: &[String],
        replace: Option<(&str, &str)>,
    ) -> Result<()> {
        self.edit_trackers_impl(info_hash, add, remove, replace)
            .await
    }

    async fn ban_peers(&self, peers: &[String]) -> Result<()> {
        self.ban_peers_impl(peers).await
    }

    async fn get_global_limits(&self) -> Result<GlobalSpeedLimits> {
        self.get_global_limits_impl().await
    }

    async fn set_global_limits(
        &self,
        dl_bps: Option<u64>,
        ul_bps: Option<u64>,
        toggle_alt: Option<bool>,
    ) -> Result<GlobalSpeedLimits> {
        self.set_global_limits_impl(dl_bps, ul_bps, toggle_alt)
            .await
    }

    async fn poll_delta_completions(&self) -> Result<Vec<TransferDeltaCompletion>> {
        self.sync_maindata().await
    }

    async fn list_all_peers(&self) -> Result<Vec<TorrentPeerBatch>> {
        self.list_all_peers_impl().await
    }
}

impl QbittorrentBackend {
    pub async fn audit_client_privacy(&self) -> Result<ClientPrivacyAudit> {
        self.ensure_auth().await?;
        let prefs_body = self
            .get_json_or_text_with_retry("/api/v2/app/preferences")
            .await?;
        let prefs: serde_json::Value =
            serde_json::from_str(&prefs_body).unwrap_or(serde_json::Value::Null);
        let dht = prefs.get("dht").and_then(|v| v.as_bool());
        let pex = prefs.get("pex").and_then(|v| v.as_bool());
        let lsd = prefs.get("lsd").and_then(|v| v.as_bool());

        let connectable = match self
            .get_json_or_text_with_retry("/api/v2/transfer/info")
            .await
        {
            Ok(body) => {
                let info: serde_json::Value =
                    serde_json::from_str(&body).unwrap_or(serde_json::Value::Null);
                match info.get("connection_status").and_then(|v| v.as_str()) {
                    Some("connected") => Some(true),
                    Some("firewalled") | Some("disconnected") => Some(false),
                    _ => None,
                }
            }
            Err(_) => None,
        };

        let mut warnings = Vec::new();
        if dht == Some(true) {
            warnings.push(
                "qBittorrent global dht=true (private torrents honor BEP-27, but verify per-torrent)"
                    .into(),
            );
        }
        if pex == Some(true) {
            warnings.push("qBittorrent global pex=true".into());
        }
        if lsd == Some(true) {
            warnings.push("qBittorrent global lsd=true".into());
        }
        if connectable == Some(false) {
            warnings.push(
                "qBittorrent connection_status is not 'connected' (firewalled/disconnected; may stall BTN seed time)"
                    .into(),
            );
        }
        let client_name = match &self.cfg().id {
            Some(id) if !id.trim().is_empty() => format!("qBittorrent ({})", id.trim()),
            _ => "qBittorrent".to_string(),
        };
        Ok(ClientPrivacyAudit {
            backend: TransferBackendKind::Qbittorrent,
            client_name,
            dht_enabled: dht,
            pex_enabled: pex,
            lsd_enabled: lsd,
            connectable,
            warnings,
        })
    }
}

// ---- Transmission JSON-RPC Adapter ----

#[derive(Clone)]
pub struct TransmissionBackend {
    cfg: TransmissionConfig,
    http: Client,
    session_id: Arc<RwLock<String>>,
}

impl TransmissionBackend {
    pub fn new(cfg: TransmissionConfig) -> Result<Self> {
        let http = Client::builder()
            .timeout(Duration::from_secs(20))
            .user_agent("Monarr/0.1.0")
            .build()
            .map_err(|e| MonarrError::Network(e.to_string()))?;
        Ok(Self {
            cfg,
            http,
            session_id: Arc::new(RwLock::new(String::new())),
        })
    }

    async fn rpc_call(
        &self,
        method: &str,
        arguments: serde_json::Value,
    ) -> Result<serde_json::Value> {
        let payload = serde_json::json!({
            "method": method,
            "arguments": arguments,
        });

        for attempt in 0..2 {
            let sid = self.session_id.read().await.clone();
            let mut req = self.http.post(&self.cfg.url).json(&payload);
            if !sid.is_empty() {
                req = req.header("X-Transmission-Session-Id", sid);
            }
            if let Some(user) = &self.cfg.username {
                req = req.basic_auth(user, self.cfg.password.as_ref().map(|p| p.expose_secret()));
            }
            let resp = req.send().await.map_err(|e| MonarrError::Transfer {
                backend: "transmission".into(),
                message: e.to_string(),
            })?;

            if resp.status().as_u16() == 409 && attempt == 0 {
                if let Some(hdr) = resp.headers().get("X-Transmission-Session-Id") {
                    if let Ok(new_sid) = hdr.to_str() {
                        *self.session_id.write().await = new_sid.to_string();
                        continue;
                    }
                }
            }

            if !resp.status().is_success() {
                return Err(MonarrError::Transfer {
                    backend: "transmission".into(),
                    message: format!("RPC HTTP {}", resp.status()),
                });
            }

            let json: serde_json::Value = resp.json().await.map_err(|e| MonarrError::Transfer {
                backend: "transmission".into(),
                message: e.to_string(),
            })?;
            if json.get("result").and_then(|v| v.as_str()) != Some("success") {
                return Err(MonarrError::Transfer {
                    backend: "transmission".into(),
                    message: format!("RPC error: {}", json["result"]),
                });
            }
            return Ok(json["arguments"].clone());
        }

        Err(MonarrError::Transfer {
            backend: "transmission".into(),
            message: "failed Transmission 409 session handshake".into(),
        })
    }
}

#[async_trait]
impl TransferBackend for TransmissionBackend {
    fn kind(&self) -> TransferBackendKind {
        TransferBackendKind::Transmission
    }

    fn name(&self) -> &str {
        "transmission"
    }

    async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
        let args = self
            .rpc_call(
                "torrent-get",
                serde_json::json!({
                    "fields": [
                        "hashString", "name", "status", "downloadDir", "totalSize",
                        "downloadedEver", "uploadedEver", "rateDownload", "rateUpload",
                        "percentDone", "uploadRatio", "secondsSeeding", "addedDate",
                        "doneDate", "isPrivate", "labels"
                    ]
                }),
            )
            .await?;
        let mut out = Vec::new();
        if let Some(list) = args.get("torrents").and_then(|t| t.as_array()) {
            for t in list {
                let hash = t["hashString"]
                    .as_str()
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                let status_code = t["status"].as_i64().unwrap_or(0);
                let state = match status_code {
                    0 => TransferState::Paused,
                    1 | 2 => TransferState::Checking,
                    3 | 4 => TransferState::Downloading,
                    5 | 6 => TransferState::Seeding,
                    _ => TransferState::Queued,
                };
                out.push(TransferInfo {
                    id: hash.clone(),
                    info_hash: hash,
                    name: t["name"].as_str().unwrap_or_default().to_string(),
                    backend: TransferBackendKind::Transmission,
                    state,
                    is_private: t["isPrivate"].as_bool().unwrap_or(false),
                    tracker_domain: None,
                    tracker_status: None,
                    category: None,
                    tags: t["labels"]
                        .as_array()
                        .map(|a| {
                            a.iter()
                                .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                                .collect()
                        })
                        .unwrap_or_default(),
                    save_path: PathBuf::from(t["downloadDir"].as_str().unwrap_or_default()),
                    total_bytes: t["totalSize"].as_u64().unwrap_or(0),
                    downloaded_bytes: t["downloadedEver"].as_u64().unwrap_or(0),
                    uploaded_bytes: t["uploadedEver"].as_u64().unwrap_or(0),
                    download_rate_bps: t["rateDownload"].as_u64().unwrap_or(0),
                    upload_rate_bps: t["rateUpload"].as_u64().unwrap_or(0),
                    progress: t["percentDone"].as_f64().unwrap_or(0.0),
                    ratio: t["uploadRatio"].as_f64().unwrap_or(0.0),
                    seed_time_secs: t["secondsSeeding"].as_u64().unwrap_or(0),
                    added_at: DateTime::from_timestamp(t["addedDate"].as_i64().unwrap_or(0), 0)
                        .unwrap_or_else(Utc::now),
                    completed_at: t["doneDate"]
                        .as_i64()
                        .filter(|&v| v > 0)
                        .and_then(|v| DateTime::from_timestamp(v, 0)),
                    files: Vec::new(),
                    last_activity_at: None,
                    ratio_limit: None,
                    seeding_time_limit_mins: None,
                    inactive_seeding_time_limit_mins: None,
                    client_state: None,
                });
            }
        }
        Ok(out)
    }

    async fn get_transfer(&self, info_hash: &str) -> Result<Option<TransferInfo>> {
        let all = self.list_transfers().await?;
        let needle = info_hash.to_ascii_lowercase();
        Ok(all.into_iter().find(|t| t.info_hash == needle))
    }

    async fn add_transfer(&self, req: AddTransferRequest) -> Result<TransferInfo> {
        if self.cfg.read_only {
            return Err(MonarrError::Policy(
                "transmission backend is configured read_only; mutation refused".into(),
            ));
        }
        let mut args = serde_json::Map::new();
        args.insert("paused".into(), serde_json::Value::Bool(req.paused));
        if let Some(save) = &req.save_path {
            args.insert(
                "download-dir".into(),
                serde_json::Value::String(save.to_string_lossy().to_string()),
            );
        }
        match &req.source {
            TransferSource::TorrentBytes(raw) => {
                args.insert(
                    "metainfo".into(),
                    serde_json::Value::String(
                        base64::engine::general_purpose::STANDARD.encode(raw),
                    ),
                );
            }
            TransferSource::Magnet(uri) => {
                args.insert("filename".into(), serde_json::Value::String(uri.clone()));
            }
            TransferSource::NzbBytes(_) => {
                return Err(MonarrError::Transfer {
                    backend: "transmission".into(),
                    message: "Transmission cannot accept NZB files".into(),
                });
            }
        }
        let res = self
            .rpc_call("torrent-add", serde_json::Value::Object(args))
            .await?;
        let added = res
            .get("torrent-added")
            .or_else(|| res.get("torrent-duplicate"))
            .cloned()
            .unwrap_or_default();
        let hash = added["hashString"]
            .as_str()
            .unwrap_or("pending")
            .to_ascii_lowercase();
        let name = added["name"].as_str().unwrap_or("unknown").to_string();
        Ok(TransferInfo {
            id: hash.clone(),
            info_hash: hash,
            name,
            backend: TransferBackendKind::Transmission,
            state: if req.paused {
                TransferState::Paused
            } else {
                TransferState::Queued
            },
            is_private: false,
            tracker_domain: None,
            tracker_status: None,
            category: req.category,
            tags: req.tags,
            save_path: req.save_path.unwrap_or_default(),
            total_bytes: 0,
            downloaded_bytes: 0,
            uploaded_bytes: 0,
            download_rate_bps: 0,
            upload_rate_bps: 0,
            progress: 0.0,
            ratio: 0.0,
            seed_time_secs: 0,
            added_at: Utc::now(),
            completed_at: None,
            files: Vec::new(),
            last_activity_at: None,
            ratio_limit: req.ratio_limit,
            seeding_time_limit_mins: req.seeding_time_limit_mins,
            inactive_seeding_time_limit_mins: None,
            client_state: None,
        })
    }

    async fn control_transfer(
        &self,
        info_hash: &str,
        action: TransferAction,
        delete_policy: DeletePolicy,
    ) -> Result<()> {
        if self.cfg.read_only {
            return Err(MonarrError::Policy(
                "backend is configured read_only; mutation refused".into(),
            ));
        }
        let method = match action {
            TransferAction::Pause => "torrent-stop",
            TransferAction::Resume => "torrent-start",
            TransferAction::Recheck => "torrent-verify",
            TransferAction::Remove => "torrent-remove",
        };
        let mut args = serde_json::json!({ "ids": [info_hash] });
        if action == TransferAction::Remove {
            let delete_local = matches!(delete_policy, DeletePolicy::ForceDelete);
            args["delete-local-data"] = serde_json::Value::Bool(delete_local);
        }
        let _ = self.rpc_call(method, args).await?;
        Ok(())
    }

    async fn health_check(&self) -> Result<()> {
        let _ = self.rpc_call("session-get", serde_json::json!({})).await?;
        Ok(())
    }

    async fn client_version(&self) -> Option<ClientVersionInfo> {
        let client_name = "Transmission".to_string();
        match self.rpc_call("session-get", serde_json::json!({})).await {
            Ok(args) => {
                let version = args
                    .get("version")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown")
                    .to_string();
                Some(ClientVersionInfo {
                    backend: TransferBackendKind::Transmission,
                    client_name,
                    app_version: version,
                    api_version: args
                        .get("rpc-version")
                        .and_then(|v| v.as_i64())
                        .map(|n| n.to_string()),
                    engine_version: None,
                    read_only: self.cfg.read_only,
                    reachable: true,
                    error: None,
                })
            }
            Err(e) => Some(ClientVersionInfo {
                backend: TransferBackendKind::Transmission,
                client_name,
                app_version: "unknown".into(),
                api_version: None,
                engine_version: None,
                read_only: self.cfg.read_only,
                reachable: false,
                error: Some(e.to_string()),
            }),
        }
    }
}

impl TransmissionBackend {
    pub async fn audit_client_privacy(&self) -> Result<ClientPrivacyAudit> {
        let args = self.rpc_call("session-get", serde_json::json!({})).await?;
        let dht = args.get("dht-enabled").and_then(|v| v.as_bool());
        let pex = args.get("pex-enabled").and_then(|v| v.as_bool());
        let lsd = args.get("lpd-enabled").and_then(|v| v.as_bool());
        let port_open = match self.rpc_call("port-test", serde_json::json!({})).await {
            Ok(res) => res.get("port-is-open").and_then(|v| v.as_bool()),
            Err(_) => None,
        };
        let mut warnings = Vec::new();
        if dht == Some(true) {
            warnings.push("Transmission global dht-enabled=true (private torrents honor BEP-27, but verify per-torrent)".into());
        }
        if pex == Some(true) {
            warnings.push("Transmission global pex-enabled=true".into());
        }
        if port_open == Some(false) {
            warnings.push("Transmission port-test reports port closed (not connectable; may stall BTN seed time)".into());
        }
        Ok(ClientPrivacyAudit {
            backend: TransferBackendKind::Transmission,
            client_name: "Transmission".into(),
            dht_enabled: dht,
            pex_enabled: pex,
            lsd_enabled: lsd,
            connectable: port_open,
            warnings,
        })
    }
}

// ---- Unified TransferRouter (Dual-Mode Native BT + External Adapters + Usenet) ----

const ROUTER_VERSION_CACHE_TTL: Duration = Duration::from_secs(5);
const ROUTER_VERSION_TIMEOUT: Duration = Duration::from_secs(2);

type BackendEnabledPredicate = Arc<dyn Fn(TransferBackendKind) -> bool + Send + Sync>;

#[derive(Clone)]
pub struct TransferRouter {
    cfg: Arc<StdRwLock<ExternalClientsConfig>>,
    backends: Arc<RwLock<Vec<Arc<dyn TransferBackend>>>>,
    approved_native_trackers: Arc<StdRwLock<Vec<String>>>,
    backend_enabled_predicate: Arc<StdRwLock<Option<BackendEnabledPredicate>>>,
    version_cache: RouterVersionCache,
}

impl TransferRouter {
    pub fn new(cfg: ExternalClientsConfig) -> Self {
        Self {
            cfg: Arc::new(StdRwLock::new(cfg)),
            backends: Arc::new(RwLock::new(Vec::new())),
            approved_native_trackers: Arc::new(StdRwLock::new(Vec::new())),
            backend_enabled_predicate: Arc::new(StdRwLock::new(None)),
            version_cache: Arc::new(RwLock::new(None)),
        }
    }

    pub fn module_id_for_backend_kind(kind: TransferBackendKind) -> ModuleId {
        match kind {
            TransferBackendKind::NativeBt => ModuleId::BtNative,
            TransferBackendKind::Usenet => ModuleId::Usenet,
            TransferBackendKind::Qbittorrent | TransferBackendKind::Transmission => {
                ModuleId::BtExternal
            }
        }
    }

    pub fn set_backend_enabled_predicate(
        &self,
        predicate: Arc<dyn Fn(TransferBackendKind) -> bool + Send + Sync>,
    ) {
        let mut guard = self
            .backend_enabled_predicate
            .write()
            .unwrap_or_else(|e| e.into_inner());
        *guard = Some(predicate);
    }

    pub fn is_backend_enabled(&self, kind: TransferBackendKind) -> bool {
        let guard = self
            .backend_enabled_predicate
            .read()
            .unwrap_or_else(|e| e.into_inner());
        guard.as_ref().is_none_or(|pred| pred(kind))
    }

    async fn active_backends(&self) -> Vec<Arc<dyn TransferBackend>> {
        let guard = self.backends.read().await;
        guard
            .iter()
            .filter(|b| self.is_backend_enabled(b.kind()))
            .cloned()
            .collect()
    }

    async fn active_backends_default_first(&self) -> Vec<Arc<dyn TransferBackend>> {
        let default_kind = self.kind();
        let backends = self.active_backends().await;
        let mut ordered = Vec::with_capacity(backends.len());
        if let Some(primary) = backends.iter().find(|b| b.kind() == default_kind) {
            ordered.push(Arc::clone(primary));
        }
        ordered.extend(backends.into_iter().filter(|b| b.kind() != default_kind));
        ordered
    }

    pub fn set_approved_native_trackers(&self, domains: Vec<String>) {
        let mut guard = self
            .approved_native_trackers
            .write()
            .unwrap_or_else(|e| e.into_inner());
        *guard = domains;
    }

    pub fn approved_native_trackers(&self) -> Vec<String> {
        self.approved_native_trackers
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn is_native_bt_tracker_approved(&self, domain: &str) -> bool {
        let guard = self
            .approved_native_trackers
            .read()
            .unwrap_or_else(|e| e.into_inner());
        domain_matches_allowlist(domain, &guard)
    }

    pub fn cfg_snapshot(&self) -> ExternalClientsConfig {
        self.cfg.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn routing_snapshot(&self) -> (TransferBackendKind, BTreeMap<String, TransferBackendKind>) {
        let cfg = self.cfg.read().unwrap_or_else(|e| e.into_inner());
        (cfg.default_backend, cfg.tracker_routes.clone())
    }

    pub fn set_tracker_route(&self, domain: String, kind: TransferBackendKind) {
        if let Err(err) = self.try_set_tracker_route(domain, kind) {
            warn!(error = %err, "refused invalid tracker route update");
        }
    }

    pub fn try_set_tracker_route(&self, domain: String, kind: TransferBackendKind) -> Result<()> {
        let key = domain.trim().to_ascii_lowercase();
        if key.is_empty() {
            return Ok(());
        }
        let matches_strict = STRICT_WHITELIST_TRACKERS.iter().any(|strict| {
            key == *strict || key.ends_with(&format!(".{strict}")) || key.contains(strict)
        });
        if matches_strict
            && kind == TransferBackendKind::NativeBt
            && !self.is_native_bt_tracker_approved(&key)
        {
            return Err(MonarrError::Policy(format!(
                "tracker '{key}' requires a staff-whitelisted external BT client; routing to native_bt is prohibited until approved in bt_native.approved_private_trackers"
            )));
        }
        let mut cfg = self.cfg.write().unwrap_or_else(|e| e.into_inner());
        cfg.tracker_routes.insert(key, kind);
        Ok(())
    }

    pub fn remove_tracker_route(&self, domain: &str) -> bool {
        let key = domain.trim().to_ascii_lowercase();
        let mut cfg = self.cfg.write().unwrap_or_else(|e| e.into_inner());
        cfg.tracker_routes.remove(&key).is_some()
    }

    pub fn set_default_backend(&self, kind: TransferBackendKind) {
        let mut cfg = self.cfg.write().unwrap_or_else(|e| e.into_inner());
        cfg.default_backend = kind;
    }

    pub async fn backend_for_kind(
        &self,
        kind: TransferBackendKind,
    ) -> Option<Arc<dyn TransferBackend>> {
        if !self.is_backend_enabled(kind) {
            return None;
        }
        let guard = self.backends.read().await;
        guard.iter().find(|b| b.kind() == kind).cloned()
    }

    pub async fn backends_for_kind(
        &self,
        kind: TransferBackendKind,
    ) -> Vec<Arc<dyn TransferBackend>> {
        if !self.is_backend_enabled(kind) {
            return Vec::new();
        }
        let guard = self.backends.read().await;
        guard.iter().filter(|b| b.kind() == kind).cloned().collect()
    }

    pub async fn find_backend_for_transfer(
        &self,
        info_hash: &str,
    ) -> Result<Arc<dyn TransferBackend>> {
        let backends = self.active_backends().await;
        for b in backends {
            if let Ok(Some(_)) = b.get_transfer(info_hash).await {
                return Ok(b);
            }
        }
        Err(MonarrError::NotFound(format!(
            "transfer '{info_hash}' not found on any active backend"
        )))
    }

    pub async fn migrate_transfers(
        &self,
        req: &TransferMigrationRequest,
    ) -> Result<TransferMigrationReport> {
        migrate::migrate_transfers(self, req).await
    }

    pub async fn register_backend(&self, backend: Arc<dyn TransferBackend>) {
        {
            let mut guard = self.backends.write().await;
            if let Some(slot) = guard
                .iter_mut()
                .find(|b| b.kind() == backend.kind() && b.name() == backend.name())
            {
                *slot = backend;
            } else {
                guard.push(backend);
            }
        }
        *self.version_cache.write().await = None;
    }

    pub async fn unregister_backend_kind(&self, kind: TransferBackendKind) -> usize {
        let removed = {
            let mut guard = self.backends.write().await;
            let before = guard.len();
            guard.retain(|b| b.kind() != kind);
            before.saturating_sub(guard.len())
        };
        *self.version_cache.write().await = None;
        removed
    }

    pub async fn invalidate_version_cache(&self) {
        *self.version_cache.write().await = None;
    }

    pub async fn registered_kinds(&self) -> Vec<TransferBackendKind> {
        let guard = self.backends.read().await;
        let mut kinds = Vec::new();
        for b in guard.iter() {
            let k = b.kind();
            if self.is_backend_enabled(k) && !kinds.contains(&k) {
                kinds.push(k);
            }
        }
        kinds
    }

    pub async fn client_versions(&self) -> Vec<ClientVersionInfo> {
        let backends = self.active_backends().await;
        let prev_cached = {
            let guard = self.version_cache.read().await;
            if let Some((cached_at, versions)) = guard.as_ref() {
                let cache_matches_active = versions.len() == backends.len()
                    && versions.iter().all(|v| self.is_backend_enabled(v.backend))
                    && backends
                        .iter()
                        .all(|b| versions.iter().any(|v| v.backend == b.kind()));
                if cached_at.elapsed() < ROUTER_VERSION_CACHE_TTL && cache_matches_active {
                    return versions.clone();
                }
                versions.clone()
            } else {
                Vec::new()
            }
        };

        let futs = backends.into_iter().map(|b| {
            let prev = prev_cached.clone();
            async move {
                let b_kind = b.kind();
                let b_name = b.name().to_string();
                match tokio::time::timeout(ROUTER_VERSION_TIMEOUT, b.client_version()).await {
                    Ok(info) => info,
                    Err(_) => {
                        warn!(backend = %b_name, "backend client_version timed out after 2s; using fallback");
                        prev.into_iter()
                            .find(|c| c.backend == b_kind)
                            .or_else(|| {
                                Some(ClientVersionInfo {
                                    backend: b_kind,
                                    client_name: b_name,
                                    app_version: "unknown".into(),
                                    api_version: None,
                                    engine_version: None,
                                    read_only: false,
                                    reachable: false,
                                    error: Some("client_version timed out".into()),
                                })
                            })
                    }
                }
            }
        });
        let versions: Vec<ClientVersionInfo> = futures::future::join_all(futs)
            .await
            .into_iter()
            .flatten()
            .collect();
        *self.version_cache.write().await = Some((Instant::now(), versions.clone()));
        versions
    }

    pub async fn hydrate_transfers(&self, transfers: &mut [TransferInfo]) -> Result<()> {
        let backends = self.active_backends().await;
        for b in backends {
            if let Err(e) = b.hydrate_transfer_details(transfers).await {
                warn!(backend = %b.name(), error = %e, "backend hydrate_transfer_details failed (isolated)");
            }
        }
        Ok(())
    }

    pub async fn reannounce_transfer(&self, info_hash: &str) -> Result<()> {
        let backend = self.find_backend_for_transfer(info_hash).await?;
        backend.reannounce_transfer(info_hash).await
    }

    fn select_backend_kind_with_explicit(
        &self,
        req: &AddTransferRequest,
    ) -> (TransferBackendKind, bool) {
        if matches!(req.source, TransferSource::NzbBytes(_)) {
            return (TransferBackendKind::Usenet, true);
        }
        if let Some(pref) = req.preferred_backend {
            return (pref, true);
        }
        let tracker_domain = req.tracker_hint.clone().or_else(|| {
            if let TransferSource::TorrentBytes(raw) = &req.source {
                TorrentMetainfo::from_bytes(raw)
                    .ok()
                    .and_then(|m| m.tracker_domain())
            } else {
                None
            }
        });
        let cfg = self.cfg.read().unwrap_or_else(|e| e.into_inner());
        if let Some(domain) = tracker_domain {
            let d_low = domain.to_ascii_lowercase();
            for (pattern, kind) in &cfg.tracker_routes {
                if d_low.contains(&pattern.to_ascii_lowercase()) {
                    return (*kind, true);
                }
            }
        }
        (cfg.default_backend, false)
    }

    pub fn select_backend_kind(&self, req: &AddTransferRequest) -> TransferBackendKind {
        self.select_backend_kind_with_explicit(req).0
    }

    fn is_strict_whitelist_request(req: &AddTransferRequest) -> Option<String> {
        if let Some(hint) = req.tracker_hint.as_deref() {
            if is_strict_whitelist_tracker_domain(hint)
                || STRICT_WHITELIST_TRACKERS
                    .iter()
                    .any(|r| hint.to_ascii_lowercase().contains(r))
            {
                return Some(hint.to_ascii_lowercase());
            }
        }
        if let TransferSource::TorrentBytes(raw) = &req.source {
            if let Ok(meta) = TorrentMetainfo::from_bytes(raw) {
                for url in meta.all_announce_urls() {
                    if let Ok(parsed) = url::Url::parse(&url) {
                        if let Some(host) = parsed.host_str() {
                            if is_strict_whitelist_tracker_domain(host) {
                                return Some(
                                    host.trim().trim_end_matches('.').to_ascii_lowercase(),
                                );
                            }
                        }
                    }
                }
            }
        }
        if let TransferSource::Magnet(uri) = &req.source {
            if let Ok(parsed_magnet) = url::Url::parse(uri.trim()) {
                for (k, v) in parsed_magnet.query_pairs() {
                    if !k.eq_ignore_ascii_case("tr") {
                        continue;
                    }
                    let trimmed = v.trim();
                    if let Ok(tr_url) = url::Url::parse(trimmed) {
                        if let Some(host) = tr_url.host_str() {
                            if is_strict_whitelist_tracker_domain(host) {
                                return Some(
                                    host.trim().trim_end_matches('.').to_ascii_lowercase(),
                                );
                            }
                        }
                    } else {
                        let lower = trimmed.to_ascii_lowercase();
                        if STRICT_WHITELIST_TRACKERS.iter().any(|r| lower.contains(r)) {
                            return Some(lower);
                        }
                    }
                }
            }
        }
        None
    }

    fn extract_info_hash_from_request(req: &AddTransferRequest) -> Option<String> {
        match &req.source {
            TransferSource::TorrentBytes(raw) => TorrentMetainfo::from_bytes(raw)
                .ok()
                .map(|m| m.info_hash_v1_hex.to_ascii_lowercase()),
            TransferSource::Magnet(uri) => {
                let lower = uri.to_ascii_lowercase();
                lower.split("xt=urn:btih:").nth(1).and_then(|rest| {
                    let hash = rest.split('&').next().unwrap_or("");
                    if hash.len() == 40 && hash.chars().all(|c| c.is_ascii_hexdigit()) {
                        Some(hash.to_string())
                    } else {
                        None
                    }
                })
            }
            TransferSource::NzbBytes(_) => None,
        }
    }
}

#[async_trait]
impl TransferBackend for TransferRouter {
    fn kind(&self) -> TransferBackendKind {
        self.cfg
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .default_backend
    }

    fn name(&self) -> &str {
        "transfer_router"
    }

    async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
        let backends = self.active_backends().await;
        let futs = backends.into_iter().map(|b| async move {
            let res = b.list_transfers().await;
            (b, res)
        });
        let results = futures::future::join_all(futs).await;
        let mut all = Vec::new();
        for (b, res) in results {
            match res {
                Ok(mut items) => all.append(&mut items),
                Err(e) => {
                    warn!(backend = %b.name(), error = %e, "backend list_transfers failed (isolated)");
                }
            }
        }
        Ok(all)
    }

    async fn list_all_peers(&self) -> Result<Vec<TorrentPeerBatch>> {
        let backends = self.active_backends().await;
        let futs = backends.into_iter().map(|b| async move {
            let res = b.list_all_peers().await;
            (b, res)
        });
        let results = futures::future::join_all(futs).await;
        let mut all = Vec::new();
        for (b, res) in results {
            match res {
                Ok(mut batches) => all.append(&mut batches),
                Err(e) => {
                    warn!(backend = %b.name(), error = %e, "backend list_all_peers failed (isolated)");
                }
            }
        }
        Ok(all)
    }

    async fn get_transfer(&self, info_hash: &str) -> Result<Option<TransferInfo>> {
        let backends = self.active_backends().await;
        for b in backends {
            if let Ok(Some(found)) = b.get_transfer(info_hash).await {
                return Ok(Some(found));
            }
        }
        Ok(None)
    }

    async fn add_transfer(&self, req: AddTransferRequest) -> Result<TransferInfo> {
        let (mut target_kind, mut explicit_route) = self.select_backend_kind_with_explicit(&req);
        let strict_domain = Self::is_strict_whitelist_request(&req);
        let info_hash = Self::extract_info_hash_from_request(&req);

        let guard = self.backends.read().await;

        let named_backend = req
            .preferred_backend_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());

        if let Some(target_name) = named_backend {
            let candidate = guard
                .iter()
                .find(|b| b.name().eq_ignore_ascii_case(target_name))
                .cloned()
                .ok_or_else(|| {
                    MonarrError::Policy(format!(
                        "preferred backend instance '{target_name}' is not registered; refusing unsafe fallback"
                    ))
                })?;
            let chosen_kind = candidate.kind();

            if !self.is_backend_enabled(chosen_kind) {
                return Err(MonarrError::ModuleDisabled(
                    Self::module_id_for_backend_kind(chosen_kind),
                ));
            }

            if let Some(domain) = strict_domain {
                if chosen_kind == TransferBackendKind::NativeBt
                    && !self.is_native_bt_tracker_approved(&domain)
                {
                    return Err(MonarrError::Policy(format!(
                        "strict-whitelist tracker '{domain}' refuses native_bt backend; route to a whitelisted external client (qBittorrent/Transmission) or authorize in bt_native.approved_private_trackers"
                    )));
                }
            }

            if let Some(hash) = info_hash.as_deref() {
                if let Ok(Some(existing)) = candidate.get_transfer(hash).await {
                    return Err(MonarrError::Policy(format!(
                        "info_hash '{hash}' already exists on named backend '{}' ({})",
                        candidate.name(),
                        existing.backend
                    )));
                }
            }

            drop(guard);
            return candidate.add_transfer(req).await;
        }

        // Enforce P0 same-IP cross-client infohash deduplication across ALL active backends.
        if let Some(hash) = info_hash.as_deref() {
            for existing_backend in guard.iter().filter(|b| self.is_backend_enabled(b.kind())) {
                if let Ok(Some(existing)) = existing_backend.get_transfer(hash).await {
                    return Err(MonarrError::Policy(format!(
                        "refusing duplicate transfer '{hash}' already loaded on '{}' (strict trackers prohibit running the same infohash on multiple clients from one IP)",
                        existing.backend
                    )));
                }
            }
        }

        // Strict-whitelist interlock: BTN/PTP must NEVER land on native_bt unless explicitly
        // authorized in `bt_native.approved_private_trackers` — fail closed on explicit NativeBt
        // routes OR when external BT clients are disabled/unregistered.
        let forbid_native_bt = strict_domain
            .as_deref()
            .is_some_and(|d| !self.is_native_bt_tracker_approved(d));

        if let Some(ref domain) = strict_domain {
            if forbid_native_bt && target_kind == TransferBackendKind::NativeBt {
                if explicit_route {
                    return Err(MonarrError::Policy(format!(
                        "strict-whitelist tracker '{domain}' refuses native_bt backend; route to a whitelisted external client (qBittorrent/Transmission) or authorize in bt_native.approved_private_trackers"
                    )));
                }
                if let Some(ext) = guard.iter().find(|b| {
                    self.is_backend_enabled(b.kind())
                        && matches!(
                            b.kind(),
                            TransferBackendKind::Qbittorrent | TransferBackendKind::Transmission
                        )
                }) {
                    target_kind = ext.kind();
                    explicit_route = true;
                } else if !self.is_backend_enabled(TransferBackendKind::Qbittorrent)
                    && !self.is_backend_enabled(TransferBackendKind::Transmission)
                {
                    return Err(MonarrError::ModuleDisabled(ModuleId::BtExternal));
                } else {
                    return Err(MonarrError::Policy(format!(
                        "strict-whitelist tracker '{domain}' cannot use native_bt and no whitelisted external BT client is registered"
                    )));
                }
            }
        }

        // Explicit route (NZB / preferred_backend / tracker_routes) to a disabled backend MUST fail closed.
        if explicit_route && !self.is_backend_enabled(target_kind) {
            return Err(MonarrError::ModuleDisabled(
                Self::module_id_for_backend_kind(target_kind),
            ));
        }

        // Strict-whitelist request targeting a disabled external client MUST fail closed (never fall back to NativeBt).
        if forbid_native_bt && !self.is_backend_enabled(target_kind) {
            return Err(MonarrError::ModuleDisabled(
                Self::module_id_for_backend_kind(target_kind),
            ));
        }

        let backend = if explicit_route {
            guard
                .iter()
                .find(|b| b.kind() == target_kind && self.is_backend_enabled(b.kind()))
                .cloned()
        } else {
            guard
                .iter()
                .find(|b| b.kind() == target_kind && self.is_backend_enabled(b.kind()))
                .or_else(|| {
                    guard.iter().find(|b| {
                        self.is_backend_enabled(b.kind())
                            && (!forbid_native_bt || b.kind() != TransferBackendKind::NativeBt)
                    })
                })
                .cloned()
        }
        .ok_or_else(|| {
            if !self.is_backend_enabled(target_kind) {
                MonarrError::ModuleDisabled(Self::module_id_for_backend_kind(target_kind))
            } else if forbid_native_bt {
                let domain = strict_domain.as_deref().unwrap_or("strict-tracker");
                MonarrError::Policy(format!(
                    "strict-whitelist tracker '{domain}' cannot use native_bt and no whitelisted external BT client is registered"
                ))
            } else if explicit_route {
                MonarrError::Policy(format!(
                    "explicit transfer route requires '{target_kind}', which is not registered; refusing unsafe fallback"
                ))
            } else {
                MonarrError::Transfer {
                    backend: "router".into(),
                    message: format!("no transfer backend registered for {target_kind}"),
                }
            }
        })?;
        drop(guard);
        backend.add_transfer(req).await
    }

    async fn control_transfer(
        &self,
        info_hash: &str,
        action: TransferAction,
        delete_policy: DeletePolicy,
    ) -> Result<()> {
        let backend = self.find_backend_for_transfer(info_hash).await?;
        backend
            .control_transfer(info_hash, action, delete_policy)
            .await
    }

    async fn health_check(&self) -> Result<()> {
        let backends = self.active_backends().await;
        if backends.is_empty() {
            return Err(MonarrError::Transfer {
                backend: "router".into(),
                message: "no transfer backends registered".into(),
            });
        }
        Ok(())
    }

    async fn export_torrent(&self, info_hash: &str) -> Result<Vec<u8>> {
        let backend = self.find_backend_for_transfer(info_hash).await?;
        backend.export_torrent(info_hash).await
    }

    async fn inspect_transfer(&self, info_hash: &str) -> Result<TransferDetailView> {
        let backend = self.find_backend_for_transfer(info_hash).await?;
        backend.inspect_transfer(info_hash).await
    }

    async fn tune_transfer(&self, info_hash: &str, patch: &TransferTuningPatch) -> Result<()> {
        let backend = self.find_backend_for_transfer(info_hash).await?;
        backend.tune_transfer(info_hash, patch).await
    }

    async fn set_location(&self, info_hash: &str, new_path: &Path) -> Result<()> {
        let backend = self.find_backend_for_transfer(info_hash).await?;
        backend.set_location(info_hash, new_path).await
    }

    async fn set_file_priority(
        &self,
        info_hash: &str,
        file_ids: &[usize],
        priority: TransferFilePriority,
    ) -> Result<()> {
        let backend = self.find_backend_for_transfer(info_hash).await?;
        backend
            .set_file_priority(info_hash, file_ids, priority)
            .await
    }

    async fn edit_trackers(
        &self,
        info_hash: &str,
        add: &[String],
        remove: &[String],
        replace: Option<(&str, &str)>,
    ) -> Result<()> {
        let backend = self.find_backend_for_transfer(info_hash).await?;
        backend.edit_trackers(info_hash, add, remove, replace).await
    }

    async fn ban_peers(&self, peers: &[String]) -> Result<()> {
        let backends = self.active_backends().await;
        let mut any_ok = false;
        let mut last_err = None;
        for b in backends {
            match b.ban_peers(peers).await {
                Ok(()) => any_ok = true,
                Err(e) => last_err = Some(e),
            }
        }
        if any_ok {
            Ok(())
        } else {
            Err(last_err.unwrap_or_else(|| MonarrError::Transfer {
                backend: "router".into(),
                message: "no transfer backend supports ban_peers".into(),
            }))
        }
    }

    async fn get_global_limits(&self) -> Result<GlobalSpeedLimits> {
        for b in self.active_backends_default_first().await {
            if let Ok(limits) = b.get_global_limits().await {
                return Ok(limits);
            }
        }
        Err(MonarrError::Transfer {
            backend: "router".into(),
            message: "no transfer backend supports global speed limits".into(),
        })
    }

    async fn set_global_limits(
        &self,
        dl_bps: Option<u64>,
        ul_bps: Option<u64>,
        toggle_alt: Option<bool>,
    ) -> Result<GlobalSpeedLimits> {
        for b in self.active_backends_default_first().await {
            match b.set_global_limits(dl_bps, ul_bps, toggle_alt).await {
                Ok(limits) => return Ok(limits),
                Err(e @ MonarrError::Policy(_)) => return Err(e),
                Err(_) => {}
            }
        }
        Err(MonarrError::Transfer {
            backend: "router".into(),
            message: "no transfer backend supports setting global speed limits".into(),
        })
    }

    async fn poll_delta_completions(&self) -> Result<Vec<TransferDeltaCompletion>> {
        let backends = self.active_backends().await;
        let mut out = Vec::new();
        for b in backends {
            match b.poll_delta_completions().await {
                Ok(mut items) => out.append(&mut items),
                Err(e) => {
                    warn!(backend = %b.name(), error = %e, "backend poll_delta_completions failed (isolated)");
                }
            }
        }
        Ok(out)
    }

    async fn disable_default_share_limits(&self) -> Result<()> {
        let backends = self.active_backends().await;
        for b in backends {
            b.disable_default_share_limits().await?;
        }
        Ok(())
    }
}

/// Bounded exponential-backoff state for automatic unregistered-torrent reannounce retries.
#[derive(Debug, Default)]
pub struct ReannounceTracker {
    attempts: HashMap<String, (u32, DateTime<Utc>)>,
}

impl ReannounceTracker {
    const BACKOFF_SECS: &'static [i64] = &[5, 15, 30, 60, 120];
    const MAX_ATTEMPTS: u32 = 5;

    pub fn should_attempt(
        &mut self,
        info_hash: &str,
        added_at: DateTime<Utc>,
        grace_secs: u64,
        now: DateTime<Utc>,
    ) -> bool {
        if (now - added_at).num_seconds() > grace_secs as i64 {
            self.attempts.remove(info_hash);
            return false;
        }
        match self.attempts.get(info_hash) {
            None => true,
            Some(&(count, _)) if count >= Self::MAX_ATTEMPTS => false,
            Some(&(count, last_at)) => {
                let idx = (count as usize)
                    .saturating_sub(1)
                    .min(Self::BACKOFF_SECS.len() - 1);
                (now - last_at).num_seconds() >= Self::BACKOFF_SECS[idx]
            }
        }
    }

    pub fn record_attempt(&mut self, info_hash: &str, now: DateTime<Utc>) {
        let entry = self
            .attempts
            .entry(info_hash.to_string())
            .or_insert((0, now));
        entry.0 = entry.0.saturating_add(1);
        entry.1 = now;
    }

    pub fn prune_stale(&mut self, now: DateTime<Utc>, grace_secs: u64) {
        let cutoff = (grace_secs as i64).saturating_mul(2).max(60);
        self.attempts
            .retain(|_, (_, last_at)| (now - *last_at).num_seconds() <= cutoff);
    }
}

fn looks_temporarily_unregistered(status: &str) -> bool {
    let s = status.to_ascii_lowercase();
    s.contains("unregistered") || s.contains("not found") || s.contains("not registered")
}

/// Module wrapper for external BT client adapters (`ModuleId::BtExternal`).
#[derive(Clone)]
pub struct ExternalClientsModule {
    router: TransferRouter,
    events: Option<EventBus>,
}

impl ExternalClientsModule {
    pub fn new(router: TransferRouter) -> Self {
        Self {
            router,
            events: None,
        }
    }

    pub fn with_events(router: TransferRouter, events: EventBus) -> Self {
        Self {
            router,
            events: Some(events),
        }
    }
}

#[async_trait]
impl Module for ExternalClientsModule {
    fn id(&self) -> ModuleId {
        ModuleId::BtExternal
    }

    fn display_name(&self) -> &'static str {
        "External BitTorrent Adapters"
    }

    fn description(&self) -> &'static str {
        "qBittorrent WebUI v2 and Transmission JSON-RPC adapters for strict-whitelist private trackers"
    }

    async fn run(&self, cancel: CancellationToken) -> Result<()> {
        let kinds = self.router.registered_kinds().await;
        debug!(backends = ?kinds, "external clients module active");

        let cfg_init = self.router.cfg_snapshot();
        if !cfg_init.enable_delta_sync && !cfg_init.auto_reannounce_unregistered {
            cancel.cancelled().await;
            return Ok(());
        }

        let mut tracker = ReannounceTracker::default();
        let sync_secs = cfg_init.sync_interval_secs.max(2);
        let mut delta_ticker = tokio::time::interval(Duration::from_secs(sync_secs));
        delta_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        let mut reannounce_ticker = tokio::time::interval(Duration::from_secs(15));
        reannounce_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = delta_ticker.tick() => {
                    let cfg_now = self.router.cfg_snapshot();
                    if !cfg_now.enable_delta_sync {
                        continue;
                    }
                    if let Ok(completions) = self.router.poll_delta_completions().await {
                        if let Some(ref bus) = self.events {
                            for comp in completions {
                                info!(hash = %comp.info_hash, name = %comp.name, "delta sync detected transfer completion");
                                bus.publish(MonarrEvent::TransferCompleted {
                                    info_hash: comp.info_hash,
                                    name: comp.name,
                                    backend: comp.backend,
                                    save_path: comp.save_path,
                                    at: Utc::now(),
                                });
                            }
                        }
                    }
                }
                _ = reannounce_ticker.tick() => {
                    let cfg_now = self.router.cfg_snapshot();
                    if !cfg_now.auto_reannounce_unregistered {
                        continue;
                    }
                    let Ok(mut transfers) = self.router.list_transfers().await else {
                        continue;
                    };
                    let _ = self.router.hydrate_transfers(&mut transfers).await;
                    let now = Utc::now();
                    let grace = cfg_now.reannounce_grace_secs;
                    for t in transfers {
                        let Some(ref st) = t.tracker_status else {
                            continue;
                        };
                        if !looks_temporarily_unregistered(st) {
                            continue;
                        }
                        if tracker.should_attempt(&t.info_hash, t.added_at, grace, now) {
                            tracker.record_attempt(&t.info_hash, now);
                            match self.router.reannounce_transfer(&t.info_hash).await {
                                Ok(()) => info!(hash = %t.info_hash, "reannounced newly added unregistered torrent"),
                                Err(MonarrError::Policy(_)) => {}
                                Err(e) => warn!(hash = %t.info_hash, error = %e, "auto-reannounce failed"),
                            }
                        }
                    }
                    tracker.prune_stale(now, grace);
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        http::{HeaderMap, StatusCode},
        routing::{get, post},
        Json, Router,
    };
    use monarr_core::SecretString;
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn qbittorrent_adapter_logs_in_and_lists_torrents() {
        let app = Router::new()
            .route("/api/v2/auth/login", post(|| async { "Ok." }))
            .route(
                "/api/v2/torrents/info",
                get(|| async {
                    Json(serde_json::json!([{
                        "hash": "0123456789abcdef0123456789abcdef01234567",
                        "name": "Example.Movie.2024.1080p",
                        "state": "uploading",
                        "category": "radarr",
                        "tags": "ptp,hd",
                        "save_path": "/data/downloads",
                        "content_path": "/data/downloads/Example.Movie.2024.1080p.mkv",
                        "size": 1000000,
                        "downloaded": 1000000,
                        "uploaded": 2500000,
                        "progress": 1.0,
                        "ratio": 2.5,
                        "seeding_time": 100000,
                        "tracker": "https://passthepopcorn.me/announce"
                    }]))
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = QbittorrentBackend::new(QbittorrentConfig {
            id: None,
            url: format!("http://{addr}"),
            username: "admin".into(),
            password: SecretString::new("pass"),
            default_category: None,
            read_only: false,
            allowed_write_categories: Vec::new(),
            audit_concurrency: 4,
        })
        .unwrap();

        let list = client.list_transfers().await.unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].backend, TransferBackendKind::Qbittorrent);
        assert_eq!(list[0].tracker_domain.as_deref(), Some("passthepopcorn.me"));
        assert_eq!(list[0].ratio, 2.5);
        assert_eq!(list[0].files.len(), 1);
        assert_eq!(
            list[0].files[0].path,
            PathBuf::from("/data/downloads/Example.Movie.2024.1080p.mkv")
        );
    }

    #[tokio::test]
    async fn transmission_adapter_handles_409_session_handshake() {
        let app = Router::new().route(
            "/transmission/rpc",
            post(|headers: HeaderMap| async move {
                if headers.get("X-Transmission-Session-Id").is_none() {
                    let mut h = HeaderMap::new();
                    h.insert("X-Transmission-Session-Id", "sess-xyz".parse().unwrap());
                    return (StatusCode::CONFLICT, h, Json(serde_json::json!({})));
                }
                (
                    StatusCode::OK,
                    HeaderMap::new(),
                    Json(serde_json::json!({
                        "result": "success",
                        "arguments": {
                            "torrents": [{
                                "hashString": "aaaa1111bbbb2222cccc3333dddd4444eeee5555",
                                "name": "Test.Show.S01",
                                "status": 6,
                                "downloadDir": "/downloads",
                                "totalSize": 5000,
                                "downloadedEver": 5000,
                                "uploadedEver": 10000,
                                "percentDone": 1.0,
                                "uploadRatio": 2.0,
                                "secondsSeeding": 3600,
                                "isPrivate": true
                            }]
                        }
                    })),
                )
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let tr = TransmissionBackend::new(TransmissionConfig {
            url: format!("http://{addr}/transmission/rpc"),
            username: None,
            password: None,
            read_only: false,
        })
        .unwrap();

        let list = tr.list_transfers().await.unwrap();
        assert_eq!(list.len(), 1);
        assert!(list[0].is_private);
        assert_eq!(list[0].state, TransferState::Seeding);
    }

    #[tokio::test]
    async fn read_only_qbittorrent_refuses_mutations_without_http_calls() {
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = Arc::clone(&hits);
        let app = Router::new().fallback(move || {
            let hits = Arc::clone(&hits_clone);
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                StatusCode::OK
            }
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = QbittorrentBackend::new(QbittorrentConfig {
            id: None,
            url: format!("http://{addr}"),
            username: "admin".into(),
            password: SecretString::new("pass"),
            default_category: None,
            read_only: true,
            allowed_write_categories: Vec::new(),
            audit_concurrency: 4,
        })
        .unwrap();

        let add_err = client
            .add_transfer(AddTransferRequest {
                source: TransferSource::Magnet(
                    "magnet:?xt=urn:btih:0000000000000000000000000000000000000000".into(),
                ),
                save_path: None,
                category: None,
                tags: vec![],
                paused: false,
                skip_hash_check: false,
                preferred_backend: None,
                tracker_hint: None,
                auto_tmm: None,
                content_layout: None,
                preferred_backend_name: None,
                initial_file_priorities: None,
                ratio_limit: None,
                seeding_time_limit_mins: None,
            })
            .await
            .unwrap_err();
        assert!(matches!(add_err, MonarrError::Policy(_)));

        let ctrl_err = client
            .control_transfer(
                "0123456789abcdef0123456789abcdef01234567",
                TransferAction::Remove,
                DeletePolicy::ForceDelete,
            )
            .await
            .unwrap_err();
        assert!(matches!(ctrl_err, MonarrError::Policy(_)));

        let tr = TransmissionBackend::new(TransmissionConfig {
            url: format!("http://{addr}/transmission/rpc"),
            username: None,
            password: None,
            read_only: true,
        })
        .unwrap();
        let tr_err = tr
            .control_transfer(
                "aaaa1111bbbb2222cccc3333dddd4444eeee5555",
                TransferAction::Pause,
                DeletePolicy::SafeHardlink,
            )
            .await
            .unwrap_err();
        assert!(matches!(tr_err, MonarrError::Policy(_)));

        assert_eq!(hits.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn qbittorrent_reports_live_version_and_buildinfo_and_skips_empty_login() {
        let login_calls = Arc::new(AtomicUsize::new(0));
        let version_calls = Arc::new(AtomicUsize::new(0));
        let login_calls_c = Arc::clone(&login_calls);
        let version_calls_c = Arc::clone(&version_calls);

        let app = Router::new()
            .route(
                "/api/v2/auth/login",
                post(move || {
                    let calls = Arc::clone(&login_calls_c);
                    async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        "Ok."
                    }
                }),
            )
            .route(
                "/api/v2/app/version",
                get(move || {
                    let calls = Arc::clone(&version_calls_c);
                    async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        "v5.2.3\n"
                    }
                }),
            )
            .route("/api/v2/app/webapiVersion", get(|| async { "2.15.1" }))
            .route(
                "/api/v2/app/buildInfo",
                get(|| async {
                    Json(serde_json::json!({
                        "qt": "6.8.1",
                        "libtorrent": "2.0.14.0",
                        "boost": "1.86.0"
                    }))
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = QbittorrentBackend::new(QbittorrentConfig {
            id: None,
            url: format!("http://{addr}"),
            username: String::new(),
            password: SecretString::new(""),
            default_category: None,
            read_only: true,
            allowed_write_categories: Vec::new(),
            audit_concurrency: 4,
        })
        .unwrap();

        let info = client.client_version().await.unwrap();
        assert_eq!(login_calls.load(Ordering::SeqCst), 0);
        assert!(info.reachable);
        assert!(info.read_only);
        assert_eq!(info.client_name, "qBittorrent");
        assert_eq!(info.app_version, "v5.2.3");
        assert_eq!(info.api_version.as_deref(), Some("2.15.1"));
        assert_eq!(info.engine_version.as_deref(), Some("libtorrent 2.0.14.0"));
        assert!(info.error.is_none());

        // Second call within TTL hits version_cache without re-fetching.
        let cached = client.client_version().await.unwrap();
        assert_eq!(cached.app_version, "v5.2.3");
        assert_eq!(version_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn qbittorrent_hydrates_files_with_cache_and_extracts_unregistered_tracker_msg() {
        let files_calls = Arc::new(AtomicUsize::new(0));
        let files_calls_c = Arc::clone(&files_calls);

        let app = Router::new()
            .route(
                "/api/v2/torrents/info",
                get(|| async {
                    Json(serde_json::json!([{
                        "hash": "0123456789abcdef0123456789abcdef01234567",
                        "name": "Example.Movie.2024.1080p",
                        "state": "stalledUP",
                        "save_path": "/downloads/movies",
                        "size": 1000,
                        "downloaded": 1000,
                        "uploaded": 0,
                        "progress": 1.0,
                        "ratio": 0.0,
                        "seeding_time": 3600,
                        "tracker": ""
                    }]))
                }),
            )
            .route(
                "/api/v2/torrents/files",
                get(move || {
                    let calls = Arc::clone(&files_calls_c);
                    async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        Json(serde_json::json!([{
                            "name": "Example.Movie.2024.1080p/movie.mkv",
                            "size": 1000,
                            "progress": 1.0
                        }]))
                    }
                }),
            )
            .route(
                "/api/v2/torrents/trackers",
                get(|| async {
                    Json(serde_json::json!([
                        { "url": "**[DHT]**", "status": 0, "tier": -1, "msg": "ignored dht" },
                        { "url": "**[PeX]**", "status": 0, "tier": "", "msg": "ignored pex" },
                        { "url": "https://alpha.tracker.org/announce", "status": 2, "tier": 0, "msg": "Working" },
                        { "url": "https://beta.tracker.org/announce", "status": 4, "tier": 1, "msg": "Torrent not registered" }
                    ]))
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = QbittorrentBackend::new(QbittorrentConfig {
            id: None,
            url: format!("http://{addr}"),
            username: String::new(),
            password: SecretString::new(""),
            default_category: None,
            read_only: false,
            allowed_write_categories: Vec::new(),
            audit_concurrency: 4,
        })
        .unwrap();

        let mut transfers = client.list_transfers().await.unwrap();
        assert!(transfers[0].tracker_domain.is_none());
        client
            .hydrate_transfer_details(&mut transfers)
            .await
            .unwrap();

        assert_eq!(transfers[0].files.len(), 1);
        assert_eq!(
            transfers[0].files[0].path,
            PathBuf::from("/downloads/movies/Example.Movie.2024.1080p/movie.mkv")
        );
        assert_eq!(
            transfers[0].tracker_domain.as_deref(),
            Some("alpha.tracker.org")
        );
        assert_eq!(
            transfers[0].tracker_status.as_deref(),
            Some("Torrent not registered")
        );
        assert_eq!(files_calls.load(Ordering::SeqCst), 1);

        // Second hydration reuses file_cache for completed torrent (progress >= 1.0).
        let mut transfers_second = client.list_transfers().await.unwrap();
        client
            .hydrate_transfer_details(&mut transfers_second)
            .await
            .unwrap();
        assert_eq!(transfers_second[0].files.len(), 1);
        assert_eq!(files_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn router_selects_external_client_for_strict_private_tracker_domains() {
        let mut routes = BTreeMap::new();
        routes.insert(
            "passthepopcorn.me".to_string(),
            TransferBackendKind::Qbittorrent,
        );
        let router = TransferRouter::new(ExternalClientsConfig {
            default_backend: TransferBackendKind::NativeBt,
            tracker_routes: routes,
            ..Default::default()
        });

        let req_ptp = AddTransferRequest {
            source: TransferSource::Magnet(
                "magnet:?xt=urn:btih:0000000000000000000000000000000000000000".into(),
            ),
            save_path: None,
            category: None,
            tags: vec![],
            paused: false,
            skip_hash_check: false,
            preferred_backend: None,
            tracker_hint: Some("please.passthepopcorn.me".into()),
            auto_tmm: None,
            content_layout: None,
            preferred_backend_name: None,
            initial_file_priorities: None,
            ratio_limit: None,
            seeding_time_limit_mins: None,
        };
        assert_eq!(
            router.select_backend_kind(&req_ptp),
            TransferBackendKind::Qbittorrent
        );

        let req_other = AddTransferRequest {
            tracker_hint: Some("open.tracker.org".into()),
            ..req_ptp
        };
        assert_eq!(
            router.select_backend_kind(&req_other),
            TransferBackendKind::NativeBt
        );
    }

    #[tokio::test]
    async fn multi_instance_qbittorrent_aggregates_and_routes_controls() {
        let paused_two = Arc::new(AtomicUsize::new(0));
        let paused_two_c = Arc::clone(&paused_two);

        let app1 = Router::new().route(
            "/api/v2/torrents/info",
            get(|| async {
                Json(serde_json::json!([{
                    "hash": "1111111111111111111111111111111111111111",
                    "name": "Box1.Movie.2024",
                    "state": "uploading",
                    "save_path": "/box1",
                    "size": 100,
                    "downloaded": 100,
                    "uploaded": 200,
                    "progress": 1.0,
                    "ratio": 2.0,
                    "seeding_time": 100,
                    "tracker": "https://one.tracker/announce"
                }]))
            }),
        );
        let app2 = Router::new()
            .route(
                "/api/v2/torrents/info",
                get(|| async {
                    Json(serde_json::json!([{
                        "hash": "2222222222222222222222222222222222222222",
                        "name": "Box2.Show.S01",
                        "state": "uploading",
                        "save_path": "/box2",
                        "size": 200,
                        "downloaded": 200,
                        "uploaded": 400,
                        "progress": 1.0,
                        "ratio": 2.0,
                        "seeding_time": 200,
                        "tracker": "https://two.tracker/announce"
                    }]))
                }),
            )
            .route(
                "/api/v2/torrents/pause",
                post(move || {
                    let c = Arc::clone(&paused_two_c);
                    async move {
                        c.fetch_add(1, Ordering::SeqCst);
                        "Ok."
                    }
                }),
            );

        let l1 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let a1 = l1.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(l1, app1).await;
        });

        let l2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let a2 = l2.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(l2, app2).await;
        });

        let router = TransferRouter::new(ExternalClientsConfig::default());
        let qb1 = QbittorrentBackend::new(QbittorrentConfig {
            id: Some("seedbox-1".into()),
            url: format!("http://{a1}"),
            username: String::new(),
            password: SecretString::new(""),
            default_category: None,
            read_only: false,
            allowed_write_categories: Vec::new(),
            audit_concurrency: 2,
        })
        .unwrap();
        let qb2 = QbittorrentBackend::new(QbittorrentConfig {
            id: Some("seedbox-2".into()),
            url: format!("http://{a2}"),
            username: String::new(),
            password: SecretString::new(""),
            default_category: None,
            read_only: false,
            allowed_write_categories: Vec::new(),
            audit_concurrency: 2,
        })
        .unwrap();

        router.register_backend(Arc::new(qb1)).await;
        router.register_backend(Arc::new(qb2)).await;

        let all = router.list_transfers().await.unwrap();
        assert_eq!(all.len(), 2);

        router
            .control_transfer(
                "2222222222222222222222222222222222222222",
                TransferAction::Pause,
                DeletePolicy::SafeHardlink,
            )
            .await
            .unwrap();
        assert_eq!(paused_two.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn qbittorrent_reannounce_hits_endpoint_and_respects_read_only() {
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_c = Arc::clone(&hits);
        let app = Router::new().route(
            "/api/v2/torrents/reannounce",
            post(move || {
                let c = Arc::clone(&hits_c);
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    "Ok."
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let ro = QbittorrentBackend::new(QbittorrentConfig {
            id: None,
            url: format!("http://{addr}"),
            username: String::new(),
            password: SecretString::new(""),
            default_category: None,
            read_only: true,
            allowed_write_categories: Vec::new(),
            audit_concurrency: 2,
        })
        .unwrap();
        assert!(matches!(
            ro.reannounce_transfer("deadbeef").await,
            Err(MonarrError::Policy(_))
        ));
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        let rw = QbittorrentBackend::new(QbittorrentConfig {
            id: None,
            url: format!("http://{addr}"),
            username: String::new(),
            password: SecretString::new(""),
            default_category: None,
            read_only: false,
            allowed_write_categories: Vec::new(),
            audit_concurrency: 2,
        })
        .unwrap();
        rw.reannounce_transfer("deadbeef").await.unwrap();
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn reannounce_tracker_enforces_backoff_and_max_attempts() {
        let mut tracker = ReannounceTracker::default();
        let t0 = Utc::now();
        assert!(tracker.should_attempt("h1", t0, 300, t0));
        tracker.record_attempt("h1", t0);

        // Immediately within 5s backoff -> false.
        assert!(!tracker.should_attempt("h1", t0, 300, t0 + chrono::Duration::seconds(2)));
        // At +5s -> true.
        let t1 = t0 + chrono::Duration::seconds(5);
        assert!(tracker.should_attempt("h1", t0, 300, t1));
        tracker.record_attempt("h1", t1);

        // Exhaust remaining attempts (up to MAX_ATTEMPTS = 5).
        let mut cur = t1;
        for step in [15i64, 30, 60] {
            cur += chrono::Duration::seconds(step);
            assert!(tracker.should_attempt("h1", t0, 300, cur));
            tracker.record_attempt("h1", cur);
        }
        // 6th attempt -> capped at MAX_ATTEMPTS.
        assert!(!tracker.should_attempt("h1", t0, 300, cur + chrono::Duration::seconds(130)));
        // Past grace window -> false.
        assert!(!tracker.should_attempt("h2", t0, 300, t0 + chrono::Duration::seconds(301)));
    }

    fn build_valid_torrent(announce: &str, name: &str, payload: &[u8]) -> (Vec<u8>, String) {
        use monarr_metainfo::bencode::BencodeValue;
        use sha1::{Digest, Sha1};

        let piece_hash = Sha1::digest(payload);
        let mut info = BTreeMap::new();
        info.insert(
            b"name".to_vec(),
            BencodeValue::Bytes(name.as_bytes().to_vec()),
        );
        info.insert(b"length".to_vec(), BencodeValue::Int(payload.len() as i64));
        info.insert(b"piece length".to_vec(), BencodeValue::Int(16384));
        info.insert(b"pieces".to_vec(), BencodeValue::Bytes(piece_hash.to_vec()));
        info.insert(b"private".to_vec(), BencodeValue::Int(1));
        let mut root = BTreeMap::new();
        root.insert(
            b"announce".to_vec(),
            BencodeValue::Bytes(announce.as_bytes().to_vec()),
        );
        root.insert(b"info".to_vec(), BencodeValue::Dict(info));
        let raw = BencodeValue::Dict(root).encode();
        let meta = TorrentMetainfo::from_bytes(&raw).unwrap();
        (raw, meta.info_hash_v1_hex)
    }

    #[tokio::test]
    async fn qbittorrent_delta_sync_patches_state_and_emits_only_live_completions() {
        use axum::extract::Query;
        let app = Router::new().route(
            "/api/v2/sync/maindata",
            get(|Query(q): Query<HashMap<String, String>>| async move {
                let rid: i64 = q.get("rid").and_then(|s| s.parse().ok()).unwrap_or(0);
                if rid == 0 {
                    Json(serde_json::json!({
                        "rid": 1,
                        "full_update": true,
                        "torrents": {
                            "aaaa1111bbbb2222cccc3333dddd4444eeee5555": {
                                "name": "Already.Done.2024",
                                "state": "uploading",
                                "progress": 1.0,
                                "size": 1000,
                                "downloaded": 1000,
                                "uploaded": 500,
                                "save_path": "/dl",
                                "tracker": "https://passthepopcorn.me/announce"
                            },
                            "1111222233334444555566667777888899990000": {
                                "name": "In.Flight.Show.S01E01",
                                "state": "downloading",
                                "progress": 0.5,
                                "size": 2000,
                                "downloaded": 1000,
                                "uploaded": 0,
                                "save_path": "/dl/tv",
                                "tracker": "https://broadcasthe.net/announce"
                            },
                            "9999999999999999999999999999999999999999": {
                                "name": "Will.Be.Removed",
                                "state": "pausedDL",
                                "progress": 0.1,
                                "size": 500,
                                "save_path": "/dl"
                            }
                        },
                        "server_state": {
                            "dl_rate_limit": 1048576,
                            "up_rate_limit": 2097152,
                            "use_alt_speed_limits": false,
                            "dl_info_speed": 50000,
                            "up_info_speed": 10000
                        }
                    }))
                } else if rid == 1 {
                    Json(serde_json::json!({
                        "rid": 2,
                        "full_update": false,
                        "torrents": {
                            "1111222233334444555566667777888899990000": {
                                "state": "uploading",
                                "progress": 1.0,
                                "downloaded": 2000,
                                "content_path": "/dl/tv/In.Flight.Show.S01E01.mkv"
                            }
                        },
                        "torrents_removed": ["9999999999999999999999999999999999999999"]
                    }))
                } else {
                    Json(serde_json::json!({
                        "rid": 3,
                        "full_update": false,
                        "torrents": {
                            "1111222233334444555566667777888899990000": {
                                "uploaded": 3000
                            }
                        }
                    }))
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = QbittorrentBackend::new(QbittorrentConfig {
            id: None,
            url: format!("http://{addr}"),
            username: String::new(),
            password: SecretString::new(""),
            default_category: None,
            read_only: false,
            allowed_write_categories: Vec::new(),
            audit_concurrency: 2,
        })
        .unwrap();

        // Initial full_update must NOT fire spurious TransferCompleted for already-complete torrent.
        let c0 = client.poll_delta_completions().await.unwrap();
        assert!(c0.is_empty());

        // Second poll transitions 0.5 -> 1.0 and removes the 3rd torrent.
        let c1 = client.poll_delta_completions().await.unwrap();
        assert_eq!(c1.len(), 1);
        assert_eq!(c1[0].info_hash, "1111222233334444555566667777888899990000");
        assert_eq!(
            c1[0].save_path,
            PathBuf::from("/dl/tv/In.Flight.Show.S01E01.mkv")
        );

        let cached = client.list_transfers().await.unwrap();
        assert_eq!(cached.len(), 2);
        let merged = cached
            .iter()
            .find(|t| t.info_hash == "1111222233334444555566667777888899990000")
            .unwrap();
        assert_eq!(merged.name, "In.Flight.Show.S01E01");
        assert_eq!(merged.state, TransferState::Seeding);

        // Third poll deduplicates completion.
        let c2 = client.poll_delta_completions().await.unwrap();
        assert!(c2.is_empty());
    }

    #[tokio::test]
    async fn qbittorrent_deep_control_and_v5_stop_start_fallback() {
        use axum::body::Bytes;
        use std::sync::Mutex;

        let calls = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let calls_c = Arc::clone(&calls);
        let (raw_torrent, hash) = build_valid_torrent(
            "https://passthepopcorn.me/announce",
            "Test.Movie.mkv",
            b"hello qbit payload",
        );
        let raw_c = raw_torrent.clone();
        let hash_c = hash.clone();

        let app = Router::new()
            .route(
                "/api/v2/torrents/export",
                get(move || {
                    let b = raw_c.clone();
                    async move { b }
                }),
            )
            .route(
                "/api/v2/torrents/info",
                get(move || {
                    let h = hash_c.clone();
                    async move {
                        Json(serde_json::json!([{
                            "hash": h,
                            "name": "Test.Movie.mkv",
                            "state": "uploading",
                            "save_path": "/downloads",
                            "size": 18,
                            "downloaded": 18,
                            "uploaded": 36,
                            "progress": 1.0,
                            "ratio": 2.0,
                            "seeding_time": 1200,
                            "tracker": "https://passthepopcorn.me/announce",
                            "dl_limit": 0,
                            "up_limit": 500000,
                            "ratio_limit": 2.5,
                            "seeding_time_limit": 10080,
                            "inactive_seeding_time_limit": -1,
                            "force_start": false,
                            "seq_dl": false,
                            "f_l_piece_prio": true,
                            "super_seeding": false,
                            "auto_tmm": true
                        }]))
                    }
                }),
            )
            .route(
                "/api/v2/torrents/properties",
                get(|| async {
                    Json(serde_json::json!({
                        "dl_limit": 0,
                        "up_limit": 500000,
                        "share_ratio": 2.0,
                        "seeding_time": 1200
                    }))
                }),
            )
            .route(
                "/api/v2/torrents/trackers",
                get(|| async {
                    Json(serde_json::json!([{
                        "url": "https://passthepopcorn.me/announce",
                        "status": 2,
                        "tier": 0,
                        "num_peers": 10,
                        "num_seeds": 8,
                        "num_leeches": 2,
                        "msg": "Working"
                    }]))
                }),
            )
            .route(
                "/api/v2/sync/torrentPeers",
                get(|| async {
                    Json(serde_json::json!({
                        "peers": {
                            "1.2.3.4:51413": {
                                "ip": "1.2.3.4",
                                "port": 51413,
                                "client": "qBittorrent/5.0.0",
                                "progress": 1.0,
                                "dl_speed": 0,
                                "up_speed": 12000,
                                "downloaded": 0,
                                "uploaded": 18,
                                "flags": "U",
                                "connection": "BT"
                            }
                        }
                    }))
                }),
            )
            .route(
                "/api/v2/torrents/files",
                get(|| async {
                    Json(serde_json::json!([{
                        "name": "Test.Movie.mkv",
                        "size": 18,
                        "progress": 1.0
                    }]))
                }),
            )
            .route(
                "/api/v2/transfer/downloadLimit",
                get(|| async { "1000000" }),
            )
            .route("/api/v2/transfer/uploadLimit", get(|| async { "2000000" }))
            .route("/api/v2/transfer/speedLimitsMode", get(|| async { "0" }))
            .route(
                "/api/v2/torrents/pause",
                post(|| async { StatusCode::NOT_FOUND }),
            )
            .route(
                "/api/v2/torrents/resume",
                post(|| async { StatusCode::NOT_FOUND }),
            )
            .fallback(move |uri: axum::http::Uri, body: Bytes| {
                let c = Arc::clone(&calls_c);
                async move {
                    let b = String::from_utf8_lossy(&body).to_string();
                    c.lock().unwrap().push((uri.path().to_string(), b));
                    "Ok."
                }
            });

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = QbittorrentBackend::new(QbittorrentConfig {
            id: None,
            url: format!("http://{addr}"),
            username: String::new(),
            password: SecretString::new(""),
            default_category: None,
            read_only: false,
            allowed_write_categories: Vec::new(),
            audit_concurrency: 2,
        })
        .unwrap();

        assert_eq!(client.export_torrent(&hash).await.unwrap(), raw_torrent);
        let detail = client.inspect_transfer(&hash).await.unwrap();
        assert_eq!(detail.peers.len(), 1);
        assert_eq!(detail.trackers.len(), 1);
        assert_eq!(detail.upload_limit_bps, 500000);
        assert!(detail.first_last_piece_prio);

        // v5 /stop and /start 404 fallback
        client
            .control_transfer(&hash, TransferAction::Pause, DeletePolicy::TorrentOnly)
            .await
            .unwrap();
        client
            .control_transfer(&hash, TransferAction::Resume, DeletePolicy::TorrentOnly)
            .await
            .unwrap();

        // Deep tune (sequential_download false -> true triggers toggle; first_last_piece_prio true -> true does NOT!)
        client
            .tune_transfer(
                &hash,
                &TransferTuningPatch {
                    category: Some("movies".into()),
                    add_tags: vec!["ptp".into()],
                    upload_limit_bps: Some(750000),
                    ratio_limit: Some(3.0),
                    sequential_download: Some(true),
                    first_last_piece_prio: Some(true),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        client
            .set_location(&hash, Path::new("/data/new"))
            .await
            .unwrap();
        client
            .set_file_priority(&hash, &[0, 1], TransferFilePriority::High)
            .await
            .unwrap();
        client
            .edit_trackers(
                &hash,
                &["https://backup.tracker/announce".into()],
                &[],
                None,
            )
            .await
            .unwrap();
        client.ban_peers(&["1.2.3.4:51413".into()]).await.unwrap();
        let limits = client
            .set_global_limits(Some(5_000_000), None, Some(true))
            .await
            .unwrap();
        assert_eq!(limits.download_limit_bps, 1_000_000);

        let recorded = calls.lock().unwrap().clone();
        let paths: Vec<&str> = recorded.iter().map(|(p, _)| p.as_str()).collect();
        assert!(paths.contains(&"/api/v2/torrents/stop"));
        assert!(paths.contains(&"/api/v2/torrents/start"));
        assert!(paths.contains(&"/api/v2/torrents/setCategory"));
        assert!(paths.contains(&"/api/v2/torrents/addTags"));
        assert!(paths.contains(&"/api/v2/torrents/setUploadLimit"));
        assert!(paths.contains(&"/api/v2/torrents/setShareLimits"));
        assert!(paths.contains(&"/api/v2/torrents/toggleSequentialDownload"));
        assert!(!paths.contains(&"/api/v2/torrents/toggleFirstLastPiecePrio"));
        assert!(paths.contains(&"/api/v2/torrents/setLocation"));
        assert!(paths.contains(&"/api/v2/torrents/filePrio"));
        assert!(paths.contains(&"/api/v2/torrents/addTrackers"));
        assert!(paths.contains(&"/api/v2/transfer/banPeers"));
        assert!(paths.contains(&"/api/v2/transfer/setDownloadLimit"));
        assert!(paths.contains(&"/api/v2/transfer/toggleSpeedLimitsMode"));

        // Verify read_only refuses mutations with 0 HTTP hits
        let ro = QbittorrentBackend::new(QbittorrentConfig {
            id: None,
            url: format!("http://{addr}"),
            username: String::new(),
            password: SecretString::new(""),
            default_category: None,
            read_only: true,
            allowed_write_categories: Vec::new(),
            audit_concurrency: 2,
        })
        .unwrap();
        let before = calls.lock().unwrap().len();
        assert!(matches!(
            ro.tune_transfer(&hash, &TransferTuningPatch::default())
                .await,
            Err(MonarrError::Policy(_))
        ));
        assert!(matches!(
            ro.ban_peers(&["1.2.3.4:51413".into()]).await,
            Err(MonarrError::Policy(_))
        ));
        assert_eq!(calls.lock().unwrap().len(), before);
    }

    #[tokio::test]
    async fn router_fails_closed_when_explicit_private_tracker_backend_missing() {
        use monarr_bt::NativeBtEngine;
        use monarr_core::config::BtNativeConfig;
        use monarr_db::Database;
        use monarr_storage::StorageEngine;
        use tempfile::tempdir;

        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let native = NativeBtEngine::new(
            BtNativeConfig {
                download_dir: dir.path().join("dl"),
                resume_dir: dir.path().join("resume"),
                ..Default::default()
            },
            db,
            storage,
            EventBus::default(),
        )
        .unwrap();

        let mut routes = BTreeMap::new();
        routes.insert(
            "passthepopcorn.me".to_string(),
            TransferBackendKind::Qbittorrent,
        );
        let router = TransferRouter::new(ExternalClientsConfig {
            default_backend: TransferBackendKind::NativeBt,
            tracker_routes: routes,
            ..Default::default()
        });
        router.register_backend(Arc::new(native)).await;

        let (raw, _) = build_valid_torrent(
            "https://passthepopcorn.me/announce",
            "Private.Movie.mkv",
            b"private data",
        );
        let err = router
            .add_transfer(AddTransferRequest {
                source: TransferSource::TorrentBytes(raw),
                save_path: None,
                category: None,
                tags: vec![],
                paused: true,
                skip_hash_check: false,
                preferred_backend: None,
                tracker_hint: None,
                auto_tmm: None,
                content_layout: None,
                preferred_backend_name: None,
                initial_file_priorities: None,
                ratio_limit: None,
                seeding_time_limit_mins: None,
            })
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)));
    }

    #[tokio::test]
    async fn lossless_migration_qbit_to_native_and_rollback() {
        use monarr_bt::NativeBtEngine;
        use monarr_core::config::BtNativeConfig;
        use monarr_db::Database;
        use monarr_storage::StorageEngine;
        use std::sync::Mutex;
        use tempfile::tempdir;

        let dir = tempdir().unwrap();
        let save_dir = dir.path().join("movies");
        std::fs::create_dir_all(&save_dir).unwrap();
        let payload = b"lossless private tracker movie payload";
        std::fs::write(save_dir.join("Lossless.Movie.mkv"), payload).unwrap();

        let tracker_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tracker_addr = tracker_listener.local_addr().unwrap();
        tokio::spawn(async move {
            let app = Router::new().route("/announce", get(|| async { "d8:intervali1800ee" }));
            let _ = axum::serve(tracker_listener, app).await;
        });

        let announce_url = format!("http://{tracker_addr}/announce");
        let (raw_torrent, hash) = build_valid_torrent(&announce_url, "Lossless.Movie.mkv", payload);

        let paused_count = Arc::new(AtomicUsize::new(0));
        let resumed_count = Arc::new(AtomicUsize::new(0));
        let deleted_torrent_only = Arc::new(AtomicUsize::new(0));
        let added_back = Arc::new(AtomicUsize::new(0));
        let actions_log = Arc::new(Mutex::new(Vec::<String>::new()));

        let paused_c = Arc::clone(&paused_count);
        let resumed_c = Arc::clone(&resumed_count);
        let del_c = Arc::clone(&deleted_torrent_only);
        let add_c = Arc::clone(&added_back);
        let log_c = Arc::clone(&actions_log);
        let raw_c = raw_torrent.clone();
        let hash_c = hash.clone();
        let save_s = save_dir.to_string_lossy().to_string();
        let host_domain = "127.0.0.1".to_string();

        let del_info_c = Arc::clone(&deleted_torrent_only);
        let add_info_c = Arc::clone(&added_back);
        let qbit_app = Router::new()
            .route(
                "/api/v2/torrents/info",
                get(move || {
                    let h = hash_c.clone();
                    let sp = save_s.clone();
                    let ann = announce_url.clone();
                    let del = Arc::clone(&del_info_c);
                    let add = Arc::clone(&add_info_c);
                    async move {
                        if del.load(Ordering::SeqCst) > add.load(Ordering::SeqCst) {
                            return Json(serde_json::json!([]));
                        }
                        Json(serde_json::json!([{
                            "hash": h,
                            "name": "Lossless.Movie.mkv",
                            "state": "uploading",
                            "category": "movies",
                            "tags": "ptp",
                            "save_path": sp,
                            "size": 38,
                            "downloaded": 38,
                            "uploaded": 152,
                            "progress": 1.0,
                            "ratio": 4.0,
                            "seeding_time": 7200,
                            "added_on": 1700000000,
                            "completion_on": 1700000100,
                            "tracker": ann
                        }]))
                    }
                }),
            )
            .route(
                "/api/v2/torrents/export",
                get(move || {
                    let b = raw_c.clone();
                    async move { b }
                }),
            )
            .route(
                "/api/v2/torrents/pause",
                post(move || {
                    let c = Arc::clone(&paused_c);
                    let l = Arc::clone(&log_c);
                    async move {
                        c.fetch_add(1, Ordering::SeqCst);
                        l.lock().unwrap().push("pause".into());
                        "Ok."
                    }
                }),
            )
            .route(
                "/api/v2/torrents/resume",
                post(move || {
                    let c = Arc::clone(&resumed_c);
                    async move {
                        c.fetch_add(1, Ordering::SeqCst);
                        "Ok."
                    }
                }),
            )
            .route(
                "/api/v2/torrents/delete",
                post(
                    move |axum::extract::Form(form): axum::extract::Form<
                        HashMap<String, String>,
                    >| {
                        let c = Arc::clone(&del_c);
                        async move {
                            assert_eq!(form.get("deleteFiles").map(String::as_str), Some("false"));
                            c.fetch_add(1, Ordering::SeqCst);
                            "Ok."
                        }
                    },
                ),
            )
            .route(
                "/api/v2/torrents/add",
                post(move || {
                    let c = Arc::clone(&add_c);
                    async move {
                        c.fetch_add(1, Ordering::SeqCst);
                        "Ok."
                    }
                }),
            );

        let qbit_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let qbit_addr = qbit_listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(qbit_listener, qbit_app).await;
        });

        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let native = NativeBtEngine::new(
            BtNativeConfig {
                download_dir: dir.path().join("native-dl"),
                resume_dir: dir.path().join("native-resume"),
                ..Default::default()
            },
            db,
            storage,
            EventBus::default(),
        )
        .unwrap();
        let qb = QbittorrentBackend::new(QbittorrentConfig {
            id: None,
            url: format!("http://{qbit_addr}"),
            username: String::new(),
            password: SecretString::new(""),
            default_category: None,
            read_only: false,
            allowed_write_categories: Vec::new(),
            audit_concurrency: 2,
        })
        .unwrap();

        let mut routes = BTreeMap::new();
        routes.insert(host_domain.clone(), TransferBackendKind::Qbittorrent);
        let router = TransferRouter::new(ExternalClientsConfig {
            default_backend: TransferBackendKind::NativeBt,
            tracker_routes: routes,
            ..Default::default()
        });
        router.register_backend(Arc::new(qb)).await;
        router.register_backend(Arc::new(native.clone())).await;

        // 1. Dry run plans cleanly without mutating source or target.
        let dry_report = router
            .migrate_transfers(&TransferMigrationRequest {
                source_backend: TransferBackendKind::Qbittorrent,
                target_backend: TransferBackendKind::NativeBt,
                tracker_filter: None,
                info_hashes: vec![hash.clone()],
                dry_run: true,
                remove_source: true,
                skip_hash_check: false,
                start_paused: false,
                flip_tracker_route: true,
                settle_ms: 0,
            })
            .await
            .unwrap();
        assert_eq!(dry_report.planned, 1);
        assert_eq!(paused_count.load(Ordering::SeqCst), 0);
        assert!(native.get_transfer(&hash).await.unwrap().is_none());

        // 2. Live cutover: pauses qBit, imports to NativeBt preserving seed stats, deletes torrent-only on qBit, flips route.
        let live_report = router
            .migrate_transfers(&TransferMigrationRequest {
                source_backend: TransferBackendKind::Qbittorrent,
                target_backend: TransferBackendKind::NativeBt,
                tracker_filter: Some(host_domain.clone()),
                info_hashes: vec![hash.clone()],
                dry_run: false,
                remove_source: true,
                skip_hash_check: false,
                start_paused: false,
                flip_tracker_route: true,
                settle_ms: 0,
            })
            .await
            .unwrap();
        assert_eq!(live_report.migrated, 1);
        assert_eq!(live_report.failed, 0);
        assert_eq!(paused_count.load(Ordering::SeqCst), 1);
        assert_eq!(deleted_torrent_only.load(Ordering::SeqCst), 1);
        assert!(save_dir.join("Lossless.Movie.mkv").exists());

        let migrated_info = native.get_transfer(&hash).await.unwrap().unwrap();
        assert_eq!(migrated_info.state, TransferState::Seeding);
        assert_eq!(migrated_info.uploaded_bytes, 152);
        assert_eq!(migrated_info.seed_time_secs, 7200);
        assert_eq!(
            router.routing_snapshot().1.get(&host_domain),
            Some(&TransferBackendKind::NativeBt)
        );

        // 3. Reverse rollback: NativeBt -> Qbittorrent exports stored .torrent and hands back cleanly.
        let rev_report = router
            .migrate_transfers(&TransferMigrationRequest {
                source_backend: TransferBackendKind::NativeBt,
                target_backend: TransferBackendKind::Qbittorrent,
                tracker_filter: None,
                info_hashes: vec![hash.clone()],
                dry_run: false,
                remove_source: false,
                skip_hash_check: true,
                start_paused: false,
                flip_tracker_route: true,
                settle_ms: 0,
            })
            .await
            .unwrap();
        assert_eq!(rev_report.migrated, 1);
        assert_eq!(added_back.load(Ordering::SeqCst), 1);
        assert_eq!(
            native.get_transfer(&hash).await.unwrap().unwrap().state,
            TransferState::Paused
        );

        // 4. Failure rollback test: when target is read_only, source is automatically resumed.
        let ro_qb = QbittorrentBackend::new(QbittorrentConfig {
            id: Some("ro".into()),
            url: format!("http://{qbit_addr}"),
            username: String::new(),
            password: SecretString::new(""),
            default_category: None,
            read_only: true,
            allowed_write_categories: Vec::new(),
            audit_concurrency: 2,
        })
        .unwrap();
        let fail_router = TransferRouter::new(ExternalClientsConfig::default());
        fail_router.register_backend(Arc::new(ro_qb)).await;
        fail_router
            .register_backend(Arc::new(
                QbittorrentBackend::new(QbittorrentConfig {
                    id: Some("src".into()),
                    url: format!("http://{qbit_addr}"),
                    username: String::new(),
                    password: SecretString::new(""),
                    default_category: None,
                    read_only: false,
                    allowed_write_categories: Vec::new(),
                    audit_concurrency: 2,
                })
                .unwrap(),
            ))
            .await;
        // NativeBt (source) -> Qbittorrent (read_only target = first registered Qbittorrent):
        let rb_router = TransferRouter::new(ExternalClientsConfig::default());
        rb_router.register_backend(Arc::new(native.clone())).await;
        rb_router
            .register_backend(Arc::new(
                QbittorrentBackend::new(QbittorrentConfig {
                    id: Some("ro".into()),
                    url: format!("http://{qbit_addr}"),
                    username: String::new(),
                    password: SecretString::new(""),
                    default_category: None,
                    read_only: true,
                    allowed_write_categories: Vec::new(),
                    audit_concurrency: 2,
                })
                .unwrap(),
            ))
            .await;
        native
            .control_transfer(&hash, TransferAction::Resume, DeletePolicy::TorrentOnly)
            .await
            .unwrap();
        let rb_report = rb_router
            .migrate_transfers(&TransferMigrationRequest {
                source_backend: TransferBackendKind::NativeBt,
                target_backend: TransferBackendKind::Qbittorrent,
                tracker_filter: None,
                info_hashes: vec![hash.clone()],
                dry_run: false,
                remove_source: true,
                skip_hash_check: true,
                start_paused: false,
                flip_tracker_route: false,
                settle_ms: 0,
            })
            .await
            .unwrap();
        assert_eq!(rb_report.failed, 1);
        assert!(rb_report.items[0].detail.contains("rolled back"));
        assert_eq!(
            native.get_transfer(&hash).await.unwrap().unwrap().state,
            TransferState::Seeding
        );
    }

    #[tokio::test]
    async fn read_only_allows_only_configured_write_categories() {
        let added = Arc::new(AtomicUsize::new(0));
        let added_srv = Arc::clone(&added);
        let app = Router::new().route(
            "/api/v2/torrents/add",
            post(move || {
                let added_srv = Arc::clone(&added_srv);
                async move {
                    added_srv.fetch_add(1, Ordering::SeqCst);
                    "Ok."
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let qb = QbittorrentBackend::new(QbittorrentConfig {
            id: Some("tv-scoped".into()),
            url: format!("http://{addr}"),
            username: String::new(),
            password: SecretString::new(""),
            default_category: None,
            read_only: true,
            allowed_write_categories: vec!["tv-sonarr".into()],
            audit_concurrency: 2,
        })
        .unwrap();

        // Non-allowlisted category and uncategorized adds are refused fail-closed.
        let err_radarr = qb
            .add_transfer(AddTransferRequest {
                source: TransferSource::Magnet(
                    "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567".into(),
                ),
                save_path: None,
                category: Some("radarr".into()),
                tags: Vec::new(),
                paused: false,
                skip_hash_check: false,
                tracker_hint: None,
                preferred_backend: None,
                auto_tmm: None,
                content_layout: None,
                preferred_backend_name: None,
                initial_file_priorities: None,
                ratio_limit: None,
                seeding_time_limit_mins: None,
            })
            .await
            .unwrap_err();
        assert!(matches!(err_radarr, MonarrError::Policy(_)));

        let err_none = qb
            .add_transfer(AddTransferRequest {
                source: TransferSource::Magnet(
                    "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567".into(),
                ),
                save_path: None,
                category: None,
                tags: Vec::new(),
                paused: false,
                skip_hash_check: false,
                tracker_hint: None,
                preferred_backend: None,
                auto_tmm: None,
                content_layout: None,
                preferred_backend_name: None,
                initial_file_priorities: None,
                ratio_limit: None,
                seeding_time_limit_mins: None,
            })
            .await
            .unwrap_err();
        assert!(matches!(err_none, MonarrError::Policy(_)));

        // Control actions remain strictly refused when read_only = true.
        let err_ctrl = qb
            .control_transfer("abc", TransferAction::Remove, DeletePolicy::TorrentOnly)
            .await
            .unwrap_err();
        assert!(matches!(err_ctrl, MonarrError::Policy(_)));

        // Allowlisted category (`tv-sonarr`) is permitted.
        let info = qb
            .add_transfer(AddTransferRequest {
                source: TransferSource::Magnet(
                    "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567".into(),
                ),
                save_path: None,
                category: Some("tv-sonarr".into()),
                tags: Vec::new(),
                paused: false,
                skip_hash_check: false,
                tracker_hint: None,
                preferred_backend: None,
                auto_tmm: None,
                content_layout: None,
                preferred_backend_name: None,
                initial_file_priorities: None,
                ratio_limit: None,
                seeding_time_limit_mins: None,
            })
            .await
            .unwrap();
        assert_eq!(info.category.as_deref(), Some("tv-sonarr"));
        assert_eq!(added.load(Ordering::SeqCst), 1);
    }

    struct StubBackend {
        kind: TransferBackendKind,
        name: String,
        existing_hash: Option<String>,
        added: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait]
    impl TransferBackend for StubBackend {
        fn kind(&self) -> TransferBackendKind {
            self.kind
        }
        fn name(&self) -> &str {
            &self.name
        }
        async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
            Ok(Vec::new())
        }
        async fn get_transfer(&self, info_hash: &str) -> Result<Option<TransferInfo>> {
            if self
                .existing_hash
                .as_deref()
                .is_some_and(|h| h.eq_ignore_ascii_case(info_hash))
            {
                Ok(Some(TransferInfo {
                    id: info_hash.to_string(),
                    info_hash: info_hash.to_string(),
                    name: "stub".into(),
                    backend: self.kind,
                    state: TransferState::Seeding,
                    is_private: true,
                    tracker_domain: Some("landof.tv".into()),
                    tracker_status: None,
                    category: None,
                    tags: Vec::new(),
                    save_path: PathBuf::from("/downloads"),
                    total_bytes: 100,
                    downloaded_bytes: 100,
                    uploaded_bytes: 0,
                    download_rate_bps: 0,
                    upload_rate_bps: 0,
                    progress: 1.0,
                    ratio: 1.0,
                    seed_time_secs: 60,
                    added_at: Utc::now(),
                    completed_at: None,
                    files: Vec::new(),
                    last_activity_at: None,
                    ratio_limit: None,
                    seeding_time_limit_mins: None,
                    inactive_seeding_time_limit_mins: None,
                    client_state: None,
                }))
            } else {
                Ok(None)
            }
        }
        async fn add_transfer(&self, _req: AddTransferRequest) -> Result<TransferInfo> {
            self.added.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(TransferInfo {
                id: "added".into(),
                info_hash: "0123456789abcdef0123456789abcdef01234567".into(),
                name: "added".into(),
                backend: self.kind,
                state: TransferState::Downloading,
                is_private: true,
                tracker_domain: Some("landof.tv".into()),
                tracker_status: None,
                category: None,
                tags: Vec::new(),
                save_path: PathBuf::from("/downloads"),
                total_bytes: 100,
                downloaded_bytes: 0,
                uploaded_bytes: 0,
                download_rate_bps: 0,
                upload_rate_bps: 0,
                progress: 0.0,
                ratio: 0.0,
                seed_time_secs: 0,
                added_at: Utc::now(),
                completed_at: None,
                files: Vec::new(),
                last_activity_at: None,
                ratio_limit: None,
                seeding_time_limit_mins: None,
                inactive_seeding_time_limit_mins: None,
                client_state: None,
            })
        }
        async fn control_transfer(
            &self,
            _info_hash: &str,
            _action: TransferAction,
            _delete_policy: DeletePolicy,
        ) -> Result<()> {
            Ok(())
        }
        async fn health_check(&self) -> Result<()> {
            Ok(())
        }
    }

    #[test]
    fn btn_external_client_whitelist_enforces_exact_rules() {
        assert!(validate_btn_external_client("qBittorrent", "v4.5.2").is_ok());
        assert!(validate_btn_external_client("qBittorrent", "5.1.0").is_ok());
        assert!(validate_btn_external_client("qBittorrent", "4.5.1").is_err());
        assert!(validate_btn_external_client("qBittorrent", "4.5.0").is_err());
        assert!(validate_btn_external_client("Transmission", "4.0.6").is_ok());
        assert!(validate_btn_external_client("aria2", "1.37.0").is_err());
        assert!(validate_btn_external_client("Tixati", "3.19").is_err());
        assert!(validate_btn_external_client("Transmission-QT", "4.0.5").is_err());
    }

    #[tokio::test]
    async fn router_blocks_btn_on_native_bt_and_cross_client_duplicates() {
        let cfg = ExternalClientsConfig::default();
        let router = TransferRouter::new(cfg);

        // try_set_tracker_route rejects native_bt for strict whitelist domains.
        let err = router
            .try_set_tracker_route("landof.tv".into(), TransferBackendKind::NativeBt)
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)));

        let native_added = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let qbit_added = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let dup_hash = "0123456789abcdef0123456789abcdef01234567";

        router
            .register_backend(Arc::new(StubBackend {
                kind: TransferBackendKind::NativeBt,
                name: "native".into(),
                existing_hash: None,
                added: native_added.clone(),
            }))
            .await;
        router
            .register_backend(Arc::new(StubBackend {
                kind: TransferBackendKind::Qbittorrent,
                name: "qb".into(),
                existing_hash: Some(dup_hash.to_string()),
                added: qbit_added.clone(),
            }))
            .await;

        // Explicit preferred NativeBt for BTN must fail closed.
        let err = router
            .add_transfer(AddTransferRequest {
                source: TransferSource::Magnet(
                    "magnet:?xt=urn:btih:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
                ),
                save_path: None,
                category: None,
                tags: Vec::new(),
                paused: false,
                skip_hash_check: false,
                tracker_hint: Some("landof.tv".into()),
                preferred_backend: Some(TransferBackendKind::NativeBt),
                auto_tmm: None,
                content_layout: None,
                preferred_backend_name: None,
                initial_file_priorities: None,
                ratio_limit: None,
                seeding_time_limit_mins: None,
            })
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)));
        assert_eq!(native_added.load(std::sync::atomic::Ordering::SeqCst), 0);

        // Non-explicit default NativeBt auto-routes BTN to registered qBittorrent backend.
        router
            .add_transfer(AddTransferRequest {
                source: TransferSource::Magnet(
                    "magnet:?xt=urn:btih:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
                ),
                save_path: None,
                category: None,
                tags: Vec::new(),
                paused: false,
                skip_hash_check: false,
                tracker_hint: Some("landof.tv".into()),
                preferred_backend: None,
                auto_tmm: None,
                content_layout: None,
                preferred_backend_name: None,
                initial_file_priorities: None,
                ratio_limit: None,
                seeding_time_limit_mins: None,
            })
            .await
            .unwrap();
        assert_eq!(qbit_added.load(std::sync::atomic::Ordering::SeqCst), 1);

        // Same-IP cross-client duplicate rejection when infohash already exists on any backend.
        let err = router
            .add_transfer(AddTransferRequest {
                source: TransferSource::Magnet(format!("magnet:?xt=urn:btih:{dup_hash}")),
                save_path: None,
                category: None,
                tags: Vec::new(),
                paused: false,
                skip_hash_check: false,
                tracker_hint: Some("landof.tv".into()),
                preferred_backend: None,
                auto_tmm: None,
                content_layout: None,
                preferred_backend_name: None,
                initial_file_priorities: None,
                ratio_limit: None,
                seeding_time_limit_mins: None,
            })
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)));
    }

    #[tokio::test]
    async fn read_only_category_allows_control_and_tune_and_blocks_other_categories() {
        let info_rows = serde_json::json!([
            {
                "hash": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "name": "Allowed.Show.S01E01",
                "state": "stalledUP",
                "category": "tv",
                "progress": 1.0,
                "save_path": "/downloads/tv"
            },
            {
                "hash": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                "name": "Blocked.Movie.2024",
                "state": "stalledUP",
                "category": "movies",
                "progress": 1.0,
                "save_path": "/downloads/movies"
            }
        ]);
        let app = Router::new()
            .route(
                "/api/v2/torrents/info",
                get(move || {
                    let body = info_rows.to_string();
                    async move { body }
                }),
            )
            .route("/api/v2/torrents/pause", post(|| async { "Ok." }))
            .route("/api/v2/torrents/reannounce", post(|| async { "Ok." }))
            .route("/api/v2/torrents/addTags", post(|| async { "Ok." }));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let qb = QbittorrentBackend::new(QbittorrentConfig {
            id: Some("tv-cat".into()),
            url: format!("http://{addr}"),
            username: String::new(),
            password: SecretString::new(""),
            default_category: None,
            read_only: true,
            allowed_write_categories: vec!["tv".into()],
            audit_concurrency: 2,
        })
        .unwrap();

        qb.control_transfer(
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            TransferAction::Pause,
            DeletePolicy::TorrentOnly,
        )
        .await
        .unwrap();
        qb.reannounce_transfer("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
            .await
            .unwrap();
        qb.tune_transfer_impl(
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            &TransferTuningPatch {
                add_tags: vec!["monarr".into()],
                ..Default::default()
            },
        )
        .await
        .unwrap();

        let err = qb
            .control_transfer(
                "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                TransferAction::Pause,
                DeletePolicy::TorrentOnly,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)));
    }

    #[tokio::test]
    async fn ensure_auth_caches_session_and_relogs_on_403() {
        let login_hits = Arc::new(AtomicUsize::new(0));
        let force_403 = Arc::new(AtomicBool::new(false));
        let login_hits_srv = Arc::clone(&login_hits);
        let force_403_srv = Arc::clone(&force_403);
        let app = Router::new()
            .route(
                "/api/v2/auth/login",
                post(move || {
                    let login_hits_srv = Arc::clone(&login_hits_srv);
                    async move {
                        login_hits_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        "Ok."
                    }
                }),
            )
            .route(
                "/api/v2/app/version",
                get(move || {
                    let force_403_srv = Arc::clone(&force_403_srv);
                    async move {
                        if force_403_srv.swap(false, std::sync::atomic::Ordering::SeqCst) {
                            (axum::http::StatusCode::FORBIDDEN, "Forbidden")
                        } else {
                            (axum::http::StatusCode::OK, "v5.0.0")
                        }
                    }
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let qb = QbittorrentBackend::new(QbittorrentConfig {
            id: Some("auth-cache".into()),
            url: format!("http://{addr}"),
            username: "admin".into(),
            password: SecretString::new("pass"),
            default_category: None,
            read_only: false,
            allowed_write_categories: Vec::new(),
            audit_concurrency: 2,
        })
        .unwrap();

        qb.health_check().await.unwrap();
        qb.health_check().await.unwrap();
        assert_eq!(login_hits.load(std::sync::atomic::Ordering::SeqCst), 1);

        force_403.store(true, std::sync::atomic::Ordering::SeqCst);
        qb.health_check().await.unwrap();
        assert_eq!(login_hits.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn qbit_sync_skips_checking_and_moving_states_until_ready() {
        let step = Arc::new(AtomicUsize::new(0));
        let step_srv = Arc::clone(&step);
        let app = Router::new().route(
            "/api/v2/sync/maindata",
            get(move || {
                let n = step_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let body = match n {
                    0 => serde_json::json!({
                        "rid": 1,
                        "full_update": true,
                        "torrents": {
                            "deadbeef01": {
                                "name": "Test.Show.S01E01",
                                "state": "downloading",
                                "progress": 0.5,
                                "save_path": "/downloads/tv"
                            }
                        }
                    }),
                    1 => serde_json::json!({
                        "rid": 2,
                        "torrents": {
                            "deadbeef01": {
                                "state": "checkingDL",
                                "progress": 1.0
                            }
                        }
                    }),
                    _ => serde_json::json!({
                        "rid": 3,
                        "torrents": {
                            "deadbeef01": {
                                "state": "uploading",
                                "progress": 1.0
                            }
                        }
                    }),
                };
                async move { body.to_string() }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let qb = QbittorrentBackend::new(QbittorrentConfig {
            id: Some("sync-state".into()),
            url: format!("http://{addr}"),
            username: String::new(),
            password: SecretString::new(""),
            default_category: None,
            read_only: false,
            allowed_write_categories: Vec::new(),
            audit_concurrency: 2,
        })
        .unwrap();

        let d0 = qb.sync_maindata().await.unwrap();
        assert!(d0.is_empty());
        // checkingDL at 1.0 must NOT emit completion prematurely
        let d1 = qb.sync_maindata().await.unwrap();
        assert!(d1.is_empty());
        // Transition to uploading at 1.0 DOES emit completion
        let d2 = qb.sync_maindata().await.unwrap();
        assert_eq!(d2.len(), 1);
        assert_eq!(d2[0].info_hash, "deadbeef01");
    }

    #[test]
    fn approved_native_trackers_unlock_only_exact_or_subdomain_matches() {
        let router = TransferRouter::new(ExternalClientsConfig::default());

        // Default fail-closed for BTN (landof.tv) & PTP (passthepopcorn.me)
        assert!(router
            .try_set_tracker_route("landof.tv".into(), TransferBackendKind::NativeBt)
            .is_err());
        assert!(router
            .try_set_tracker_route("passthepopcorn.me".into(), TransferBackendKind::NativeBt)
            .is_err());

        // Approving broadcasthe.net must NOT implicitly approve landof.tv announce host
        router.set_approved_native_trackers(vec!["broadcasthe.net".into()]);
        assert!(router
            .try_set_tracker_route("landof.tv".into(), TransferBackendKind::NativeBt)
            .is_err());

        // Approving landof.tv allows exact + subdomain routing while PTP stays blocked
        router.set_approved_native_trackers(vec!["landof.tv".into()]);
        assert!(router
            .try_set_tracker_route("landof.tv".into(), TransferBackendKind::NativeBt)
            .is_ok());
        assert!(router
            .try_set_tracker_route("tracker.landof.tv".into(), TransferBackendKind::NativeBt)
            .is_ok());
        assert!(router
            .try_set_tracker_route("passthepopcorn.me".into(), TransferBackendKind::NativeBt)
            .is_err());
    }

    #[tokio::test]
    async fn router_client_versions_times_out_at_2s_and_uses_5s_cache() {
        struct SlowBackend {
            delay: Duration,
            calls: Arc<AtomicUsize>,
        }

        #[async_trait]
        impl TransferBackend for SlowBackend {
            fn kind(&self) -> TransferBackendKind {
                TransferBackendKind::Qbittorrent
            }
            fn name(&self) -> &str {
                "slow-qbit"
            }
            async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
                Ok(Vec::new())
            }
            async fn get_transfer(&self, _: &str) -> Result<Option<TransferInfo>> {
                Ok(None)
            }
            async fn add_transfer(&self, _: AddTransferRequest) -> Result<TransferInfo> {
                unreachable!()
            }
            async fn control_transfer(
                &self,
                _: &str,
                _: TransferAction,
                _: DeletePolicy,
            ) -> Result<()> {
                Ok(())
            }
            async fn health_check(&self) -> Result<()> {
                Ok(())
            }
            async fn client_version(&self) -> Option<ClientVersionInfo> {
                self.calls.fetch_add(1, AtomicOrdering::SeqCst);
                tokio::time::sleep(self.delay).await;
                Some(ClientVersionInfo {
                    backend: TransferBackendKind::Qbittorrent,
                    client_name: "qBittorrent".into(),
                    app_version: "5.2.3".into(),
                    api_version: None,
                    engine_version: None,
                    read_only: false,
                    reachable: true,
                    error: None,
                })
            }
        }

        let router = TransferRouter::new(ExternalClientsConfig::default());
        let calls = Arc::new(AtomicUsize::new(0));
        router
            .register_backend(Arc::new(SlowBackend {
                delay: Duration::from_secs(4),
                calls: Arc::clone(&calls),
            }))
            .await;

        let t0 = Instant::now();
        let v1 = router.client_versions().await;
        assert!(t0.elapsed() < Duration::from_secs(3), "must not stall 4s");
        assert_eq!(v1.len(), 1);
        assert!(!v1[0].reachable);
        assert_eq!(calls.load(AtomicOrdering::SeqCst), 1);

        // Within 5s TTL, second call hits router version_cache immediately.
        let v2 = router.client_versions().await;
        assert_eq!(v2.len(), 1);
        assert_eq!(calls.load(AtomicOrdering::SeqCst), 1);
    }

    #[tokio::test]
    async fn transfer_router_list_transfers_runs_concurrently() {
        use std::time::{Duration, Instant};

        struct TimedListBackend {
            name: &'static str,
            delay: Duration,
            hash: &'static str,
        }
        #[async_trait]
        impl TransferBackend for TimedListBackend {
            fn kind(&self) -> TransferBackendKind {
                TransferBackendKind::Qbittorrent
            }
            fn name(&self) -> &str {
                self.name
            }
            async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
                tokio::time::sleep(self.delay).await;
                Ok(vec![TransferInfo {
                    id: self.hash.into(),
                    info_hash: self.hash.into(),
                    name: self.name.into(),
                    backend: TransferBackendKind::Qbittorrent,
                    state: TransferState::Seeding,
                    is_private: true,
                    tracker_domain: None,
                    tracker_status: None,
                    category: None,
                    tags: Vec::new(),
                    save_path: PathBuf::from("/downloads"),
                    total_bytes: 100,
                    downloaded_bytes: 100,
                    uploaded_bytes: 0,
                    ratio: 0.0,
                    seed_time_secs: 0,
                    progress: 1.0,
                    download_rate_bps: 0,
                    upload_rate_bps: 0,
                    added_at: Utc::now(),
                    completed_at: None,
                    files: Vec::new(),
                    last_activity_at: None,
                    ratio_limit: None,
                    seeding_time_limit_mins: None,
                    inactive_seeding_time_limit_mins: None,
                    client_state: None,
                }])
            }
            async fn get_transfer(&self, _: &str) -> Result<Option<TransferInfo>> {
                Ok(None)
            }
            async fn add_transfer(&self, _: AddTransferRequest) -> Result<TransferInfo> {
                unreachable!()
            }
            async fn control_transfer(
                &self,
                _: &str,
                _: TransferAction,
                _: DeletePolicy,
            ) -> Result<()> {
                Ok(())
            }
            async fn health_check(&self) -> Result<()> {
                Ok(())
            }
        }

        let router = TransferRouter::new(ExternalClientsConfig::default());
        for (i, h) in ["h1", "h2", "h3", "h4"].into_iter().enumerate() {
            router
                .register_backend(Arc::new(TimedListBackend {
                    name: Box::leak(format!("b{i}").into_boxed_str()),
                    delay: Duration::from_millis(120),
                    hash: h,
                }))
                .await;
        }
        let t0 = Instant::now();
        let items = router.list_transfers().await.unwrap();
        let elapsed = t0.elapsed();
        assert_eq!(items.len(), 4);
        assert!(
            elapsed < Duration::from_millis(320),
            "expected concurrent join_all (~120ms), got {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn qbittorrent_slow_server_trips_cooldown_and_returns_under_50ms() {
        use axum::{routing::get, Json, Router};
        use tokio::net::TcpListener;

        let hang_mode = Arc::new(AtomicBool::new(true));
        let hang_mode_ver = Arc::clone(&hang_mode);
        let hang_mode_list = Arc::clone(&hang_mode);
        let ver_calls = Arc::new(AtomicUsize::new(0));
        let ver_calls_c = Arc::clone(&ver_calls);
        let list_calls = Arc::new(AtomicUsize::new(0));
        let list_calls_c = Arc::clone(&list_calls);

        let app = Router::new()
            .route(
                "/api/v2/app/version",
                get(move || {
                    let hang = Arc::clone(&hang_mode_ver);
                    let calls = Arc::clone(&ver_calls_c);
                    async move {
                        calls.fetch_add(1, AtomicOrdering::SeqCst);
                        if hang.load(AtomicOrdering::SeqCst) {
                            tokio::time::sleep(Duration::from_secs(4)).await;
                        }
                        "v5.2.3"
                    }
                }),
            )
            .route("/api/v2/app/webapiVersion", get(|| async { "2.15.1" }))
            .route(
                "/api/v2/app/buildInfo",
                get(|| async { Json(serde_json::json!({ "libtorrent": "2.0.14.0" })) }),
            )
            .route(
                "/api/v2/torrents/info",
                get(move || {
                    let hang = Arc::clone(&hang_mode_list);
                    let calls = Arc::clone(&list_calls_c);
                    async move {
                        calls.fetch_add(1, AtomicOrdering::SeqCst);
                        if hang.load(AtomicOrdering::SeqCst) {
                            tokio::time::sleep(Duration::from_secs(4)).await;
                        }
                        Json(serde_json::json!([{
                            "hash": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                            "name": "SlowServer.Snapshot",
                            "state": "stalledUP",
                            "save_path": "/downloads",
                            "size": 100,
                            "downloaded": 100,
                            "uploaded": 0,
                            "progress": 1.0,
                            "ratio": 0.0,
                            "seeding_time": 10
                        }]))
                    }
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = QbittorrentBackend::new(QbittorrentConfig {
            id: Some("slow-8085".into()),
            url: format!("http://{addr}"),
            username: String::new(),
            password: SecretString::new(""),
            default_category: None,
            read_only: false,
            allowed_write_categories: Vec::new(),
            audit_concurrency: 2,
        })
        .unwrap();

        // 1) Cold miss on hanging client_version bounds < 1s and caches unreachable state + cooldown.
        let t0 = Instant::now();
        let v1 = client.client_version().await.unwrap();
        assert!(!v1.reachable);
        assert!(
            t0.elapsed() < Duration::from_millis(1200),
            "expected < 1200ms cold miss, got {:?}",
            t0.elapsed()
        );
        assert_eq!(ver_calls.load(AtomicOrdering::SeqCst), 1);

        // Second client_version within cooldown returns immediately (< 50ms) without hitting server.
        let t1 = Instant::now();
        let v2 = client.client_version().await.unwrap();
        assert!(!v2.reachable);
        assert!(
            t1.elapsed() < Duration::from_millis(50),
            "expected < 50ms during cooldown, got {:?}",
            t1.elapsed()
        );
        assert_eq!(ver_calls.load(AtomicOrdering::SeqCst), 1);

        // 2) Cold miss on hanging list_transfers bounds < 1s and trips exponential cooldown.
        let t2 = Instant::now();
        let err = client.list_transfers().await.unwrap_err();
        assert!(err.to_string().contains("timed out") || !err.to_string().is_empty());
        assert!(
            t2.elapsed() < Duration::from_millis(1200),
            "expected < 1200ms cold miss, got {:?}",
            t2.elapsed()
        );
        assert_eq!(list_calls.load(AtomicOrdering::SeqCst), 1);

        // Second list_transfers within cooldown returns immediately (< 50ms).
        let t3 = Instant::now();
        let list_during_cd = client.list_transfers().await.unwrap();
        assert!(list_during_cd.is_empty());
        assert!(
            t3.elapsed() < Duration::from_millis(50),
            "expected < 50ms during cooldown, got {:?}",
            t3.elapsed()
        );
        assert_eq!(list_calls.load(AtomicOrdering::SeqCst), 1);

        // Expired cooldown with no prior snapshot triggers background refresh and returns immediately (< 50ms).
        *client.transfer_refresh_cooldown.write().await =
            Some(Instant::now() - Duration::from_secs(20));
        let t_exp = Instant::now();
        let list_after_exp = client.list_transfers().await.unwrap();
        assert!(list_after_exp.is_empty());
        assert!(
            t_exp.elapsed() < Duration::from_millis(50),
            "expected non-blocking background refresh on expired cooldown, got {:?}",
            t_exp.elapsed()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(qbit_backoff_cooldown(1), Duration::from_secs(15));
        assert_eq!(qbit_backoff_cooldown(2), Duration::from_secs(30));
        assert_eq!(qbit_backoff_cooldown(3), Duration::from_secs(60));
        assert_eq!(qbit_backoff_cooldown(4), Duration::from_secs(120));

        // 3) Warm SWR: clear cooldown, let one fetch succeed, then re-enable hang and confirm stale return < 50ms.
        hang_mode.store(false, AtomicOrdering::SeqCst);
        *client.transfer_refresh_cooldown.write().await = None;
        let ok_list = client.list_transfers().await.unwrap();
        assert_eq!(ok_list.len(), 1);
        assert_eq!(ok_list[0].name, "SlowServer.Snapshot");

        hang_mode.store(true, AtomicOrdering::SeqCst);
        // Simulate stale cached_transfers (sync_state untouched -> cached_transfers is None) while last_known_transfers is populated.
        let t4 = Instant::now();
        let swr_list = client.list_transfers().await.unwrap();
        assert_eq!(swr_list.len(), 1);
        assert_eq!(swr_list[0].name, "SlowServer.Snapshot");
        assert!(
            t4.elapsed() < Duration::from_millis(50),
            "expected < 50ms SWR return, got {:?}",
            t4.elapsed()
        );
    }

    fn make_qbit_test_torrent(announce: &str) -> Vec<u8> {
        let piece_hash = [0x11u8; 20];
        let mut info = Vec::new();
        info.extend_from_slice(
            b"d6:lengthi16384e4:name8:test.bin12:piece lengthi16384e6:pieces20:",
        );
        info.extend_from_slice(&piece_hash);
        info.push(b'e');
        let mut root = Vec::new();
        root.extend_from_slice(format!("d8:announce{}:{announce}", announce.len()).as_bytes());
        root.extend_from_slice(b"4:info");
        root.extend_from_slice(&info);
        root.push(b'e');
        root
    }

    #[tokio::test]
    async fn qbit_v5_add_transfer_sends_stopped_paused_auto_tmm_layout_and_disable_limits() {
        let recorded_body = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let rec_add = Arc::clone(&recorded_body);
        let rec_prefs = Arc::clone(&recorded_body);

        let app = Router::new()
            .route("/api/v2/torrents/info", get(|| async { "[]" }))
            .route(
                "/api/v2/torrents/add",
                post(move |body: axum::body::Bytes| {
                    let rec = Arc::clone(&rec_add);
                    async move {
                        rec.lock()
                            .unwrap()
                            .push(String::from_utf8_lossy(&body).into_owned());
                        "Ok."
                    }
                }),
            )
            .route(
                "/api/v2/app/setPreferences",
                post(
                    move |axum::extract::Form(form): axum::extract::Form<
                        HashMap<String, String>,
                    >| {
                        let rec = Arc::clone(&rec_prefs);
                        async move {
                            if let Some(j) = form.get("json") {
                                rec.lock().unwrap().push(j.clone());
                            }
                            "Ok."
                        }
                    },
                ),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = QbittorrentBackend::new(QbittorrentConfig {
            id: Some("qbit-instance-a".into()),
            url: format!("http://{addr}"),
            username: String::new(),
            password: SecretString::new(""),
            default_category: None,
            read_only: false,
            allowed_write_categories: Vec::new(),
            audit_concurrency: 2,
        })
        .unwrap();

        let torrent = make_qbit_test_torrent("https://example.invalid/announce");
        let added = client
            .add_transfer(AddTransferRequest {
                source: TransferSource::TorrentBytes(torrent),
                save_path: Some(PathBuf::from("/downloads/movies")),
                category: Some("movies".into()),
                tags: vec!["cross-seed".into()],
                paused: true,
                skip_hash_check: true,
                preferred_backend: None,
                tracker_hint: None,
                auto_tmm: Some(false),
                content_layout: Some(monarr_core::TransferContentLayout::NoSubfolder),
                preferred_backend_name: None,
                initial_file_priorities: None,
                ratio_limit: Some(-1.0),
                seeding_time_limit_mins: Some(4320),
            })
            .await
            .unwrap();
        assert_eq!(added.state, TransferState::Paused);
        assert_eq!(added.ratio_limit, Some(-1.0));
        assert_eq!(added.seeding_time_limit_mins, Some(4320));

        client.disable_default_share_limits().await.unwrap();

        let calls = recorded_body.lock().unwrap().clone();
        let add_raw = &calls[0];
        assert!(add_raw.contains("name=\"paused\""));
        assert!(add_raw.contains("name=\"stopped\""));
        assert!(add_raw.contains("name=\"autoTMM\""));
        assert!(add_raw.contains("name=\"contentLayout\""));
        assert!(add_raw.contains("NoSubfolder"));
        assert!(add_raw.contains("name=\"ratioLimit\""));
        assert!(add_raw.contains("name=\"seedingTimeLimit\""));
        let prefs_val = &calls[1];
        assert!(prefs_val.contains("\"max_ratio_enabled\":false"));
        assert!(prefs_val.contains("\"max_seeding_time_enabled\":false"));
        assert!(prefs_val.contains("\"max_inactive_seeding_time_enabled\":false"));
    }

    #[test]
    fn to_transfer_info_hydrates_share_limits_and_preserves_unlimited_sentinel() {
        let raw = QbitTorrentJson {
            hash: "DeadBeef".repeat(5),
            name: "Movie".into(),
            state: "stalledUP".into(),
            category: "tv".into(),
            tags: "hd, x265".into(),
            save_path: "/data/tv".into(),
            content_path: "/data/tv/Movie".into(),
            size: 1000,
            downloaded: 1000,
            uploaded: 2000,
            dlspeed: 0,
            upspeed: 0,
            progress: 1.0,
            ratio: 2.0,
            seeding_time: 600,
            added_on: 1_700_000_000,
            completion_on: 1_700_000_100,
            tracker: "https://tracker.invalid/announce".into(),
            is_private: Some(true),
            last_activity: 1_700_000_500,
            ratio_limit: Some(-1.0),
            seeding_time_limit: Some(10080),
            inactive_seeding_time_limit: Some(-2),
            infohash_v2: Some("ff".repeat(32)),
        };
        let info = QbittorrentBackend::to_transfer_info(raw);
        assert_eq!(info.client_state.as_deref(), Some("stalledUP"));
        assert_eq!(info.ratio_limit, Some(-1.0));
        assert_eq!(info.seeding_time_limit_mins, Some(10080));
        assert_eq!(info.inactive_seeding_time_limit_mins, None);
        assert!(info.last_activity_at.is_some());
    }

    #[tokio::test]
    async fn router_honors_preferred_backend_name_for_multi_instance_qbit() {
        let app_a = Router::new()
            .route("/api/v2/torrents/info", get(|| async { "[]" }))
            .route("/api/v2/torrents/add", post(|| async { "Ok." }));
        let app_b = Router::new()
            .route("/api/v2/torrents/info", get(|| async { "[]" }))
            .route("/api/v2/torrents/add", post(|| async { "Ok." }));
        let lis_a = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_a = lis_a.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(lis_a, app_a).await;
        });
        let lis_b = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_b = lis_b.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(lis_b, app_b).await;
        });

        let client_a = Arc::new(
            QbittorrentBackend::new(QbittorrentConfig {
                id: Some("qbit-movies".into()),
                url: format!("http://{addr_a}"),
                username: String::new(),
                password: SecretString::new(""),
                default_category: None,
                read_only: false,
                allowed_write_categories: Vec::new(),
                audit_concurrency: 2,
            })
            .unwrap(),
        );
        let client_b = Arc::new(
            QbittorrentBackend::new(QbittorrentConfig {
                id: Some("qbit-tv".into()),
                url: format!("http://{addr_b}"),
                username: String::new(),
                password: SecretString::new(""),
                default_category: None,
                read_only: false,
                allowed_write_categories: Vec::new(),
                audit_concurrency: 2,
            })
            .unwrap(),
        );

        let router = TransferRouter::new(ExternalClientsConfig {
            default_backend: TransferBackendKind::Qbittorrent,
            ..Default::default()
        });
        router.register_backend(client_a).await;
        router.register_backend(client_b).await;

        let torrent = make_qbit_test_torrent("https://example.invalid/announce");
        let added = router
            .add_transfer(AddTransferRequest {
                source: TransferSource::TorrentBytes(torrent.clone()),
                save_path: Some(PathBuf::from("/downloads/tv")),
                category: Some("tv".into()),
                tags: vec![],
                paused: true,
                skip_hash_check: false,
                preferred_backend: None,
                tracker_hint: None,
                auto_tmm: Some(false),
                content_layout: None,
                preferred_backend_name: Some("qbit-tv".into()),
                initial_file_priorities: None,
                ratio_limit: None,
                seeding_time_limit_mins: None,
            })
            .await
            .unwrap();
        assert_eq!(added.save_path, PathBuf::from("/downloads/tv"));

        // Non-existent preferred_backend_name fails closed.
        let missing_err = router
            .add_transfer(AddTransferRequest {
                source: TransferSource::TorrentBytes(torrent),
                save_path: None,
                category: None,
                tags: vec![],
                paused: true,
                skip_hash_check: false,
                preferred_backend: None,
                tracker_hint: None,
                auto_tmm: None,
                content_layout: None,
                preferred_backend_name: Some("qbit-unknown".into()),
                initial_file_priorities: None,
                ratio_limit: None,
                seeding_time_limit_mins: None,
            })
            .await
            .unwrap_err();
        assert!(matches!(missing_err, MonarrError::Policy(_)));
    }

    #[tokio::test]
    async fn transfer_router_disabled_backend_rejects_explicit_and_never_falls_back_btn_to_native()
    {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        struct CountingBackend {
            kind: TransferBackendKind,
            name: &'static str,
            add_calls: Arc<AtomicUsize>,
            list_calls: Arc<AtomicUsize>,
        }

        #[async_trait]
        impl TransferBackend for CountingBackend {
            fn kind(&self) -> TransferBackendKind {
                self.kind
            }
            fn name(&self) -> &str {
                self.name
            }
            async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
                self.list_calls.fetch_add(1, Ordering::SeqCst);
                Ok(vec![TransferInfo {
                    id: format!("id-{}", self.name),
                    info_hash: format!("hash-{}", self.name),
                    name: format!("item-{}", self.name),
                    backend: self.kind,
                    state: TransferState::Seeding,
                    save_path: PathBuf::from("/tmp"),
                    category: None,
                    tags: vec![],
                    tracker_domain: None,
                    tracker_status: None,
                    is_private: true,
                    total_bytes: 100,
                    downloaded_bytes: 100,
                    uploaded_bytes: 0,
                    download_rate_bps: 0,
                    upload_rate_bps: 0,
                    progress: 1.0,
                    ratio: 0.0,
                    seed_time_secs: 0,
                    added_at: Utc::now(),
                    completed_at: None,
                    files: vec![],
                    last_activity_at: None,
                    ratio_limit: None,
                    seeding_time_limit_mins: None,
                    inactive_seeding_time_limit_mins: None,
                    client_state: None,
                }])
            }
            async fn get_transfer(&self, _info_hash: &str) -> Result<Option<TransferInfo>> {
                Ok(None)
            }
            async fn add_transfer(&self, _req: AddTransferRequest) -> Result<TransferInfo> {
                self.add_calls.fetch_add(1, Ordering::SeqCst);
                Ok(TransferInfo {
                    id: format!("added-id-{}", self.name),
                    info_hash: format!("added-{}", self.name),
                    name: format!("added-{}", self.name),
                    backend: self.kind,
                    state: TransferState::Downloading,
                    save_path: PathBuf::from("/tmp"),
                    category: None,
                    tags: vec![],
                    tracker_domain: None,
                    tracker_status: None,
                    is_private: true,
                    total_bytes: 100,
                    downloaded_bytes: 0,
                    uploaded_bytes: 0,
                    download_rate_bps: 0,
                    upload_rate_bps: 0,
                    progress: 0.0,
                    ratio: 0.0,
                    seed_time_secs: 0,
                    added_at: Utc::now(),
                    completed_at: None,
                    files: vec![],
                    last_activity_at: None,
                    ratio_limit: None,
                    seeding_time_limit_mins: None,
                    inactive_seeding_time_limit_mins: None,
                    client_state: None,
                })
            }
            async fn control_transfer(
                &self,
                _info_hash: &str,
                _action: TransferAction,
                _delete_policy: DeletePolicy,
            ) -> Result<()> {
                Ok(())
            }
            async fn health_check(&self) -> Result<()> {
                Ok(())
            }
        }

        let ext_enabled = Arc::new(AtomicBool::new(false));
        let native_enabled = Arc::new(AtomicBool::new(true));
        let usenet_enabled = Arc::new(AtomicBool::new(false));

        let qbit_adds = Arc::new(AtomicUsize::new(0));
        let qbit_lists = Arc::new(AtomicUsize::new(0));
        let native_adds = Arc::new(AtomicUsize::new(0));
        let native_lists = Arc::new(AtomicUsize::new(0));
        let usenet_adds = Arc::new(AtomicUsize::new(0));
        let usenet_lists = Arc::new(AtomicUsize::new(0));

        let qbit_backend = Arc::new(CountingBackend {
            kind: TransferBackendKind::Qbittorrent,
            name: "qbit-main",
            add_calls: Arc::clone(&qbit_adds),
            list_calls: Arc::clone(&qbit_lists),
        });
        let native_backend = Arc::new(CountingBackend {
            kind: TransferBackendKind::NativeBt,
            name: "native-bt",
            add_calls: Arc::clone(&native_adds),
            list_calls: Arc::clone(&native_lists),
        });
        let usenet_backend = Arc::new(CountingBackend {
            kind: TransferBackendKind::Usenet,
            name: "usenet-main",
            add_calls: Arc::clone(&usenet_adds),
            list_calls: Arc::clone(&usenet_lists),
        });

        let router = TransferRouter::new(ExternalClientsConfig {
            default_backend: TransferBackendKind::NativeBt,
            ..Default::default()
        });
        router.register_backend(qbit_backend.clone()).await;
        router.register_backend(native_backend.clone()).await;
        router.register_backend(usenet_backend.clone()).await;

        {
            let ext = Arc::clone(&ext_enabled);
            let nat = Arc::clone(&native_enabled);
            let usn = Arc::clone(&usenet_enabled);
            router.set_backend_enabled_predicate(Arc::new(move |kind| match kind {
                TransferBackendKind::NativeBt => nat.load(Ordering::SeqCst),
                TransferBackendKind::Usenet => usn.load(Ordering::SeqCst),
                TransferBackendKind::Qbittorrent | TransferBackendKind::Transmission => {
                    ext.load(Ordering::SeqCst)
                }
            }));
        }

        // 1. Disabled backends are skipped by list_transfers and registered_kinds.
        let listed = router.list_transfers().await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].backend, TransferBackendKind::NativeBt);
        assert_eq!(qbit_lists.load(Ordering::SeqCst), 0);
        assert_eq!(usenet_lists.load(Ordering::SeqCst), 0);
        assert_eq!(
            router.registered_kinds().await,
            vec![TransferBackendKind::NativeBt]
        );

        let make_req = |tracker: Option<&str>,
                        pref: Option<TransferBackendKind>,
                        pref_name: Option<&str>,
                        source: TransferSource| AddTransferRequest {
            source,
            save_path: None,
            category: None,
            tags: vec![],
            paused: false,
            skip_hash_check: false,
            preferred_backend: pref,
            tracker_hint: tracker.map(str::to_string),
            auto_tmm: None,
            content_layout: None,
            preferred_backend_name: pref_name.map(str::to_string),
            initial_file_priorities: None,
            ratio_limit: None,
            seeding_time_limit_mins: None,
        };

        // 2. BTN with default_backend=NativeBt and BtExternal DISABLED -> MUST fail closed (ModuleDisabled(BtExternal)), NEVER fall back to NativeBt!
        let btn_err = router
            .add_transfer(make_req(
                Some("broadcasthe.net"),
                None,
                None,
                TransferSource::Magnet(
                    "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567".into(),
                ),
            ))
            .await
            .unwrap_err();
        assert!(
            matches!(btn_err, MonarrError::ModuleDisabled(ModuleId::BtExternal)),
            "expected ModuleDisabled(BtExternal), got {btn_err:?}"
        );
        assert_eq!(native_adds.load(Ordering::SeqCst), 0);

        // 3. PTP with default_backend=Qbittorrent and BtExternal DISABLED -> MUST fail closed, NEVER fall back to NativeBt!
        router.set_default_backend(TransferBackendKind::Qbittorrent);
        let ptp_err = router
            .add_transfer(make_req(
                Some("passthepopcorn.me"),
                None,
                None,
                TransferSource::Magnet(
                    "magnet:?xt=urn:btih:abcdef0123456789abcdef0123456789abcdef01".into(),
                ),
            ))
            .await
            .unwrap_err();
        assert!(
            matches!(ptp_err, MonarrError::ModuleDisabled(ModuleId::BtExternal)),
            "expected ModuleDisabled(BtExternal), got {ptp_err:?}"
        );
        assert_eq!(native_adds.load(Ordering::SeqCst), 0);

        // 4. Explicit preferred_backend and preferred_backend_name targeting disabled BtExternal -> reject ModuleDisabled(BtExternal).
        let explicit_qbit_err = router
            .add_transfer(make_req(
                None,
                Some(TransferBackendKind::Qbittorrent),
                None,
                TransferSource::Magnet(
                    "magnet:?xt=urn:btih:1111111111111111111111111111111111111111".into(),
                ),
            ))
            .await
            .unwrap_err();
        assert!(matches!(
            explicit_qbit_err,
            MonarrError::ModuleDisabled(ModuleId::BtExternal)
        ));

        let named_qbit_err = router
            .add_transfer(make_req(
                None,
                None,
                Some("qbit-main"),
                TransferSource::Magnet(
                    "magnet:?xt=urn:btih:2222222222222222222222222222222222222222".into(),
                ),
            ))
            .await
            .unwrap_err();
        assert!(matches!(
            named_qbit_err,
            MonarrError::ModuleDisabled(ModuleId::BtExternal)
        ));

        // 5. NZB while Usenet is disabled -> reject ModuleDisabled(Usenet).
        let nzb_err = router
            .add_transfer(make_req(
                None,
                None,
                None,
                TransferSource::NzbBytes(b"<nzb/>".to_vec()),
            ))
            .await
            .unwrap_err();
        assert!(matches!(
            nzb_err,
            MonarrError::ModuleDisabled(ModuleId::Usenet)
        ));
        assert_eq!(usenet_adds.load(Ordering::SeqCst), 0);

        // 6. Unregister Qbittorrent even while BtExternal predicate is true -> BTN still fails closed, NEVER falls back to NativeBt!
        ext_enabled.store(true, Ordering::SeqCst);
        let removed = router
            .unregister_backend_kind(TransferBackendKind::Qbittorrent)
            .await;
        assert_eq!(removed, 1);
        let btn_unreg_err = router
            .add_transfer(make_req(
                Some("landof.tv"),
                None,
                None,
                TransferSource::Magnet(
                    "magnet:?xt=urn:btih:3333333333333333333333333333333333333333".into(),
                ),
            ))
            .await
            .unwrap_err();
        assert!(
            matches!(btn_unreg_err, MonarrError::Policy(_)),
            "expected Policy fail-closed when no external client is registered, got {btn_unreg_err:?}"
        );
        assert_eq!(native_adds.load(Ordering::SeqCst), 0);

        // 7. Re-register Qbittorrent & disable BtNative -> explicit NativeBt rejects with ModuleDisabled(BtNative), while BTN dispatches to Qbittorrent!
        router.register_backend(qbit_backend.clone()).await;
        native_enabled.store(false, Ordering::SeqCst);
        let native_disabled_err = router
            .add_transfer(make_req(
                None,
                Some(TransferBackendKind::NativeBt),
                None,
                TransferSource::Magnet(
                    "magnet:?xt=urn:btih:4444444444444444444444444444444444444444".into(),
                ),
            ))
            .await
            .unwrap_err();
        assert!(matches!(
            native_disabled_err,
            MonarrError::ModuleDisabled(ModuleId::BtNative)
        ));
        assert_eq!(native_adds.load(Ordering::SeqCst), 0);

        let btn_ok = router
            .add_transfer(make_req(
                Some("broadcasthe.net"),
                None,
                None,
                TransferSource::Magnet(
                    "magnet:?xt=urn:btih:5555555555555555555555555555555555555555".into(),
                ),
            ))
            .await
            .unwrap();
        assert_eq!(btn_ok.backend, TransferBackendKind::Qbittorrent);
        assert_eq!(qbit_adds.load(Ordering::SeqCst), 1);
        assert_eq!(native_adds.load(Ordering::SeqCst), 0);
    }

    async fn read_raw_http_request(stream: &mut tokio::net::TcpStream) -> Option<String> {
        use tokio::io::AsyncReadExt as _;
        let mut buf = Vec::with_capacity(1024);
        let mut tmp = [0u8; 512];
        loop {
            let n = stream.read(&mut tmp).await.ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&tmp[..n]);
            if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                return Some(String::from_utf8_lossy(&buf).into_owned());
            }
        }
    }

    #[tokio::test]
    async fn sync_maindata_retries_transient_keepalive_reset_with_fresh_connection() {
        use tokio::io::AsyncWriteExt as _;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let conn_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let conn_count_srv = Arc::clone(&conn_count);

        let srv = tokio::spawn(async move {
            // Connection 1: serves rid=0 with keep-alive, then abruptly drops the socket when rid=1
            // arrives on that reused pooled connection (simulating qBittorrent closing idle/stale socket).
            let (mut sock1, _) = listener.accept().await.unwrap();
            conn_count_srv.fetch_add(1, AtomicOrdering::SeqCst);
            let req1 = read_raw_http_request(&mut sock1).await.unwrap();
            assert!(
                req1.contains("GET /api/v2/sync/maindata?rid=0 "),
                "req1={req1}"
            );
            let body1 = serde_json::json!({
                "rid": 1,
                "full_update": true,
                "torrents": {
                    "deadbeef01": {
                        "name": "Transient.Show.S01E01",
                        "state": "downloading",
                        "progress": 0.5,
                        "save_path": "/downloads/tv"
                    }
                }
            })
            .to_string();
            let resp1 = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{}",
                body1.len(),
                body1
            );
            sock1.write_all(resp1.as_bytes()).await.unwrap();
            sock1.flush().await.unwrap();

            // Wait for hyper to reuse pooled connection #1 for rid=1, then drop without responding.
            let stale_req = read_raw_http_request(&mut sock1).await.unwrap();
            assert!(
                stale_req.contains("GET /api/v2/sync/maindata?rid=1 "),
                "stale_req={stale_req}"
            );
            drop(sock1);

            // Connection 2: retry must open a fresh TCP connection with `Connection: close`.
            let (mut sock2, _) = listener.accept().await.unwrap();
            conn_count_srv.fetch_add(1, AtomicOrdering::SeqCst);
            let retry_req = read_raw_http_request(&mut sock2).await.unwrap();
            assert!(
                retry_req.contains("GET /api/v2/sync/maindata?rid=1 "),
                "retry_req={retry_req}"
            );
            assert!(
                retry_req.to_ascii_lowercase().contains("connection: close"),
                "retry must request Connection: close, got:\n{retry_req}"
            );
            let body2 = serde_json::json!({
                "rid": 2,
                "full_update": false,
                "torrents": {
                    "deadbeef01": {
                        "state": "uploading",
                        "progress": 1.0,
                        "content_path": "/downloads/tv/Transient.Show.S01E01.mkv"
                    }
                }
            })
            .to_string();
            let resp2 = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body2.len(),
                body2
            );
            sock2.write_all(resp2.as_bytes()).await.unwrap();
            sock2.flush().await.unwrap();
        });

        let qb = QbittorrentBackend::new(QbittorrentConfig {
            id: Some("sync-retry".into()),
            url: format!("http://{addr}"),
            username: String::new(),
            password: SecretString::new(""),
            default_category: None,
            read_only: false,
            allowed_write_categories: Vec::new(),
            audit_concurrency: 2,
        })
        .unwrap();

        let d0 = qb.sync_maindata().await.unwrap();
        assert!(d0.is_empty());

        let d1 = qb.sync_maindata().await.unwrap();
        assert_eq!(d1.len(), 1);
        assert_eq!(d1[0].info_hash, "deadbeef01");
        assert_eq!(
            d1[0].save_path,
            PathBuf::from("/downloads/tv/Transient.Show.S01E01.mkv")
        );
        assert_eq!(qb.sync_state.read().await.rid, 2);
        assert_eq!(conn_count.load(AtomicOrdering::SeqCst), 2);
        srv.await.unwrap();
    }

    #[tokio::test]
    async fn sync_maindata_retries_transient_error_then_reauths_on_403_and_timeouts() {
        use tokio::io::AsyncWriteExt as _;

        // Part A: transient drop -> fresh retry gets 403 -> login sets SID -> fresh retry succeeds.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let srv = tokio::spawn(async move {
            // 1. Initial login succeeds and sets SID cookie.
            let (mut sock_login1, _) = listener.accept().await.unwrap();
            let req = read_raw_http_request(&mut sock_login1).await.unwrap();
            assert!(req.starts_with("POST /api/v2/auth/login "), "req={req}");
            sock_login1
                .write_all(
                    b"HTTP/1.1 200 OK\r\nSet-Cookie: SID=sess1; Path=/\r\nContent-Length: 3\r\nConnection: close\r\n\r\nOk.",
                )
                .await
                .unwrap();
            drop(sock_login1);

            // 2. First sync_maindata attempt drops socket abruptly.
            let (mut sock_drop, _) = listener.accept().await.unwrap();
            let req = read_raw_http_request(&mut sock_drop).await.unwrap();
            assert!(
                req.contains("GET /api/v2/sync/maindata?rid=0 "),
                "req={req}"
            );
            drop(sock_drop);

            // 3. Fresh retry hits 403 Forbidden (e.g. qBittorrent restarted and lost SID).
            let (mut sock_403, _) = listener.accept().await.unwrap();
            let req = read_raw_http_request(&mut sock_403).await.unwrap();
            assert!(req.to_ascii_lowercase().contains("connection: close"));
            sock_403
                .write_all(
                    b"HTTP/1.1 403 Forbidden\r\nContent-Length: 9\r\nConnection: close\r\n\r\nForbidden",
                )
                .await
                .unwrap();
            drop(sock_403);

            // 4. Re-login issues new SID cookie.
            let (mut sock_login2, _) = listener.accept().await.unwrap();
            let req = read_raw_http_request(&mut sock_login2).await.unwrap();
            assert!(req.starts_with("POST /api/v2/auth/login "), "req={req}");
            sock_login2
                .write_all(
                    b"HTTP/1.1 200 OK\r\nSet-Cookie: SID=sess2; Path=/\r\nContent-Length: 3\r\nConnection: close\r\n\r\nOk.",
                )
                .await
                .unwrap();
            drop(sock_login2);

            // 5. Final retry on fresh client carries new SID=sess2 cookie and succeeds.
            let (mut sock_ok, _) = listener.accept().await.unwrap();
            let req = read_raw_http_request(&mut sock_ok).await.unwrap();
            assert!(
                req.contains("SID=sess2"),
                "fresh client must share cookie jar after re-login, got:\n{req}"
            );
            let body = r#"{"rid":7,"full_update":true,"torrents":{}}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            sock_ok.write_all(resp.as_bytes()).await.unwrap();
            drop(sock_ok);

            // Part B: timeout on first attempt retries cleanly on fresh connection.
            let (mut sock_slow, _) = listener.accept().await.unwrap();
            tokio::spawn(async move {
                let _ = read_raw_http_request(&mut sock_slow).await;
                tokio::time::sleep(Duration::from_millis(220)).await;
                drop(sock_slow);
            });

            let (mut sock_fast, _) = listener.accept().await.unwrap();
            let req = read_raw_http_request(&mut sock_fast).await.unwrap();
            assert!(req.to_ascii_lowercase().contains("connection: close"));
            sock_fast
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
                .await
                .unwrap();
        });

        let qb = QbittorrentBackend::new(QbittorrentConfig {
            id: Some("sync-reauth".into()),
            url: format!("http://{addr}"),
            username: "admin".into(),
            password: SecretString::new("secret"),
            default_category: None,
            read_only: false,
            allowed_write_categories: Vec::new(),
            audit_concurrency: 2,
        })
        .unwrap();

        let d0 = qb.sync_maindata().await.unwrap();
        assert!(d0.is_empty());
        assert_eq!(qb.sync_state.read().await.rid, 7);

        let body = qb
            .get_json_or_text_with_retry_timeout(
                "/api/v2/sync/maindata?rid=7",
                Duration::from_millis(80),
            )
            .await
            .unwrap();
        assert_eq!(body, "{}");
        srv.await.unwrap();
    }

    #[tokio::test]
    async fn transfer_router_global_limits_invokes_failing_default_backend_once() {
        #[derive(Clone)]
        enum Mode {
            Ok(GlobalSpeedLimits),
            TransferErr(&'static str),
            PolicyErr(&'static str),
        }

        struct LimitsMockBackend {
            kind: TransferBackendKind,
            name: &'static str,
            get_calls: Arc<AtomicUsize>,
            set_calls: Arc<AtomicUsize>,
            get_mode: Arc<StdRwLock<Mode>>,
            set_mode: Arc<StdRwLock<Mode>>,
        }

        impl LimitsMockBackend {
            fn new(
                kind: TransferBackendKind,
                name: &'static str,
                get_mode: Mode,
                set_mode: Mode,
            ) -> Self {
                Self {
                    kind,
                    name,
                    get_calls: Arc::new(AtomicUsize::new(0)),
                    set_calls: Arc::new(AtomicUsize::new(0)),
                    get_mode: Arc::new(StdRwLock::new(get_mode)),
                    set_mode: Arc::new(StdRwLock::new(set_mode)),
                }
            }

            fn eval_mode(&self, mode: &StdRwLock<Mode>) -> Result<GlobalSpeedLimits> {
                match &*mode.read().unwrap() {
                    Mode::Ok(l) => Ok(l.clone()),
                    Mode::TransferErr(msg) => Err(MonarrError::Transfer {
                        backend: self.name.into(),
                        message: (*msg).into(),
                    }),
                    Mode::PolicyErr(msg) => Err(MonarrError::Policy((*msg).into())),
                }
            }
        }

        #[async_trait]
        impl TransferBackend for LimitsMockBackend {
            fn kind(&self) -> TransferBackendKind {
                self.kind
            }
            fn name(&self) -> &str {
                self.name
            }
            async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
                Ok(Vec::new())
            }
            async fn get_transfer(&self, _: &str) -> Result<Option<TransferInfo>> {
                Ok(None)
            }
            async fn add_transfer(&self, _: AddTransferRequest) -> Result<TransferInfo> {
                unreachable!()
            }
            async fn control_transfer(
                &self,
                _: &str,
                _: TransferAction,
                _: DeletePolicy,
            ) -> Result<()> {
                Ok(())
            }
            async fn health_check(&self) -> Result<()> {
                Ok(())
            }
            async fn get_global_limits(&self) -> Result<GlobalSpeedLimits> {
                self.get_calls.fetch_add(1, AtomicOrdering::SeqCst);
                self.eval_mode(&self.get_mode)
            }
            async fn set_global_limits(
                &self,
                _dl_bps: Option<u64>,
                _ul_bps: Option<u64>,
                _toggle_alt: Option<bool>,
            ) -> Result<GlobalSpeedLimits> {
                self.set_calls.fetch_add(1, AtomicOrdering::SeqCst);
                self.eval_mode(&self.set_mode)
            }
        }

        let native_limits = GlobalSpeedLimits {
            download_limit_bps: 420_000,
            upload_limit_bps: 210_000,
            alt_speed_enabled: true,
            current_dl_rate_bps: 0,
            current_ul_rate_bps: 0,
        };
        let qbit1 = Arc::new(LimitsMockBackend::new(
            TransferBackendKind::Qbittorrent,
            "qbit-1",
            Mode::TransferErr("qbit1 down"),
            Mode::TransferErr("qbit1 set down"),
        ));
        let qbit2 = Arc::new(LimitsMockBackend::new(
            TransferBackendKind::Qbittorrent,
            "qbit-2",
            Mode::Ok(GlobalSpeedLimits::default()),
            Mode::Ok(GlobalSpeedLimits::default()),
        ));
        let native = Arc::new(LimitsMockBackend::new(
            TransferBackendKind::NativeBt,
            "native-bt",
            Mode::Ok(native_limits.clone()),
            Mode::Ok(native_limits.clone()),
        ));

        let router = TransferRouter::new(ExternalClientsConfig {
            default_backend: TransferBackendKind::Qbittorrent,
            ..Default::default()
        });
        router.register_backend(qbit1.clone()).await;
        router.register_backend(qbit2.clone()).await;
        router.register_backend(native.clone()).await;

        // 1. Failing default backend is invoked once, default_kind skipped in fallback, native succeeds.
        let got = router.get_global_limits().await.unwrap();
        assert_eq!(got.download_limit_bps, 420_000);
        assert_eq!(qbit1.get_calls.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(qbit2.get_calls.load(AtomicOrdering::SeqCst), 0);
        assert_eq!(native.get_calls.load(AtomicOrdering::SeqCst), 1);

        let set = router
            .set_global_limits(Some(100), Some(200), Some(true))
            .await
            .unwrap();
        assert_eq!(set.upload_limit_bps, 210_000);
        assert_eq!(qbit1.set_calls.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(qbit2.set_calls.load(AtomicOrdering::SeqCst), 0);
        assert_eq!(native.set_calls.load(AtomicOrdering::SeqCst), 1);

        // 2. When all backends fail, each unique candidate (primary once + non-default fallback once) is invoked once.
        *native.get_mode.write().unwrap() = Mode::TransferErr("native down");
        *native.set_mode.write().unwrap() = Mode::TransferErr("native set down");
        assert!(matches!(
            router.get_global_limits().await,
            Err(MonarrError::Transfer { .. })
        ));
        assert_eq!(qbit1.get_calls.load(AtomicOrdering::SeqCst), 2);
        assert_eq!(native.get_calls.load(AtomicOrdering::SeqCst), 2);

        assert!(matches!(
            router.set_global_limits(None, None, None).await,
            Err(MonarrError::Transfer { .. })
        ));
        assert_eq!(qbit1.set_calls.load(AtomicOrdering::SeqCst), 2);
        assert_eq!(native.set_calls.load(AtomicOrdering::SeqCst), 2);

        // 3. Policy error from default backend short-circuits set_global_limits immediately without fallback.
        *qbit1.set_mode.write().unwrap() = Mode::PolicyErr("read_only");
        let policy_err = router
            .set_global_limits(Some(500), None, None)
            .await
            .unwrap_err();
        assert!(matches!(policy_err, MonarrError::Policy(_)));
        assert_eq!(qbit1.set_calls.load(AtomicOrdering::SeqCst), 3);
        assert_eq!(native.set_calls.load(AtomicOrdering::SeqCst), 2);
    }

    #[test]
    fn transfer_router_detects_strict_whitelist_magnet_tr_params() {
        let req_btn = AddTransferRequest {
            source: TransferSource::Magnet(
                "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&tr=https%3A%2F%2Flandof.tv.%2Fpasskey%2Fannounce"
                    .to_string(),
            ),
            save_path: None,
            category: None,
            tags: vec![],
            paused: false,
            skip_hash_check: false,
            preferred_backend: None,
            tracker_hint: None,
            auto_tmm: None,
            content_layout: None,
            preferred_backend_name: None,
            initial_file_priorities: None,
            ratio_limit: None,
            seeding_time_limit_mins: None,
        };
        assert_eq!(
            TransferRouter::is_strict_whitelist_request(&req_btn).as_deref(),
            Some("landof.tv")
        );

        let req_pub = AddTransferRequest {
            source: TransferSource::Magnet(
                "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&tr=https%3A%2F%2Ftracker.opentrackr.org%3A1337%2Fannounce"
                    .to_string(),
            ),
            ..req_btn
        };
        assert_eq!(TransferRouter::is_strict_whitelist_request(&req_pub), None);
    }
}
