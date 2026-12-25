use super::feed_recycle::{
    canonical_receipt_id, format_revision_id, lookup_recycle_provenance_tx,
    parse_bound_feed_action, recycle_and_commit_feed_output, restore_staged_feed_output_with_auth,
    FeedRemovalError, FeedSource, ParsedFeedAction, RecycleCommitSummary, RestoreBinding,
};
mod channel_grab;
mod discovery;
pub use discovery::automatic::AutomaticLink;
#[cfg(test)]
mod fallback_tests;
mod feed_search;
mod official_channels;
pub use super::youtube_identity::{is_valid_channel_id, official_channels};
mod listening;
mod publication;
#[cfg(test)]
mod recovery_tests;
mod sidecar_publication;
pub use listening::SpeechReview;
mod spoken;
mod wanted;
use crate::domains::feeds::{poll_inventory, FeedsDomain, YouTubeAtomEntry};
use crate::domains::{youtube_native_extractor, youtube_native_muxer, youtube_qr};
use crate::sanitize_path_segment;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use chrono::{DateTime, Datelike, Duration as ChronoDuration, NaiveDate, Utc};
use monarr_core::config::{FeedsDomainConfig, YouTubeOAuthConfig};
use monarr_core::{
    escape_xml, mask_secret_hint, mediainfo_fingerprint, CatalogItem, CatalogNode, EventBus,
    MediaAudioTrack, MediaInfoSummary, MediaKind, MonarrError, MonarrEvent, NodeStatus,
    PostProcessJobKind, Result, SecretString, SecretVault,
};
use monarr_db::metadata::CatalogArtworkRow;
use monarr_db::playlist_occurrences::{PlaylistPageOutcome, PlaylistPageState};
use monarr_db::rusqlite::{params, OptionalExtension};
use monarr_db::youtube::{
    NewYouTubeVideoInput, OAuthSubscriptionInput, PollInventory, SeedDownloadedVideoInput,
    YouTubeChannelPatch, YouTubeChannelRow, YouTubeOAuthAccountRow, YouTubePresetInput,
    YouTubePresetRow, YouTubeStatsRow, YouTubeVideoRow,
};
use monarr_db::{Database, MediaFileEntry, PostprocessJobV2Row};
use monarr_kernel::{
    validate_http_url_with_policy, AdmissionKind, ContainerMemoryBudget, IpScopePolicy,
    MemoryPressureLevel, MemoryPressureMonitor, SharedAdmissionController,
};
use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::{Notify, RwLock, Semaphore};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};
use uuid::Uuid;

const YOUTUBE_READONLY_SCOPE: &str = "https://www.googleapis.com/auth/youtube.readonly";
const GOOGLE_DEVICE_CODE_URL: &str = "https://oauth2.googleapis.com/device/code";
const GOOGLE_DEVICE_VERIFICATION_URL: &str = "https://www.google.com/device";
const GOOGLE_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const GOOGLE_AUTH_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const YOUTUBE_CHANNELS_API: &str = "https://www.googleapis.com/youtube/v3/channels";
const YOUTUBE_SUBSCRIPTIONS_API: &str = "https://www.googleapis.com/youtube/v3/subscriptions";
const YOUTUBE_TV_URL: &str = "https://www.youtube.com/tv";
const YOUTUBE_TV_USER_AGENT: &str = "Mozilla/5.0 (ChromiumStylePlatform) Cobalt/Version";
const YOUTUBE_TV_DEVICE_CODE_URL: &str = "https://www.youtube.com/o/oauth2/device/code";
const YOUTUBE_TV_OAUTH_TOKEN_URL: &str = "https://www.youtube.com/o/oauth2/token";
const YOUTUBE_TV_OAUTH_SCOPE: &str =
    "http://gdata.youtube.com https://www.googleapis.com/auth/youtube-paid-content";
const YOUTUBE_TV_DEVICE_MODEL: &str = "ytlr::";
const YOUTUBE_TV_DEFAULT_CLIENT_VERSION: &str = "7.20261208.15.00";
const YOUTUBE_TV_CACHE_TTL_HOURS: i64 = 12;
const ENV_OAUTH_BROKER_URL: &str = "MONARR_YOUTUBE_OAUTH_BROKER_URL";
const SETUP_LINK_ENABLE_YOUTUBE_API: &str =
    "https://console.cloud.google.com/apis/library/youtube.googleapis.com";
const SETUP_LINK_CREATE_OAUTH_CLIENT: &str =
    "https://console.cloud.google.com/apis/credentials/oauthclient";
const SETUP_LINK_TEST_USERS: &str = "https://console.cloud.google.com/auth/audience";
const SETUP_LINK_TAKEOUT_YOUTUBE: &str =
    "https://takeout.google.com/settings/takeout/custom/youtube";
const USER_CODE_ENCODE_SET: &percent_encoding::AsciiSet =
    &NON_ALPHANUMERIC.remove(b'-').remove(b'_');
const KV_OAUTH_CFG_KEY: &str = "youtube.oauth.config";
const VAULT_OAUTH_SECRET_KEY: &str = "youtube.oauth.client_secret";
const VAULT_COOKIES_SECRET_KEY: &str = "youtube.cookies_txt";
const MAX_ATOM_BODY_BYTES: usize = 2 * 1024 * 1024;
/// Upper bound on playlist occurrences fetched per poll. Reaching it never counts as complete.
const PLAYLIST_SNAPSHOT_LIMIT: usize = 1000;
const PLAYLIST_MEMBERSHIP_PROVIDER: &str = "youtube";
const PLAYLIST_DB_PAGE_SIZE: usize = 64;
const MAX_HTML_BODY_BYTES: usize = 1024 * 1024;
const MAX_ARTWORK_BYTES: usize = 4 * 1024 * 1024;
const MAX_YTDLP_STDOUT_LINE_BYTES: usize = 64 * 1024;
const MAX_STDERR_RING_LINES: usize = 32;
const MAX_STDERR_RING_BYTES: usize = 16 * 1024;
const MAX_COOKIES_BYTES: usize = 512 * 1024;
const MAX_TAKEOUT_BYTES: usize = 4 * 1024 * 1024;
/// Channel IDs per retention preview page.
const RETENTION_BATCH: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct YouTubeTvOAuthIdentity {
    pub client_id: String,
    pub client_secret: String,
    pub api_key: Option<String>,
    pub client_version: String,
}

#[derive(Debug, Clone)]
struct CachedTvIdentity {
    identity: YouTubeTvOAuthIdentity,
    fetched_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
struct PendingWebOAuth {
    code_verifier: String,
    redirect_uri: String,
    created_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
struct BinaryProbeCache {
    checked_at: DateTime<Utc>,
    engine: YouTubeEngineStatus,
    yt_dlp: BinaryStatus,
    ffmpeg: BinaryStatus,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BinaryStatus {
    pub available: bool,
    pub version: Option<String>,
    pub bin: String,
    #[serde(default)]
    pub builtin: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EngineFallbackStatus {
    pub available: bool,
    pub version: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EngineComponentStatus {
    pub ready: bool,
    pub builtin: bool,
    pub name: String,
    pub version: String,
    pub external_fallback: EngineFallbackStatus,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct YouTubeEngineStatus {
    pub ready: bool,
    pub mode: String,
    pub downloader: EngineComponentStatus,
    pub muxer: EngineComponentStatus,
    pub summary: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredOAuthKv {
    #[serde(default)]
    client_id: String,
    #[serde(default)]
    client_secret: String,
    #[serde(default)]
    redirect_uri: Option<String>,
    #[serde(default)]
    client_type: Option<String>,
    #[serde(default)]
    default_download_enabled: Option<bool>,
    #[serde(default)]
    auto_poll_enabled: Option<bool>,
}

#[derive(Debug, Clone)]
struct ResolvedOAuthCreds {
    client_id: String,
    client_secret: String,
    redirect_uri: Option<String>,
    client_type: Option<String>,
    credential_source: String,
    broker_url: Option<String>,
    default_download_enabled: bool,
    auto_poll_enabled: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct OAuthConfigSaveReq {
    #[serde(default)]
    pub client_id: String,
    #[serde(default)]
    pub client_secret: Option<String>,
    #[serde(default)]
    pub redirect_uri: Option<String>,
    #[serde(default)]
    pub client_json: Option<String>,
    #[serde(default)]
    pub client_type: Option<String>,
    pub default_download_enabled: Option<bool>,
    pub auto_poll_enabled: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParsedGoogleClientJson {
    pub client_id: String,
    pub client_secret: Option<String>,
    pub client_type: String,
    pub redirect_uris: Vec<String>,
    pub suggested_redirect_uri: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TakeoutImportReq {
    pub content: String,
    #[serde(default)]
    pub download_enabled: Option<bool>,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct CookiesSyncReq {
    #[serde(default)]
    pub cookies_txt: Option<String>,
    #[serde(default)]
    pub download_enabled: Option<bool>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct AddChannelReq {
    pub input: String,
    pub download_enabled: Option<bool>,
    pub backfill_limit: Option<usize>,
    pub preset_id: Option<String>,
    pub bucket_id: Option<String>,
    pub root_path_override: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GrabVideoReq {
    pub catalog_item_id: Option<String>,
    pub video_id: Option<String>,
    pub url: Option<String>,
    pub title: Option<String>,
    pub quality: Option<String>,
    pub channel_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FeedProgressSnapshot {
    pub source_kind: String,
    pub item_id: String,
    pub channel_id: Option<String>,
    pub title: String,
    pub stage: String,
    pub percent: Option<f32>,
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
    pub speed_bps: Option<u64>,
    pub eta_secs: Option<u64>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PostProcessJobSpec {
    pub kind: PostProcessJobKind,
    pub catalog_item_id: String,
    pub media_file_id: Option<String>,
    pub detail_json: Value,
}

type ActiveDownloadTokens = Arc<Mutex<HashMap<String, (Option<String>, CancellationToken)>>>;

#[derive(Clone)]
pub struct YouTubeEngine {
    discovery: Arc<discovery::Discovery>,
    cfg: Arc<RwLock<FeedsDomainConfig>>,
    db: Database,
    events: EventBus,
    vault: SecretVault,
    http: reqwest::Client,
    dl_sem: Arc<Semaphore>,
    admission: SharedAdmissionController,
    memory_budget: ContainerMemoryBudget,
    queue_notify: Arc<Notify>,
    poll_lock: Arc<tokio::sync::Mutex<()>>,
    acquisition_claims: wanted::Claims,
    pending_web_oauth: Arc<Mutex<HashMap<String, PendingWebOAuth>>>,
    tv_oauth_cache: Arc<RwLock<Option<CachedTvIdentity>>>,
    binary_cache: Arc<Mutex<Option<BinaryProbeCache>>>,
    active_downloads: Arc<Mutex<HashSet<String>>>,
    active_download_tokens: ActiveDownloadTokens,
    active_progress: Arc<Mutex<HashMap<String, FeedProgressSnapshot>>>,
    run_cancel: Arc<RwLock<Option<CancellationToken>>>,
    auth_revocation_epoch: Arc<AtomicU64>,
    #[cfg(test)]
    test_allow_loopback: bool,
    #[cfg(test)]
    test_api_base: Option<String>,
    #[cfg(test)]
    test_innertube_base: Option<String>,
}

struct YouTubeActiveDownloadGuard {
    active_tokens: ActiveDownloadTokens,
    active_downloads: Arc<Mutex<HashSet<String>>>,
    active_progress: Arc<Mutex<HashMap<String, FeedProgressSnapshot>>>,
    video_id: String,
}

impl Drop for YouTubeActiveDownloadGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.active_tokens.lock() {
            guard.remove(&self.video_id);
        }
        if let Ok(mut guard) = self.active_downloads.lock() {
            guard.remove(&self.video_id);
        }
        if let Ok(mut guard) = self.active_progress.lock() {
            guard.remove(&self.video_id);
        }
    }
}

struct ScopedStagingCookieGuard(Option<PathBuf>);

impl ScopedStagingCookieGuard {
    fn path(&self) -> Option<&Path> {
        self.0.as_deref()
    }

    fn clear_now(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

impl Drop for ScopedStagingCookieGuard {
    fn drop(&mut self) {
        self.clear_now();
    }
}

pub type YoutubeManager = YouTubeEngine;

const MAX_OAUTH_JSON_BYTES: usize = 2 * 1024 * 1024;
const MAX_COOKIES_FILE_BYTES: usize = 1024 * 1024;

fn sanitize_innertube_api_key(raw: Option<&str>) -> Option<String> {
    let k = raw?.trim();
    if k.is_empty()
        || k.len() > 128
        || !k
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return None;
    }
    Some(k.to_string())
}

async fn read_bounded_line<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
    out: &mut Vec<u8>,
) -> std::io::Result<usize> {
    use tokio::io::AsyncReadExt;
    out.clear();
    let n = reader
        .take((max_bytes.saturating_add(1)) as u64)
        .read_until(b'\n', out)
        .await?;
    if n == 0 {
        return Ok(0);
    }
    if out.len() > max_bytes && out.last() != Some(&b'\n') {
        // Drain remainder of oversized line in bounded scratch buffer without growing `out`.
        out.truncate(max_bytes);
        let mut discard = [0u8; 4096];
        loop {
            let chunk = reader.fill_buf().await?;
            if chunk.is_empty() {
                break;
            }
            if let Some(pos) = chunk.iter().position(|&b| b == b'\n') {
                reader.consume(pos + 1);
                break;
            }
            let take = chunk.len().min(discard.len());
            discard[..take].copy_from_slice(&chunk[..take]);
            reader.consume(take);
        }
    }
    Ok(n)
}

fn compile_cached_filter_regex(pat: &str) -> std::result::Result<Regex, String> {
    use std::sync::OnceLock;
    static CACHE: OnceLock<Mutex<HashMap<String, std::result::Result<Regex, String>>>> =
        OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = cache.lock() {
        if let Some(hit) = guard.get(pat) {
            return hit.clone();
        }
    }
    let compiled = regex::RegexBuilder::new(pat)
        .size_limit(1 << 20)
        .dfa_size_limit(1 << 20)
        .build()
        .map_err(|e| e.to_string());
    if let Ok(mut guard) = cache.lock() {
        if guard.len() >= 256 {
            guard.clear();
        }
        guard.insert(pat.to_string(), compiled.clone());
    }
    compiled
}

fn read_cookies_file_bounded_sync(path: &Path) -> Result<String> {
    use std::io::Read;
    let lmeta = std::fs::symlink_metadata(path)
        .map_err(|e| MonarrError::Config(format!("failed inspecting cookies_file: {e}")))?;
    if lmeta.file_type().is_symlink() || !lmeta.file_type().is_file() {
        return Err(MonarrError::Policy(
            "configured cookies_file must be a regular file (not a symlink)".into(),
        ));
    }
    if lmeta.len() > MAX_COOKIES_FILE_BYTES as u64 {
        return Err(MonarrError::Policy(format!(
            "configured cookies_file exceeds {MAX_COOKIES_FILE_BYTES} byte cap"
        )));
    }
    let file = std::fs::File::open(path)
        .map_err(|e| MonarrError::Config(format!("failed reading configured cookies_file: {e}")))?;
    let mut buf = Vec::with_capacity((lmeta.len() as usize).min(64 * 1024));
    file.take((MAX_COOKIES_FILE_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .map_err(|e| MonarrError::Config(format!("failed reading configured cookies_file: {e}")))?;
    if buf.len() > MAX_COOKIES_FILE_BYTES {
        return Err(MonarrError::Policy(format!(
            "configured cookies_file exceeds {MAX_COOKIES_FILE_BYTES} byte cap"
        )));
    }
    String::from_utf8(buf)
        .map_err(|_| MonarrError::Config("configured cookies_file must be valid UTF-8".into()))
}

impl YouTubeEngine {
    pub fn new(cfg: FeedsDomainConfig, db: Database, events: EventBus) -> Self {
        Self::with_vault(cfg, db, events, SecretVault::ephemeral())
    }

    pub fn with_vault(
        cfg: FeedsDomainConfig,
        db: Database,
        events: EventBus,
        vault: SecretVault,
    ) -> Self {
        let budget = ContainerMemoryBudget::detect();
        let admission = SharedAdmissionController::new(&budget);
        Self::with_admission(cfg, db, events, vault, admission, budget)
    }

    pub fn with_admission(
        cfg: FeedsDomainConfig,
        db: Database,
        events: EventBus,
        vault: SecretVault,
        admission: SharedAdmissionController,
        memory_budget: ContainerMemoryBudget,
    ) -> Self {
        let permits = cfg
            .max_concurrent_downloads
            .min(memory_budget.heavy_slot_permits.max(1))
            .clamp(1, 4);
        let http = reqwest::Client::builder()
            .no_proxy()
            .connect_timeout(std::time::Duration::from_secs(5))
            .timeout(std::time::Duration::from_secs(25))
            .redirect(reqwest::redirect::Policy::none())
            .dns_resolver(Arc::new(
                monarr_kernel::http::SsrfValidatingResolver::public_only(),
            ))
            .user_agent("Monarr/0.1 (+https://github.com/getmonarr/monarr)")
            .build()
            .unwrap_or_else(|_| {
                monarr_kernel::http::HttpClientPool::shared()
                    .standard()
                    .clone()
            });
        Self {
            discovery: Arc::default(),
            cfg: Arc::new(RwLock::new(cfg)),
            db,
            events,
            vault,
            http,
            dl_sem: Arc::new(Semaphore::new(permits)),
            admission,
            memory_budget,
            queue_notify: Arc::new(Notify::new()),
            poll_lock: Arc::new(tokio::sync::Mutex::new(())),
            acquisition_claims: wanted::Claims::default(),
            pending_web_oauth: Arc::new(Mutex::new(HashMap::new())),
            tv_oauth_cache: Arc::new(RwLock::new(None)),
            binary_cache: Arc::new(Mutex::new(None)),
            active_downloads: Arc::new(Mutex::new(HashSet::new())),
            active_download_tokens: Arc::new(Mutex::new(HashMap::new())),
            active_progress: Arc::new(Mutex::new(HashMap::new())),
            run_cancel: Arc::new(RwLock::new(None)),
            auth_revocation_epoch: Arc::new(AtomicU64::new(0)),
            #[cfg(test)]
            test_allow_loopback: false,
            #[cfg(test)]
            test_api_base: None,
            #[cfg(test)]
            test_innertube_base: None,
        }
    }

    #[cfg(test)]
    pub fn with_test_allow_loopback(mut self, allow: bool) -> Self {
        self.test_allow_loopback = allow;
        if allow {
            self.http = reqwest::Client::builder()
                .no_proxy()
                .connect_timeout(std::time::Duration::from_secs(5))
                .timeout(std::time::Duration::from_secs(25))
                .redirect(reqwest::redirect::Policy::none())
                .dns_resolver(Arc::new(
                    monarr_kernel::http::SsrfValidatingResolver::allow_private_block_metadata(),
                ))
                .user_agent("Monarr/0.1 (+https://github.com/monarr/monarr)")
                .build()
                .unwrap_or_else(|_| reqwest::Client::new());
        }
        self
    }

    #[cfg(test)]
    pub(crate) fn with_test_endpoints(
        mut self,
        api_base: impl Into<String>,
        innertube_base: impl Into<String>,
    ) -> Self {
        self.test_allow_loopback = true;
        self.http = reqwest::Client::builder()
            .no_proxy()
            .connect_timeout(std::time::Duration::from_secs(5))
            .timeout(std::time::Duration::from_secs(25))
            .redirect(reqwest::redirect::Policy::none())
            .dns_resolver(Arc::new(
                monarr_kernel::http::SsrfValidatingResolver::allow_private_block_metadata(),
            ))
            .user_agent("Monarr/0.1 (+https://github.com/monarr/monarr)")
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        self.test_api_base = Some(api_base.into().trim_end_matches('/').to_string());
        self.test_innertube_base = Some(innertube_base.into().trim_end_matches('/').to_string());
        self
    }

    async fn ssrf_get(&self, raw_url: &str) -> Result<reqwest::Response> {
        let policy = if self.allow_loopback_in_tests() {
            monarr_kernel::http::IpScopePolicy::AllowPrivateButBlockMetadata
        } else {
            monarr_kernel::http::IpScopePolicy::PublicOnly
        };
        let mut current = monarr_kernel::http::validate_http_url_with_policy(raw_url, policy)?;
        for hop in 0..=5usize {
            let resp = self
                .http
                .get(current.clone())
                .send()
                .await
                .map_err(|e| MonarrError::Network(monarr_kernel::http::redact_error(&e)))?;
            let status = resp.status();
            if matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308) {
                if hop == 5 {
                    return Err(MonarrError::Policy(
                        "youtube outbound request exceeded redirect limit".into(),
                    ));
                }
                let Some(loc) = resp
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|v| v.to_str().ok())
                else {
                    return Ok(resp);
                };
                let next = current
                    .join(loc.trim())
                    .map_err(|e| MonarrError::Policy(format!("invalid redirect Location: {e}")))?;
                current =
                    monarr_kernel::http::validate_http_url_with_policy(next.as_str(), policy)?;
                continue;
            }
            return Ok(resp);
        }
        Err(MonarrError::Network("redirect loop terminated".into()))
    }

    fn allow_loopback_in_tests(&self) -> bool {
        #[cfg(test)]
        {
            self.test_allow_loopback
        }
        #[cfg(not(test))]
        {
            false
        }
    }

    fn validate_source_url(&self, raw: &str) -> Result<url::Url> {
        validate_http_url_with_loopback(raw, self.allow_loopback_in_tests())
    }

    pub fn cfg(&self) -> &Arc<RwLock<FeedsDomainConfig>> {
        &self.cfg
    }

    pub fn db(&self) -> &Database {
        &self.db
    }

    pub fn events(&self) -> &EventBus {
        &self.events
    }

    pub fn admission(&self) -> &SharedAdmissionController {
        &self.admission
    }

    pub fn memory_budget(&self) -> &ContainerMemoryBudget {
        &self.memory_budget
    }

    pub fn active_progress_snapshot(&self) -> Vec<FeedProgressSnapshot> {
        self.active_progress
            .lock()
            .map(|g| g.values().cloned().collect())
            .unwrap_or_default()
    }

    pub fn check_parallel_download_budget(&self) -> bool {
        let active_cnt = self.active_downloads.lock().map(|g| g.len()).unwrap_or(0);
        if active_cnt >= self.memory_budget.heavy_slot_permits.max(1) {
            return false;
        }
        let mon = MemoryPressureMonitor::new(self.memory_budget.clone());
        mon.pressure_level() != MemoryPressureLevel::Hard
    }

    pub async fn save_cookies_txt(&self, raw_cookies: &str) -> Result<Value> {
        let sanitized = validate_and_sanitize_netscape_cookies(raw_cookies)?;
        let line_count = sanitized
            .lines()
            .filter(|l| {
                let t = l.trim();
                !t.is_empty() && (!t.starts_with('#') || t.starts_with("#HttpOnly_"))
            })
            .count();
        let (ciphertext, nonce) = self.vault.seal(VAULT_COOKIES_SECRET_KEY, &sanitized)?;
        self.db
            .upsert_vault_secret(
                VAULT_COOKIES_SECRET_KEY,
                &ciphertext,
                &nonce,
                "YouTube Netscape cookies.txt",
                &format!("netscape-cookies ({line_count} entries)"),
            )
            .await?;
        Ok(json!({
            "saved": true,
            "entries": line_count,
            "vault_key": VAULT_COOKIES_SECRET_KEY,
        }))
    }

    pub async fn clear_cookies_txt(&self) -> Result<Value> {
        self.auth_revocation_epoch.fetch_add(1, Ordering::AcqRel);
        let deleted = self
            .db
            .delete_vault_secret(VAULT_COOKIES_SECRET_KEY)
            .await?;
        Ok(json!({ "cleared": deleted }))
    }

    pub async fn cookies_configured(&self) -> bool {
        if let Ok(Some(_)) = self
            .db
            .get_vault_secret_blob(VAULT_COOKIES_SECRET_KEY)
            .await
        {
            return true;
        }
        let cfg = self.cfg.read().await;
        match cfg.cookies_file.as_ref() {
            Some(p) => tokio::fs::try_exists(p).await.unwrap_or(false),
            None => false,
        }
    }

    async fn load_vault_cookies_txt(&self) -> Option<String> {
        let blob = self
            .db
            .get_vault_secret_blob(VAULT_COOKIES_SECRET_KEY)
            .await
            .ok()??;
        let sec = self
            .vault
            .open(VAULT_COOKIES_SECRET_KEY, &blob.ciphertext, &blob.nonce)
            .ok()?;
        let val = sec.expose_secret().to_string();
        if val.trim().is_empty() {
            None
        } else {
            Some(val)
        }
    }

    /// Background coordinator loop run by `FeedsMediaModule`.
    async fn collect_recycle_roots(&self) -> Vec<PathBuf> {
        let mut roots = vec![self.cfg.read().await.root_path.clone()];
        if let Ok(extra) = self
            .db
            .with_conn(|conn| {
                let mut stmt = conn
                    .prepare(
                        "SELECT DISTINCT output_root FROM youtube_channels
                         WHERE output_root IS NOT NULL AND length(trim(output_root)) > 0",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map([], |r| r.get::<_, String>(0))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut out = Vec::new();
                for r in rows {
                    out.push(PathBuf::from(
                        r.map_err(|e| MonarrError::Database(e.to_string()))?,
                    ));
                }
                Ok(out)
            })
            .await
        {
            for p in extra {
                if !roots.contains(&p) {
                    roots.push(p);
                }
            }
        }
        roots
    }

    pub async fn run_loop(&self, cancel: CancellationToken) -> Result<()> {
        self.run_loop_with_retention_interval(cancel, std::time::Duration::from_secs(6 * 3600))
            .await
    }

    async fn run_loop_with_retention_interval(
        &self,
        cancel: CancellationToken,
        retention_interval: std::time::Duration,
    ) -> Result<()> {
        *self.run_cancel.write().await = Some(cancel.clone());
        if let Ok(reset) = self.db.reset_stale_downloading_youtube_videos().await {
            if reset > 0 {
                info!(
                    reset,
                    "re-queued interrupted yt-dlp downloads from prior run"
                );
            }
        }
        if let Err(err) = self.reconcile_pending_publications().await {
            warn!(error = %err, "initial YouTube publication receipt recovery failed");
        }
        let recycle_roots = self.collect_recycle_roots().await;
        match super::feed_recycle::reconcile_recycle_intents(
            &self.db,
            FeedSource::YouTube,
            &recycle_roots,
        )
        .await
        {
            Ok(n) if n > 0 => {
                info!(
                    reconciled = n,
                    "reconciled interrupted YouTube recycle intents"
                )
            }
            Ok(_) => {}
            Err(err) => {
                warn!(error = %err, "initial YouTube recycle intent reconciliation failed")
            }
        }

        let (poll_secs, sync_secs) = {
            let c = self.cfg.read().await;
            (
                c.poll_interval_secs.max(60),
                c.subscription_sync_interval_secs.max(300),
            )
        };

        let mut poll_tick = tokio::time::interval(std::time::Duration::from_secs(poll_secs));
        let mut sync_tick = tokio::time::interval(std::time::Duration::from_secs(sync_secs));
        let mut queue_tick = tokio::time::interval(std::time::Duration::from_secs(30));
        let mut retention_tick = tokio::time::interval(retention_interval);
        // A long download blocks this loop. Missed ticks must not then run as a burst.
        for tick in [
            &mut poll_tick,
            &mut sync_tick,
            &mut queue_tick,
            &mut retention_tick,
        ] {
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        }

        // Consume initial immediate ticks so startup stays fast/lightweight; queue runs on notify or 30s.
        poll_tick.tick().await;
        sync_tick.tick().await;
        retention_tick.tick().await;

        loop {
            tokio::select! {
                _ = cancel.cancelled() => {
                    debug!("youtube engine cancelled");
                    break;
                }
                _ = self.queue_notify.notified() => {
                    if let Err(e) = self.process_queue_batch(8).await {
                        warn!(error = %e, "youtube download queue pass failed");
                    }
                }
                _ = queue_tick.tick() => {
                    if let Err(e) = self.process_queue_batch(4).await {
                        warn!(error = %e, "scheduled youtube download queue pass failed");
                    }
                }
                _ = poll_tick.tick() => {
                    let auto_poll = self.resolve_oauth_creds().await.auto_poll_enabled;
                    if auto_poll {
                        tokio::select! {
                            _ = cancel.cancelled() => break,
                            result = self.poll_enabled_channels() => if let Err(e) = result {
                                warn!(error = %e, "scheduled youtube channel RSS poll failed");
                            }
                        }
                    }
                }
                _ = sync_tick.tick() => {
                    if let Ok(Some(_)) = self.db.get_primary_youtube_oauth_account().await {
                        if let Err(e) = self.sync_oauth_subscriptions().await {
                            warn!(error = %e, "scheduled youtube OAuth subscription sync failed");
                        }
                    }
                }
                _ = retention_tick.tick() => {
                    // Scheduled retention is preview only until recoverable pruning lands.
                    tokio::select! {
                        _ = cancel.cancelled() => break,
                        result = self.preview_retention() => match result {
                            Ok(candidates) if !candidates.is_empty() => info!(
                                candidates = candidates.len(),
                                "youtube retention preview found candidates; scheduled pruning is disabled"
                            ),
                            Ok(_) => {}
                            Err(e) => warn!(error = %e, "youtube retention preview failed"),
                        }
                    }
                }
            }
        }
        Ok(())
    }

    async fn resolve_oauth_creds(&self) -> ResolvedOAuthCreds {
        let cfg = self.cfg.read().await.oauth.clone();
        let kv: Option<StoredOAuthKv> = self
            .db
            .get_kv(KV_OAUTH_CFG_KEY)
            .await
            .ok()
            .flatten()
            .and_then(|v| serde_json::from_value(v).ok());

        let env_id = std::env::var("MONARR_YOUTUBE_CLIENT_ID")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let env_secret = std::env::var("MONARR_YOUTUBE_CLIENT_SECRET")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let kv_id = kv
            .as_ref()
            .map(|k| k.client_id.trim().to_string())
            .filter(|s| !s.is_empty());
        let legacy_kv_secret = kv
            .as_ref()
            .map(|k| k.client_secret.trim().to_string())
            .filter(|s| !s.is_empty() && s != "[REDACTED]");

        let vault_secret = match self.db.get_vault_secret_blob(VAULT_OAUTH_SECRET_KEY).await {
            Ok(Some(blob)) => self
                .vault
                .open(VAULT_OAUTH_SECRET_KEY, &blob.ciphertext, &blob.nonce)
                .ok()
                .map(|s| s.expose_secret().trim().to_string())
                .filter(|s| !s.is_empty()),
            _ => None,
        };

        // Best-effort transparent migration: seal legacy plaintext secret from kv_settings
        // into SecretVault and scrub plaintext from kv_settings.
        if let Some(ref legacy) = legacy_kv_secret {
            let mut migrated = vault_secret.is_some();
            if vault_secret.is_none() {
                if let Ok((ciphertext, nonce)) = self.vault.seal(VAULT_OAUTH_SECRET_KEY, legacy) {
                    if self
                        .db
                        .upsert_vault_secret(
                            VAULT_OAUTH_SECRET_KEY,
                            &ciphertext,
                            &nonce,
                            "YouTube OAuth Client Secret",
                            &mask_secret_hint(legacy),
                        )
                        .await
                        .is_ok()
                    {
                        migrated = true;
                    }
                }
            }
            if migrated {
                if let Some(ref k) = kv {
                    let scrubbed_kv = json!({
                        "client_id": k.client_id,
                        "redirect_uri": k.redirect_uri,
                        "client_type": k.client_type,
                        "default_download_enabled": k.default_download_enabled,
                        "auto_poll_enabled": k.auto_poll_enabled,
                    });
                    let _ = self.db.set_kv(KV_OAUTH_CFG_KEY, &scrubbed_kv).await;
                }
            }
        }

        let broker_url = match std::env::var(ENV_OAUTH_BROKER_URL) {
            Ok(raw) if !raw.trim().is_empty() => match validate_oauth_broker_url(&raw) {
                Ok(validated) => Some(validated),
                Err(e) => {
                    warn!(
                        env = ENV_OAUTH_BROKER_URL,
                        error = %e,
                        "ignoring invalid YouTube OAuth broker URL"
                    );
                    None
                }
            },
            _ => None,
        };

        let cfg_id = cfg.client_id.trim();
        let (client_id, credential_source) = if !cfg_id.is_empty() {
            (cfg_id.to_string(), "config".to_string())
        } else if let Some(id) = kv_id {
            (id, "vault".to_string())
        } else if let Some(id) = env_id {
            (id, "env".to_string())
        } else if broker_url.is_some() {
            (String::new(), "broker".to_string())
        } else {
            (String::new(), "youtube_tv".to_string())
        };

        let cfg_secret = cfg.client_secret.expose_secret().trim().to_string();
        let client_secret = if !cfg_secret.is_empty() && cfg_secret != "[REDACTED]" {
            cfg_secret
        } else {
            vault_secret
                .or(legacy_kv_secret)
                .or(env_secret)
                .unwrap_or_default()
        };

        let redirect_uri = cfg
            .redirect_uri
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                kv.as_ref()
                    .and_then(|k| k.redirect_uri.clone())
                    .filter(|s| !s.trim().is_empty())
            });
        let client_type = kv
            .as_ref()
            .and_then(|k| k.client_type.clone())
            .filter(|s| !s.trim().is_empty());

        let default_download_enabled = kv
            .as_ref()
            .and_then(|k| k.default_download_enabled)
            .unwrap_or(cfg.default_download_enabled);
        let auto_poll_enabled = kv
            .as_ref()
            .and_then(|k| k.auto_poll_enabled)
            .unwrap_or(cfg.auto_poll_enabled);

        ResolvedOAuthCreds {
            client_id,
            client_secret,
            redirect_uri,
            client_type,
            credential_source,
            broker_url,
            default_download_enabled,
            auto_poll_enabled,
        }
    }

    pub async fn save_oauth_config(&self, req: OAuthConfigSaveReq) -> Result<Value> {
        let parsed_json = match req.client_json.as_deref().map(str::trim) {
            Some(raw) if !raw.is_empty() => Some(parse_google_oauth_client_json(raw)?),
            _ => None,
        };

        let client_id = if !req.client_id.trim().is_empty() {
            req.client_id.trim().to_string()
        } else if let Some(ref pj) = parsed_json {
            pj.client_id.clone()
        } else {
            return Err(MonarrError::Config(
                "oauth client_id cannot be empty".into(),
            ));
        };

        let existing = self.resolve_oauth_creds().await;
        let client_secret = match req.client_secret.as_deref().map(str::trim) {
            Some(s) if !s.is_empty() && s != "[REDACTED]" => s.to_string(),
            _ => parsed_json
                .as_ref()
                .and_then(|p| p.client_secret.clone())
                .filter(|s| !s.is_empty())
                .unwrap_or(existing.client_secret),
        };
        let redirect_uri = req
            .redirect_uri
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                parsed_json
                    .as_ref()
                    .and_then(|p| p.suggested_redirect_uri.clone())
            })
            .or_else(|| {
                if parsed_json.is_some() {
                    None
                } else {
                    existing.redirect_uri
                }
            });
        let client_type = req
            .client_type
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .or_else(|| parsed_json.as_ref().map(|p| p.client_type.clone()))
            .or(existing.client_type);

        let default_download_enabled = req
            .default_download_enabled
            .unwrap_or(existing.default_download_enabled);
        let auto_poll_enabled = req.auto_poll_enabled.unwrap_or(existing.auto_poll_enabled);

        if client_secret.is_empty() {
            let _ = self.db.delete_vault_secret(VAULT_OAUTH_SECRET_KEY).await;
        } else {
            let (ciphertext, nonce) = self.vault.seal(VAULT_OAUTH_SECRET_KEY, &client_secret)?;
            self.db
                .upsert_vault_secret(
                    VAULT_OAUTH_SECRET_KEY,
                    &ciphertext,
                    &nonce,
                    "YouTube OAuth Client Secret",
                    &mask_secret_hint(&client_secret),
                )
                .await?;
        }

        // Never store plaintext client_secret in kv_settings.
        let kv_val = json!({
            "client_id": client_id,
            "redirect_uri": redirect_uri,
            "client_type": client_type,
            "default_download_enabled": default_download_enabled,
            "auto_poll_enabled": auto_poll_enabled,
        });
        self.db.set_kv(KV_OAUTH_CFG_KEY, &kv_val).await?;

        {
            let mut guard = self.cfg.write().await;
            guard.oauth = YouTubeOAuthConfig {
                client_id: client_id.clone(),
                client_secret: SecretString::new(client_secret.clone()),
                redirect_uri: redirect_uri.clone(),
                default_download_enabled,
                auto_poll_enabled,
            };
        }

        let client_secret_hint = if client_secret.is_empty() {
            Value::Null
        } else {
            json!(mask_secret_hint(&client_secret))
        };

        Ok(json!({
            "saved": true,
            "client_id": client_id,
            "client_secret_configured": !client_secret.is_empty(),
            "client_secret_hint": client_secret_hint,
            "client_type": client_type,
            "redirect_uri": redirect_uri,
            "default_download_enabled": default_download_enabled,
            "auto_poll_enabled": auto_poll_enabled,
        }))
    }

    pub async fn status(&self) -> Result<Value> {
        let creds = self.resolve_oauth_creds().await;
        let accounts = self.db.list_youtube_oauth_accounts_redacted().await?;
        let stats: YouTubeStatsRow = self.db.youtube_stats().await?;
        let (engine, yt_dlp, ffmpeg) = self.probe_engine_and_binaries().await;
        let cfg = self.cfg.read().await.clone();
        let active_count = self.active_downloads.lock().map(|g| g.len()).unwrap_or(0);
        let cookies_configured = self.cookies_configured().await;
        let presets_count = self
            .db
            .list_youtube_presets()
            .await
            .map(|p| p.len())
            .unwrap_or(0);
        let active_progress = self.active_progress_snapshot();
        let client_secret_hint = if creds.client_secret.is_empty() {
            Value::Null
        } else {
            json!(mask_secret_hint(&creds.client_secret))
        };
        let broker_configured = creds.broker_url.is_some();
        let ready_for_one_click = true;
        let recommended_flow =
            if !creds.client_id.is_empty() && creds.client_type.as_deref() == Some("web") {
                "web"
            } else {
                "device"
            };
        let active_scope = if creds.credential_source == "youtube_tv" {
            YOUTUBE_TV_OAUTH_SCOPE
        } else {
            YOUTUBE_READONLY_SCOPE
        };

        Ok(json!({
            "engine": engine,
            "binaries": {
                "yt_dlp": yt_dlp,
                "ffmpeg": ffmpeg,
            },
            "oauth": {
                "client_id": if creds.client_id.is_empty() { Value::Null } else { json!(creds.client_id) },
                "client_id_configured": !creds.client_id.is_empty(),
                "client_secret_configured": !creds.client_secret.is_empty(),
                "client_secret_hint": client_secret_hint,
                "client_type": creds.client_type,
                "credential_source": creds.credential_source,
                "broker_configured": broker_configured,
                "ready_for_one_click": ready_for_one_click,
                "recommended_flow": recommended_flow,
                "setup_links": {
                    "enable_youtube_api": SETUP_LINK_ENABLE_YOUTUBE_API,
                    "create_oauth_client": SETUP_LINK_CREATE_OAUTH_CLIENT,
                    "test_users": SETUP_LINK_TEST_USERS,
                    "takeout_youtube": SETUP_LINK_TAKEOUT_YOUTUBE,
                    "device_verification": GOOGLE_DEVICE_VERIFICATION_URL,
                },
                "redirect_uri": creds.redirect_uri,
                "default_download_enabled": creds.default_download_enabled,
                "auto_poll_enabled": creds.auto_poll_enabled,
                "scope": active_scope,
                "accounts": accounts,
            },
            "config": {
                "root_path": cfg.root_path,
                "default_quality": cfg.default_quality,
                "default_video_codec": cfg.default_video_codec,
                "default_audio_format": cfg.default_audio_format,
                "container_format": cfg.container_format,
                "sponsorblock_mode": cfg.sponsorblock_mode,
                "skip_shorts_default": cfg.skip_shorts_default,
                "min_duration_secs_default": cfg.min_duration_secs_default,
                "max_concurrent_downloads": cfg.max_concurrent_downloads,
                "download_timeout_secs": cfg.download_timeout_secs,
                "cookies_configured": cookies_configured,
                "default_preset_id": cfg.default_preset_id,
            },
            "presets_count": presets_count,
            "memory_budget": {
                "heavy_slot_permits": self.memory_budget.heavy_slot_permits,
                "medium_slot_permits": self.memory_budget.medium_slot_permits,
            },
            "stats": stats,
            "active_downloads": active_count,
            "active_progress": active_progress,
        }))
    }

    pub async fn list_presets_with_resolved(&self) -> Result<Value> {
        let cfg = self.cfg.read().await.clone();
        let rows = self.db.list_youtube_presets().await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let chain = self
                .db
                .resolve_preset_chain(&row.id)
                .await
                .unwrap_or_else(|_| vec![row.clone()]);
            let resolved = presets::ResolvedDownloadSpec::resolve(&cfg, &chain, None);
            out.push(json!({
                "preset": row,
                "resolved": resolved,
            }));
        }
        Ok(json!({ "presets": out }))
    }

    pub async fn upsert_preset(&self, input: YouTubePresetInput) -> Result<Value> {
        let cfg = self.cfg.read().await.clone();
        if let Some(ref root) = input.output_root {
            presets::validate_output_root(&cfg, Path::new(root), &[])?;
        }
        if let Some(ref tpl) = input.folder_template {
            presets::validate_template_string(tpl)?;
        }
        if let Some(ref tpl) = input.season_folder_template {
            presets::validate_template_string(tpl)?;
        }
        if let Some(ref tpl) = input.filename_template {
            presets::validate_template_string(tpl)?;
        }
        if let Some(ref sel) = input.custom_format_selector {
            presets::validate_custom_format_selector(sel)?;
        }
        presets::validate_extra_yt_dlp_args(&input.extra_yt_dlp_args)?;
        let saved = self.db.upsert_youtube_preset(&input).await?;
        let chain = self.db.resolve_preset_chain(&saved.id).await?;
        let resolved = presets::ResolvedDownloadSpec::resolve(&cfg, &chain, None);
        Ok(json!({ "preset": saved, "resolved": resolved }))
    }

    pub async fn delete_preset(&self, id: &str) -> Result<Value> {
        let deleted = self.db.delete_youtube_preset(id).await?;
        if !deleted {
            return Err(MonarrError::NotFound(format!(
                "youtube preset '{id}' not found"
            )));
        }
        Ok(json!({ "deleted": true, "id": id }))
    }

    pub async fn preview_preset_and_args(
        &self,
        preset_id: Option<&str>,
        sample_channel: Option<&str>,
        sample_title: Option<&str>,
        sample_uid: Option<&str>,
    ) -> Result<Value> {
        let cfg = self.cfg.read().await.clone();
        let chain = match preset_id {
            Some(pid) if !pid.trim().is_empty() => self.db.resolve_preset_chain(pid).await?,
            _ => match cfg.default_preset_id.as_deref() {
                Some(pid) => self.db.resolve_preset_chain(pid).await.unwrap_or_default(),
                None => presets::builtin_preset_chain("preset-plex-tv-date"),
            },
        };
        let spec = presets::ResolvedDownloadSpec::resolve(&cfg, &chain, None);
        let channel = sample_channel.unwrap_or("Example Channel");
        let ctx = presets::TemplateContext {
            subscription_name: channel.to_string(),
            uploader: channel.to_string(),
            title: sample_title.unwrap_or("Example Episode").to_string(),
            uid: sample_uid.unwrap_or("VIDEO_ID").to_string(),
            ext: spec.container.clone(),
            published_at: Utc::now(),
            season: Utc::now().year(),
            episode: (Utc::now().month() * 100 + Utc::now().day()) as i32,
            episode_numbering_mode: spec.episode_numbering_mode.clone(),
            playlist_index: Some(1),
            playlist_title: None,
        };
        let output_path = presets::render_output_path(&spec, &ctx)?;
        let args = presets::build_yt_dlp_args_from_spec(
            &cfg,
            &spec,
            "/staging/%(id)s.%(ext)s",
            &format!("https://www.youtube.com/watch?v={}", ctx.uid),
            None,
            false,
            true,
        )?;
        Ok(json!({
            "resolved": spec,
            "output_path": output_path.to_string_lossy(),
            "yt_dlp_args": args,
        }))
    }

    pub async fn import_ytdl_sub(
        &self,
        req: ytdl_sub_import::YtdlSubImportRequest,
    ) -> Result<ytdl_sub_import::YtdlSubImportReport> {
        let cfg = self.cfg.read().await.clone();
        ytdl_sub_import::execute_import(&self.db, &cfg, req).await
    }

    pub async fn probe_engine_and_binaries(
        &self,
    ) -> (YouTubeEngineStatus, BinaryStatus, BinaryStatus) {
        if let Ok(guard) = self.binary_cache.lock() {
            if let Some(ref cached) = *guard {
                if Utc::now().signed_duration_since(cached.checked_at) < ChronoDuration::seconds(60)
                {
                    return (
                        cached.engine.clone(),
                        cached.yt_dlp.clone(),
                        cached.ffmpeg.clone(),
                    );
                }
            }
        }
        let (yt_bin, ff_bin) = {
            let c = self.cfg.read().await;
            (c.yt_dlp_bin.clone(), c.ffmpeg_bin.clone())
        };
        let ext_dl = probe_one_binary(&yt_bin, "--version").await;
        let ext_mux = probe_one_binary(&ff_bin, "-version").await;
        let engine = build_engine_status(&ext_dl, &ext_mux);
        let yt_dlp = if ext_dl.available {
            ext_dl
        } else {
            BinaryStatus {
                available: true,
                version: Some("monarr-native/0.1 (pure-rust)".into()),
                bin: "native-rust-innertube".into(),
                builtin: true,
            }
        };
        let ffmpeg = if ext_mux.available {
            ext_mux
        } else {
            BinaryStatus {
                available: true,
                version: Some("monarr-native/0.1 (pure-rust)".into()),
                bin: "native-rust-mp4-remuxer".into(),
                builtin: true,
            }
        };
        if let Ok(mut guard) = self.binary_cache.lock() {
            *guard = Some(BinaryProbeCache {
                checked_at: Utc::now(),
                engine: engine.clone(),
                yt_dlp: yt_dlp.clone(),
                ffmpeg: ffmpeg.clone(),
            });
        }
        (engine, yt_dlp, ffmpeg)
    }

    pub async fn probe_binaries(&self) -> (BinaryStatus, BinaryStatus) {
        let (_, yt_dlp, ffmpeg) = self.probe_engine_and_binaries().await;
        (yt_dlp, ffmpeg)
    }

    // ---- OAuth 2.0 Device Flow & Web PKCE Flow ----

    async fn fetch_youtube_tv_oauth_identity(
        &self,
        force_refresh: bool,
    ) -> Result<YouTubeTvOAuthIdentity> {
        if !force_refresh {
            if let Some(ref cached) = *self.tv_oauth_cache.read().await {
                if Utc::now().signed_duration_since(cached.fetched_at)
                    < ChronoDuration::hours(YOUTUBE_TV_CACHE_TTL_HOURS)
                {
                    return Ok(cached.identity.clone());
                }
            }
        }

        let tv_url = {
            #[cfg(test)]
            {
                self.test_innertube_base
                    .as_deref()
                    .map(|b| format!("{b}/tv"))
                    .unwrap_or_else(|| YOUTUBE_TV_URL.to_string())
            }
            #[cfg(not(test))]
            {
                YOUTUBE_TV_URL.to_string()
            }
        };
        let resp = self
            .http
            .get(&tv_url)
            .header(reqwest::header::USER_AGENT, YOUTUBE_TV_USER_AGENT)
            .header(reqwest::header::ACCEPT_LANGUAGE, "en-US,en;q=0.9")
            .send()
            .await
            .map_err(|e| {
                MonarrError::Network(format!(
                    "youtube_tv: failed bootstrapping TV OAuth: {}",
                    monarr_kernel::http::redact_error(&e)
                ))
            })?;
        if !resp.status().is_success() {
            return Err(MonarrError::Network(format!(
                "youtube_tv: TV bootstrap returned HTTP {}",
                resp.status()
            )));
        }
        let bytes = monarr_kernel::http::read_bounded_bytes(resp, MAX_HTML_BODY_BYTES * 8).await?;
        let html = String::from_utf8_lossy(&bytes);
        let identity = parse_youtube_tv_oauth_identity(&html)?;
        *self.tv_oauth_cache.write().await = Some(CachedTvIdentity {
            identity: identity.clone(),
            fetched_at: Utc::now(),
        });
        Ok(identity)
    }

    pub async fn start_device_auth(&self) -> Result<Value> {
        let creds = self.resolve_oauth_creds().await;
        if !creds.client_id.is_empty() || creds.broker_url.is_some() {
            let (target_url, form, using_broker): (String, Vec<(&str, &str)>, bool) =
                if !creds.client_id.is_empty() {
                    (
                        GOOGLE_DEVICE_CODE_URL.to_string(),
                        vec![
                            ("client_id", creds.client_id.as_str()),
                            ("scope", YOUTUBE_READONLY_SCOPE),
                        ],
                        false,
                    )
                } else if let Some(ref broker) = creds.broker_url {
                    (
                        format!("{broker}/device/start"),
                        vec![("scope", YOUTUBE_READONLY_SCOPE)],
                        true,
                    )
                } else {
                    unreachable!()
                };

            let resp = self
                .http
                .post(&target_url)
                .form(&form)
                .send()
                .await
                .map_err(|e| {
                    MonarrError::Network(format!(
                        "google_oauth: device code request failed: {}",
                        monarr_kernel::http::redact_error(&e)
                    ))
                })?;

            let status = resp.status();
            let mut body: Value =
                monarr_kernel::http::read_bounded_json(resp, MAX_OAUTH_JSON_BYTES)
                    .await
                    .map_err(|e| {
                        MonarrError::Network(format!("google_oauth: invalid device code JSON: {e}"))
                    })?;
            let body_error = body
                .get("error")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if !status.is_success() || body_error.is_some() {
                let err_code = body_error.unwrap_or("");
                let desc = body
                    .get("error_description")
                    .and_then(Value::as_str)
                    .unwrap_or("device code rejected by Google");
                return Err(MonarrError::Network(diagnose_google_oauth_error(
                    "device",
                    err_code,
                    desc,
                    using_broker || !creds.client_secret.is_empty(),
                )));
            }
            enrich_device_auth_response(&mut body);
            return Ok(body);
        }

        // Built-in zero-GCP Dynamic YouTube TV Device OAuth flow.
        let mut tv = self.fetch_youtube_tv_oauth_identity(false).await?;
        for attempt in 0..2 {
            let device_id = Uuid::new_v4().to_string();
            let resp = self
                .http
                .post(YOUTUBE_TV_DEVICE_CODE_URL)
                .header(reqwest::header::USER_AGENT, YOUTUBE_TV_USER_AGENT)
                .json(&json!({
                    "client_id": tv.client_id,
                    "scope": YOUTUBE_TV_OAUTH_SCOPE,
                    "device_id": device_id,
                    "device_model": YOUTUBE_TV_DEVICE_MODEL,
                }))
                .send()
                .await
                .map_err(|e| {
                    MonarrError::Network(format!(
                        "youtube_tv: device code request failed: {}",
                        monarr_kernel::http::redact_error(&e)
                    ))
                })?;
            let status = resp.status();
            let mut body: Value =
                monarr_kernel::http::read_bounded_json(resp, MAX_OAUTH_JSON_BYTES)
                    .await
                    .map_err(|e| {
                        MonarrError::Network(format!("youtube_tv: invalid device code JSON: {e}"))
                    })?;
            let body_error = body
                .get("error")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if !status.is_success() || body_error.is_some() {
                let err_code = body_error.unwrap_or("");
                if err_code == "invalid_client" && attempt == 0 {
                    tv = self.fetch_youtube_tv_oauth_identity(true).await?;
                    continue;
                }
                let desc = body
                    .get("error_description")
                    .and_then(Value::as_str)
                    .unwrap_or("device code rejected by YouTube");
                return Err(MonarrError::Network(diagnose_google_oauth_error(
                    "device", err_code, desc, true,
                )));
            }
            enrich_device_auth_response(&mut body);
            return Ok(body);
        }

        Err(MonarrError::Network(
            "youtube_tv: failed to obtain device code after refreshing TV identity".into(),
        ))
    }

    pub async fn poll_device_auth(&self, device_code: &str) -> Result<Value> {
        let device_code = device_code.trim();
        if device_code.is_empty() {
            return Err(MonarrError::Config("device_code is required".into()));
        }
        let creds = self.resolve_oauth_creds().await;
        if !creds.client_id.is_empty() || creds.broker_url.is_some() {
            let (target_url, form, has_secret): (String, Vec<(&str, &str)>, bool) =
                if !creds.client_id.is_empty() {
                    let mut f: Vec<(&str, &str)> = vec![
                        ("client_id", creds.client_id.as_str()),
                        ("device_code", device_code),
                        ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                    ];
                    if !creds.client_secret.is_empty() {
                        f.push(("client_secret", creds.client_secret.as_str()));
                    }
                    (
                        GOOGLE_TOKEN_URL.to_string(),
                        f,
                        !creds.client_secret.is_empty(),
                    )
                } else if let Some(ref broker) = creds.broker_url {
                    (
                        format!("{broker}/device/poll"),
                        vec![
                            ("device_code", device_code),
                            ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                        ],
                        true,
                    )
                } else {
                    unreachable!()
                };

            let resp = self
                .http
                .post(&target_url)
                .form(&form)
                .send()
                .await
                .map_err(|e| {
                    MonarrError::Network(format!(
                        "google_oauth: device token poll failed: {}",
                        monarr_kernel::http::redact_error(&e)
                    ))
                })?;
            let status = resp.status();
            let body: Value = monarr_kernel::http::read_bounded_json(resp, MAX_OAUTH_JSON_BYTES)
                .await
                .map_err(|e| {
                    MonarrError::Network(format!("google_oauth: invalid token JSON: {e}"))
                })?;

            if let Some(err_resp) =
                classify_device_poll_response(status.is_success(), &body, has_secret)
            {
                return err_resp;
            }

            let acct = self
                .persist_token_response(&body, None, YOUTUBE_READONLY_SCOPE)
                .await?;
            return Ok(json!({
                "status": "connected",
                "account": redact_account(&acct),
            }));
        }

        // Built-in zero-GCP Dynamic YouTube TV token poll (note: returns HTTP 200 even on errors).
        let mut tv = self.fetch_youtube_tv_oauth_identity(false).await?;
        for attempt in 0..2 {
            let resp = self
                .http
                .post(YOUTUBE_TV_OAUTH_TOKEN_URL)
                .header(reqwest::header::USER_AGENT, YOUTUBE_TV_USER_AGENT)
                .json(&json!({
                    "client_id": tv.client_id,
                    "client_secret": tv.client_secret,
                    "code": device_code,
                    "grant_type": "http://oauth.net/grant_type/device/1.0",
                }))
                .send()
                .await
                .map_err(|e| {
                    MonarrError::Network(format!(
                        "youtube_tv: device token poll failed: {}",
                        monarr_kernel::http::redact_error(&e)
                    ))
                })?;
            let status = resp.status();
            let body: Value = monarr_kernel::http::read_bounded_json(resp, MAX_OAUTH_JSON_BYTES)
                .await
                .map_err(|e| {
                    MonarrError::Network(format!("youtube_tv: invalid token JSON: {e}"))
                })?;
            if body.get("error").and_then(Value::as_str) == Some("invalid_client") && attempt == 0 {
                tv = self.fetch_youtube_tv_oauth_identity(true).await?;
                continue;
            }
            if let Some(err_resp) = classify_device_poll_response(status.is_success(), &body, true)
            {
                return err_resp;
            }
            let acct = self
                .persist_token_response(&body, None, YOUTUBE_TV_OAUTH_SCOPE)
                .await?;
            return Ok(json!({
                "status": "connected",
                "account": redact_account(&acct),
            }));
        }

        Err(MonarrError::Network(
            "youtube_tv: device token poll failed after refreshing TV identity".into(),
        ))
    }

    pub async fn start_web_oauth(&self, requested_redirect_uri: Option<&str>) -> Result<Value> {
        let creds = self.resolve_oauth_creds().await;
        if creds.client_id.is_empty() {
            return Err(MonarrError::Config(
                "YouTube OAuth client_id is not configured yet".into(),
            ));
        }
        let redirect_uri = requested_redirect_uri
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or(creds.redirect_uri)
            .ok_or_else(|| {
                MonarrError::Config(
                    "redirect_uri could not be determined; pass redirect_uri or use Device Sign-In"
                        .into(),
                )
            })?;

        let state = random_b64url(32);
        let verifier = random_b64url(32);
        let challenge = pkce_s256_challenge(&verifier);

        {
            let mut guard = self
                .pending_web_oauth
                .lock()
                .map_err(|_| MonarrError::Internal("oauth state lock poisoned".into()))?;
            let cutoff = Utc::now() - ChronoDuration::minutes(15);
            guard.retain(|_, v| v.created_at >= cutoff);
            if guard.len() >= 32 {
                if let Some(oldest_k) = guard
                    .iter()
                    .min_by_key(|(_, v)| v.created_at)
                    .map(|(k, _)| k.clone())
                {
                    guard.remove(&oldest_k);
                }
            }
            guard.insert(
                state.clone(),
                PendingWebOAuth {
                    code_verifier: verifier,
                    redirect_uri: redirect_uri.clone(),
                    created_at: Utc::now(),
                },
            );
        }

        let auth_url = build_google_auth_url(&creds.client_id, &redirect_uri, &state, &challenge);
        Ok(json!({
            "auth_url": auth_url,
            "redirect_uri": redirect_uri,
            "state": state,
            "expires_in_secs": 900,
        }))
    }

    pub async fn complete_web_oauth(&self, code: &str, state: &str) -> Result<Value> {
        let code = code.trim();
        let state = state.trim();
        if code.is_empty() || state.is_empty() {
            return Err(MonarrError::Policy(
                "missing OAuth code or state parameter".into(),
            ));
        }

        let pending = {
            let mut guard = self
                .pending_web_oauth
                .lock()
                .map_err(|_| MonarrError::Internal("oauth state lock poisoned".into()))?;
            guard.remove(state)
        }
        .ok_or_else(|| MonarrError::Policy("invalid or already used OAuth state".into()))?;

        if Utc::now().signed_duration_since(pending.created_at) > ChronoDuration::minutes(15) {
            return Err(MonarrError::Policy("OAuth state expired (15m TTL)".into()));
        }

        let creds = self.resolve_oauth_creds().await;
        let mut form: Vec<(&str, &str)> = vec![
            ("code", code),
            ("client_id", creds.client_id.as_str()),
            ("redirect_uri", pending.redirect_uri.as_str()),
            ("code_verifier", pending.code_verifier.as_str()),
            ("grant_type", "authorization_code"),
        ];
        if !creds.client_secret.is_empty() {
            form.push(("client_secret", creds.client_secret.as_str()));
        }

        let resp = self
            .http
            .post(GOOGLE_TOKEN_URL)
            .form(&form)
            .send()
            .await
            .map_err(|e| {
                MonarrError::Network(format!(
                    "google_oauth: code exchange failed: {}",
                    monarr_kernel::http::redact_error(&e)
                ))
            })?;
        let status = resp.status();
        let body: Value = monarr_kernel::http::read_bounded_json(resp, MAX_OAUTH_JSON_BYTES)
            .await
            .map_err(|e| {
                MonarrError::Network(format!("google_oauth: invalid token exchange JSON: {e}"))
            })?;
        if !status.is_success() {
            let err_code = body.get("error").and_then(Value::as_str).unwrap_or("");
            let desc = body
                .get("error_description")
                .and_then(Value::as_str)
                .unwrap_or("OAuth code exchange rejected");
            return Err(MonarrError::Network(diagnose_google_oauth_error(
                "web",
                err_code,
                desc,
                !creds.client_secret.is_empty(),
            )));
        }

        let acct = self
            .persist_token_response(&body, None, YOUTUBE_READONLY_SCOPE)
            .await?;
        Ok(json!({
            "status": "connected",
            "account": redact_account(&acct),
        }))
    }

    /// Import YouTube subscriptions from Google Takeout `subscriptions.csv` or OPML XML (zero GCP).
    pub async fn import_takeout_subscriptions(&self, req: TakeoutImportReq) -> Result<Value> {
        let subs = parse_youtube_takeout_subscriptions(&req.content)?;
        let dl = req
            .download_enabled
            .unwrap_or(self.resolve_oauth_creds().await.default_download_enabled);
        let summary = self
            .db
            .import_youtube_subscriptions("takeout_csv", &subs, dl)
            .await?;
        info!(
            fetched = summary.total_fetched,
            added = summary.added,
            updated = summary.updated,
            "youtube takeout subscription import complete"
        );
        Ok(json!({
            "source": "takeout_csv",
            "default_download_enabled": dl,
            "summary": summary,
        }))
    }

    /// Sync YouTube subscriptions using sealed/configured `cookies.txt` (zero GCP).
    pub async fn sync_subscriptions_from_cookies(&self, req: CookiesSyncReq) -> Result<Value> {
        if let Some(ref raw) = req.cookies_txt {
            if !raw.trim().is_empty() {
                self.save_cookies_txt(raw).await?;
            }
        }

        let (raw_cookies, from_vault) = match self.load_vault_cookies_txt().await {
            Some(v) => (v, true),
            None => {
                let path = self.cfg.read().await.cookies_file.clone();
                match path {
                    Some(p) => (
                        tokio::task::spawn_blocking(move || read_cookies_file_bounded_sync(&p))
                            .await
                            .map_err(|e| {
                                MonarrError::Internal(format!("cookies_file read task failed: {e}"))
                            })??,
                        false,
                    ),
                    None => {
                        return Err(MonarrError::Config(
                            "No YouTube cookies.txt found. Upload your cookies.txt first.".into(),
                        ))
                    }
                }
            }
        };
        let auth_epoch = self.auth_revocation_epoch.load(Ordering::Acquire);

        let session = extract_youtube_cookie_session(&raw_cookies)?;
        if !session.has_auth_cookie {
            return Err(MonarrError::Config(
                "cookies.txt does not contain logged-in YouTube session cookies (SID/HSID/SAPISID). Export cookies while signed into YouTube.".into(),
            ));
        }

        const CHROME_UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

        let feed_channels_url = {
            #[cfg(test)]
            {
                self.test_innertube_base
                    .as_deref()
                    .map(|b| format!("{b}/feed/channels"))
                    .unwrap_or_else(|| "https://www.youtube.com/feed/channels".to_string())
            }
            #[cfg(not(test))]
            {
                "https://www.youtube.com/feed/channels".to_string()
            }
        };
        let resp = self
            .http
            .get(&feed_channels_url)
            .header(reqwest::header::COOKIE, &session.cookie_header)
            .header(reqwest::header::USER_AGENT, CHROME_UA)
            .header(reqwest::header::ACCEPT_LANGUAGE, "en-US,en;q=0.9")
            .header("X-YouTube-Client-Name", "1")
            .send()
            .await
            .map_err(|e| {
                MonarrError::Network(format!(
                    "youtube_cookies: failed fetching /feed/channels: {e}"
                ))
            })?;

        if !resp.status().is_success() {
            return Err(MonarrError::Network(format!(
                "youtube_cookies: YouTube returned HTTP {}",
                resp.status()
            )));
        }

        let bytes = monarr_kernel::http::read_bounded_bytes(resp, MAX_HTML_BODY_BYTES * 8).await?;
        let html = String::from_utf8_lossy(&bytes);

        let initial_json_str = extract_yt_initial_data_json(&html).ok_or_else(|| {
            MonarrError::Network(
                "youtube_cookies: YouTube page did not include subscription data; your cookies may be expired or signed out.".into(),
            )
        })?;
        let initial_val: Value = serde_json::from_str(&initial_json_str).map_err(|e| {
            MonarrError::Parse(format!("youtube_cookies: invalid ytInitialData JSON: {e}"))
        })?;

        let mut subs = Vec::new();
        let mut seen = HashSet::new();
        let mut next_token: Option<String> = None;
        collect_channel_renderers(&initial_val, &mut subs, &mut seen, &mut next_token);

        if let (Some(mut token), Some(api_key), Some(client_ver)) = (
            next_token.take(),
            sanitize_innertube_api_key(extract_ytcfg_str(&html, "INNERTUBE_API_KEY").as_deref()),
            extract_ytcfg_str(&html, "INNERTUBE_CLIENT_VERSION"),
        ) {
            let browse_base = {
                #[cfg(test)]
                {
                    self.test_innertube_base
                        .as_deref()
                        .unwrap_or("https://www.youtube.com")
                        .to_string()
                }
                #[cfg(not(test))]
                {
                    "https://www.youtube.com".to_string()
                }
            };
            for _ in 0..20 {
                let mut browse_req = self
                    .http
                    .post(format!("{browse_base}/youtubei/v1/browse?key={api_key}"))
                    .header(reqwest::header::COOKIE, &session.cookie_header)
                    .header(reqwest::header::USER_AGENT, CHROME_UA)
                    .header(reqwest::header::ORIGIN, "https://www.youtube.com")
                    .header(
                        reqwest::header::REFERER,
                        "https://www.youtube.com/feed/channels",
                    )
                    .header("X-YouTube-Client-Name", "1")
                    .header("X-YouTube-Client-Version", &client_ver)
                    .json(&json!({
                        "context": {
                            "client": {
                                "clientName": "WEB",
                                "clientVersion": client_ver,
                            }
                        },
                        "continuation": token,
                    }));
                if let Some(ref sapisid) = session.sapisid {
                    let ts = Utc::now().timestamp();
                    let auth = compute_sapisidhash(sapisid, "https://www.youtube.com", ts);
                    browse_req = browse_req.header(reqwest::header::AUTHORIZATION, auth);
                }
                let Ok(page_resp) = browse_req.send().await else {
                    break;
                };
                if !page_resp.status().is_success() {
                    break;
                }
                let Ok(page_val) = monarr_kernel::http::read_bounded_json::<Value>(
                    page_resp,
                    MAX_OAUTH_JSON_BYTES * 4,
                )
                .await
                else {
                    break;
                };
                let mut page_next = None;
                collect_channel_renderers(&page_val, &mut subs, &mut seen, &mut page_next);
                match page_next {
                    Some(t) if !t.is_empty() && t != token => token = t,
                    _ => break,
                }
            }
        }

        if subs.is_empty() {
            return Err(MonarrError::Network(
                "youtube_cookies: 0 subscribed channels found. Your cookies.txt may be expired, from an incognito window, or signed into an account without subscriptions.".into(),
            ));
        }

        if from_vault
            && (self.auth_revocation_epoch.load(Ordering::Acquire) != auth_epoch
                || self.load_vault_cookies_txt().await.is_none())
        {
            return Err(MonarrError::Policy(
                "youtube cookies were cleared during subscription sync".into(),
            ));
        }

        let dl = req
            .download_enabled
            .unwrap_or(self.resolve_oauth_creds().await.default_download_enabled);
        let summary = self
            .db
            .import_youtube_subscriptions("cookies_sync", &subs, dl)
            .await?;
        info!(
            fetched = summary.total_fetched,
            added = summary.added,
            updated = summary.updated,
            "youtube cookies subscription sync complete"
        );
        Ok(json!({
            "source": "cookies_sync",
            "default_download_enabled": dl,
            "summary": summary,
        }))
    }

    async fn persist_token_response(
        &self,
        token_json: &Value,
        existing_id: Option<&str>,
        default_scope: &str,
    ) -> Result<YouTubeOAuthAccountRow> {
        let access_token = token_json
            .get("access_token")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                MonarrError::Network("google_oauth: token response missing access_token".into())
            })?
            .to_string();
        let refresh_token = token_json
            .get("refresh_token")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let expires_in = token_json
            .get("expires_in")
            .and_then(Value::as_i64)
            .unwrap_or(3600);
        let raw_scope = token_json
            .get("scope")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(default_scope);
        let creds = self.resolve_oauth_creds().await;
        let is_tv_flow = is_youtube_tv_scope(default_scope)
            || should_use_tv_innertube(raw_scope, &creds.credential_source);
        // Preserve TV scope marker even when Google canonicalizes/omits gdata.youtube.com.
        let scope = if is_tv_flow && !is_youtube_tv_scope(raw_scope) {
            YOUTUBE_TV_OAUTH_SCOPE.to_string()
        } else {
            raw_scope.to_string()
        };
        let expires_at = Some(monarr_core::utc_secs_from(
            Utc::now(),
            expires_in.max(60).unsigned_abs(),
        ));

        let profile = self
            .fetch_mine_channel_profile(&access_token, is_tv_flow)
            .await
            .ok()
            .flatten();
        let now = Utc::now();
        let account_id = existing_id
            .map(str::to_string)
            .or_else(|| profile.as_ref().map(|p| format!("yt-{}", p.channel_id)))
            .unwrap_or_else(|| "yt-primary".to_string());

        let effective_refresh = if !refresh_token.is_empty() {
            refresh_token.clone()
        } else {
            self.load_oauth_tokens_from_vault(&account_id)
                .await
                .map(|(_, r)| r)
                .unwrap_or_default()
        };
        self.seal_oauth_tokens(&account_id, &access_token, &effective_refresh)
            .await?;

        let row = YouTubeOAuthAccountRow {
            id: account_id,
            account_label: profile
                .as_ref()
                .map(|p| p.title.clone())
                .unwrap_or_else(|| "YouTube Account".to_string()),
            youtube_channel_id: profile.as_ref().map(|p| p.channel_id.clone()),
            youtube_handle: profile.as_ref().and_then(|p| p.handle.clone()),
            thumbnail_url: profile.as_ref().and_then(|p| p.thumbnail_url.clone()),
            access_token: monarr_db::youtube::OAUTH_TOKEN_VAULT_SENTINEL.to_string(),
            refresh_token: monarr_db::youtube::OAUTH_TOKEN_VAULT_SENTINEL.to_string(),
            token_expires_at: expires_at,
            scope,
            status: "connected".to_string(),
            last_error: None,
            last_synced_at: None,
            created_at: now,
            updated_at: now,
        };
        self.db.upsert_youtube_oauth_account(&row).await?;
        Ok(row)
    }

    async fn seal_oauth_tokens(
        &self,
        account_id: &str,
        access_token: &str,
        refresh_token: &str,
    ) -> Result<()> {
        let key = monarr_db::youtube::youtube_oauth_vault_key(account_id);
        let payload = serde_json::to_string(&json!({
            "access_token": access_token,
            "refresh_token": refresh_token,
        }))
        .map_err(|e| MonarrError::Internal(format!("failed encoding oauth tokens: {e}")))?;
        let (ct, nonce) = self.vault.seal(&key, &payload)?;
        self.db
            .upsert_vault_secret(&key, &ct, &nonce, "YouTube OAuth Tokens", "oauth-tokens")
            .await
    }

    async fn load_oauth_tokens_from_vault(&self, account_id: &str) -> Option<(String, String)> {
        let key = monarr_db::youtube::youtube_oauth_vault_key(account_id);
        let blob = self.db.get_vault_secret_blob(&key).await.ok()??;
        let plain = self.vault.open(&key, &blob.ciphertext, &blob.nonce).ok()?;
        let val: Value = serde_json::from_str(plain.expose_secret()).ok()?;
        let access = val
            .get("access_token")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let refresh = val
            .get("refresh_token")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        Some((access, refresh))
    }

    async fn open_or_migrate_oauth_tokens(
        &self,
        acct: &YouTubeOAuthAccountRow,
    ) -> Result<(String, String)> {
        if let Some(tokens) = self.load_oauth_tokens_from_vault(&acct.id).await {
            return Ok(tokens);
        }
        let sentinel = monarr_db::youtube::OAUTH_TOKEN_VAULT_SENTINEL;
        let plain_access = if !acct.access_token.is_empty() && acct.access_token != sentinel {
            acct.access_token.clone()
        } else {
            String::new()
        };
        let plain_refresh = if !acct.refresh_token.is_empty() && acct.refresh_token != sentinel {
            acct.refresh_token.clone()
        } else {
            String::new()
        };
        if !plain_access.is_empty() || !plain_refresh.is_empty() {
            self.seal_oauth_tokens(&acct.id, &plain_access, &plain_refresh)
                .await?;
            let _ = self
                .db
                .update_youtube_oauth_tokens(
                    &acct.id,
                    sentinel,
                    Some(sentinel),
                    acct.token_expires_at,
                )
                .await;
        }
        Ok((plain_access, plain_refresh))
    }

    async fn fetch_mine_channel_profile(
        &self,
        access_token: &str,
        use_tv: bool,
    ) -> Result<Option<MineChannelProfile>> {
        if use_tv {
            return self.fetch_mine_channel_profile_tv(access_token).await;
        }
        let resp = self
            .http
            .get(YOUTUBE_CHANNELS_API)
            .bearer_auth(access_token)
            .query(&[("part", "snippet"), ("mine", "true")])
            .send()
            .await
            .map_err(|e| {
                MonarrError::Network(format!(
                    "youtube_api: channels.list failed: {}",
                    monarr_kernel::http::redact_error(&e)
                ))
            })?;
        if !resp.status().is_success() {
            return Ok(None);
        }
        let body: Value = monarr_kernel::http::read_bounded_json(resp, MAX_OAUTH_JSON_BYTES)
            .await
            .map_err(|e| {
                MonarrError::Network(format!("youtube_api: invalid channels.list JSON: {e}"))
            })?;
        let Some(first) = body
            .get("items")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
        else {
            return Ok(None);
        };
        let channel_id = first
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if channel_id.is_empty() {
            return Ok(None);
        }
        let snippet = first.get("snippet");
        let title = snippet
            .and_then(|s| s.get("title"))
            .and_then(Value::as_str)
            .unwrap_or(&channel_id)
            .to_string();
        let handle = snippet
            .and_then(|s| s.get("customUrl"))
            .and_then(Value::as_str)
            .map(str::to_string);
        let thumbnail_url = extract_best_thumbnail(snippet);
        Ok(Some(MineChannelProfile {
            channel_id,
            title,
            handle,
            thumbnail_url,
        }))
    }

    async fn fetch_mine_channel_profile_tv(
        &self,
        access_token: &str,
    ) -> Result<Option<MineChannelProfile>> {
        let tv = self.fetch_youtube_tv_oauth_identity(false).await?;
        let base_host = {
            #[cfg(test)]
            {
                self.test_innertube_base
                    .as_deref()
                    .unwrap_or("https://www.youtube.com")
                    .to_string()
            }
            #[cfg(not(test))]
            {
                "https://www.youtube.com".to_string()
            }
        };
        let url = match sanitize_innertube_api_key(tv.api_key.as_deref()) {
            Some(k) => {
                format!("{base_host}/youtubei/v1/account/account_menu?key={k}")
            }
            None => format!("{base_host}/youtubei/v1/account/account_menu"),
        };
        let clients = [
            ("TVHTML5", tv.client_version.as_str(), YOUTUBE_TV_USER_AGENT),
            (
                "WEB",
                "2.20261208.00.00",
                "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36",
            ),
        ];
        for (client_name, client_version, user_agent) in clients {
            let Ok(resp) = self
                .http
                .post(&url)
                .bearer_auth(access_token)
                .header(reqwest::header::USER_AGENT, user_agent)
                .json(&json!({
                    "context": {
                        "client": {
                            "clientName": client_name,
                            "clientVersion": client_version,
                            "hl": "en",
                            "gl": "US",
                        }
                    }
                }))
                .send()
                .await
            else {
                continue;
            };
            if !resp.status().is_success() {
                continue;
            }
            if let Ok(body) =
                monarr_kernel::http::read_bounded_json::<Value>(resp, MAX_OAUTH_JSON_BYTES).await
            {
                if let Some(profile) = parse_tv_account_menu_profile(&body) {
                    return Ok(Some(profile));
                }
            }
        }
        Ok(None)
    }

    async fn get_valid_access_token(&self, acct: &YouTubeOAuthAccountRow) -> Result<String> {
        let (stored_access, stored_refresh) = self.open_or_migrate_oauth_tokens(acct).await?;
        let needs_refresh = acct
            .token_expires_at
            .is_none_or(|exp| Utc::now() + ChronoDuration::seconds(120) >= exp);
        if !needs_refresh && !stored_access.is_empty() {
            return Ok(stored_access);
        }
        if stored_refresh.is_empty() {
            let _ = self
                .db
                .mark_youtube_oauth_status(
                    &acct.id,
                    "needs_reauth",
                    Some("missing refresh token"),
                    None,
                )
                .await;
            return Err(MonarrError::Network("google_oauth: YouTube OAuth session expired and has no refresh_token; reconnect OAuth".into()));
        }

        let creds = self.resolve_oauth_creds().await;
        let use_tv = is_youtube_tv_scope(&acct.scope)
            || (creds.client_id.is_empty() && creds.broker_url.is_none());

        let (status, body) = if use_tv {
            let mut tv = self.fetch_youtube_tv_oauth_identity(false).await?;
            let mut last = None;
            for attempt in 0..2 {
                let resp = self
                    .http
                    .post(YOUTUBE_TV_OAUTH_TOKEN_URL)
                    .header(reqwest::header::USER_AGENT, YOUTUBE_TV_USER_AGENT)
                    .json(&json!({
                        "client_id": tv.client_id,
                        "client_secret": tv.client_secret,
                        "refresh_token": stored_refresh,
                        "grant_type": "refresh_token",
                    }))
                    .send()
                    .await
                    .map_err(|e| {
                        MonarrError::Network(format!(
                            "youtube_tv: token refresh failed: {}",
                            monarr_kernel::http::redact_error(&e)
                        ))
                    })?;
                let st = resp.status();
                let b: Value = monarr_kernel::http::read_bounded_json(resp, MAX_OAUTH_JSON_BYTES)
                    .await
                    .map_err(|e| {
                        MonarrError::Network(format!("youtube_tv: invalid refresh JSON: {e}"))
                    })?;
                if b.get("error").and_then(Value::as_str) == Some("invalid_client") && attempt == 0
                {
                    tv = self.fetch_youtube_tv_oauth_identity(true).await?;
                    continue;
                }
                last = Some((st, b));
                break;
            }
            last.ok_or_else(|| {
                MonarrError::Network(
                    "youtube_tv: token refresh failed after refreshing TV identity".into(),
                )
            })?
        } else {
            let (target_url, form): (String, Vec<(&str, &str)>) = if !creds.client_id.is_empty() {
                let mut f: Vec<(&str, &str)> = vec![
                    ("client_id", creds.client_id.as_str()),
                    ("refresh_token", stored_refresh.as_str()),
                    ("grant_type", "refresh_token"),
                ];
                if !creds.client_secret.is_empty() {
                    f.push(("client_secret", creds.client_secret.as_str()));
                }
                (GOOGLE_TOKEN_URL.to_string(), f)
            } else if let Some(ref broker) = creds.broker_url {
                (
                    format!("{broker}/token/refresh"),
                    vec![
                        ("refresh_token", stored_refresh.as_str()),
                        ("grant_type", "refresh_token"),
                    ],
                )
            } else {
                unreachable!()
            };

            let resp = self
                .http
                .post(&target_url)
                .form(&form)
                .send()
                .await
                .map_err(|e| {
                    MonarrError::Network(format!(
                        "google_oauth: token refresh failed: {}",
                        monarr_kernel::http::redact_error(&e)
                    ))
                })?;
            let st = resp.status();
            let b: Value = monarr_kernel::http::read_bounded_json(resp, MAX_OAUTH_JSON_BYTES)
                .await
                .map_err(|e| {
                    MonarrError::Network(format!("google_oauth: invalid refresh JSON: {e}"))
                })?;
            (st, b)
        };

        let body_error = body
            .get("error")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if !status.is_success() || body_error.is_some() {
            let err_code = body_error.unwrap_or("refresh_failed");
            let msg = body
                .get("error_description")
                .and_then(Value::as_str)
                .unwrap_or(err_code);
            let next_status = if err_code == "invalid_grant" {
                "needs_reauth"
            } else {
                "error"
            };
            let _ = self
                .db
                .mark_youtube_oauth_status(&acct.id, next_status, Some(msg), None)
                .await;
            return Err(MonarrError::Network(format!(
                "google_oauth: OAuth refresh failed ({err_code}): {msg}"
            )));
        }

        let access_token = body
            .get("access_token")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                MonarrError::Network("google_oauth: refresh response missing access_token".into())
            })?
            .to_string();
        let new_refresh = body.get("refresh_token").and_then(Value::as_str);
        let effective_refresh = new_refresh
            .filter(|s| !s.is_empty())
            .unwrap_or(stored_refresh.as_str());
        let expires_in = body
            .get("expires_in")
            .and_then(Value::as_i64)
            .unwrap_or(3600);
        let exp = Some(monarr_core::utc_secs_from(
            Utc::now(),
            expires_in.max(60).unsigned_abs(),
        ));
        self.seal_oauth_tokens(&acct.id, &access_token, effective_refresh)
            .await?;
        let sentinel = monarr_db::youtube::OAUTH_TOKEN_VAULT_SENTINEL;
        self.db
            .update_youtube_oauth_tokens(&acct.id, sentinel, Some(sentinel), exp)
            .await?;
        Ok(access_token)
    }

    pub async fn disconnect_oauth(&self, account_id: Option<&str>) -> Result<Value> {
        let target = match account_id {
            Some(id) => self.db.get_youtube_oauth_account(id).await?,
            None => self.db.get_primary_youtube_oauth_account().await?,
        };
        let Some(acct) = target else {
            return Ok(json!({ "disconnected": false, "reason": "no connected account" }));
        };
        self.auth_revocation_epoch.fetch_add(1, Ordering::AcqRel);
        *self.tv_oauth_cache.write().await = None;
        if let Ok(mut pending) = self.pending_web_oauth.lock() {
            pending.clear();
        }
        // Best-effort remote token revocation before removing local vault secrets.
        if let Ok((access_tok, refresh_tok)) = self.open_or_migrate_oauth_tokens(&acct).await {
            let token_to_revoke = if !refresh_tok.is_empty() {
                refresh_tok
            } else {
                access_tok
            };
            if !token_to_revoke.is_empty() {
                let revoke_res = self
                    .http
                    .post("https://oauth2.googleapis.com/revoke")
                    .timeout(std::time::Duration::from_secs(5))
                    .form(&[("token", token_to_revoke.as_str())])
                    .send()
                    .await;
                if let Err(err) = revoke_res {
                    let safe = monarr_kernel::http::redact_error(&err);
                    warn!(account_id = %acct.id, error = %safe, "best-effort Google OAuth revocation failed");
                }
            }
        }
        let vault_key = monarr_db::youtube::youtube_oauth_vault_key(&acct.id);
        let _ = self.db.delete_vault_secret(&vault_key).await;
        let deleted = self.db.delete_youtube_oauth_account(&acct.id).await?;
        Ok(json!({
            "disconnected": deleted,
            "account_id": acct.id,
        }))
    }

    /// Sync all subscriptions from the linked YouTube account into `youtube_channels`.
    /// New channels default to `download_enabled = oauth.default_download_enabled` (false by default).
    pub async fn sync_oauth_subscriptions(&self) -> Result<Value> {
        let mut acct = self
            .db
            .get_primary_youtube_oauth_account()
            .await?
            .ok_or_else(|| {
                MonarrError::Config("no connected YouTube OAuth account; sign in first".into())
            })?;
        let auth_epoch = self.auth_revocation_epoch.load(Ordering::Acquire);
        let access_token = self.get_valid_access_token(&acct).await?;
        let creds = self.resolve_oauth_creds().await;
        let use_tv = should_use_tv_innertube(&acct.scope, &creds.credential_source);

        if use_tv && acct.account_label == "YouTube Account" {
            if let Ok(Some(profile)) = self.fetch_mine_channel_profile_tv(&access_token).await {
                acct.account_label = profile.title;
                acct.youtube_channel_id = Some(profile.channel_id);
                acct.youtube_handle = profile.handle;
                acct.thumbnail_url = profile.thumbnail_url;
                if !is_youtube_tv_scope(&acct.scope) {
                    acct.scope = YOUTUBE_TV_OAUTH_SCOPE.to_string();
                }
                acct.updated_at = Utc::now();
                if self.auth_revocation_epoch.load(Ordering::Acquire) == auth_epoch
                    && self
                        .db
                        .get_youtube_oauth_account(&acct.id)
                        .await
                        .ok()
                        .flatten()
                        .is_some()
                {
                    let _ = self.db.upsert_youtube_oauth_account(&acct).await;
                }
            }
        }

        let fetched = if use_tv {
            self.fetch_tv_subscriptions(&access_token).await
        } else {
            self.fetch_api_subscriptions(&access_token).await
        };
        if self.auth_revocation_epoch.load(Ordering::Acquire) != auth_epoch
            || self.db.get_youtube_oauth_account(&acct.id).await?.is_none()
        {
            return Err(MonarrError::Policy(
                "youtube oauth account disconnected during subscription sync".into(),
            ));
        }
        let subs = match fetched {
            Ok(rows) => rows,
            Err(error) => {
                let _ = self
                    .db
                    .mark_youtube_oauth_status(&acct.id, "error", Some(&error.to_string()), None)
                    .await;
                return Err(error);
            }
        };
        let summary = if use_tv {
            self.db
                .merge_oauth_youtube_channels(&acct.id, &subs, creds.default_download_enabled)
                .await?
        } else {
            self.db
                .sync_oauth_youtube_channels(&acct.id, &subs, creds.default_download_enabled)
                .await?
        };

        info!(
            account = %acct.account_label,
            fetched = summary.total_fetched,
            added = summary.added,
            updated = summary.updated,
            unsubscribed = summary.marked_unsubscribed,
            "youtube oauth subscription sync complete"
        );

        Ok(json!({
            "account_id": acct.id,
            "account_label": acct.account_label,
            "default_download_enabled": creds.default_download_enabled,
            "summary": summary,
        }))
    }

    async fn fetch_api_subscriptions(
        &self,
        access_token: &str,
    ) -> Result<Vec<OAuthSubscriptionInput>> {
        let mut snapshot = SubscriptionSnapshot::default();
        let mut page_token: Option<String> = None;
        let subs_url = {
            #[cfg(test)]
            {
                self.test_api_base
                    .as_deref()
                    .map(|b| format!("{b}/youtube/v3/subscriptions"))
                    .unwrap_or_else(|| YOUTUBE_SUBSCRIPTIONS_API.to_string())
            }
            #[cfg(not(test))]
            {
                YOUTUBE_SUBSCRIPTIONS_API.to_string()
            }
        };
        for _ in 0..100 {
            let mut req = self.http.get(&subs_url).bearer_auth(access_token).query(&[
                ("part", "snippet"),
                ("mine", "true"),
                ("maxResults", "50"),
            ]);
            if let Some(ref pt) = page_token {
                req = req.query(&[("pageToken", pt.as_str())]);
            }
            let resp = req.send().await.map_err(|e| {
                MonarrError::Network(format!(
                    "youtube_api: subscriptions.list failed: {}",
                    monarr_kernel::http::redact_error(&e)
                ))
            })?;
            let status = resp.status();
            let body: Value =
                monarr_kernel::http::read_bounded_json(resp, MAX_OAUTH_JSON_BYTES * 4)
                    .await
                    .map_err(|e| {
                        MonarrError::Network(format!(
                            "youtube_api: invalid subscriptions.list JSON: {e}"
                        ))
                    })?;
            if !status.is_success() {
                return Err(MonarrError::Network(format!(
                    "youtube_api: subscriptions.list returned {status}"
                )));
            }
            page_token = snapshot.consume(&body)?;
            if page_token.is_none() {
                return Ok(snapshot.rows);
            }
        }
        Err(MonarrError::Network(
            "youtube_api: subscription pagination limit reached".into(),
        ))
    }

    /// Fetch subscribed channels via InnerTube (`FEchannels` / `FEsubscriptions` / `guide`) using
    /// the YouTube TV OAuth bearer token.
    /// Safety invariant: this token is used strictly for lightweight browse/guide/account_menu
    /// calls, NEVER for video downloads.
    async fn fetch_tv_subscriptions(
        &self,
        access_token: &str,
    ) -> Result<Vec<OAuthSubscriptionInput>> {
        let tv = self.fetch_youtube_tv_oauth_identity(false).await?;
        let key_suffix = match sanitize_innertube_api_key(tv.api_key.as_deref()) {
            Some(k) => format!("?key={k}"),
            None => String::new(),
        };
        let base_host = {
            #[cfg(test)]
            {
                self.test_innertube_base
                    .as_deref()
                    .unwrap_or("https://www.youtube.com")
                    .to_string()
            }
            #[cfg(not(test))]
            {
                "https://www.youtube.com".to_string()
            }
        };
        let browse_url = format!("{base_host}/youtubei/v1/browse{key_suffix}");
        let guide_url = format!("{base_host}/youtubei/v1/guide{key_suffix}");

        const WEB_UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

        // Try TVHTML5 first (native client for TV OAuth bearer tokens), then WEB fallbacks.
        let strategies: [(&str, Option<&str>, &str, &str, &str); 5] = [
            (
                &browse_url,
                Some("FEchannels"),
                "TVHTML5",
                tv.client_version.as_str(),
                YOUTUBE_TV_USER_AGENT,
            ),
            (
                &browse_url,
                Some("FEsubscriptions"),
                "TVHTML5",
                tv.client_version.as_str(),
                YOUTUBE_TV_USER_AGENT,
            ),
            (
                &guide_url,
                None,
                "TVHTML5",
                tv.client_version.as_str(),
                YOUTUBE_TV_USER_AGENT,
            ),
            (
                &browse_url,
                Some("FEchannels"),
                "WEB",
                "2.20261208.00.00",
                WEB_UA,
            ),
            (&guide_url, None, "WEB", "2.20261208.00.00", WEB_UA),
        ];

        let mut last_error: Option<String> = None;

        for (endpoint_url, browse_id, client_name, client_version, user_agent) in strategies {
            let mut subs = Vec::new();
            let mut seen = HashSet::new();
            let mut continuation: Option<String> = None;
            let mut tokens = HashSet::new();
            let max_pages = if browse_id.is_some() { 30 } else { 1 };

            for _page in 0..max_pages {
                let mut payload = json!({
                    "context": {
                        "client": {
                            "clientName": client_name,
                            "clientVersion": client_version,
                            "hl": "en",
                            "gl": "US",
                        }
                    }
                });
                if let Some(ref tok) = continuation {
                    payload["continuation"] = json!(tok);
                } else if let Some(bid) = browse_id {
                    payload["browseId"] = json!(bid);
                }

                let resp = match self
                    .http
                    .post(endpoint_url)
                    .bearer_auth(access_token)
                    .header(reqwest::header::USER_AGENT, user_agent)
                    .json(&payload)
                    .send()
                    .await
                {
                    Ok(r) => r,
                    Err(e) => {
                        last_error = Some(format!(
                            "youtube_tv: InnerTube request failed: {}",
                            e.without_url()
                        ));
                        break;
                    }
                };
                let status = resp.status();
                let Ok(body) =
                    monarr_kernel::http::read_bounded_json::<Value>(resp, MAX_OAUTH_JSON_BYTES * 4)
                        .await
                else {
                    last_error = Some("youtube_tv: invalid InnerTube JSON response".into());
                    break;
                };
                if !status.is_success() {
                    let msg = body
                        .get("error")
                        .and_then(|e| e.get("message"))
                        .and_then(Value::as_str)
                        .unwrap_or("YouTube InnerTube request returned an error");
                    last_error = Some(format!("youtube_tv: {msg}"));
                    break;
                }
                let before = subs.len();
                let mut next_token = None;
                collect_channel_renderers(&body, &mut subs, &mut seen, &mut next_token);
                if body.get("error").is_some() {
                    last_error =
                        Some("youtube_tv: missing or unrecognized subscription page".into());
                    break;
                }
                if subs.len() == before {
                    // Valid empty FEchannels response represents a signed-in account with 0 subscriptions.
                    if browse_id == Some("FEchannels")
                        && subs.is_empty()
                        && next_token.is_none()
                        && body.get("contents").is_some()
                    {
                        return Ok(Vec::new());
                    }
                    last_error =
                        Some("youtube_tv: missing or unrecognized subscription page".into());
                    break;
                }
                match next_token {
                    None => return Ok(subs),
                    Some(t) if tokens.insert(t.clone()) => continuation = Some(t),
                    _ => {
                        last_error = Some("youtube_tv: repeated continuation".into());
                        break;
                    }
                }
            }
        }
        Err(MonarrError::Network(last_error.unwrap_or_else(|| {
            "youtube_tv: incomplete subscription snapshot".into()
        })))
    }

    // ---- Channels & Selection ----

    pub async fn list_channels(
        &self,
        q: Option<&str>,
        download_enabled: Option<bool>,
        source: Option<&str>,
        limit: usize,
        offset: usize,
    ) -> Result<Value> {
        let (items, total) = self
            .db
            .list_youtube_channels(q, download_enabled, source, limit, offset)
            .await?;
        Ok(json!({
            "total": total,
            "count": items.len(),
            "limit": limit,
            "offset": offset,
            "items": items,
        }))
    }

    pub async fn add_channel(&self, req: AddChannelReq) -> Result<Value> {
        self.add_searched_channel(req, None).await
    }

    pub async fn add_searched_channel(
        &self,
        req: AddChannelReq,
        official_query: Option<&str>,
    ) -> Result<Value> {
        let raw = req.input.trim();
        if raw.is_empty() {
            return Err(MonarrError::Config("channel input cannot be empty".into()));
        }
        if let Some(ref root_override) = req.root_path_override {
            let cfg = self.cfg.read().await.clone();
            presets::validate_output_root(&cfg, Path::new(root_override), &[])?;
        }
        let resolved = if let Some(query) = official_query {
            // Recheck the association immediately before writing. Pin both the ID
            // and the displayed name to the directory, never a submitted handle.
            self.confirm_feed(query, raw).await?
        } else {
            self.resolve_channel_input(raw).await?
        };
        let download_enabled = req.download_enabled.unwrap_or(true);
        let download_after = if download_enabled && req.backfill_limit.is_none() {
            Some(Utc::now())
        } else {
            None
        };
        let channel = if let Some(ref pl_id) = resolved.playlist_id {
            let pl = self
                .db
                .upsert_manual_youtube_playlist(
                    &resolved.channel_id,
                    pl_id,
                    &resolved.channel_url,
                    &resolved.title,
                    resolved.thumbnail_url.as_deref(),
                    req.preset_id.as_deref(),
                    download_enabled,
                    download_after,
                )
                .await?;
            if req.bucket_id.is_some() || req.root_path_override.is_some() {
                self.db
                    .update_youtube_channel(
                        &pl.channel_id,
                        YouTubeChannelPatch {
                            bucket_id: req.bucket_id.as_ref().map(|b| Some(b.clone())),
                            root_path_override: req
                                .root_path_override
                                .as_ref()
                                .map(|r| Some(r.clone())),
                            ..Default::default()
                        },
                    )
                    .await?;
            }
            pl
        } else {
            let ch = self
                .db
                .upsert_manual_youtube_channel(
                    &resolved.channel_id,
                    &resolved.title,
                    resolved.handle.as_deref(),
                    &resolved.channel_url,
                    resolved.thumbnail_url.as_deref(),
                    download_enabled,
                    download_after,
                )
                .await?;
            if req.preset_id.is_some()
                || resolved.fanart_url.is_some()
                || req.bucket_id.is_some()
                || req.root_path_override.is_some()
            {
                self.db
                    .update_youtube_channel(
                        &ch.channel_id,
                        YouTubeChannelPatch {
                            preset_id: req.preset_id.as_ref().map(|p| Some(p.clone())),
                            fanart_url: resolved.fanart_url.as_ref().map(|u| Some(u.clone())),
                            bucket_id: req.bucket_id.as_ref().map(|b| Some(b.clone())),
                            root_path_override: req
                                .root_path_override
                                .as_ref()
                                .map(|r| Some(r.clone())),
                            ..Default::default()
                        },
                    )
                    .await?;
            }
            ch
        };

        let mut poll_result = Value::Null;
        if download_enabled || req.backfill_limit.is_some() {
            if let Ok(pr) = self
                .poll_channel(&channel.channel_id, req.backfill_limit)
                .await
            {
                poll_result = pr;
            }
        }
        let fresh = self
            .db
            .get_youtube_channel(&channel.channel_id)
            .await?
            .unwrap_or(channel);

        Ok(json!({
            "channel": fresh,
            "poll": poll_result,
        }))
    }

    pub async fn update_channel(
        &self,
        channel_id: &str,
        patch: YouTubeChannelPatch,
    ) -> Result<YouTubeChannelRow> {
        let cfg = self.cfg.read().await.clone();
        if let Some(Some(ref root)) = patch.root_path_override {
            presets::validate_output_root(&cfg, Path::new(root), &[])?;
        }
        if let Some(Some(ref tpl)) = patch.folder_template_override {
            presets::validate_template_string(tpl)?;
        }
        if let Some(Some(ref tpl)) = patch.season_folder_template_override {
            presets::validate_template_string(tpl)?;
        }
        if let Some(Some(ref tpl)) = patch.filename_template_override {
            presets::validate_template_string(tpl)?;
        }
        if let Some(Some(ref sel)) = patch.custom_format_selector {
            presets::validate_custom_format_selector(sel)?;
        }
        let updated = self
            .db
            .update_youtube_channel(channel_id, patch)
            .await?
            .ok_or_else(|| {
                MonarrError::NotFound(format!("youtube channel '{channel_id}' not found"))
            })?;
        Ok(updated)
    }

    pub async fn bulk_select_channels(
        &self,
        channel_ids: &[String],
        download_enabled: bool,
        set_cutoff_if_empty: bool,
    ) -> Result<Value> {
        let updated = self
            .db
            .bulk_set_youtube_channels_download(channel_ids, download_enabled, set_cutoff_if_empty)
            .await?;
        Ok(json!({
            "updated": updated,
            "download_enabled": download_enabled,
        }))
    }

    pub async fn delete_channel(&self, channel_id: &str) -> Result<Value> {
        if let Ok(guard) = self.active_download_tokens.lock() {
            for (cid, token) in guard.values() {
                if cid.as_deref() == Some(channel_id) {
                    token.cancel();
                }
            }
        }
        let deleted = self.db.delete_youtube_channel(channel_id).await?;
        if !deleted {
            return Err(MonarrError::NotFound(format!(
                "youtube channel '{channel_id}' not found"
            )));
        }
        Ok(json!({ "deleted": true, "channel_id": channel_id }))
    }

    /// Inspect video -> playlist_occurrences -> catalog -> media_file -> revision -> publication receipt provenance across reopens.
    pub async fn video_provenance(&self, video_id: &str) -> Result<Value> {
        let video = self.db.get_youtube_video(video_id).await?.ok_or_else(|| {
            MonarrError::NotFound(format!("youtube video '{video_id}' not found"))
        })?;
        let channel = match video.channel_id.as_deref() {
            Some(cid) => self.db.get_youtube_channel(cid).await?,
            None => None,
        };
        let media_file = if let Some(ref mf_id) = video.media_file_id {
            self.db.get_media_file(mf_id).await?
        } else {
            None
        };
        let mf_id_for_conn = video.media_file_id.clone();
        let fp_for_conn = video.file_path.clone();
        let vid_rev = video_id.to_string();
        let playlist_id_for_conn = channel.as_ref().and_then(|c| c.playlist_id.clone());
        let (revision, occurrences, publication_receipt, recycle_prov) = self
            .db
            .with_conn(move |conn| {
                let rev: Option<(String, String)> = if let Some(ref mf_id) = mf_id_for_conn {
                    conn.query_row(
                        "SELECT lower(hex(sha256)), stat_token FROM media_file_revisions WHERE media_file_id = ?1",
                        params![mf_id],
                        |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))?
                } else {
                    None
                };
                let mut occ_stmt = conn
                    .prepare(
                        "SELECT account, provider, source, occurrence_id, position
                         FROM playlist_occurrences
                         WHERE video_id = ?1
                         ORDER BY position IS NULL ASC, position ASC, occurrence_id ASC",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let occs = occ_stmt
                    .query_map(params![&vid_rev], |r| {
                        Ok(json!({
                            "account": r.get::<_, String>(0)?,
                            "provider": r.get::<_, String>(1)?,
                            "source": r.get::<_, String>(2)?,
                            "occurrence_id": r.get::<_, String>(3)?,
                            "position": r.get::<_, Option<i64>>(4)?,
                        }))
                    })
                    .map_err(|e| MonarrError::Database(e.to_string()))?
                    .collect::<std::result::Result<Vec<_>, _>>()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let receipt: Option<Value> = if let Some(ref fp) = fp_for_conn {
                    let mut h = Sha256::new();
                    h.update(fp.as_bytes());
                    let key = format!("publication.youtube.v1.{}", hex::encode(h.finalize()));
                    conn.query_row(
                        "SELECT value_json FROM kv_settings WHERE key = ?1",
                        params![key],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))?
                    .and_then(|s| serde_json::from_str(&s).ok())
                } else {
                    None
                };
                let recycled = lookup_recycle_provenance_tx(conn, FeedSource::YouTube, &vid_rev)?;
                Ok((rev, occs, receipt, recycled))
            })
            .await?;

        let primary_active_occ = occurrences
            .iter()
            .find(|o| {
                !o["position"].is_null()
                    && playlist_id_for_conn
                        .as_deref()
                        .is_none_or(|pl| o["source"].as_str() == Some(pl))
            })
            .and_then(|o| o["occurrence_id"].as_str().map(ToOwned::to_owned));
        let occurrence_id = recycle_prov
            .as_ref()
            .and_then(|r| r.occurrence_id.clone())
            .or(primary_active_occ)
            .unwrap_or_else(|| {
                format!(
                    "youtube:{}:{}",
                    video.channel_id.as_deref().unwrap_or("adhoc"),
                    video.video_id
                )
            });
        let eff_media_file_id = video
            .media_file_id
            .clone()
            .or_else(|| recycle_prov.as_ref().and_then(|r| r.media_file_id.clone()));
        let eff_file_path = video
            .file_path
            .clone()
            .or_else(|| recycle_prov.as_ref().and_then(|r| r.file_path.clone()));
        let eff_sha256_hex = revision
            .as_ref()
            .map(|(s, _)| s.clone())
            .or_else(|| recycle_prov.as_ref().and_then(|r| r.sha256_hex.clone()));
        let eff_stat_token = revision
            .as_ref()
            .map(|(_, t)| t.clone())
            .or_else(|| recycle_prov.as_ref().and_then(|r| r.stat_token.clone()));
        let eff_revision_id =
            format_revision_id(eff_media_file_id.as_deref(), eff_sha256_hex.as_deref())
                .or_else(|| recycle_prov.as_ref().and_then(|r| r.revision_id.clone()));
        let eff_receipt_id = recycle_prov
            .as_ref()
            .and_then(|r| r.receipt_id.clone())
            .or_else(|| {
                eff_file_path.as_deref().map(|p| {
                    canonical_receipt_id(
                        FeedSource::YouTube,
                        &video.video_id,
                        p,
                        eff_media_file_id.as_deref(),
                    )
                })
            });
        let eff_catalog_item_id = media_file
            .as_ref()
            .map(|m| m.catalog_item_id.clone())
            .or_else(|| {
                recycle_prov
                    .as_ref()
                    .and_then(|r| r.catalog_item_id.clone())
            })
            .or_else(|| channel.as_ref().and_then(|c| c.catalog_item_id.clone()));

        Ok(json!({
            "source": "youtube",
            "video_id": video.video_id,
            "channel_id": video.channel_id,
            "source_kind": channel.as_ref().map(|c| c.source_kind.clone()),
            "playlist_id": channel.as_ref().and_then(|c| c.playlist_id.clone()),
            "occurrence_id": occurrence_id,
            "receipt_id": eff_receipt_id,
            "recycle_operation_id": recycle_prov.as_ref().and_then(|r| r.committed_operation_id.clone()),
            "restored_operation_id": recycle_prov.as_ref().and_then(|r| r.restored_operation_id.clone()),
            "status": video.status,
            "catalog_item_id": eff_catalog_item_id,
            "media_file_id": eff_media_file_id,
            "revision_id": eff_revision_id,
            "file_path": eff_file_path,
            "sha256_hex": eff_sha256_hex,
            "stat_token": eff_stat_token,
            "occurrences": occurrences,
            "publication_receipt": publication_receipt,
        }))
    }

    pub async fn restore_recycled_video_with_auth<F, Fut>(
        &self,
        video_id: &str,
        operation: &str,
        occurrence_id: &str,
        receipt_id: &str,
        dry_run: bool,
        authorize_commit: F,
    ) -> Result<Value>
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = Result<()>>,
    {
        let video = self.db.get_youtube_video(video_id).await?.ok_or_else(|| {
            MonarrError::NotFound(format!("youtube video '{video_id}' not found"))
        })?;
        let channel = match video.channel_id.as_deref() {
            Some(cid) => self.db.get_youtube_channel(cid).await?,
            None => None,
        };
        let cfg = self.cfg.read().await.clone();
        let spec = self.resolve_effective_spec(&cfg, channel.as_ref()).await;
        presets::validate_output_root(&cfg, &spec.output_root, &[])?;
        let allowed_roots = [spec.output_root];
        restore_staged_feed_output_with_auth(
            &self.db,
            operation,
            dry_run,
            RestoreBinding {
                expected_source: FeedSource::YouTube,
                expected_item_id: video_id,
                expected_occurrence_id: occurrence_id,
                expected_receipt_id: receipt_id,
                allowed_roots: &allowed_roots,
            },
            authorize_commit,
        )
        .await
    }

    pub async fn restore_recycled_video(
        &self,
        video_id: &str,
        operation: &str,
        occurrence_id: &str,
        receipt_id: &str,
        dry_run: bool,
    ) -> Result<Value> {
        self.restore_recycled_video_with_auth(
            video_id,
            operation,
            occurrence_id,
            receipt_id,
            dry_run,
            || std::future::ready(Ok(())),
        )
        .await
    }

    // ---- RSS Polling & Backfill ----

    pub async fn poll_enabled_channels(&self) -> Result<Value> {
        let _guard = self
            .poll_lock
            .try_lock()
            .map_err(|_| MonarrError::Policy("YouTube poll already running".into()))?;
        let library = &tokio::sync::OnceCell::new();
        poll_inventory(
            &self.db,
            PollInventory::YouTube,
            &self.queue_notify,
            |id| async move {
                let result = self.poll_channel_inner(&id, None, true, library).await;
                tokio::time::sleep(Duration::from_millis(250)).await;
                result
            },
        )
        .await
    }

    pub async fn poll_channel(
        &self,
        channel_id: &str,
        backfill_limit: Option<usize>,
    ) -> Result<Value> {
        self.poll_channel_inner(
            channel_id,
            backfill_limit,
            false,
            &tokio::sync::OnceCell::new(),
        )
        .await
    }

    async fn poll_channel_inner(
        &self,
        channel_id: &str,
        backfill_limit: Option<usize>,
        enabled_only: bool,
        library: &tokio::sync::OnceCell<HashSet<String>>,
    ) -> Result<Value> {
        let channel = self
            .db
            .get_youtube_channel(channel_id)
            .await?
            .ok_or_else(|| {
                MonarrError::NotFound(format!("youtube channel '{channel_id}' not found"))
            })?;
        if enabled_only && !channel.download_enabled {
            return Ok(json!({"disabled": true}));
        }
        let cfg = self.cfg.read().await.clone();

        let is_playlist = channel.source_kind == "playlist";
        let playlist_source_id = channel
            .playlist_id
            .as_deref()
            .unwrap_or(&channel.channel_id);
        let feed_url = if is_playlist {
            format!("https://www.youtube.com/feeds/videos.xml?playlist_id={playlist_source_id}")
        } else {
            format!("https://www.youtube.com/feeds/videos.xml?channel_id={channel_id}")
        };

        #[cfg(test)]
        let feed_url = self
            .test_api_base
            .as_ref()
            .map(|base| feed_url.replacen("https://www.youtube.com", base, 1))
            .unwrap_or(feed_url);

        // Playlist membership reconciles against the ordered InnerTube snapshot only.
        // Atom and yt-dlp results still drive discovery but never touch membership.
        let playlist_plan = if is_playlist {
            match self
                .observe_playlist_snapshot(&channel, playlist_source_id)
                .await
            {
                Ok(plan) => plan,
                Err(e) => {
                    let _ = self
                        .db
                        .mark_youtube_channel_polled(
                            &channel.channel_id,
                            None,
                            Some(&e.to_string()),
                        )
                        .await;
                    return Err(e);
                }
            }
        } else {
            None
        };

        let mut entries_with_idx: Vec<(YouTubeAtomEntry, Option<i32>)> = match self
            .fetch_atom_entries(&feed_url)
            .await
        {
            Ok(list) => list
                .into_iter()
                .enumerate()
                .map(|(i, e)| {
                    let pl_idx = is_playlist.then_some((i + 1) as i32);
                    (e, pl_idx)
                })
                .collect(),
            Err(e) => {
                let _ = self
                    .db
                    .mark_youtube_channel_polled(&channel.channel_id, None, Some(&e.to_string()))
                    .await;
                return Err(e);
            }
        };
        if let Some(plan) = playlist_plan.as_ref() {
            for (entry, playlist_index) in entries_with_idx.iter_mut() {
                if let Some(position) = plan.position_of(&entry.video_id) {
                    *playlist_index = Some(position);
                }
            }
        }

        if let Some(limit) = backfill_limit {
            let capped = limit.clamp(1, 200);
            let extra: Vec<(YouTubeAtomEntry, Option<i32>)> =
                if let Some(plan) = playlist_plan.as_ref() {
                    plan.discoveries.iter().take(capped).cloned().collect()
                } else {
                    let source_url = if is_playlist {
                        channel
                            .playlist_url
                            .clone()
                            .unwrap_or_else(|| channel.channel_url.clone())
                    } else {
                        format!(
                            "https://www.youtube.com/channel/{}/videos",
                            channel.channel_id
                        )
                    };
                    self.fetch_backfill_entries_for_url(&source_url, capped)
                        .await
                        .map(|list| {
                            list.into_iter()
                                .enumerate()
                                .map(|(idx, item)| (item, is_playlist.then_some((idx + 1) as i32)))
                                .collect()
                        })
                        .unwrap_or_default()
                };
            let mut seen: HashSet<String> = entries_with_idx
                .iter()
                .map(|(e, _)| e.video_id.clone())
                .collect();
            for (item, pl_idx) in extra {
                if seen.insert(item.video_id.clone()) {
                    entries_with_idx.push((item, pl_idx));
                }
            }
        }

        let ignore_cutoff = backfill_limit.is_some();
        let mut discovered_new = 0usize;
        let mut queued = 0usize;
        let mut skipped = 0usize;
        let mut latest_pub: Option<DateTime<Utc>> = channel.last_video_published_at;

        for (entry, playlist_index) in &entries_with_idx {
            if let Some(pub_dt) = entry.published_at {
                if latest_pub.is_none_or(|prev| pub_dt > prev) {
                    latest_pub = Some(pub_dt);
                }
            }

            if !is_valid_youtube_video_id(&entry.video_id)
                || library
                    .get_or_try_init(|| self.feed_library_ids())
                    .await?
                    .contains(&entry.video_id)
            {
                continue;
            }
            let Some(_claim) = self.acquisition_claims.acquire(&entry.video_id, None)? else {
                continue;
            };
            // Discovery must not take over an existing queue entry, a manual
            // skip or a file owned by another subscription.
            if self
                .db
                .get_youtube_video(&entry.video_id)
                .await?
                .is_some_and(|v| {
                    v.channel_id.as_deref() != Some(&channel.channel_id)
                        || v.media_file_id.is_some()
                        || v.file_path.is_some()
                        || !matches!(v.status.as_str(), "discovered" | "skipped")
                        || (v.status == "skipped"
                            && v.skip_reason.as_deref() == Some("manual_skip"))
                })
            {
                continue;
            }
            let filter_outcome = evaluate_channel_filters(&cfg, &channel, entry, ignore_cutoff);
            let (status, skip_reason) = if !channel.download_enabled && backfill_limit.is_none() {
                ("discovered".to_string(), None)
            } else {
                match filter_outcome {
                    Ok(()) => ("queued".to_string(), None),
                    Err(reason) => ("skipped".to_string(), Some(reason)),
                }
            };

            // An explicit backfill includes uploads before the subscription date, so
            // mark them like a channel grab. The downloader would drop them otherwise.
            let explicit = backfill_limit.is_some() && status == "queued";
            let extractor = if explicit {
                channel_grab::UPLOADS_EXTRACTOR
            } else {
                "youtube"
            };
            let inserted = self
                .db
                .upsert_youtube_video_discovered(&NewYouTubeVideoInput {
                    video_id: entry.video_id.clone(),
                    channel_id: Some(channel.channel_id.clone()),
                    extractor: extractor.to_string(),
                    title: entry.title.clone(),
                    webpage_url: format!("https://www.youtube.com/watch?v={}", entry.video_id),
                    description: entry.description.clone(),
                    thumbnail_url: entry.thumbnail_url.clone(),
                    published_at: entry.published_at,
                    duration_secs: None,
                    is_short: entry.is_short,
                    is_live: false,
                    status: status.clone(),
                    skip_reason: skip_reason.clone(),
                    quality_label: channel
                        .quality_override
                        .clone()
                        .or_else(|| Some(cfg.default_quality.clone())),
                    playlist_index: *playlist_index,
                })
                .await?;

            if inserted {
                discovered_new += 1;
                match status.as_str() {
                    "queued" => queued += 1,
                    "skipped" => skipped += 1,
                    _ => {}
                }
            } else if explicit {
                // Explicit backfill can promote previously 'discovered' videos to 'queued'.
                let video_id = entry.video_id.clone();
                queued += self
                    .db
                    .with_conn(move |conn| {
                        conn.execute(
                            "UPDATE youtube_videos
                             SET status = 'queued', skip_reason = NULL, error_message = NULL,
                                 extractor = ?2, updated_at = ?3
                             WHERE video_id = ?1 AND status IN ('discovered', 'skipped')",
                            params![video_id, extractor, Utc::now().to_rfc3339()],
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))
                    })
                    .await?;
            }
        }

        self.db
            .mark_youtube_channel_polled(&channel.channel_id, latest_pub, None)
            .await?;

        if queued > 0 {
            self.queue_notify.notify_one();
        }

        Ok(json!({
            "channel_id": channel.channel_id,
            "source_kind": channel.source_kind,
            "entries_seen": entries_with_idx.len(),
            "discovered_new": discovered_new,
            "queued": queued,
            "skipped": skipped,
        }))
    }

    async fn fetch_atom_entries(&self, feed_url: &str) -> Result<Vec<YouTubeAtomEntry>> {
        let resp = self.ssrf_get(feed_url).await.map_err(|e| {
            MonarrError::Network(format!("youtube_rss: failed fetching Atom feed: {e}"))
        })?;
        let status = resp.status();
        if !status.is_success() {
            return Err(MonarrError::Network(format!(
                "youtube_rss: Atom feed returned HTTP {status}"
            )));
        }
        let bytes = monarr_kernel::http::read_bounded_bytes(resp, MAX_ATOM_BODY_BYTES)
            .await
            .map_err(|e| {
                MonarrError::Network(format!("youtube_rss: failed reading Atom feed body: {e}"))
            })?;
        let xml = String::from_utf8_lossy(&bytes);
        Ok(FeedsDomain::parse_youtube_atom_xml(&xml))
    }

    /// Records every playlist occurrence from one InnerTube snapshot under the stable
    /// account, provider and playlist ID. A failed or empty fetch returns `None` so the
    /// caller falls back to Atom discovery without touching membership.
    async fn observe_playlist_snapshot(
        &self,
        channel: &YouTubeChannelRow,
        playlist_id: &str,
    ) -> Result<Option<PlaylistPollPlan>> {
        if !is_valid_playlist_id(playlist_id) {
            return Ok(None);
        }
        let source_url = format!("https://www.youtube.com/playlist?list={playlist_id}");
        let snapshot = match youtube_native_extractor::fetch_playlist_snapshot_innertube(
            &self.http,
            &source_url,
            PLAYLIST_SNAPSHOT_LIMIT,
        )
        .await
        {
            Ok(snapshot) => snapshot,
            Err(e) => {
                debug!(
                    playlist_id = %playlist_id,
                    error = %e,
                    "youtube playlist snapshot unavailable, membership left unchanged"
                );
                return Ok(None);
            }
        };
        self.record_playlist_snapshot(channel.account_id.as_deref(), playlist_id, snapshot)
            .await
    }

    async fn record_playlist_snapshot(
        &self,
        account_id: Option<&str>,
        playlist_id: &str,
        snapshot: youtube_native_extractor::PlaylistSnapshot,
    ) -> Result<Option<PlaylistPollPlan>> {
        let plan =
            plan_playlist_snapshot(snapshot.entries, snapshot.complete, PLAYLIST_SNAPSHOT_LIMIT);
        // An empty page is indistinguishable from a parse failure, so it never clears membership.
        if plan.occurrences.is_empty() {
            return Ok(None);
        }
        if !plan.authoritative {
            self.db
                .observe_playlist_entries(
                    account_id,
                    PLAYLIST_MEMBERSHIP_PROVIDER,
                    playlist_id,
                    &plan.occurrences,
                    false,
                )
                .await?;
            return Ok(Some(plan));
        }

        if plan.occurrences.len() <= PLAYLIST_DB_PAGE_SIZE {
            let outcome = self
                .db
                .observe_playlist_page(
                    account_id,
                    PLAYLIST_MEMBERSHIP_PROVIDER,
                    playlist_id,
                    None,
                    None,
                    &plan.occurrences,
                )
                .await?;
            if outcome != PlaylistPageOutcome::Completed {
                return Err(MonarrError::Policy(
                    "single-page playlist snapshot did not complete".into(),
                ));
            }
            return Ok(Some(plan));
        }

        let digest = playlist_snapshot_digest(&plan.occurrences);
        let chunks: Vec<&[(String, String)]> =
            plan.occurrences.chunks(PLAYLIST_DB_PAGE_SIZE).collect();
        let existing_state = self
            .db
            .playlist_page_state(account_id, PLAYLIST_MEMBERSHIP_PROVIDER, playlist_id)
            .await?;
        let start_idx = existing_state
            .as_ref()
            .map(|state| {
                resume_playlist_snapshot_page_index(
                    state,
                    &digest,
                    &plan.occurrences,
                    PLAYLIST_DB_PAGE_SIZE,
                )
            })
            .unwrap_or(0);

        for (idx, chunk) in chunks.iter().enumerate().skip(start_idx) {
            let page_token = (idx > 0).then(|| playlist_snapshot_page_token(&digest, idx));
            let next_page_token =
                (idx + 1 < chunks.len()).then(|| playlist_snapshot_page_token(&digest, idx + 1));
            let outcome = self
                .db
                .observe_playlist_page(
                    account_id,
                    PLAYLIST_MEMBERSHIP_PROVIDER,
                    playlist_id,
                    page_token.as_deref(),
                    next_page_token.as_deref(),
                    chunk,
                )
                .await?;
            let expected = if next_page_token.is_some() {
                PlaylistPageOutcome::Partial
            } else {
                PlaylistPageOutcome::Completed
            };
            if outcome != expected {
                return Err(MonarrError::Policy(
                    "unexpected playlist page outcome during snapshot reconciliation".into(),
                ));
            }
        }
        Ok(Some(plan))
    }

    async fn fetch_backfill_entries_for_url(
        &self,
        source_url: &str,
        limit: usize,
    ) -> Result<Vec<YouTubeAtomEntry>> {
        let cfg = self.cfg.read().await.clone();
        self.validate_source_url(source_url)?;
        if youtube_native_extractor::is_youtube_url(source_url) {
            match youtube_native_extractor::fetch_channel_videos_innertube(
                &self.http, source_url, limit,
            )
            .await
            {
                Ok(entries) if !entries.is_empty() => return Ok(entries),
                Ok(_) | Err(_) => {
                    if !probe_one_binary(&cfg.yt_dlp_bin, "--version")
                        .await
                        .available
                    {
                        return youtube_native_extractor::fetch_channel_videos_innertube(
                            &self.http, source_url, limit,
                        )
                        .await;
                    }
                }
            }
        }
        let end = limit.to_string();
        let mut args = vec![
            "--flat-playlist",
            "--no-warnings",
            "--playlist-end",
            end.as_str(),
            "-J",
        ];
        let cookies_str = cfg
            .cookies_file
            .as_ref()
            .filter(|p| p.exists())
            .map(|p| p.to_string_lossy().to_string());
        if let Some(ref cp) = cookies_str {
            args.push("--cookies");
            args.push(cp.as_str());
        }
        args.push("--");
        args.push(source_url);

        let out = run_bounded_yt_dlp_json(&cfg.yt_dlp_bin, &args, 45).await?;
        let json_val: Value = serde_json::from_slice(&out)
            .map_err(|e| MonarrError::Network(format!("yt-dlp: invalid playlist JSON: {e}")))?;
        let mut entries = Vec::new();
        if let Some(arr) = json_val.get("entries").and_then(Value::as_array) {
            for e in arr {
                let Some(vid) = e.get("id").and_then(Value::as_str) else {
                    continue;
                };
                let title = e
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or(vid)
                    .to_string();
                let webpage = e
                    .get("url")
                    .and_then(Value::as_str)
                    .filter(|u| u.starts_with("http"))
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("https://www.youtube.com/watch?v={vid}"));
                let is_short = webpage.contains("/shorts/");
                let published_at = e
                    .get("timestamp")
                    .and_then(Value::as_i64)
                    .and_then(|ts| DateTime::from_timestamp(ts, 0));
                let thumbnail_url = e
                    .get("thumbnails")
                    .and_then(Value::as_array)
                    .and_then(|a| a.last())
                    .and_then(|t| t.get("url"))
                    .and_then(Value::as_str)
                    .map(str::to_string);
                entries.push(YouTubeAtomEntry {
                    video_id: vid.to_string(),
                    title,
                    url: webpage,
                    published_at,
                    thumbnail_url,
                    description: None,
                    is_short,
                });
            }
        }
        Ok(entries)
    }

    // ---- Videos, Ad-hoc Grab, Queue Worker ----

    pub async fn list_videos(
        &self,
        channel_id: Option<&str>,
        status: Option<&str>,
        q: Option<&str>,
        limit: usize,
        offset: usize,
    ) -> Result<Value> {
        let (items, total) = self
            .db
            .list_youtube_videos(channel_id, status, q, limit, offset)
            .await?;
        Ok(json!({
            "total": total,
            "count": items.len(),
            "limit": limit,
            "offset": offset,
            "items": items,
        }))
    }

    pub async fn grab_video_or_url(&self, req: GrabVideoReq) -> Result<Value> {
        let requested_id = req
            .video_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let existing = match requested_id {
            Some(vid) => self.db.get_youtube_video(vid).await?,
            None => None,
        };
        // Interactive catalog results use the feed queue. Bind the actual URL
        // we queue (including an existing row) to the verified video.
        let catalog_url = if let Some(item_id) = req.catalog_item_id.as_deref() {
            let (url, id) = validate_wanted_youtube_url(req.url.as_deref().unwrap_or_default())?;
            if requested_id != Some(id.as_str()) {
                return Err(MonarrError::Parse(
                    "YouTube URL does not match video_id".into(),
                ));
            }
            let item = self
                .db
                .get_catalog_item(item_id)
                .await?
                .ok_or_else(|| MonarrError::NotFound("Title not found".into()))?;
            self.verify_catalog_video(&item, &id).await?;
            Some(url)
        } else {
            None
        };
        if let Some(existing) = existing {
            let submission = self.claim_submission(&existing.video_id).await?;
            let q = req
                .quality
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or(existing.quality_label.clone());
            self.db
                .upsert_youtube_video_queued(&NewYouTubeVideoInput {
                    video_id: existing.video_id.clone(),
                    channel_id: existing.channel_id.clone(),
                    extractor: existing.extractor.clone(),
                    title: existing.title.clone(),
                    webpage_url: catalog_url.unwrap_or(existing.webpage_url),
                    description: existing.description.clone(),
                    thumbnail_url: existing.thumbnail_url.clone(),
                    published_at: existing.published_at,
                    duration_secs: existing.duration_secs,
                    is_short: existing.is_short,
                    is_live: existing.is_live,
                    status: "queued".to_string(),
                    skip_reason: None,
                    quality_label: q,
                    playlist_index: existing.playlist_index,
                })
                .await?;
            drop(submission);
            self.queue_notify.notify_one();
            let row = self.db.get_youtube_video(&existing.video_id).await?;
            return Ok(json!({ "queued": true, "video": row }));
        }

        let raw_url = req
            .url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| match requested_id {
                Some(vid) => MonarrError::NotFound(format!("youtube video '{vid}' not found")),
                None => MonarrError::Config("either video_id or url is required".into()),
            })?;
        self.validate_source_url(raw_url)?;

        // Interactive search results aren't local feed rows. Only accept a URL
        // for that exact YouTube video when an unknown ID was supplied.
        let (webpage_url, video_id, extractor) = if let Some(vid) = requested_id {
            let (url, id) = validate_wanted_youtube_url(raw_url)?;
            if id != vid {
                return Err(MonarrError::Parse(
                    "YouTube URL does not match video_id".into(),
                ));
            }
            (url, id, "youtube".to_string())
        } else {
            let (id, extractor) = derive_video_id_from_url(raw_url);
            (raw_url.to_string(), id, extractor)
        };
        let submission = self.claim_submission(&video_id).await?;
        let default_q = self.cfg.read().await.default_quality.clone();
        let quality = req
            .quality
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or(default_q);

        let title = req
            .title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("Grab {video_id}"));

        self.db
            .upsert_youtube_video_queued(&NewYouTubeVideoInput {
                video_id: video_id.clone(),
                channel_id: if catalog_url.is_some() {
                    None
                } else {
                    req.channel_id
                },
                extractor,
                title,
                webpage_url,
                description: None,
                thumbnail_url: None,
                published_at: Some(Utc::now()),
                duration_secs: None,
                is_short: raw_url.contains("/shorts/"),
                is_live: false,
                status: "queued".to_string(),
                skip_reason: None,
                quality_label: Some(quality),
                playlist_index: None,
            })
            .await?;

        drop(submission);
        self.queue_notify.notify_one();
        let row = self.db.get_youtube_video(&video_id).await?;
        Ok(json!({ "queued": true, "video": row }))
    }

    /// Download and import a specific YouTube video for a wanted catalog item (and optional
    /// episode `node_id`), using pure-Rust InnerTube + native MP4 muxer with optional `yt-dlp`
    /// fallback when available.
    pub async fn grab_wanted_video(
        &self,
        catalog_item_id: &str,
        node_id: Option<&str>,
        video_url: &str,
    ) -> Result<Value> {
        self.grab_wanted_with_check(catalog_item_id, node_id, video_url, false, || {
            std::future::ready(Ok(()))
        })
        .await
    }

    /// Check the runtime's current local episode coverage after admission and
    /// only for a fresh TV transfer. Recover our own durable receipt first.
    pub async fn grab_wanted_with_check<F, Fut>(
        &self,
        catalog_item_id: &str,
        node_id: Option<&str>,
        video_url: &str,
        monitored: bool,
        check_local: F,
    ) -> Result<Value>
    where
        F: Fn() -> Fut,
        Fut: std::future::Future<Output = Result<()>>,
    {
        self.grab_wanted_with_source_check(
            catalog_item_id,
            node_id,
            video_url,
            monitored,
            None,
            None,
            check_local,
        )
        .await
    }

    /// A scheduler-selected automatic channel and language are one decision.
    /// Never silently fall back to manual links if either changes during a wait.
    #[allow(clippy::too_many_arguments)]
    pub async fn grab_wanted_with_source_check<F, Fut>(
        &self,
        catalog_item_id: &str,
        node_id: Option<&str>,
        video_url: &str,
        monitored: bool,
        expected: Option<(&str, &str)>,
        review: Option<SpeechReview>,
        check_local: F,
    ) -> Result<Value>
    where
        F: Fn() -> Fut,
        Fut: std::future::Future<Output = Result<()>>,
    {
        if expected.is_some() && !monitored {
            return Err(MonarrError::Policy(
                "An automatic link requires episode monitoring.".into(),
            ));
        }
        let (canonical_url, video_id) = validate_wanted_youtube_url(video_url)?;
        let clean_node_id = node_id.map(str::trim).filter(|s| !s.is_empty());
        let _claim = self
            .acquisition_claims
            .acquire(&video_id, clean_node_id)?
            .ok_or_else(|| {
                MonarrError::Policy("This episode or video is already being acquired.".into())
            })?;
        let item = self
            .db
            .get_catalog_item(catalog_item_id)
            .await?
            .ok_or_else(|| {
                MonarrError::NotFound(format!("catalog item '{catalog_item_id}' not found"))
            })?;
        if item.kind.is_restricted() {
            return Err(MonarrError::Policy(
                "restricted catalog items cannot be finalized via YouTube feeds".into(),
            ));
        }
        validate_catalog_root_path(&item.root_path)?;

        let target_node = match clean_node_id {
            Some(nid) => {
                let nodes = self.db.list_catalog_nodes(&item.id).await?;
                let found = nodes.into_iter().find(|n| n.id == nid).ok_or_else(|| {
                    MonarrError::NotFound(format!(
                        "catalog node '{nid}' not found for item '{}'",
                        item.id
                    ))
                })?;
                Some(found)
            }
            None => None,
        };

        let cfg = self.cfg.read().await.clone();
        let mut spec = self.resolve_effective_spec(&cfg, None).await;
        spec.output_root = item.root_path.clone();
        spec.container = "mp4".to_string();
        spec.min_duration_secs = None;
        spec.max_duration_secs = None;
        spec.skip_shorts = false;
        spec.download_after = None;

        let staging_dir = item
            .root_path
            .join(".staging")
            .join(format!("wanted-{}", sanitize_path_segment(&video_id)));

        let synth_title = target_node
            .as_ref()
            .map(|n| n.title.clone())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| item.title.clone());

        let recovery = publication::recover_staging(
            &self.db,
            &video_id,
            Some(&item.id),
            target_node.as_ref().map(|n| n.id.as_str()),
            &staging_dir,
            &item.root_path,
        )
        .await?;
        let mut reviewed = None;
        if review.is_some() && !matches!(&recovery, publication::Recovery::Fresh) {
            return Err(MonarrError::Policy(
                "An episode receipt already exists.".into(),
            ));
        }
        let (produced_file, printed_meta, recovered_dest, monitored_source) = match recovery {
            publication::Recovery::Fresh => {
                let require_monitoring = monitored || item.kind == MediaKind::Tv;
                // Do not hold a queue slot for an already present or claimed target.
                self.check_wanted_duplicate(&video_id, target_node.as_ref())
                    .await?;
                let permit = self.dl_sem.clone().acquire_owned().await.map_err(|e| {
                    MonarrError::Internal(format!("download semaphore closed: {e}"))
                })?;
                let _admission_permit = self.admission.acquire(AdmissionKind::Ytdlp).await?;
                if require_monitoring {
                    self.check_monitored_target(&item, target_node.as_ref())
                        .await?;
                    check_local().await?;
                }
                if monitored
                    && expected.is_none()
                    && official_channels(&item, &self.db.list_external_ids(&item.id).await?)?
                        .is_empty()
                {
                    return Err(MonarrError::Policy(
                        "This monitored episode no longer has a linked YouTube channel.".into(),
                    ));
                }
                // Verify the uploader before creating staging files. Never use a
                // stream download to discover whether the channel is authorized.
                let (native_available, owner) = self
                    .verify_catalog_video_for(&item, &video_id, expected.map(|p| p.0))
                    .await?;
                let source = monitored.then(|| match expected {
                    Some((_, language)) => wanted::MonitoredSource::Automatic {
                        channel_id: owner,
                        language: language.to_owned(),
                    },
                    None => wanted::MonitoredSource::Manual { channel_id: owner },
                });
                let audio = wanted::required_audio(&item, source.as_ref())?;
                let verify_speech = spoken_russian_verification_enabled()
                    && audio == Some("ru")
                    && require_monitoring
                    && matches!(source.as_ref(), Some(wanted::MonitoredSource::Manual{channel_id})
                    if target_node.as_ref().is_some_and(|n| {
                        let r=&n.domain_meta["edition_upload"];
                        r["video_id"] == video_id && r["channel_id"].as_str()==Some(channel_id.as_str())
                            && r["title"]==n.title && r["duration"].as_u64().is_some_and(|s|(300..=1800).contains(&s))
                    }));
                if let Some(request) = &review {
                    if !verify_speech {
                        return Err(MonarrError::Policy(
                            "The reviewed Russian edition changed.".into(),
                        ));
                    }
                    request.consume(&item, target_node.as_ref(), &video_id)?;
                }
                if require_monitoring {
                    if native_available {
                        check_local().await?;
                    }
                    self.check_monitored_target(&item, target_node.as_ref())
                        .await?;
                }
                self.check_wanted_duplicate(&video_id, target_node.as_ref())
                    .await?;
                if let Some(pin) = &source {
                    pin.recheck(self, &item).await?;
                }
                tokio::fs::create_dir_all(&staging_dir).await.map_err(|e| {
                    MonarrError::Storage(format!("failed creating staging dir: {e}"))
                })?;

                let now = Utc::now();
                let synth_video = YouTubeVideoRow {
                    video_id: video_id.clone(),
                    channel_id: None,
                    channel_title: Some(item.title.clone()),
                    extractor: "youtube".to_string(),
                    title: synth_title.clone(),
                    webpage_url: canonical_url.clone(),
                    description: None,
                    thumbnail_url: None,
                    published_at: target_node.as_ref().and_then(|n| n.air_or_release_at),
                    duration_secs: None,
                    is_short: false,
                    is_live: false,
                    status: "downloading".to_string(),
                    skip_reason: None,
                    error_message: None,
                    retry_count: 0,
                    media_file_id: None,
                    file_path: None,
                    file_size_bytes: None,
                    quality_label: Some(spec.quality.clone()),
                    downloaded_at: None,
                    created_at: now,
                    updated_at: now,
                    playlist_index: None,
                    season_number: target_node.as_ref().and_then(|n| n.index_number),
                    episode_number: target_node.as_ref().and_then(|n| n.secondary_index),
                    video_codec: None,
                    audio_codec: None,
                };

                if let Ok(mut guard) = self.active_downloads.lock() {
                    guard.insert(video_id.clone());
                }
                let _active_guard = YouTubeActiveDownloadGuard {
                    active_tokens: Arc::clone(&self.active_download_tokens),
                    active_downloads: Arc::clone(&self.active_downloads),
                    active_progress: Arc::clone(&self.active_progress),
                    video_id: video_id.clone(),
                };

                let cancel = self
                    .run_cancel
                    .read()
                    .await
                    .clone()
                    .unwrap_or_else(CancellationToken::new);
                let timeout_secs = cfg.download_timeout_secs.max(60);
                // Native selection loses audioTrack identity. An edition with
                // a required language cannot fall back to the default dub.
                let native_res = if let Some(code) = audio {
                    Err(MonarrError::Policy(format!(
                        "Selecting {code} audio requires the configured YouTube helper."
                    )))
                } else if native_available {
                    self.download_single_video_native(
                        &synth_video,
                        &spec,
                        &staging_dir,
                        timeout_secs,
                        cancel.clone(),
                    )
                    .await
                } else {
                    Err(MonarrError::Network(
                        "Native YouTube player unavailable during uploader verification.".into(),
                    ))
                };

                let stream_res = match native_res {
                    Ok(meta) => Ok(meta),
                    Err(native_err) if !cancel.is_cancelled() => {
                        let (engine, yt_dlp, _) = self.probe_engine_and_binaries().await;
                        if let Some(helper) = authorized_external_fallback(&cfg, &engine, &yt_dlp) {
                            if audio.is_none() {
                                warn!(
                                    video_id = %video_id,
                                    helper_bin = %helper.bin,
                                    helper_version = %helper.version,
                                    error = %native_err,
                                    "built-in wanted grab failed; retrying via authorized external fallback"
                                );
                            }
                            clean_staging_media_preserving_cookies(&staging_dir, None).await;
                            let output_tpl = staging_dir
                                .join("%(id)s.%(ext)s")
                                .to_string_lossy()
                                .to_string();
                            let epoch = self.auth_revocation_epoch.load(Ordering::Acquire);
                            let mut cookies = ScopedStagingCookieGuard(
                                self.materialize_cookies_in_staging(&staging_dir).await,
                            );
                            if self.auth_revocation_epoch.load(Ordering::Acquire) != epoch {
                                cookies.clear_now();
                            }
                            loop {
                                if require_monitoring {
                                    check_local().await?;
                                    self.check_monitored_target(&item, target_node.as_ref())
                                        .await?;
                                    self.check_wanted_duplicate(&video_id, target_node.as_ref())
                                        .await?;
                                }
                                let mut args = presets::build_yt_dlp_args_from_spec(
                                    &cfg,
                                    &spec,
                                    &output_tpl,
                                    &canonical_url,
                                    cookies.path().or_else(|| {
                                        cfg.cookies_file.as_deref().filter(|p| p.exists())
                                    }),
                                    false,
                                    true,
                                )?;
                                args.insert(0, "--ignore-config".into());
                                if let Some(code) = audio {
                                    if verify_speech {
                                        wanted::select_audio(&mut args, code, true)?;
                                    } else {
                                        wanted::require_audio(&mut args, code)?;
                                    }
                                }
                                if let Some(pin) = &source {
                                    pin.recheck(self, &item).await?;
                                }
                                // A scoped playback grant may expire during the transfer.
                                // Cancel only this helper, never the shared runtime token.
                                let transfer = cancel.child_token();
                                let download = self.run_yt_dlp_streaming(
                                    &helper.bin,
                                    &args,
                                    &video_id,
                                    None,
                                    &synth_title,
                                    timeout_secs,
                                    transfer.clone(),
                                );
                                tokio::pin!(download);
                                let result = loop {
                                    tokio::select! {
                                        result=&mut download => break result,
                                        _=tokio::time::sleep(Duration::from_secs(5)), if expected.is_some() || verify_speech => {
                                            if let Err(err)=check_local().await {
                                                transfer.cancel();
                                                let _ = download.await;
                                                break Err(err);
                                            }
                                        }
                                    }
                                };
                                if audio.is_some()
                                    && matches!(&result, Err(MonarrError::Network(message))
                                    if message == "yt-dlp: The requested format is not available.")
                                {
                                    break Err(MonarrError::Policy(
                                        "No audio stream matched the required language and video format.".into(),
                                    ));
                                }
                                // yt-dlp requests captions before the media streams. If
                                // only optional captions were throttled, try the same
                                // video once without them. Never ignore media errors.
                                if !monitored
                                    || !spec.embed_subtitles
                                    || spec.explicit_embed_subtitles
                                    || spec.write_sidecar_subtitles
                                    || !matches!(&result, Err(MonarrError::Network(message))
                                        if message.contains("Unable to download video subtitles")
                                            && message.contains("HTTP Error 429"))
                                    || cancel.is_cancelled()
                                    || self.auth_revocation_epoch.load(Ordering::Acquire) != epoch
                                {
                                    break result;
                                }
                                let (_, owner) = self
                                    .verify_catalog_video_for(
                                        &item,
                                        &video_id,
                                        expected.map(|p| p.0),
                                    )
                                    .await?;
                                if source.as_ref().is_some_and(|pin| pin.channel_id() != owner) {
                                    break Err(MonarrError::Policy(
                                        "The YouTube uploader changed before retry.".into(),
                                    ));
                                }
                                if cancel.is_cancelled()
                                    || self.auth_revocation_epoch.load(Ordering::Acquire) != epoch
                                {
                                    break result;
                                }
                                warn!(video_id = %video_id, "YouTube throttled optional subtitles. Retrying the verified episode without captions.");
                                clean_staging_media_preserving_cookies(
                                    &staging_dir,
                                    cookies.path(),
                                )
                                .await;
                                spec.embed_subtitles = false;
                            }
                        } else {
                            Err(native_err)
                        }
                    }
                    Err(native_err) => Err(native_err),
                };

                drop(_active_guard);
                drop(permit);

                let printed_meta = match stream_res {
                    Ok(m) => m,
                    Err(e) => {
                        let _ = tokio::fs::remove_dir_all(&staging_dir).await;
                        return Err(e);
                    }
                };

                let produced_file = match find_staged_media_file(&staging_dir).await? {
                    Some(f) => f,
                    None => {
                        let _ = tokio::fs::remove_dir_all(&staging_dir).await;
                        return Err(MonarrError::Storage(format!(
                            "wanted download for '{video_id}' produced no media file"
                        )));
                    }
                };
                if verify_speech {
                    let verification = spoken::verify_russian(
                        Path::new(&cfg.ffmpeg_bin),
                        &produced_file,
                        review.as_ref(),
                    );
                    tokio::pin!(verification);
                    let verified = loop {
                        tokio::select! {
                            result=&mut verification=>break result,
                            _=cancel.cancelled()=>break Err(MonarrError::Policy("Speech check cancelled.".into())),
                            _=tokio::time::sleep(Duration::from_secs(5))=>{
                                if let Err(e)=check_local().await {break Err(e)}
                            }
                        }
                    };
                    match verified {
                        Ok(file) if file.is_some() == review.is_some() => reviewed = file,
                        other => {
                            let _ = tokio::fs::remove_dir_all(&staging_dir).await;
                            return Err(other.err().unwrap_or_else(|| {
                                MonarrError::Policy("Missing audio review evidence.".into())
                            }));
                        }
                    }
                }
                (produced_file, printed_meta, None, source)
            }
            publication::Recovery::Pending {
                source,
                destination,
                monitored_source,
            } => {
                if monitored_source
                    .as_ref()
                    .is_some_and(|pin| !monitored || !pin.matches_request(expected))
                    || (expected.is_some() && monitored_source.is_none())
                {
                    return Err(MonarrError::Policy(
                        "Pending episode belongs to a different YouTube source.".into(),
                    ));
                }
                (source, None, Some(destination), monitored_source)
            }
            publication::Recovery::Committed {
                file_id,
                destination,
            } => {
                let file_size = tokio::fs::metadata(&destination)
                    .await
                    .map(|m| m.len())
                    .unwrap_or(0);
                return Ok(json!({
                    "ok": true,
                    "catalog_item_id": item.id,
                    "node_id": target_node.as_ref().map(|n| n.id.clone()),
                    "video_id": video_id,
                    "title": synth_title,
                    "media_file_id": file_id,
                    "file_path": destination.to_string_lossy(),
                    "size_bytes": file_size,
                    "item_status": item.status,
                    "node_status": target_node.as_ref().map(|n| n.status.as_str().to_string()),
                }));
            }
        };

        let res = self
            .finalize_wanted_download_with_spec_and_dest(
                item,
                target_node,
                &video_id,
                &produced_file,
                printed_meta.as_ref(),
                &spec.quality,
                Some(&staging_dir),
                &spec,
                recovered_dest.as_deref(),
                monitored_source.as_ref(),
                reviewed.as_ref(),
                async {
                    if monitored {
                        check_local().await?;
                    }
                    Ok(())
                },
            )
            .await;
        if res.is_ok() {
            let _ = tokio::fs::remove_dir_all(&staging_dir).await;
        }
        res
    }

    #[cfg(test)]
    async fn finalize_wanted_download(
        &self,
        item: CatalogItem,
        target_node: Option<CatalogNode>,
        video_id: &str,
        src_file: &Path,
        printed_meta: Option<&PrintedYtDlpMeta>,
        quality_label: &str,
    ) -> Result<Value> {
        let cfg = self.cfg.read().await.clone();
        let mut spec = self.resolve_effective_spec(&cfg, None).await;
        spec.write_sidecar_subtitles = false;
        self.finalize_wanted_download_with_spec(
            item,
            target_node,
            video_id,
            src_file,
            printed_meta,
            quality_label,
            src_file.parent(),
            &spec,
        )
        .await
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    async fn finalize_wanted_download_with_spec(
        &self,
        item: CatalogItem,
        target_node: Option<CatalogNode>,
        video_id: &str,
        src_file: &Path,
        printed_meta: Option<&PrintedYtDlpMeta>,
        quality_label: &str,
        staging_dir: Option<&Path>,
        spec: &presets::ResolvedDownloadSpec,
    ) -> Result<Value> {
        self.finalize_wanted_download_with_spec_and_dest(
            item,
            target_node,
            video_id,
            src_file,
            printed_meta,
            quality_label,
            staging_dir,
            spec,
            None,
            None,
            None,
            std::future::ready(Ok(())),
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn finalize_wanted_download_with_spec_and_dest(
        &self,
        mut item: CatalogItem,
        target_node: Option<CatalogNode>,
        video_id: &str,
        src_file: &Path,
        printed_meta: Option<&PrintedYtDlpMeta>,
        quality_label: &str,
        staging_dir: Option<&Path>,
        spec: &presets::ResolvedDownloadSpec,
        recovered_dest: Option<&Path>,
        monitored_source: Option<&wanted::MonitoredSource>,
        reviewed: Option<&publication::ReviewedFile>,
        check_local: impl std::future::Future<Output = Result<()>>,
    ) -> Result<Value> {
        if item.kind.is_restricted() {
            return Err(MonarrError::Policy(
                "restricted catalog items cannot be finalized via YouTube feeds".into(),
            ));
        }
        validate_catalog_root_path(&item.root_path)?;
        let ext = src_file
            .extension()
            .and_then(|e| e.to_str())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("mp4");
        let resolved_title = printed_meta
            .and_then(|m| m.title.clone())
            .filter(|t| !t.trim().is_empty())
            .or_else(|| target_node.as_ref().map(|n| n.title.clone()))
            .unwrap_or_else(|| item.title.clone());
        let safe_show = sanitize_path_segment(&item.title);
        let safe_vid = sanitize_path_segment(video_id);

        let dest_path = if let Some(dest) = recovered_dest {
            dest.to_path_buf()
        } else if let Some(ref node) = target_node {
            let season = node.index_number.unwrap_or(1).max(0);
            let episode = node.secondary_index.unwrap_or(1).max(0);
            let ep_title = if !node.title.trim().is_empty() {
                node.title.as_str()
            } else {
                resolved_title.as_str()
            };
            let safe_ep = truncate_str(&sanitize_path_segment(ep_title), 100);
            let season_dir = if season == 0 {
                "Specials".to_string()
            } else {
                format!("Season {season:02}")
            };
            item.root_path.join(season_dir).join(format!(
                "{safe_show} - S{season:02}E{episode:02} - {safe_ep} [{safe_vid}].{ext}"
            ))
        } else {
            let safe_title = truncate_str(&sanitize_path_segment(&resolved_title), 120);
            item.root_path
                .join(format!("{safe_title} [{safe_vid}].{ext}"))
        };

        if dest_path
            .components()
            .any(|c| matches!(c, Component::ParentDir))
            || !dest_path.starts_with(&item.root_path)
        {
            return Err(MonarrError::Policy(
                "wanted destination path escaped catalog item root_path".into(),
            ));
        }

        // Include pending receipts replayed after restart. Never publish or
        // mark the episode available on the strength of selector text alone.
        if let Some(code) = wanted::required_audio(&item, monitored_source)? {
            let ffmpeg = self.cfg.read().await.ffmpeg_bin.clone();
            let media = if recovered_dest.is_some() && !tokio::fs::try_exists(src_file).await? {
                &dest_path
            } else {
                src_file
            };
            wanted::verify_audio(&ffmpeg, media, code).await?;
        }

        if let Some(pin) = monitored_source {
            self.check_monitored_target(&item, target_node.as_ref())
                .await?;
            pin.recheck(self, &item).await?;
        }
        let durable_pub = publication::reserve_reviewed_publication(
            &self.db,
            video_id,
            &item.id,
            target_node.as_ref().map(|n| n.id.as_str()),
            src_file,
            &dest_path,
            staging_dir,
            &item.root_path,
            monitored_source,
            reviewed,
        )
        .await?;
        // Staging and hashing may have waited for disk capacity.
        check_local.await?;
        if let Some(pin) = monitored_source {
            pin.recheck(self, &item).await?;
        }

        let published_sidecars = if spec.write_sidecar_subtitles && !spec.embed_subtitles {
            let staging = staging_dir.ok_or_else(|| {
                MonarrError::Storage(
                    "wanted sidecar subtitle publication requires a staging directory".into(),
                )
            })?;
            let plan = sidecar_publication::plan_sidecar_publication(
                &self.db,
                staging,
                &dest_path,
                &item.id,
                &spec.subtitle_languages,
                true,
            )
            .await?;
            sidecar_publication::publish_planned_sidecars(&plan).await?
        } else {
            Vec::new()
        };

        let verified_identity = durable_pub.publish().await?;
        let file_size = verified_identity.size_bytes;
        let (dev, ino) = (verified_identity.dev, verified_identity.ino);
        let now = Utc::now();
        let media_file_id = durable_pub.file_id.clone();

        let media_file = MediaFileEntry {
            id: media_file_id.clone(),
            catalog_item_id: item.id.clone(),
            path: dest_path.clone(),
            size_bytes: file_size,
            dev,
            ino,
            quality_label: quality_label.to_string(),
            score: 100,
            source_info_hash: None,
            imported_at: now,
        };

        let mut node_id_out: Option<String> = None;
        let mut node_status_out: Option<String> = None;
        let mut season_opt = None;
        let mut episode_opt = None;

        let updated_node = target_node.map(|mut node| {
            season_opt = node.index_number;
            episode_opt = node.secondary_index;
            node.status = NodeStatus::Available;
            node.cutoff_met = true;
            node.updated_at = now;
            node_id_out = Some(node.id.clone());
            node_status_out = Some(NodeStatus::Available.as_str().to_string());
            node
        });

        let mut nodes = self
            .db
            .list_catalog_nodes(&item.id)
            .await
            .unwrap_or_default();
        if let Some(ref updated) = updated_node {
            if let Some(existing) = nodes.iter_mut().find(|n| n.id == updated.id) {
                *existing = updated.clone();
            } else {
                nodes.push(updated.clone());
            }
        }
        item.status = compute_wanted_item_status(&item, &nodes, now);
        let supplemental = item.kind == MediaKind::Tv
            && !matches!(
                monitored_source,
                Some(wanted::MonitoredSource::Manual { .. })
            );
        if !supplemental {
            if !item.metadata_json.is_object() {
                item.metadata_json = json!({});
            }
            if let Some(obj) = item.metadata_json.as_object_mut() {
                obj.insert("is_youtube".to_string(), json!(true));
            }
        }
        item.updated_at = now;

        let event = MonarrEvent::FileImported {
            catalog_item_id: item.id.clone(),
            kind: item.kind,
            source_path: src_file.to_path_buf(),
            dest_path: dest_path.clone(),
            hardlinked: false,
            media_file_id: Some(media_file_id.clone()),
            is_upgrade: false,
            quality_label: Some(quality_label.to_string()),
            release_group: Some("YouTube".to_string()),
            custom_format_score: Some(100),
            season: season_opt,
            episode: episode_opt,
            at: now,
        };

        let sidecar_item_id = item.id.clone();
        let sidecar_mf_id = media_file_id.clone();
        let sidecars_for_tx = published_sidecars.clone();
        let cutoff_node_id = updated_node.as_ref().map(|n| n.id.clone());
        let original_path = dest_path.to_string_lossy().into_owned();
        let policy_rev = youtube_policy_revision(spec);
        let required_jobs = build_youtube_postprocess_v2_jobs(
            &item.id,
            &media_file_id,
            &dest_path,
            durable_pub.sha256_hex(),
            &policy_rev,
            true,
            None,
            now,
        );
        let claim = self.db.scoped_claim();
        if let Err(err) = self
            .db
            .commit_youtube_occurrence_publication_bundle(
                &durable_pub.key,
                &durable_pub.pending,
                &media_file,
                &event,
                Some((&item, updated_node.as_ref())),
                None,
                &required_jobs,
                claim.as_ref(),
                move |conn| {
                    // A supplemental episode must not disable regular TV sources.
                    if !supplemental {
                        conn.execute(
                            "UPDATE catalog_items
                             SET metadata_json = json_set(COALESCE(NULLIF(metadata_json, ''), '{}'), '$.is_youtube', json('true'))
                             WHERE id = ?1",
                            params![sidecar_item_id],
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    }
                    if let Some(ref nid) = cutoff_node_id {
                        conn.execute(
                            "UPDATE catalog_nodes SET cutoff_met = 1 WHERE id = ?1",
                            params![nid],
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                        // Availability, file inspection and future duplicate checks
                        // must see the same episode binding on the first read.
                        conn.execute(
                            "INSERT INTO media_file_details
                               (media_file_id, node_ids_json, release_group, updated_at, original_file_path)
                             VALUES (?1, json_array(?2), 'YouTube', ?3, ?4)",
                            params![sidecar_mf_id, nid, now.to_rfc3339(), original_path],
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                        conn.execute(
                            "WITH coverage AS (
                                 SELECT count(*) AS total,
                                        count(*) FILTER(WHERE status='available') AS present
                                   FROM catalog_nodes WHERE catalog_item_id=?1 AND node_kind='episode')
                             UPDATE catalog_items SET metadata_json=json_set(metadata_json,
                                 '$.episode_count',total, '$.episode_file_count',present,
                                 '$.percent_of_episodes',100.0*present/total)
                             FROM coverage WHERE id=?1 AND kind='tv' AND total>0",
                            params![sidecar_item_id],
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    }
                    if !sidecars_for_tx.is_empty() {
                        sidecar_publication::persist_published_sidecars_tx(
                            conn,
                            &sidecar_item_id,
                            &sidecar_mf_id,
                            &sidecars_for_tx,
                        )?;
                    }
                    Ok(())
                },
            )
            .await
        {
            sidecar_publication::rollback_published_sidecars(&published_sidecars).await;
            return Err(err);
        }

        durable_pub.finish().await?;

        self.emit_progress_event(
            "youtube",
            video_id,
            None,
            &resolved_title,
            "finished",
            Some(100.0),
            file_size,
            Some(file_size),
            None,
            Some(0),
        );
        self.events.publish(event);

        Ok(json!({
            "ok": true,
            "catalog_item_id": item.id,
            "node_id": node_id_out,
            "video_id": video_id,
            "title": resolved_title,
            "media_file_id": media_file_id,
            "file_path": dest_path.to_string_lossy(),
            "size_bytes": file_size,
            "item_status": item.status,
            "node_status": node_status_out,
        }))
    }

    async fn resolve_effective_spec(
        &self,
        cfg: &FeedsDomainConfig,
        channel: Option<&YouTubeChannelRow>,
    ) -> presets::ResolvedDownloadSpec {
        let preset_id = channel
            .and_then(|c| c.preset_id.as_deref())
            .or(cfg.default_preset_id.as_deref());
        let chain = match preset_id {
            Some(pid) if !pid.trim().is_empty() => match self.db.resolve_preset_chain(pid).await {
                Ok(c) => c,
                Err(_) => presets::builtin_preset_chain(pid),
            },
            _ => Vec::new(),
        };
        presets::ResolvedDownloadSpec::resolve(cfg, &chain, channel)
    }

    pub async fn video_action_with_auth<F, Fut>(
        &self,
        video_id: &str,
        action: &str,
        mut authorize_commit: F,
    ) -> Result<Value>
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = Result<()>>,
    {
        let parsed = parse_bound_feed_action(action)?;
        match parsed {
            ParsedFeedAction::Provenance => return self.video_provenance(video_id).await,
            ParsedFeedAction::RestorePreview(p) => {
                return self
                    .restore_recycled_video_with_auth(
                        video_id,
                        &p.operation,
                        &p.occurrence_id,
                        &p.receipt_id,
                        true,
                        authorize_commit,
                    )
                    .await;
            }
            ParsedFeedAction::Restore(p) => {
                return self
                    .restore_recycled_video_with_auth(
                        video_id,
                        &p.operation,
                        &p.occurrence_id,
                        &p.receipt_id,
                        false,
                        authorize_commit,
                    )
                    .await;
            }
            ParsedFeedAction::Simple(_) => {}
        }

        let ParsedFeedAction::Simple(simple) = parsed else {
            unreachable!()
        };
        let video = self.db.get_youtube_video(video_id).await?.ok_or_else(|| {
            MonarrError::NotFound(format!("youtube video '{video_id}' not found"))
        })?;
        let mut recycle_summary: Option<RecycleCommitSummary> = None;

        match simple.as_str() {
            "download" | "retry" | "queue" => {
                let submission = self.claim_submission(video_id).await?;
                self.db
                    .set_youtube_video_status(video_id, "queued", None)
                    .await?;
                drop(submission);
                self.queue_notify.notify_one();
            }
            "skip" => {
                if let Ok(guard) = self.active_download_tokens.lock() {
                    if let Some((_, token)) = guard.get(video_id) {
                        token.cancel();
                    }
                }
                self.db
                    .set_youtube_video_status(video_id, "skipped", Some("manual_skip"))
                    .await?;
            }
            "delete_file" => {
                authorize_commit().await?;
                if self
                    .active_downloads
                    .lock()
                    .is_ok_and(|guard| guard.contains(video_id))
                {
                    return Err(MonarrError::Policy(
                        "cannot delete video file while download is active".into(),
                    ));
                }
                if let Some(ref path_str) = video.file_path {
                    let cfg = self.cfg.read().await.clone();
                    let channel = match video.channel_id.as_deref() {
                        Some(cid) => self.db.get_youtube_channel(cid).await?,
                        None => None,
                    };
                    let spec = self.resolve_effective_spec(&cfg, channel.as_ref()).await;
                    let summary = recycle_and_commit_feed_output(
                        &self.db,
                        &spec.output_root,
                        FeedSource::YouTube,
                        video_id,
                        path_str,
                        video.media_file_id.as_deref(),
                        "manual_delete",
                    )
                    .await
                    .map_err(FeedRemovalError::into_error)?;
                    recycle_summary = Some(summary);
                } else {
                    return Err(MonarrError::Storage(
                        "video has no recorded path, row retained".into(),
                    ));
                }
            }
            other => {
                return Err(MonarrError::Config(format!(
                    "unsupported video action '{other}' (expected download|retry|skip|delete_file|provenance|restore_preview|restore)"
                )));
            }
        }
        let updated = self.db.get_youtube_video(video_id).await?;
        if let Some(summary) = recycle_summary {
            return Ok(json!({
                "ok": true,
                "video": updated,
                "recycle_operation_id": summary.recycle_operation_id,
                "occurrence_id": summary.occurrence_id,
                "receipt_id": summary.receipt_id,
                "catalog_item_id": summary.catalog_item_id,
                "media_file_id": summary.media_file_id,
                "revision_id": summary.revision_id,
                "sha256_hex": summary.sha256_hex,
                "stat_token": summary.stat_token,
                "recycled": summary,
            }));
        }
        Ok(json!({ "ok": true, "video": updated }))
    }

    pub async fn video_action(&self, video_id: &str, action: &str) -> Result<Value> {
        self.video_action_with_auth(video_id, action, || std::future::ready(Ok(())))
            .await
    }

    pub async fn process_queue_batch(&self, max_items: usize) -> Result<Value> {
        let clamped_max = max_items.clamp(1, 50);
        let mut processed = 0usize;
        let mut succeeded = 0usize;
        let mut failed = 0usize;
        let mut skipped = 0usize;
        let mut join_set = tokio::task::JoinSet::new();

        for _ in 0..clamped_max {
            if !self.check_parallel_download_budget() {
                debug!("skipping youtube download dequeue due to container memory budget");
                break;
            }
            let permit = match self.dl_sem.clone().try_acquire_owned() {
                Ok(p) => p,
                Err(_) => break,
            };
            let Some(video) = self.db.claim_next_queued_youtube_video().await? else {
                drop(permit);
                break;
            };
            let Some(claim) = self.acquisition_claims.acquire(&video.video_id, None)? else {
                // A wanted episode got here before the feed worker. Retry on
                // the next tick, once publication or failure is known.
                let id = video.video_id.clone();
                self.db.with_conn(move |conn| {
                    conn.execute(
                        "UPDATE youtube_videos SET status = 'queued' WHERE video_id = ?1 AND status = 'downloading'",
                        params![id],
                    ).map_err(|e| MonarrError::Database(e.to_string()))?;
                    Ok(())
                }).await?;
                break;
            };
            processed += 1;
            let vid = video.video_id.clone();
            if let Ok(mut guard) = self.active_downloads.lock() {
                guard.insert(vid.clone());
            }
            let engine = self.clone();
            join_set.spawn(async move {
                let _permit = permit;
                let _claim = claim;
                let _active_guard = YouTubeActiveDownloadGuard {
                    active_tokens: Arc::clone(&engine.active_download_tokens),
                    active_downloads: Arc::clone(&engine.active_downloads),
                    active_progress: Arc::clone(&engine.active_progress),
                    video_id: vid.clone(),
                };
                let res = engine.download_single_video(&video).await;
                (vid, res)
            });

            let sleep_secs = self.cfg.read().await.sleep_between_downloads_secs;
            if sleep_secs > 0 {
                tokio::time::sleep(std::time::Duration::from_secs(sleep_secs.min(30))).await;
            }
        }

        while let Some(joined) = join_set.join_next().await {
            let (vid, res) = match joined {
                Ok(pair) => pair,
                Err(e) => {
                    failed += 1;
                    warn!(error = %e, "youtube download worker panicked or cancelled");
                    continue;
                }
            };
            match res {
                Ok(DownloadOutcome::Downloaded) => succeeded += 1,
                Ok(DownloadOutcome::Skipped) => skipped += 1,
                Err(e) => {
                    failed += 1;
                    let safe_err = monarr_core::redact_embedded_urls(&e.to_string());
                    warn!(video_id = %vid, error = %safe_err, "yt-dlp download failed");
                    if self
                        .db
                        .get_youtube_video(&vid)
                        .await
                        .ok()
                        .flatten()
                        .is_some_and(|row| row.status == "downloading")
                    {
                        let _ = self.db.mark_youtube_video_failed(&vid, &safe_err).await;
                    }
                }
            }
        }

        Ok(json!({
            "processed": processed,
            "succeeded": succeeded,
            "skipped": skipped,
            "failed": failed,
        }))
    }

    async fn download_single_video(&self, video: &YouTubeVideoRow) -> Result<DownloadOutcome> {
        let parent_cancel = self.run_cancel.read().await.clone();
        let dl_cancel = parent_cancel
            .as_ref()
            .map(CancellationToken::child_token)
            .unwrap_or_default();
        if let Ok(mut guard) = self.active_download_tokens.lock() {
            guard.insert(
                video.video_id.clone(),
                (video.channel_id.clone(), dl_cancel.clone()),
            );
        }
        let _active_guard = YouTubeActiveDownloadGuard {
            active_tokens: Arc::clone(&self.active_download_tokens),
            active_downloads: Arc::clone(&self.active_downloads),
            active_progress: Arc::clone(&self.active_progress),
            video_id: video.video_id.clone(),
        };

        self.validate_source_url(&video.webpage_url)?;
        let cfg = self.cfg.read().await.clone();
        let channel = match video.channel_id.as_deref() {
            Some(cid) => {
                let ch = self.db.get_youtube_channel(cid).await?;
                if ch.is_none() || dl_cancel.is_cancelled() {
                    return Err(MonarrError::Policy(
                        "youtube channel deleted or revoked before download".into(),
                    ));
                }
                ch
            }
            None => None,
        };
        if dl_cancel.is_cancelled() {
            return Err(MonarrError::Policy(
                "youtube video download cancelled before start".into(),
            ));
        }
        let mut spec = self.resolve_effective_spec(&cfg, channel.as_ref()).await;
        // A channel grab explicitly includes uploads before the subscription date.
        // Keep that decision through retries and the external downloader fallback.
        if video.extractor == channel_grab::UPLOADS_EXTRACTOR {
            spec.download_after = None;
        }
        if let Some(ref vq) = video.quality_label {
            if !vq.trim().is_empty()
                && channel
                    .as_ref()
                    .and_then(|c| c.quality_override.as_deref())
                    .is_none()
                && channel
                    .as_ref()
                    .and_then(|c| c.preset_id.as_deref())
                    .is_none()
            {
                spec.quality = vq.clone();
            }
        }
        presets::validate_output_root(&cfg, &spec.output_root, &[])?;

        let root_path = spec.output_root.clone();
        let staging_dir = root_path
            .join(".staging")
            .join(sanitize_path_segment(&video.video_id));

        let mut recovered_pending: Option<(PathBuf, PathBuf, String)> = None;
        if publication::has_pending_staging(&self.db, &staging_dir).await? {
            let catalog_item_id = self
                .ensure_catalog_item_for_download(&root_path, channel.as_ref(), video)
                .await?;
            match publication::recover_staging(
                &self.db,
                &video.video_id,
                Some(&catalog_item_id),
                None,
                &staging_dir,
                &root_path,
            )
            .await?
            {
                publication::Recovery::Fresh => {}
                publication::Recovery::Pending {
                    source,
                    destination,
                    monitored_source: None,
                } => {
                    recovered_pending = Some((source, destination, catalog_item_id));
                }
                publication::Recovery::Pending { .. } => {
                    return Err(MonarrError::Policy(
                        "A monitored episode cannot be published as a feed video.".into(),
                    ));
                }
                publication::Recovery::Committed {
                    file_id: _,
                    destination,
                } => {
                    let file_size = tokio::fs::metadata(&destination)
                        .await
                        .map(|m| m.len())
                        .unwrap_or(0);
                    self.emit_progress_event(
                        "youtube",
                        &video.video_id,
                        video.channel_id.as_deref(),
                        &video.title,
                        "completed",
                        Some(100.0),
                        file_size,
                        Some(file_size),
                        None,
                        Some(0),
                    );
                    return Ok(DownloadOutcome::Downloaded);
                }
            }
        }

        let (src_file, printed_meta, recovered_dest, recovered_catalog_item_id) = if let Some((
            src,
            dest,
            cid,
        )) =
            recovered_pending
        {
            (src, None, Some(dest), Some(cid))
        } else {
            if is_valid_youtube_video_id(&video.video_id)
                && self.already_owned(&video.video_id, None).await?
            {
                self.db
                    .mark_youtube_video_skipped(&video.video_id, "already_in_library")
                    .await?;
                return Ok(DownloadOutcome::Skipped);
            }
            let (engine, yt_dlp, _) = self.probe_engine_and_binaries().await;
            let fallback_helper = authorized_external_fallback(&cfg, &engine, &yt_dlp);
            let prefer_native = should_prefer_native_youtube_download(
                &video.webpage_url,
                &spec,
                fallback_helper.is_some(),
            );
            if !prefer_native && fallback_helper.is_none() {
                return Err(MonarrError::Policy(
                        unsupported_native_explicit_policy(&video.webpage_url, &spec)
                            .unwrap_or_else(|| {
                                "requested YouTube download policy requires a configured authorized external fallback downloader".into()
                            }),
                    ));
            }

            tokio::fs::create_dir_all(&staging_dir)
                .await
                .map_err(|e| MonarrError::Storage(format!("failed creating staging dir: {e}")))?;

            let cookie_epoch = self.auth_revocation_epoch.load(Ordering::Acquire);
            let mut cookie_guard =
                ScopedStagingCookieGuard(self.materialize_cookies_in_staging(&staging_dir).await);
            let cfg_cookie = cfg.cookies_file.as_deref().filter(|p| p.exists());

            let output_tpl = staging_dir
                .join("%(id)s.%(ext)s")
                .to_string_lossy()
                .to_string();

            let _admission_permit = self.admission.acquire(AdmissionKind::Ytdlp).await?;
            let stream_res = if prefer_native {
                match self
                    .download_single_video_native(
                        video,
                        &spec,
                        &staging_dir,
                        cfg.download_timeout_secs.max(60),
                        dl_cancel.clone(),
                    )
                    .await
                {
                    Ok(meta) => Ok(meta),
                    Err(native_err) if !dl_cancel.is_cancelled() => {
                        if let Some(ref helper) = fallback_helper {
                            if self.auth_revocation_epoch.load(Ordering::Acquire) != cookie_epoch
                                && self.load_vault_cookies_txt().await.is_none()
                            {
                                cookie_guard.clear_now();
                            }
                            let effective_cookies = cookie_guard.path().or(cfg_cookie);
                            tracing::warn!(
                                video_id = %video.video_id,
                                helper_bin = %helper.bin,
                                helper_version = %helper.version,
                                error = %native_err,
                                "built-in stream downloader failed; retrying via authorized external fallback"
                            );
                            clean_staging_media_preserving_cookies(&staging_dir, effective_cookies)
                                .await;
                            let args = presets::build_yt_dlp_args_from_spec_with_policy(
                                &cfg,
                                &spec,
                                &output_tpl,
                                &video.webpage_url,
                                effective_cookies,
                                false,
                                true,
                                self.allow_loopback_in_tests(),
                            )?;
                            let timeout_secs = cfg.download_timeout_secs.max(30);
                            self.run_yt_dlp_streaming(
                                &helper.bin,
                                &args,
                                &video.video_id,
                                video.channel_id.as_deref(),
                                &video.title,
                                timeout_secs,
                                dl_cancel.clone(),
                            )
                            .await
                        } else {
                            Err(native_err)
                        }
                    }
                    Err(native_err) => Err(native_err),
                }
            } else {
                let helper = fallback_helper.ok_or_else(|| {
                        MonarrError::Policy(
                            unsupported_native_explicit_policy(&video.webpage_url, &spec)
                                .unwrap_or_else(|| {
                                    "requested YouTube download policy requires a configured authorized external fallback downloader".into()
                                }),
                        )
                    })?;
                let effective_cookies = cookie_guard.path().or(cfg_cookie);
                tracing::info!(
                    video_id = %video.video_id,
                    helper_bin = %helper.bin,
                    helper_version = %helper.version,
                    "routing YouTube download to authorized external fallback"
                );
                let args = presets::build_yt_dlp_args_from_spec_with_policy(
                    &cfg,
                    &spec,
                    &output_tpl,
                    &video.webpage_url,
                    effective_cookies,
                    false,
                    true,
                    self.allow_loopback_in_tests(),
                )?;

                let timeout_secs = cfg.download_timeout_secs.max(30);
                self.run_yt_dlp_streaming(
                    &helper.bin,
                    &args,
                    &video.video_id,
                    video.channel_id.as_deref(),
                    &video.title,
                    timeout_secs,
                    dl_cancel.clone(),
                )
                .await
            };

            cookie_guard.clear_now();

            let printed_meta = match stream_res {
                Ok(m) => m,
                Err(e) => {
                    let _ = tokio::fs::remove_dir_all(&staging_dir).await;
                    self.emit_progress_event(
                        "youtube",
                        &video.video_id,
                        video.channel_id.as_deref(),
                        &video.title,
                        "failed",
                        None,
                        0,
                        None,
                        None,
                        None,
                    );
                    return Err(e);
                }
            };

            let produced_file = find_staged_media_file(&staging_dir).await?;
            let Some(src_file) = produced_file else {
                let _ = tokio::fs::remove_dir_all(&staging_dir).await;
                self.db
                    .mark_youtube_video_skipped(&video.video_id, "filtered_by_rules")
                    .await?;
                return Ok(DownloadOutcome::Skipped);
            };
            (src_file, printed_meta, None, None)
        };

        let resolved_title = printed_meta
            .as_ref()
            .and_then(|m| m.title.clone())
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(|| video.title.clone());
        let resolved_duration = printed_meta
            .as_ref()
            .and_then(|m| m.duration_secs)
            .or(video.duration_secs);
        let resolved_desc = printed_meta
            .as_ref()
            .and_then(|m| m.description.clone())
            .or_else(|| video.description.clone());
        let resolved_pub = printed_meta
            .as_ref()
            .and_then(|m| m.upload_date)
            .or(video.published_at)
            .unwrap_or_else(Utc::now);
        let ext = src_file
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or(&spec.container)
            .to_string();

        let (season_num, base_ep) = compute_season_and_base_episode(
            resolved_pub,
            video.playlist_index,
            &spec.episode_numbering_mode,
        );
        let episode_num = if let Some(cid) = video.channel_id.as_deref() {
            self.db
                .next_episode_number_for_season_excluding(
                    cid,
                    season_num,
                    base_ep,
                    &spec.episode_numbering_mode,
                    Some(&video.video_id),
                )
                .await
                .unwrap_or(base_ep)
        } else {
            base_ep
        };

        let ctx = presets::TemplateContext {
            subscription_name: channel
                .as_ref()
                .map(|c| c.title.clone())
                .unwrap_or_else(|| "_AdHoc".to_string()),
            uploader: channel
                .as_ref()
                .map(|c| c.title.clone())
                .unwrap_or_else(|| "_AdHoc".to_string()),
            title: resolved_title.clone(),
            uid: video.video_id.clone(),
            ext: ext.clone(),
            published_at: resolved_pub,
            season: season_num,
            episode: episode_num,
            episode_numbering_mode: spec.episode_numbering_mode.clone(),
            playlist_index: video.playlist_index,
            playlist_title: channel.as_ref().and_then(|c| {
                if c.source_kind == "playlist" {
                    Some(c.title.clone())
                } else {
                    None
                }
            }),
        };

        let dest_path = if let Some(dest) = recovered_dest {
            dest
        } else if channel.is_some() {
            presets::render_output_path(&spec, &ctx)?
        } else {
            plan_plex_output_path(
                &root_path,
                None,
                &resolved_title,
                &video.video_id,
                Some(resolved_pub),
                &ext,
            )
        };

        if dl_cancel.is_cancelled() {
            if !publication::has_pending_staging(&self.db, &staging_dir)
                .await
                .unwrap_or(true)
            {
                let _ = tokio::fs::remove_dir_all(&staging_dir).await;
            }
            return Err(MonarrError::Policy(
                "youtube video download cancelled before publication".into(),
            ));
        }
        if let Some(ref cid) = video.channel_id {
            if self.db.get_youtube_channel(cid).await?.is_none() {
                if !publication::has_pending_staging(&self.db, &staging_dir)
                    .await
                    .unwrap_or(true)
                {
                    let _ = tokio::fs::remove_dir_all(&staging_dir).await;
                }
                return Err(MonarrError::Policy(
                    "youtube channel deleted before publication".into(),
                ));
            }
        }
        if !matches!(
            self.db.get_youtube_video(&video.video_id).await?,
            Some(ref cur) if cur.status == "downloading"
        ) {
            if !publication::has_pending_staging(&self.db, &staging_dir)
                .await
                .unwrap_or(true)
            {
                let _ = tokio::fs::remove_dir_all(&staging_dir).await;
            }
            return Err(MonarrError::Policy(
                "youtube video revoked or skipped before publication".into(),
            ));
        }

        let catalog_item_id = match recovered_catalog_item_id {
            Some(cid) => cid,
            None => {
                self.ensure_catalog_item_for_download(&root_path, channel.as_ref(), video)
                    .await?
            }
        };

        let durable_pub = publication::reserve_publication(
            &self.db,
            &video.video_id,
            &catalog_item_id,
            None,
            &src_file,
            &dest_path,
            Some(&staging_dir),
            &root_path,
        )
        .await?;

        let published_sidecars = if spec.write_sidecar_subtitles && !spec.embed_subtitles {
            let plan = sidecar_publication::plan_sidecar_publication(
                &self.db,
                &staging_dir,
                &dest_path,
                &catalog_item_id,
                &spec.subtitle_languages,
                true,
            )
            .await?;
            sidecar_publication::publish_planned_sidecars(&plan).await?
        } else {
            Vec::new()
        };

        let verified_identity = match durable_pub.publish().await {
            Ok(id) => id,
            Err(err) => {
                sidecar_publication::rollback_published_sidecars(&published_sidecars).await;
                return Err(err);
            }
        };
        let file_size = verified_identity.size_bytes;
        let (dev, ino) = (verified_identity.dev, verified_identity.ino);

        let channel_dir = root_path.join(sanitize_path_segment(
            channel
                .as_ref()
                .map(|c| c.title.as_str())
                .unwrap_or("_AdHoc"),
        ));

        let mut created_nfos: Vec<PathBuf> = Vec::new();
        if spec.write_nfo {
            if let Some(ref ch) = channel {
                let tvshow_nfo = channel_dir.join("tvshow.nfo");
                let xml = presets::render_tvshow_nfo_detailed(
                    &ch.title,
                    &ch.channel_id,
                    ch.description.as_deref(),
                    spec.download_artwork,
                );
                if matches!(
                    publication::write_nfo_if_missing_tracked(&tvshow_nfo, &xml).await,
                    Ok(true)
                ) {
                    created_nfos.push(tvshow_nfo);
                }
            }
            let ep_nfo = dest_path.with_extension("nfo");
            let xml = presets::render_episode_nfo_detailed(
                &resolved_title,
                &video.video_id,
                Some(resolved_pub),
                season_num,
                episode_num,
                resolved_desc.as_deref(),
                None,
            );
            if matches!(
                publication::write_nfo_if_missing_tracked(&ep_nfo, &xml).await,
                Ok(true)
            ) {
                created_nfos.push(ep_nfo);
            }
        }

        let vcodec = printed_meta.as_ref().and_then(|m| m.vcodec.clone());
        let acodec = printed_meta.as_ref().and_then(|m| m.acodec.clone());
        let media_file_id = durable_pub.file_id.clone();
        let now = Utc::now();

        let media_file = MediaFileEntry {
            id: media_file_id.clone(),
            catalog_item_id: catalog_item_id.clone(),
            path: dest_path.clone(),
            size_bytes: file_size,
            dev,
            ino,
            quality_label: spec.quality.clone(),
            score: 100,
            source_info_hash: None,
            imported_at: now,
        };

        let event = MonarrEvent::FileImported {
            catalog_item_id: catalog_item_id.clone(),
            kind: MediaKind::ChannelFeed,
            source_path: src_file,
            dest_path: dest_path.clone(),
            hardlinked: false,
            media_file_id: Some(media_file_id.clone()),
            is_upgrade: false,
            quality_label: Some(spec.quality.clone()),
            release_group: None,
            custom_format_score: None,
            season: Some(season_num),
            episode: Some(episode_num),
            at: now,
        };

        let sidecars_for_tx = published_sidecars.clone();
        let tx_catalog_item_id = catalog_item_id.clone();
        let tx_media_file_id = media_file_id.clone();
        let tx_video_id = video.video_id.clone();
        let tx_resolved_title = resolved_title.clone();
        let tx_dest_path_str = dest_path.to_string_lossy().to_string();
        let tx_quality = spec.quality.clone();
        let tx_vcodec = vcodec;
        let tx_acodec = acodec;

        let mediainfo_summary = printed_meta
            .as_ref()
            .and_then(|meta| meta.to_mediainfo_summary(&ext));
        let artwork_payload = if spec.download_artwork {
            channel.as_ref().and_then(|ch| {
                let sidecars = presets::plan_artwork_paths(&channel_dir, &dest_path);
                let needs_art = (!sidecars.poster.exists() && ch.thumbnail_url.is_some())
                    || (!sidecars.fanart.exists() && ch.fanart_url.is_some());
                needs_art.then(|| {
                    json!({
                        "channel_id": ch.channel_id,
                        "poster_path": sidecars.poster.to_string_lossy(),
                        "fanart_path": sidecars.fanart.to_string_lossy(),
                        "thumbnail_url": ch.thumbnail_url,
                        "fanart_url": ch.fanart_url,
                    })
                })
            })
        } else {
            None
        };
        let policy_rev = youtube_policy_revision(&spec);
        let post_jobs = build_youtube_postprocess_v2_jobs(
            &catalog_item_id,
            &media_file_id,
            &dest_path,
            durable_pub.sha256_hex(),
            &policy_rev,
            mediainfo_summary.is_none(),
            artwork_payload,
            now,
        );
        let occurrence_ref = self
            .resolve_playlist_occurrence_for_video(channel.as_ref(), video)
            .await?;
        let claim = self.db.scoped_claim();

        let sidecars_for_rollback = published_sidecars.clone();
        if let Err(err) = self
            .db
            .commit_youtube_occurrence_publication_bundle(
                &durable_pub.key,
                &durable_pub.pending,
                &media_file,
                &event,
                None,
                occurrence_ref
                    .as_ref()
                    .map(|(acc, prov, src, occ, vid, pos)| {
                        (
                            acc.as_str(),
                            prov.as_str(),
                            src.as_str(),
                            occ.as_str(),
                            vid.as_str(),
                            *pos,
                        )
                    }),
                &post_jobs,
                claim.as_ref(),
                move |conn| {
                    if !sidecars_for_tx.is_empty() {
                        sidecar_publication::persist_published_sidecars_tx(
                            conn,
                            &tx_catalog_item_id,
                            &tx_media_file_id,
                            &sidecars_for_tx,
                        )?;
                    }
                    Database::mark_youtube_video_downloaded_detailed_tx(
                        conn,
                        &tx_video_id,
                        Some(&tx_resolved_title),
                        resolved_duration,
                        Some(&tx_media_file_id),
                        &tx_dest_path_str,
                        file_size,
                        &tx_quality,
                        Some(season_num),
                        Some(episode_num),
                        tx_vcodec.as_deref(),
                        tx_acodec.as_deref(),
                    )?;
                    Ok(())
                },
            )
            .await
        {
            sidecar_publication::rollback_published_sidecars(&sidecars_for_rollback).await;
            for nfo in created_nfos {
                let _ = tokio::fs::remove_file(nfo).await;
            }
            return Err(err);
        }

        if let Some(summary) = mediainfo_summary {
            let mtime_unix = std::fs::metadata(&dest_path)
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            let fp = mediainfo_fingerprint(dev, ino, file_size, mtime_unix);
            let _ = self
                .db
                .upsert_youtube_mediainfo(&media_file_id, &summary, &fp)
                .await;
        }

        durable_pub.finish().await?;

        // Emit completion and FileImported events strictly after the single atomic tx succeeds.
        self.emit_progress_event(
            "youtube",
            &video.video_id,
            video.channel_id.as_deref(),
            &resolved_title,
            "completed",
            Some(100.0),
            file_size,
            Some(file_size),
            None,
            Some(0),
        );
        self.events.publish(event);

        let _ = tokio::fs::remove_dir_all(&staging_dir).await;

        Ok(DownloadOutcome::Downloaded)
    }

    async fn materialize_cookies_in_staging(&self, staging_dir: &Path) -> Option<PathBuf> {
        let raw = self.load_vault_cookies_txt().await?;
        let path = staging_dir.join("cookies.txt");
        let path_owned = path.clone();
        let written = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
            use std::io::Write;
            let _ = std::fs::remove_file(&path_owned);
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut f = opts.open(&path_owned)?;
            f.write_all(raw.as_bytes())?;
            f.sync_all()?;
            Ok(())
        })
        .await;
        match written {
            Ok(Ok(())) => Some(path),
            _ => None,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_progress_event(
        &self,
        source_kind: &str,
        item_id: &str,
        channel_id: Option<&str>,
        title: &str,
        stage: &str,
        percent: Option<f32>,
        downloaded_bytes: u64,
        total_bytes: Option<u64>,
        speed_bps: Option<u64>,
        eta_secs: Option<u64>,
    ) {
        let now = Utc::now();
        if let Ok(mut guard) = self.active_progress.lock() {
            if stage == "completed" || stage == "failed" {
                guard.remove(item_id);
            } else {
                guard.insert(
                    item_id.to_string(),
                    FeedProgressSnapshot {
                        source_kind: source_kind.to_string(),
                        item_id: item_id.to_string(),
                        channel_id: channel_id.map(str::to_string),
                        title: title.to_string(),
                        stage: stage.to_string(),
                        percent,
                        downloaded_bytes,
                        total_bytes,
                        speed_bps,
                        eta_secs,
                        updated_at: now,
                    },
                );
            }
        }
        self.events.publish(MonarrEvent::FeedDownloadProgress {
            source_kind: source_kind.to_string(),
            item_id: item_id.to_string(),
            channel_id: channel_id.map(str::to_string),
            title: title.to_string(),
            stage: stage.to_string(),
            percent,
            downloaded_bytes,
            total_bytes,
            speed_bps,
            eta_secs,
            at: now,
        });
    }

    #[allow(clippy::too_many_arguments)]
    async fn download_single_video_native(
        &self,
        video: &YouTubeVideoRow,
        spec: &presets::ResolvedDownloadSpec,
        staging_dir: &Path,
        timeout_secs: u64,
        cancel: CancellationToken,
    ) -> Result<Option<PrintedYtDlpMeta>> {
        if let Some(reason) = unsupported_native_explicit_policy(&video.webpage_url, spec) {
            return Err(MonarrError::Policy(reason));
        }
        let explicit = match spec.custom_format_selector.as_deref().map(str::trim) {
            Some(raw) if !raw.is_empty() => {
                Some(native_format_selector(spec, raw).ok_or_else(|| {
                    MonarrError::Policy(
                        "custom YouTube selector or postprocessing requires yt-dlp".into(),
                    )
                })?)
            }
            _ => None,
        };
        self.emit_progress_event(
            "youtube",
            &video.video_id,
            video.channel_id.as_deref(),
            &video.title,
            "starting",
            Some(0.0),
            0,
            None,
            None,
            None,
        );

        let meta =
            youtube_native_extractor::fetch_player_info(&self.http, &video.webpage_url).await?;

        if spec.skip_shorts && video.is_short {
            return Ok(None);
        }
        let dur_u32 = meta.duration_secs.and_then(|d| u32::try_from(d).ok());
        if let Some(d) = dur_u32 {
            if let Some(min_d) = spec.min_duration_secs {
                if d < min_d {
                    return Ok(None);
                }
            }
            if let Some(max_d) = spec.max_duration_secs {
                if d > max_d {
                    return Ok(None);
                }
            }
            if spec.skip_shorts && d <= 62 && video.webpage_url.contains("/shorts/") {
                return Ok(None);
            }
        }

        let selected = match explicit {
            Some((selector, audio_only)) => selector.select(&meta, audio_only)?,
            None => {
                let effective_quality = if is_audio_only_quality(&spec.quality) {
                    "audio"
                } else {
                    spec.quality.as_str()
                };
                youtube_native_extractor::select_best_streams(
                    &meta,
                    effective_quality,
                    &spec.video_codec,
                    &spec.audio_format,
                )?
            }
        };

        let safe_id = sanitize_path_segment(&video.video_id);
        let out_ext = native_output_ext(&selected, spec)?;
        match selected {
            youtube_native_extractor::SelectedStreams::SeparateAv {
                video: vfmt,
                audio: afmt,
                user_agent,
            } => {
                let v_tmp = staging_dir.join(format!("{safe_id}.v.fmp4"));
                let a_tmp = staging_dir.join(format!("{safe_id}.a.fmp4"));
                let final_out = staging_dir.join(format!("{safe_id}.{out_ext}"));

                let v_total = vfmt.content_length;
                let a_total = afmt.content_length;
                let combined_total = v_total.zip(a_total).and_then(|(v, a)| v.checked_add(a));
                let mut last_emit = Instant::now();

                let v_bytes = youtube_native_extractor::download_stream_chunked(
                    youtube_native_extractor::StreamDownloadCtx {
                        http: &self.http,
                        user_agent: &user_agent,
                        timeout_secs,
                        cancel: &cancel,
                    },
                    &vfmt.url,
                    v_total,
                    &v_tmp,
                    |dl, _| {
                        if last_emit.elapsed() >= Duration::from_secs(1) {
                            last_emit = Instant::now();
                            let pct = combined_total
                                .map(|t| ((dl as f64 / t as f64) * 95.0).clamp(0.0, 95.0) as f32);
                            self.emit_progress_event(
                                "youtube",
                                &video.video_id,
                                video.channel_id.as_deref(),
                                &meta.title,
                                "downloading",
                                pct,
                                dl,
                                combined_total,
                                None,
                                None,
                            );
                        }
                    },
                )
                .await?;

                youtube_native_extractor::download_stream_chunked(
                    youtube_native_extractor::StreamDownloadCtx {
                        http: &self.http,
                        user_agent: &user_agent,
                        timeout_secs,
                        cancel: &cancel,
                    },
                    &afmt.url,
                    a_total,
                    &a_tmp,
                    |dl, _| {
                        if last_emit.elapsed() >= Duration::from_secs(1) {
                            last_emit = Instant::now();
                            let done = v_bytes + dl;
                            let pct = combined_total
                                .map(|t| ((done as f64 / t as f64) * 95.0).clamp(0.0, 95.0) as f32);
                            self.emit_progress_event(
                                "youtube",
                                &video.video_id,
                                video.channel_id.as_deref(),
                                &meta.title,
                                "downloading",
                                pct,
                                done,
                                combined_total,
                                None,
                                None,
                            );
                        }
                    },
                )
                .await?;

                self.emit_progress_event(
                    "youtube",
                    &video.video_id,
                    video.channel_id.as_deref(),
                    &meta.title,
                    "postprocessing",
                    Some(97.0),
                    combined_total.unwrap_or(v_bytes),
                    combined_total,
                    None,
                    None,
                );

                let v_path = v_tmp.clone();
                let a_path = a_tmp.clone();
                let out_path = final_out.clone();
                tokio::task::spawn_blocking(move || {
                    youtube_native_muxer::mux_av_mp4(&v_path, &a_path, &out_path)
                })
                .await
                .map_err(|e| MonarrError::Internal(format!("native mp4 mux join failed: {e}")))??;

                let _ = tokio::fs::remove_file(&v_tmp).await;
                let _ = tokio::fs::remove_file(&a_tmp).await;

                Ok(Some(PrintedYtDlpMeta {
                    title: Some(meta.title),
                    duration_secs: dur_u32,
                    description: meta.description,
                    vcodec: Some(vfmt.codecs),
                    acodec: Some(afmt.codecs),
                    width: vfmt.width,
                    height: vfmt.height,
                    fps: vfmt.fps.map(|f| f as f64),
                    tbr_kbps: (vfmt.bitrate > 0).then_some(vfmt.bitrate as f64 / 1000.0),
                    audio_bitrate_bps: (afmt.bitrate > 0).then_some(afmt.bitrate),
                    asr_hz: None,
                    audio_channels: afmt.audio_channels,
                    language: None,
                    upload_date: meta.upload_date,
                    probe_source: Some("native_innertube".to_string()),
                    dynamic_range: None,
                }))
            }
            youtube_native_extractor::SelectedStreams::Progressive { stream, user_agent } => {
                let final_out = staging_dir.join(format!("{safe_id}.{out_ext}"));
                let mut last_emit = Instant::now();
                youtube_native_extractor::download_stream_chunked(
                    youtube_native_extractor::StreamDownloadCtx {
                        http: &self.http,
                        user_agent: &user_agent,
                        timeout_secs,
                        cancel: &cancel,
                    },
                    &stream.url,
                    stream.content_length,
                    &final_out,
                    |dl, tot| {
                        if last_emit.elapsed() >= Duration::from_secs(1) {
                            last_emit = Instant::now();
                            let pct = tot
                                .map(|t| ((dl as f64 / t as f64) * 98.0).clamp(0.0, 98.0) as f32);
                            self.emit_progress_event(
                                "youtube",
                                &video.video_id,
                                video.channel_id.as_deref(),
                                &meta.title,
                                "downloading",
                                pct,
                                dl,
                                tot,
                                None,
                                None,
                            );
                        }
                    },
                )
                .await?;
                Ok(Some(PrintedYtDlpMeta {
                    title: Some(meta.title),
                    duration_secs: dur_u32,
                    description: meta.description,
                    vcodec: Some(stream.codecs),
                    acodec: None,
                    width: stream.width,
                    height: stream.height,
                    fps: stream.fps.map(|f| f as f64),
                    tbr_kbps: (stream.bitrate > 0).then_some(stream.bitrate as f64 / 1000.0),
                    audio_bitrate_bps: None,
                    asr_hz: None,
                    audio_channels: stream.audio_channels,
                    language: None,
                    upload_date: meta.upload_date,
                    probe_source: Some("native_innertube".to_string()),
                    dynamic_range: None,
                }))
            }
            youtube_native_extractor::SelectedStreams::AudioOnly { audio, user_agent } => {
                let raw_tmp = staging_dir.join(format!("{safe_id}.a.fmp4"));
                let final_out = staging_dir.join(format!("{safe_id}.{out_ext}"));
                let mut last_emit = Instant::now();
                youtube_native_extractor::download_stream_chunked(
                    youtube_native_extractor::StreamDownloadCtx {
                        http: &self.http,
                        user_agent: &user_agent,
                        timeout_secs,
                        cancel: &cancel,
                    },
                    &audio.url,
                    audio.content_length,
                    &raw_tmp,
                    |dl, tot| {
                        if last_emit.elapsed() >= Duration::from_secs(1) {
                            last_emit = Instant::now();
                            let pct = tot
                                .map(|t| ((dl as f64 / t as f64) * 95.0).clamp(0.0, 95.0) as f32);
                            self.emit_progress_event(
                                "youtube",
                                &video.video_id,
                                video.channel_id.as_deref(),
                                &meta.title,
                                "downloading",
                                pct,
                                dl,
                                tot,
                                None,
                                None,
                            );
                        }
                    },
                )
                .await?;
                let src_p = raw_tmp.clone();
                let dst_p = final_out.clone();
                tokio::task::spawn_blocking(move || {
                    youtube_native_muxer::remux_single_mp4(&src_p, &dst_p)
                })
                .await
                .map_err(|e| {
                    MonarrError::Internal(format!("native m4a remux join failed: {e}"))
                })??;
                let _ = tokio::fs::remove_file(&raw_tmp).await;
                Ok(Some(PrintedYtDlpMeta {
                    title: Some(meta.title),
                    duration_secs: dur_u32,
                    description: meta.description,
                    vcodec: None,
                    acodec: Some(audio.codecs),
                    width: None,
                    height: None,
                    fps: None,
                    tbr_kbps: None,
                    audio_bitrate_bps: (audio.bitrate > 0).then_some(audio.bitrate),
                    asr_hz: None,
                    audio_channels: audio.audio_channels,
                    language: None,
                    upload_date: meta.upload_date,
                    probe_source: Some("native_innertube".to_string()),
                    dynamic_range: None,
                }))
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_yt_dlp_streaming(
        &self,
        yt_dlp_bin: &str,
        args: &[String],
        video_id: &str,
        channel_id: Option<&str>,
        title: &str,
        timeout_secs: u64,
        cancel: CancellationToken,
    ) -> Result<Option<PrintedYtDlpMeta>> {
        self.emit_progress_event(
            "youtube",
            video_id,
            channel_id,
            title,
            "starting",
            Some(0.0),
            0,
            None,
            None,
            None,
        );

        let mut cmd = Command::new(yt_dlp_bin);
        configure_clean_yt_helper_command(&mut cmd);
        let mut child = cmd
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::NotFound {
                    MonarrError::Config(format!(
                        "Optional external fallback downloader '{yt_dlp_bin}' was not found in PATH; standard YouTube downloads use the built-in stream engine, or configure [arr.feeds].yt_dlp_bin for external fallback/non-YouTube URLs"
                    ))
                } else {
                    MonarrError::Network(format!("yt-dlp: failed spawning yt-dlp: {e}"))
                }
            })?;

        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| MonarrError::Internal("missing yt-dlp stdout pipe".into()))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| MonarrError::Internal("missing yt-dlp stderr pipe".into()))?;

        let stderr_ring: Arc<Mutex<VecDeque<String>>> =
            Arc::new(Mutex::new(VecDeque::with_capacity(MAX_STDERR_RING_LINES)));
        let stderr_ring_task = Arc::clone(&stderr_ring);
        let stderr_task = tokio::spawn(async move {
            let mut reader = BufReader::new(stderr);
            let mut buf = Vec::new();
            let mut total_bytes = 0usize;
            while let Ok(n) =
                read_bounded_line(&mut reader, MAX_YTDLP_STDOUT_LINE_BYTES, &mut buf).await
            {
                if n == 0 {
                    break;
                }
                let line =
                    String::from_utf8_lossy(&buf[..buf.len().min(MAX_YTDLP_STDOUT_LINE_BYTES)])
                        .trim()
                        .to_string();
                buf.clear();
                if line.is_empty() {
                    continue;
                }
                if let Ok(mut ring) = stderr_ring_task.lock() {
                    while ring.len() >= MAX_STDERR_RING_LINES || total_bytes > MAX_STDERR_RING_BYTES
                    {
                        if let Some(removed) = ring.pop_front() {
                            total_bytes = total_bytes.saturating_sub(removed.len());
                        } else {
                            break;
                        }
                    }
                    total_bytes += line.len();
                    ring.push_back(line);
                }
            }
        });

        let engine = self.clone();
        let vid = video_id.to_string();
        let ch_id = channel_id.map(str::to_string);
        let title_owned = title.to_string();
        let stdout_task = tokio::spawn(async move {
            let mut reader = BufReader::new(stdout);
            let mut buf = Vec::new();
            let mut printed_meta: Option<PrintedYtDlpMeta> = None;
            let mut last_stage = String::from("starting");
            let mut last_emit = Instant::now() - Duration::from_secs(2);

            while let Ok(n) =
                read_bounded_line(&mut reader, MAX_YTDLP_STDOUT_LINE_BYTES, &mut buf).await
            {
                if n == 0 {
                    break;
                }
                let line =
                    String::from_utf8_lossy(&buf[..buf.len().min(MAX_YTDLP_STDOUT_LINE_BYTES)])
                        .trim()
                        .to_string();
                buf.clear();
                if line.is_empty() {
                    continue;
                }

                if let Some(rest) = line.strip_prefix("MONARR_META|") {
                    if let Some(meta) = parse_monarr_meta_line(rest) {
                        printed_meta = Some(meta);
                    }
                } else if let Some(rest) = line.strip_prefix("MONARR_PROG|") {
                    let parts: Vec<&str> = rest.split('|').collect();
                    if parts.len() >= 6 {
                        let dl_bytes = parts[1].trim().parse::<u64>().unwrap_or(0);
                        let total_exact = parts[2].trim().parse::<u64>().ok();
                        let total_est = parts[3].trim().parse::<u64>().ok();
                        let total = total_exact.or(total_est).filter(|v| *v > 0);
                        let speed = parts[4]
                            .trim()
                            .parse::<f64>()
                            .ok()
                            .filter(|v| *v >= 0.0)
                            .map(|v| v.round() as u64);
                        let eta = parts[5]
                            .trim()
                            .parse::<f64>()
                            .ok()
                            .filter(|v| *v >= 0.0)
                            .map(|v| v.round() as u64);
                        let stage = if parts[0].trim() == "finished" {
                            "merging"
                        } else {
                            "downloading"
                        };
                        let pct = total.map(|t| {
                            ((dl_bytes as f64 / t as f64) * 100.0).clamp(0.0, 100.0) as f32
                        });
                        let stage_changed = stage != last_stage;
                        if stage_changed || last_emit.elapsed() >= Duration::from_secs(1) {
                            last_stage = stage.to_string();
                            last_emit = Instant::now();
                            engine.emit_progress_event(
                                "youtube",
                                &vid,
                                ch_id.as_deref(),
                                &title_owned,
                                stage,
                                pct,
                                dl_bytes,
                                total,
                                speed,
                                eta,
                            );
                        }
                    }
                } else if line.starts_with("MONARR_POST|") {
                    if last_stage != "postprocessing" {
                        last_stage = "postprocessing".to_string();
                        last_emit = Instant::now();
                        engine.emit_progress_event(
                            "youtube",
                            &vid,
                            ch_id.as_deref(),
                            &title_owned,
                            "postprocessing",
                            Some(99.0),
                            0,
                            None,
                            None,
                            None,
                        );
                    }
                } else if line.starts_with('{') && printed_meta.is_none() {
                    if let Some(meta) = parse_monarr_meta_line(&line) {
                        printed_meta = Some(meta);
                    }
                }
            }
            printed_meta
        });

        let wait_fut = child.wait();
        let timeout_fut = tokio::time::sleep(Duration::from_secs(timeout_secs));
        let exit_status = tokio::select! {
            res = wait_fut => {
                res.map_err(|e| MonarrError::Network(format!("yt-dlp wait failed: {e}")))?
            }
            _ = timeout_fut => {
                kill_and_reap_yt_helper_group(&mut child).await;
                stdout_task.abort();
                stderr_task.abort();
                return Err(MonarrError::Network(format!(
                    "yt-dlp timed out after {timeout_secs}s"
                )));
            }
            _ = cancel.cancelled() => {
                kill_and_reap_yt_helper_group(&mut child).await;
                stdout_task.abort();
                stderr_task.abort();
                return Err(MonarrError::Internal("yt-dlp cancelled by shutdown".into()));
            }
        };

        let printed_meta = stdout_task.await.unwrap_or(None);
        let _ = stderr_task.await;

        if !exit_status.success() {
            let err_lines: Vec<String> = stderr_ring
                .lock()
                .map(|r| r.iter().cloned().collect())
                .unwrap_or_default();
            if is_valid_youtube_video_id(video_id) {
                let diagnostic = err_lines
                    .iter()
                    .rev()
                    .find(|line| line.starts_with("ERROR:"))
                    .or_else(|| err_lines.last())
                    .map(String::as_str)
                    .unwrap_or_default();
                return Err(MonarrError::Network(format!(
                    "yt-dlp: {}",
                    youtube_helper_cause(diagnostic)
                )));
            }
            let combined = err_lines.join(" | ");
            return Err(MonarrError::Network(format!(
                "yt-dlp: {}",
                truncate_str(
                    if combined.is_empty() {
                        "non-zero exit status"
                    } else {
                        &combined
                    },
                    500
                )
            )));
        }

        Ok(printed_meta)
    }

    async fn resolve_playlist_occurrence_for_video(
        &self,
        channel: Option<&YouTubeChannelRow>,
        video: &YouTubeVideoRow,
    ) -> Result<Option<(String, String, String, String, String, Option<i64>)>> {
        let Some(ch) = channel else {
            return Ok(None);
        };
        if ch.source_kind != "playlist" {
            return Ok(None);
        }
        let playlist_id = ch
            .playlist_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&ch.channel_id)
            .to_string();
        let account = ch.account_id.as_deref().unwrap_or("").trim().to_string();
        let provider = PLAYLIST_MEMBERSHIP_PROVIDER.to_string();
        let vid = video.video_id.clone();
        let fallback_pos = video.playlist_index.map(i64::from);

        let pl_clone = playlist_id.clone();
        let acc_clone = account.clone();
        let prov_clone = provider.clone();
        let vid_clone = vid.clone();
        let existing: Option<(String, Option<i64>)> = self
            .db
            .with_conn(move |conn| {
                conn.query_row(
                    "SELECT occurrence_id, position FROM playlist_occurrences
                     WHERE account = ?1 AND provider = ?2 AND source = ?3 AND video_id = ?4
                     ORDER BY position IS NULL ASC, position ASC, occurrence_id ASC
                     LIMIT 1",
                    params![acc_clone, prov_clone, pl_clone, vid_clone],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await?;

        let (occ_id, pos) = match existing {
            Some((id, p)) => (id, p.or(fallback_pos)),
            None => (
                format!(
                    "yt-occ:{playlist_id}:{vid}:{}",
                    video.playlist_index.unwrap_or(0)
                ),
                fallback_pos,
            ),
        };
        Ok(Some((account, provider, playlist_id, occ_id, vid, pos)))
    }

    /// Reconcile any pending/unretired YouTube publication receipts from `kv_settings`
    /// without re-downloading when verified bytes exist on disk.
    pub async fn reconcile_pending_publications(&self) -> Result<usize> {
        // Startup has no access to TV automation settings and canary gates.
        self.reconcile_publications(
            false,
            |_| std::future::ready(()),
            |_, _| std::future::ready(Ok(())),
        )
        .await
    }

    /// The scheduler must call this before skipping episodes held by receipts.
    /// Each pending automatic import needs the current TV and local-file gates.
    pub async fn recover_automatic_episodes<L, Lock, F, Fut>(
        &self,
        lock_item: L,
        check_local: F,
    ) -> Result<usize>
    where
        L: Fn(String) -> Lock,
        Lock: std::future::Future<Output = tokio::sync::OwnedMutexGuard<()>>,
        F: Fn(String, String) -> Fut,
        Fut: std::future::Future<Output = Result<()>>,
    {
        self.reconcile_publications(true, lock_item, check_local)
            .await
    }

    async fn reconcile_publications<L, Lock, Guard, F, Fut>(
        &self,
        automatic: bool,
        lock_item: L,
        check_local: F,
    ) -> Result<usize>
    where
        L: Fn(String) -> Lock,
        Lock: std::future::Future<Output = Guard>,
        F: Fn(String, String) -> Fut,
        Fut: std::future::Future<Output = Result<()>>,
    {
        let pending = self
            .db
            .pending_publication_receipts("publication.youtube.v1.")
            .await?;
        let cfg = self.cfg.read().await.clone();
        let mut recovered = 0usize;
        let mut failures: Vec<String> = Vec::new();
        for (key, val) in pending {
            let deferred =
                val["monitored_source"].get("automatic").is_some() && val["committed"] != true;
            if automatic != deferred {
                continue;
            }
            let Some(video_id) = val
                .get("video_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
            else {
                warn!(key = %key, "skipping corrupt youtube receipt missing video_id");
                failures.push(format!("{key}: missing video_id"));
                continue;
            };
            let Some(owner) = val
                .get("owner")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
            else {
                warn!(key = %key, "skipping corrupt youtube receipt missing owner");
                failures.push(format!("{key}: missing owner"));
                continue;
            };
            let node_id = val
                .get("node_id")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            // Check eligibility before touching staged media. A held episode
            // must not prevent independent receipts from recovering this tick.
            let _claim = if automatic {
                let Some(id) = &node_id else {
                    failures.push(format!("{key}: missing episode"));
                    continue;
                };
                // Take the same item lock as TV dispatch before the video claim.
                // Hold both across file checks, hashing and catalog commit.
                let dispatch = lock_item(owner.clone()).await;
                let Some(claim) = self.acquisition_claims.acquire(&video_id, Some(id))? else {
                    continue;
                };
                if check_local(owner.clone(), id.clone()).await.is_err() {
                    continue;
                }
                Some((dispatch, claim))
            } else {
                None
            };
            let Some(source_path) = val
                .get("video")
                .and_then(|v| v.get("source"))
                .and_then(Value::as_str)
                .map(PathBuf::from)
            else {
                warn!(key = %key, "skipping corrupt youtube receipt missing source");
                failures.push(format!("{key}: missing source"));
                continue;
            };
            let Some(staging_dir) = source_path.parent().map(Path::to_path_buf) else {
                warn!(key = %key, "skipping corrupt youtube receipt missing staging_dir");
                failures.push(format!("{key}: missing staging_dir"));
                continue;
            };
            let dest_root = staging_dir
                .parent()
                .filter(|p| p.file_name().and_then(|s| s.to_str()) == Some(".staging"))
                .and_then(Path::parent)
                .map(Path::to_path_buf)
                .unwrap_or_else(|| cfg.root_path.clone());

            let recovery = match publication::recover_staging(
                &self.db,
                &video_id,
                Some(&owner),
                node_id.as_deref(),
                &staging_dir,
                &dest_root,
            )
            .await
            {
                Ok(r) => r,
                Err(e) => {
                    let safe_err = monarr_core::redact_embedded_urls(&e.to_string());
                    warn!(key = %key, video_id = %video_id, error = %safe_err, "failed recovering youtube publication receipt; continuing");
                    failures.push(format!("{key}: {safe_err}"));
                    continue;
                }
            };
            match recovery {
                publication::Recovery::Committed { .. } => {
                    recovered += 1;
                }
                publication::Recovery::Pending {
                    source,
                    destination,
                    monitored_source,
                } => {
                    if automatic
                        != matches!(
                            monitored_source,
                            Some(wanted::MonitoredSource::Automatic { .. })
                        )
                    {
                        continue;
                    }
                    if monitored_source.is_some() && node_id.is_none() {
                        failures.push(format!("{key}: missing episode"));
                        continue;
                    }
                    // A channel poll may have discovered this ID since the
                    // restart. A TV receipt must still replay to its own node.
                    let feed = if node_id.is_none() {
                        self.db.get_youtube_video(&video_id).await?
                    } else {
                        None
                    };
                    if let Some(mut video) = feed {
                        if matches!(video.status.as_str(), "queued" | "downloading") {
                            if video.status == "queued" {
                                let vid_clone = video.video_id.clone();
                                self.db
                                    .with_conn(move |conn| {
                                        conn.execute(
                                            "UPDATE youtube_videos SET status = 'downloading'
                                             WHERE video_id = ?1 AND status = 'queued'",
                                            params![vid_clone],
                                        )
                                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                                        Ok(())
                                    })
                                    .await?;
                                video.status = "downloading".into();
                            }
                            if let Err(e) = self.download_single_video(&video).await {
                                let safe_err = monarr_core::redact_embedded_urls(&e.to_string());
                                warn!(key = %key, video_id = %video_id, error = %safe_err, "failed replaying youtube channel receipt");
                                failures.push(format!("{key}: {safe_err}"));
                            } else {
                                recovered += 1;
                            }
                        }
                    } else if let Ok(Some(item)) = self.db.get_catalog_item(&owner).await {
                        // Reconcile wanted receipts without touching feed ownership.
                        let target_node = if let Some(ref nid) = node_id {
                            self.db
                                .list_catalog_nodes(&item.id)
                                .await
                                .ok()
                                .and_then(|nodes| nodes.into_iter().find(|n| n.id == *nid))
                        } else {
                            None
                        };
                        let spec = self.resolve_effective_spec(&cfg, None).await;
                        let quality_label = spec.quality.clone();
                        if let Err(e) = self
                            .finalize_wanted_download_with_spec_and_dest(
                                item,
                                target_node,
                                &video_id,
                                &source,
                                None,
                                &quality_label,
                                Some(&staging_dir),
                                &spec,
                                Some(&destination),
                                monitored_source.as_ref(),
                                None,
                                async {
                                    if let Some(id) = node_id.filter(|_| automatic) {
                                        check_local(owner, id).await?;
                                    }
                                    Ok(())
                                },
                            )
                            .await
                        {
                            let safe_err = monarr_core::redact_embedded_urls(&e.to_string());
                            warn!(key = %key, video_id = %video_id, error = %safe_err, "failed replaying wanted youtube receipt");
                            failures.push(format!("{key}: {safe_err}"));
                        } else {
                            let _ = tokio::fs::remove_dir_all(&staging_dir).await;
                            recovered += 1;
                        }
                    }
                }
                publication::Recovery::Fresh => {}
            }
        }
        if !failures.is_empty() {
            return Err(MonarrError::Storage(format!(
                "youtube publication reconciliation failed for {} receipt(s) after recovering {recovered}: {}",
                failures.len(),
                failures.join("; ")
            )));
        }
        Ok(recovered)
    }

    #[allow(dead_code)]
    async fn fetch_channel_sidecar_artwork(
        &self,
        catalog_item_id: &str,
        channel: &YouTubeChannelRow,
        sidecars: &presets::ArtworkSidecarPaths,
    ) -> bool {
        let mut any_written = false;
        if let Some(ref thumb_url) = channel.thumbnail_url {
            if !sidecars.poster.exists()
                && self
                    .download_safe_artwork_file(thumb_url, &sidecars.poster)
                    .await
                    .is_ok()
            {
                any_written = true;
                let _ = self
                    .db
                    .upsert_catalog_artwork(
                        &CatalogArtworkRow {
                            catalog_item_id: catalog_item_id.to_string(),
                            kind: "poster".to_string(),
                            season_number: 0,
                            source: "sidecar".to_string(),
                            source_ref: sidecars.poster.to_string_lossy().to_string(),
                            cache_key: None,
                            pinned: false,
                            width: None,
                            height: None,
                            etag: None,
                            updated_at: Utc::now(),
                        },
                        true,
                    )
                    .await;
            }
        }
        if let Some(ref fanart_url) = channel.fanart_url {
            if !sidecars.fanart.exists()
                && self
                    .download_safe_artwork_file(fanart_url, &sidecars.fanart)
                    .await
                    .is_ok()
            {
                any_written = true;
                let _ = self
                    .db
                    .upsert_catalog_artwork(
                        &CatalogArtworkRow {
                            catalog_item_id: catalog_item_id.to_string(),
                            kind: "fanart".to_string(),
                            season_number: 0,
                            source: "sidecar".to_string(),
                            source_ref: sidecars.fanart.to_string_lossy().to_string(),
                            cache_key: None,
                            pinned: false,
                            width: None,
                            height: None,
                            etag: None,
                            updated_at: Utc::now(),
                        },
                        true,
                    )
                    .await;
            }
        }
        any_written
    }

    async fn download_safe_artwork_file(&self, url: &str, dest: &Path) -> Result<()> {
        let resp = self
            .ssrf_get(url)
            .await
            .map_err(|e| MonarrError::Policy(format!("unsafe artwork url: {e}")))?;
        if !resp.status().is_success() {
            return Err(MonarrError::Network(format!(
                "artwork HTTP {}",
                resp.status()
            )));
        }
        let bytes = monarr_kernel::http::read_bounded_bytes(resp, MAX_ARTWORK_BYTES)
            .await
            .map_err(|e| MonarrError::Network(format!("artwork read failed: {e}")))?;
        if bytes.is_empty() || bytes.len() > MAX_ARTWORK_BYTES {
            return Err(MonarrError::Policy(format!(
                "artwork size {} exceeds cap {}",
                bytes.len(),
                MAX_ARTWORK_BYTES
            )));
        }
        if let Some(parent) = dest.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| MonarrError::Storage(e.to_string()))?;
        }
        let tmp = dest.with_extension("monarr-tmp");
        tokio::fs::write(&tmp, &bytes)
            .await
            .map_err(|e| MonarrError::Storage(e.to_string()))?;
        tokio::fs::rename(&tmp, dest)
            .await
            .map_err(|e| MonarrError::Storage(e.to_string()))?;
        Ok(())
    }

    async fn ensure_catalog_item_for_download(
        &self,
        root_path: &Path,
        channel: Option<&YouTubeChannelRow>,
        video: &YouTubeVideoRow,
    ) -> Result<String> {
        if let Some(ch) = channel {
            if let Some(ref existing_id) = ch.catalog_item_id {
                let existing_kind: Option<String> = self
                    .db
                    .with_conn({
                        let id = existing_id.clone();
                        move |conn| {
                            conn.query_row(
                                "SELECT kind FROM catalog_items WHERE id = ?1",
                                params![id],
                                |r| r.get(0),
                            )
                            .optional()
                            .map_err(|e| MonarrError::Database(e.to_string()))
                        }
                    })
                    .await?;
                match existing_kind.as_deref().and_then(MediaKind::parse) {
                    Some(MediaKind::ChannelFeed) => return Ok(existing_id.clone()),
                    Some(other) => {
                        return Err(MonarrError::Policy(format!(
                            "youtube channel '{}' cannot promote video into non-feed catalog kind '{}'",
                            ch.channel_id,
                            other.as_str()
                        )));
                    }
                    None if existing_kind.is_some() => {
                        return Err(MonarrError::Policy(format!(
                            "youtube channel '{}' references unknown catalog kind",
                            ch.channel_id
                        )));
                    }
                    None => {}
                }
            }
            let cid = format!("yt-ch-{}", ch.channel_id);
            let now = Utc::now();
            self.db
                .upsert_catalog_item(&CatalogItem {
                    id: cid.clone(),
                    kind: MediaKind::ChannelFeed,
                    title: ch.title.clone(),
                    year: None,
                    external_id: Some(ch.channel_id.clone()),
                    monitored: ch.download_enabled,
                    quality_profile: ch
                        .quality_override
                        .clone()
                        .unwrap_or_else(|| "feeds-video".to_string()),
                    root_path: root_path.join(sanitize_path_segment(&ch.title)),
                    status: "continuing".to_string(),
                    metadata_json: json!({
                        "source": "youtube",
                        "channel_id": ch.channel_id,
                        "source_kind": ch.source_kind,
                        "handle": ch.handle,
                        "channel_url": ch.channel_url,
                        "thumbnail_url": ch.thumbnail_url,
                        "fanart_url": ch.fanart_url,
                    }),
                    created_at: now,
                    updated_at: now,
                })
                .await?;
            self.db
                .set_youtube_channel_catalog_item(&ch.channel_id, &cid)
                .await?;
            Ok(cid)
        } else {
            let cid = "yt-adhoc".to_string();
            let now = Utc::now();
            self.db
                .upsert_catalog_item(&CatalogItem {
                    id: cid.clone(),
                    kind: MediaKind::ChannelFeed,
                    title: "YouTube Ad-Hoc Grabs".to_string(),
                    year: None,
                    external_id: Some(video.extractor.clone()),
                    monitored: false,
                    quality_profile: "feeds-video".to_string(),
                    root_path: root_path.join("_AdHoc"),
                    status: "continuing".to_string(),
                    metadata_json: json!({ "source": "yt-dlp" }),
                    created_at: now,
                    updated_at: now,
                })
                .await?;
            Ok(cid)
        }
    }

    /// Read-only retention preview. Walks every channel, disabled ones included, in
    /// stable ID pages bounded by a high-water mark fixed on the first page. Returns
    /// ordered `(channel_id, video_id)` candidates under the effective spec rules
    /// without touching files, media rows or video status.
    pub async fn preview_retention(&self) -> Result<Vec<(String, String)>> {
        let cfg = self.cfg.read().await.clone();
        let now = Utc::now();
        let mut after = String::new();
        let mut through: Option<String> = None;
        let mut candidates = Vec::new();
        loop {
            let (bound, ids) = self
                .db
                .retention_ids(
                    PollInventory::YouTube,
                    &after,
                    through.as_deref(),
                    RETENTION_BATCH,
                )
                .await?;
            let Some(last) = ids.last().cloned() else {
                break;
            };
            let high_water = through.get_or_insert(bound).clone();
            for channel_id in &ids {
                let videos = self
                    .db
                    .list_downloaded_youtube_videos_for_channel(channel_id)
                    .await?;
                if videos.is_empty() {
                    continue;
                }
                let Some(ch) = self.db.get_youtube_channel(channel_id).await? else {
                    continue;
                };
                let spec = self.resolve_effective_spec(&cfg, Some(&ch)).await;
                let ret_days = spec.retention_days.unwrap_or(cfg.retention_days);
                let max_keep = spec.max_videos_keep;
                if ret_days == 0 && max_keep.is_none() {
                    continue;
                }
                let cutoff =
                    (ret_days > 0).then(|| monarr_core::utc_days_ago(now, u64::from(ret_days)));
                for (idx, v) in videos.iter().enumerate() {
                    let over_count = max_keep.is_some_and(|max_k| idx >= max_k as usize);
                    let over_age = cutoff.is_some_and(|cut| {
                        v.published_at
                            .or(v.downloaded_at)
                            .is_some_and(|dt| dt < cut)
                    });
                    if over_count || over_age {
                        candidates.push((ch.channel_id.clone(), v.video_id.clone()));
                    }
                }
            }
            if ids.len() < RETENTION_BATCH || last == high_water {
                break;
            }
            after = last;
        }
        Ok(candidates)
    }

    pub async fn apply_retention_detailed(&self) -> Result<Vec<Value>> {
        let cfg = self.cfg.read().await.clone();
        let now = Utc::now();
        let mut after = String::new();
        let mut through: Option<String> = None;
        let mut pruned = Vec::new();

        loop {
            let (bound, ids) = self
                .db
                .retention_ids(
                    PollInventory::YouTube,
                    &after,
                    through.as_deref(),
                    RETENTION_BATCH,
                )
                .await?;
            let Some(last) = ids.last().cloned() else {
                break;
            };
            let high_water = through.get_or_insert(bound).clone();
            let mut prev_id = after.clone();

            for channel_id in &ids {
                if *channel_id <= prev_id {
                    continue;
                }
                prev_id = channel_id.clone();

                let videos = self
                    .db
                    .list_downloaded_youtube_videos_for_channel(channel_id)
                    .await?;
                if videos.is_empty() {
                    continue;
                }
                let Some(ch) = self.db.get_youtube_channel(channel_id).await? else {
                    continue;
                };
                let spec = self.resolve_effective_spec(&cfg, Some(&ch)).await;
                let ret_days = spec.retention_days.unwrap_or(cfg.retention_days);
                let max_keep = spec.max_videos_keep;
                if ret_days == 0 && max_keep.is_none() {
                    continue;
                }
                let root = spec.output_root;
                let cutoff =
                    (ret_days > 0).then(|| monarr_core::utc_days_ago(now, u64::from(ret_days)));

                for (idx, v) in videos.iter().enumerate() {
                    let over_count = max_keep.is_some_and(|max_k| idx >= max_k as usize);
                    let over_age = cutoff.is_some_and(|cut| {
                        v.published_at
                            .or(v.downloaded_at)
                            .is_some_and(|dt| dt < cut)
                    });
                    if over_count || over_age {
                        // Without a recorded path nothing can be removed, and marking the row
                        // deleted would erase the only reference to a possibly present file.
                        let Some(ref fp) = v.file_path else {
                            warn!(video_id = %v.video_id, "retention skipped downloaded row without file_path");
                            continue;
                        };
                        match recycle_and_commit_feed_output(
                            &self.db,
                            &root,
                            FeedSource::YouTube,
                            &v.video_id,
                            fp,
                            v.media_file_id.as_deref(),
                            "retention_pruned",
                        )
                        .await
                        {
                            Ok(summary) => {
                                pruned.push(
                                    serde_json::to_value(summary)
                                        .map_err(|e| MonarrError::Internal(e.to_string()))?,
                                );
                            }
                            Err(FeedRemovalError::Skipped(e)) => {
                                warn!(video_id = %v.video_id, error = %e, "retention skipped missing, protected or out-of-root file");
                                continue;
                            }
                            Err(FeedRemovalError::CommitFailed(e)) => {
                                warn!(
                                    video_id = %v.video_id,
                                    committed = pruned.len(),
                                    error = %e,
                                    "youtube retention stopped, row update failed after staging"
                                );
                                return Err(e);
                            }
                        }
                    }
                }
            }

            if ids.len() < RETENTION_BATCH || last >= high_water || last <= after {
                break;
            }
            after = last;
        }
        Ok(pruned)
    }

    pub async fn apply_retention(&self) -> Result<usize> {
        Ok(self.apply_retention_detailed().await?.len())
    }

    async fn resolve_channel_input(&self, raw: &str) -> Result<ResolvedChannel> {
        let trimmed = raw.trim();
        if let Some(pl_id) = extract_playlist_id(trimmed) {
            let pl_url = format!("https://www.youtube.com/playlist?list={pl_id}");
            let title = self
                .lookup_playlist_title_from_html(&pl_url)
                .await
                .unwrap_or_else(|| pl_id.clone());
            return Ok(ResolvedChannel {
                channel_id: pl_id.clone(),
                title,
                handle: None,
                channel_url: pl_url,
                thumbnail_url: None,
                fanart_url: None,
                playlist_id: Some(pl_id),
            });
        }

        if is_valid_channel_id(trimmed) {
            return Ok(ResolvedChannel {
                channel_id: trimmed.to_string(),
                title: trimmed.to_string(),
                handle: None,
                channel_url: format!("https://www.youtube.com/channel/{trimmed}"),
                thumbnail_url: None,
                fanart_url: None,
                playlist_id: None,
            });
        }

        if let Some(cid) = extract_channel_id_from_url(trimmed) {
            return Ok(ResolvedChannel {
                channel_id: cid.clone(),
                title: cid.clone(),
                handle: None,
                channel_url: format!("https://www.youtube.com/channel/{cid}"),
                thumbnail_url: None,
                fanart_url: None,
                playlist_id: None,
            });
        }

        let normalized_url = if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
            self.validate_source_url(trimmed)?;
            trimmed.to_string()
        } else if trimmed.starts_with('@') {
            format!("https://www.youtube.com/{trimmed}")
        } else {
            format!("https://www.youtube.com/@{trimmed}")
        };

        // 1. Try YouTube Data API forHandle if OAuth is connected
        if let Some(handle) = extract_handle_from_url(&normalized_url) {
            if let Ok(Some(acct)) = self.db.get_primary_youtube_oauth_account().await {
                if let Ok(tok) = self.get_valid_access_token(&acct).await {
                    if let Ok(Some(resolved)) =
                        self.lookup_channel_by_handle_api(&tok, &handle).await
                    {
                        return Ok(resolved);
                    }
                }
            }
        }

        // 2. Try lightweight HTML meta extraction
        if let Ok(Some(resolved)) = self.lookup_channel_from_html(&normalized_url).await {
            return Ok(resolved);
        }

        // 2b. Try pure-Rust InnerTube resolve_url
        if let Ok(Some((cid, maybe_title))) =
            youtube_native_extractor::resolve_channel_innertube(&self.http, &normalized_url).await
        {
            return Ok(ResolvedChannel {
                channel_id: cid.clone(),
                title: maybe_title.unwrap_or_else(|| cid.clone()),
                handle: extract_handle_from_url(&normalized_url),
                channel_url: format!("https://www.youtube.com/channel/{cid}"),
                thumbnail_url: None,
                fanart_url: None,
                playlist_id: None,
            });
        }

        // 3. Fallback: yt-dlp --flat-playlist --playlist-items 1 -J (45s timeout + bounded stdout)
        let cfg = self.cfg.read().await.clone();
        let args: Vec<&str> = vec![
            "--flat-playlist",
            "--playlist-items",
            "1",
            "--no-warnings",
            "-J",
            "--",
            &normalized_url,
        ];
        if let Ok(out_bytes) = run_bounded_yt_dlp_json(&cfg.yt_dlp_bin, &args, 45).await {
            if let Ok(v) = serde_json::from_slice::<Value>(&out_bytes) {
                if let Some(cid) = v
                    .get("channel_id")
                    .or_else(|| v.get("uploader_id"))
                    .and_then(Value::as_str)
                    .filter(|s| is_valid_channel_id(s))
                {
                    let title = v
                        .get("channel")
                        .or_else(|| v.get("uploader"))
                        .or_else(|| v.get("title"))
                        .and_then(Value::as_str)
                        .unwrap_or(cid)
                        .to_string();
                    return Ok(ResolvedChannel {
                        channel_id: cid.to_string(),
                        title,
                        handle: extract_handle_from_url(&normalized_url),
                        channel_url: format!("https://www.youtube.com/channel/{cid}"),
                        thumbnail_url: None,
                        fanart_url: None,
                        playlist_id: None,
                    });
                }
            }
        }

        Err(MonarrError::NotFound(format!(
            "could not resolve YouTube channel ID from '{raw}'; paste the channel URL or UC... channel ID"
        )))
    }

    async fn lookup_playlist_title_from_html(&self, url: &str) -> Option<String> {
        let resp = self.ssrf_get(url).await.ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let bytes = monarr_kernel::http::read_bounded_bytes(resp, MAX_HTML_BODY_BYTES)
            .await
            .ok()?;
        let html = String::from_utf8_lossy(&bytes);
        Regex::new(r#"<meta\s+property="og:title"\s+content="([^"]+)""#)
            .ok()
            .and_then(|r| r.captures(&html))
            .and_then(|c| c.get(1))
            .map(|m| m.as_str().trim().to_string())
            .filter(|s| !s.is_empty())
    }

    async fn lookup_channel_by_handle_api(
        &self,
        access_token: &str,
        handle: &str,
    ) -> Result<Option<ResolvedChannel>> {
        let resp = self
            .http
            .get(YOUTUBE_CHANNELS_API)
            .bearer_auth(access_token)
            .query(&[("part", "snippet,brandingSettings"), ("forHandle", handle)])
            .send()
            .await
            .map_err(|e| MonarrError::Network(format!("youtube_api: {e}")))?;
        if !resp.status().is_success() {
            return Ok(None);
        }
        let body: Value = resp
            .json()
            .await
            .map_err(|e| MonarrError::Network(format!("youtube_api: {e}")))?;
        let Some(first) = body
            .get("items")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
        else {
            return Ok(None);
        };
        let Some(cid) = first.get("id").and_then(Value::as_str) else {
            return Ok(None);
        };
        let snippet = first.get("snippet");
        let title = snippet
            .and_then(|s| s.get("title"))
            .and_then(Value::as_str)
            .unwrap_or(cid)
            .to_string();
        let fanart_url = first
            .get("brandingSettings")
            .and_then(|b| b.get("image"))
            .and_then(|i| i.get("bannerExternalUrl"))
            .and_then(Value::as_str)
            .map(str::to_string);
        Ok(Some(ResolvedChannel {
            channel_id: cid.to_string(),
            title,
            handle: Some(handle.to_string()),
            channel_url: format!("https://www.youtube.com/channel/{cid}"),
            thumbnail_url: extract_best_thumbnail(snippet),
            fanart_url,
            playlist_id: None,
        }))
    }

    async fn lookup_channel_from_html(&self, url: &str) -> Result<Option<ResolvedChannel>> {
        let resp = self
            .ssrf_get(url)
            .await
            .map_err(|e| MonarrError::Network(format!("youtube_html: {e}")))?;
        if !resp.status().is_success() {
            return Ok(None);
        }
        let bytes = monarr_kernel::http::read_bounded_bytes(resp, MAX_HTML_BODY_BYTES)
            .await
            .map_err(|e| MonarrError::Network(format!("youtube_html: {e}")))?;
        let html = String::from_utf8_lossy(&bytes);
        Ok(extract_channel_from_html(
            &html,
            extract_handle_from_url(url),
        ))
    }
}

enum DownloadOutcome {
    Downloaded,
    Skipped,
}

struct MineChannelProfile {
    channel_id: String,
    title: String,
    handle: Option<String>,
    thumbnail_url: Option<String>,
}

struct ResolvedChannel {
    channel_id: String,
    title: String,
    handle: Option<String>,
    channel_url: String,
    thumbnail_url: Option<String>,
    fanart_url: Option<String>,
    playlist_id: Option<String>,
}

struct PrintedYtDlpMeta {
    title: Option<String>,
    duration_secs: Option<u32>,
    description: Option<String>,
    vcodec: Option<String>,
    acodec: Option<String>,
    width: Option<u32>,
    height: Option<u32>,
    fps: Option<f64>,
    tbr_kbps: Option<f64>,
    audio_bitrate_bps: Option<u64>,
    asr_hz: Option<u32>,
    audio_channels: Option<u32>,
    language: Option<String>,
    upload_date: Option<DateTime<Utc>>,
    probe_source: Option<String>,
    dynamic_range: Option<String>,
}

impl PrintedYtDlpMeta {
    fn to_mediainfo_summary(&self, ext: &str) -> Option<MediaInfoSummary> {
        if self.vcodec.is_none()
            && self.acodec.is_none()
            && self.width.is_none()
            && self.height.is_none()
        {
            return None;
        }
        let ch_fmt = self.audio_channels.map(|c| match c {
            1 => "1.0".to_string(),
            2 => "2.0".to_string(),
            6 => "5.1".to_string(),
            8 => "7.1".to_string(),
            n => format!("{n}.0"),
        });
        let audio_tracks = match &self.acodec {
            Some(ac) if !ac.is_empty() && ac != "none" => vec![MediaAudioTrack {
                stream_index: 1,
                codec: ac.clone(),
                channels: ch_fmt.clone(),
                language: self.language.clone(),
                title: None,
                default: true,
                forced: false,
                atmos: false,
                dts_x: false,
            }],
            _ => Vec::new(),
        };
        Some(MediaInfoSummary {
            schema_version: 1,
            container: Some(ext.to_ascii_lowercase()),
            duration_secs: self.duration_secs.map(f64::from),
            video_width: self.width,
            video_height: self.height,
            video_codec: self.vcodec.clone().filter(|s| s != "none"),
            video_bit_depth: None,
            video_fps: self.fps,
            video_bitrate_bps: self.tbr_kbps.map(|k| (k * 1000.0).round() as u64),
            video_dynamic_range: self.dynamic_range.clone(),
            video_dynamic_range_type: self.dynamic_range.clone(),
            audio_codec: self.acodec.clone().filter(|s| s != "none"),
            audio_channels: ch_fmt,
            audio_channels_raw: self.audio_channels,
            audio_atmos: false,
            audio_dts_x: false,
            audio_bitrate_bps: self.audio_bitrate_bps,
            audio_sample_rate_hz: self.asr_hz,
            audio_languages: self.language.iter().cloned().collect(),
            audio_tracks,
            subtitle_languages: Vec::new(),
            subtitle_tracks: Vec::new(),
            probe_source: self
                .probe_source
                .clone()
                .unwrap_or_else(|| "yt_dlp".to_string()),
        })
    }
}

fn redact_account(acct: &YouTubeOAuthAccountRow) -> Value {
    json!({
        "id": acct.id,
        "account_label": acct.account_label,
        "youtube_channel_id": acct.youtube_channel_id,
        "youtube_handle": acct.youtube_handle,
        "thumbnail_url": acct.thumbnail_url,
        "token_expires_at": acct.token_expires_at,
        "scope": acct.scope,
        "status": acct.status,
        "last_error": acct.last_error,
        "last_synced_at": acct.last_synced_at,
    })
}

fn build_engine_status(ext_dl: &BinaryStatus, ext_mux: &BinaryStatus) -> YouTubeEngineStatus {
    let mode = if ext_dl.available || ext_mux.available {
        "builtin_with_fallback"
    } else {
        "builtin"
    };
    let summary = match (ext_dl.available, ext_mux.available) {
        (true, true) => {
            "Built-in stream downloader & MP4/M4A remuxer ready (optional external fallback tools also available)."
        }
        (true, false) | (false, true) => {
            "Built-in stream downloader & MP4/M4A remuxer ready (optional external fallback partially available)."
        }
        (false, false) => "Built-in stream downloader & MP4/M4A remuxer ready.",
    };

    YouTubeEngineStatus {
        ready: true,
        mode: mode.to_string(),
        downloader: EngineComponentStatus {
            ready: true,
            builtin: true,
            name: "Built-in Stream Downloader".to_string(),
            version: "monarr-native/0.1".to_string(),
            external_fallback: EngineFallbackStatus {
                available: ext_dl.available,
                version: ext_dl.version.clone(),
            },
        },
        muxer: EngineComponentStatus {
            ready: true,
            builtin: true,
            name: "Built-in MP4/M4A Remuxer".to_string(),
            version: "monarr-native/0.1".to_string(),
            external_fallback: EngineFallbackStatus {
                available: ext_mux.available,
                version: ext_mux.version.clone(),
            },
        },
        summary: summary.to_string(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AuthorizedFallbackHelper {
    bin: String,
    version: String,
}

fn authorized_external_fallback(
    cfg: &FeedsDomainConfig,
    engine: &YouTubeEngineStatus,
    yt_dlp: &BinaryStatus,
) -> Option<AuthorizedFallbackHelper> {
    let cfg_bin = cfg.yt_dlp_bin.trim();
    if cfg_bin.is_empty() || cfg_bin.contains('\0') || cfg_bin.chars().any(|c| c.is_control()) {
        return None;
    }
    if !engine.downloader.external_fallback.available || yt_dlp.builtin || !yt_dlp.available {
        return None;
    }
    if yt_dlp.bin.trim() != cfg_bin {
        return None;
    }
    let version = engine
        .downloader
        .external_fallback
        .version
        .as_deref()
        .or(yt_dlp.version.as_deref())
        .map(str::trim)
        .filter(|v| !v.is_empty())?;
    Some(AuthorizedFallbackHelper {
        bin: yt_dlp.bin.clone(),
        version: version.to_string(),
    })
}

fn is_audio_only_quality(quality: &str) -> bool {
    matches!(
        quality.trim().to_ascii_lowercase().as_str(),
        "audio" | "audio_only" | "audio-only" | "mp3" | "m4a" | "opus" | "flac"
    )
}

fn unsupported_native_explicit_policy(
    webpage_url: &str,
    spec: &presets::ResolvedDownloadSpec,
) -> Option<String> {
    if !youtube_native_extractor::is_youtube_url(webpage_url) {
        return Some(
            "non-YouTube URL requires a configured authorized external fallback downloader".into(),
        );
    }
    if spec
        .custom_format_selector
        .as_deref()
        .map(str::trim)
        .is_some_and(|s| !s.is_empty())
    {
        return None;
    }
    if is_audio_only_quality(&spec.quality) {
        if !spec.audio_format.eq_ignore_ascii_case("m4a") {
            return Some(format!(
                "explicit audio format '{}' requires a configured authorized external fallback downloader",
                spec.audio_format
            ));
        }
        return None;
    }
    if spec.write_sidecar_subtitles {
        return Some(
            "explicit sidecar subtitle policy requires a configured authorized external fallback downloader".into(),
        );
    }
    if spec.explicit_embed_subtitles && spec.embed_subtitles {
        return Some(
            "explicit embedded subtitle policy requires a configured authorized external fallback downloader".into(),
        );
    }
    if spec.explicit_container && !spec.container.eq_ignore_ascii_case("mp4") {
        return Some(format!(
            "explicit container '{}' requires a configured authorized external fallback downloader",
            spec.container
        ));
    }
    None
}

fn native_output_ext(
    selected: &youtube_native_extractor::SelectedStreams,
    spec: &presets::ResolvedDownloadSpec,
) -> Result<&'static str> {
    match selected {
        youtube_native_extractor::SelectedStreams::SeparateAv { .. } => Ok("mp4"),
        youtube_native_extractor::SelectedStreams::AudioOnly { .. } => Ok("m4a"),
        youtube_native_extractor::SelectedStreams::Progressive { stream, .. } => {
            let mime_lc = stream.mime_type.to_ascii_lowercase();
            if mime_lc.starts_with("video/mp4") {
                Ok("mp4")
            } else if !spec.explicit_container && mime_lc.starts_with("video/webm") {
                Ok("webm")
            } else {
                Err(MonarrError::Parse(format!(
                    "progressive stream mime type '{}' is incompatible with container '{}'",
                    stream.mime_type, spec.container
                )))
            }
        }
    }
}

fn should_prefer_native_youtube_download(
    webpage_url: &str,
    spec: &presets::ResolvedDownloadSpec,
    external_fallback_available: bool,
) -> bool {
    if !youtube_native_extractor::is_youtube_url(webpage_url) {
        return false;
    }
    if unsupported_native_explicit_policy(webpage_url, spec).is_some() {
        return false;
    }
    if let Some(raw) = spec
        .custom_format_selector
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return native_format_selector(spec, raw).is_some();
    }
    if !external_fallback_available {
        return true;
    }
    spec.extra_yt_dlp_args.is_empty() && !spec.sponsorblock_mode.eq_ignore_ascii_case("remove")
}

fn native_format_selector(
    spec: &presets::ResolvedDownloadSpec,
    raw: &str,
) -> Option<(youtube_native_extractor::FormatSelector, bool)> {
    // An explicit selector previously always used the external adapter when
    // present. Keep it for jobs requiring features outside this remuxer.
    if !spec.extra_yt_dlp_args.is_empty()
        || spec.download_after.is_some()
        || spec.embed_thumbnail
        || spec.embed_chapters
        || spec.sponsorblock_mode.eq_ignore_ascii_case("remove")
        || (!spec.sponsorblock_categories.is_empty()
            && spec.sponsorblock_mode.eq_ignore_ascii_case("mark"))
    {
        return None;
    }
    let audio_only = is_audio_only_quality(&spec.quality);
    if audio_only {
        if !spec.audio_format.eq_ignore_ascii_case("m4a") {
            return None;
        }
    } else if !spec.container.eq_ignore_ascii_case("mp4")
        || spec.embed_subtitles
        || spec.write_sidecar_subtitles
    {
        return None;
    }
    let selector = youtube_native_extractor::FormatSelector::parse(raw)?;
    selector
        .supports_output(audio_only)
        .then_some((selector, audio_only))
}

async fn clean_staging_media_preserving_cookies(staging_dir: &Path, keep_file: Option<&Path>) {
    let Ok(mut entries) = tokio::fs::read_dir(staging_dir).await else {
        return;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        let p = entry.path();
        if keep_file.is_some_and(|k| k == p) {
            continue;
        }
        if p.is_dir() {
            let _ = tokio::fs::remove_dir_all(&p).await;
        } else {
            let _ = tokio::fs::remove_file(&p).await;
        }
    }
}

fn spoken_russian_verification_enabled() -> bool {
    if let Ok(raw) = std::env::var("MONARR_YOUTUBE_VERIFY_RUSSIAN_SPEECH") {
        let trimmed = raw.trim();
        if trimmed == "0" || trimmed.eq_ignore_ascii_case("false") {
            return false;
        }
        if trimmed == "1" || trimmed.eq_ignore_ascii_case("true") {
            return true;
        }
    }
    cfg!(test)
}

fn configure_clean_yt_helper_command(cmd: &mut Command) {
    cmd.env_clear().env("LC_ALL", "C");
    for key in [
        "PATH",
        "HOME",
        "LANG",
        "TMPDIR",
        "SSL_CERT_FILE",
        "SSL_CERT_DIR",
        "LD_LIBRARY_PATH",
        "DYLD_LIBRARY_PATH",
        "DYLD_FALLBACK_LIBRARY_PATH",
    ] {
        if let Some(val) = std::env::var_os(key) {
            cmd.env(key, val);
        }
    }
    #[cfg(unix)]
    cmd.process_group(0);
}

async fn kill_and_reap_yt_helper_group(child: &mut tokio::process::Child) {
    #[cfg(unix)]
    if let Some(pid) = child.id().filter(|&p| p > 1) {
        let pgid_arg = format!("-{pid}");
        for kill_bin in ["/bin/kill", "/usr/bin/kill"] {
            if std::path::Path::new(kill_bin).exists() {
                let _ = Command::new(kill_bin)
                    .env_clear()
                    .args(["-KILL", "--", &pgid_arg])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .await;
                break;
            }
        }
    }
    let _ = child.kill().await;
    let _ = tokio::time::timeout(Duration::from_secs(3), child.wait()).await;
}

async fn probe_one_binary(bin: &str, flag: &str) -> BinaryStatus {
    const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
    const MAX_PROBE_STDOUT_BYTES: usize = 64 * 1024;

    let mut cmd = Command::new(bin);
    configure_clean_yt_helper_command(&mut cmd);
    let mut child = match cmd
        .arg(flag)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
    {
        Ok(c) => c,
        Err(_) => {
            return BinaryStatus {
                available: false,
                version: None,
                bin: bin.to_string(),
                builtin: false,
            };
        }
    };

    let Some(mut stdout) = child.stdout.take() else {
        kill_and_reap_yt_helper_group(&mut child).await;
        return BinaryStatus {
            available: false,
            version: None,
            bin: bin.to_string(),
            builtin: false,
        };
    };

    let read_fut = async {
        use tokio::io::AsyncReadExt;
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            match stdout.read(&mut chunk).await {
                Ok(0) => break,
                Ok(n) => {
                    let rem = MAX_PROBE_STDOUT_BYTES.saturating_sub(buf.len());
                    if rem > 0 {
                        buf.extend_from_slice(&chunk[..n.min(rem)]);
                    } else {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        let status = child.wait().await.ok()?;
        Some((status, buf))
    };

    match tokio::time::timeout(PROBE_TIMEOUT, read_fut).await {
        Ok(Some((status, out_buf))) if status.success() => {
            let line = String::from_utf8_lossy(&out_buf)
                .lines()
                .next()
                .map(str::trim)
                .unwrap_or("ok")
                .to_string();
            BinaryStatus {
                available: true,
                version: Some(line),
                bin: bin.to_string(),
                builtin: false,
            }
        }
        Ok(_) => BinaryStatus {
            available: false,
            version: None,
            bin: bin.to_string(),
            builtin: false,
        },
        Err(_) => {
            kill_and_reap_yt_helper_group(&mut child).await;
            BinaryStatus {
                available: false,
                version: None,
                bin: bin.to_string(),
                builtin: false,
            }
        }
    }
}

fn random_b64url(len: usize) -> String {
    let mut buf = vec![0u8; len];
    rand::fill(&mut buf);
    URL_SAFE_NO_PAD.encode(buf)
}

pub fn pkce_s256_challenge(verifier: &str) -> String {
    let digest = Sha256::digest(verifier.as_bytes());
    URL_SAFE_NO_PAD.encode(digest)
}

fn build_google_auth_url(
    client_id: &str,
    redirect_uri: &str,
    state: &str,
    code_challenge: &str,
) -> String {
    let enc = |v: &str| utf8_percent_encode(v, NON_ALPHANUMERIC).to_string();
    format!(
        "{GOOGLE_AUTH_URL}?client_id={}&redirect_uri={}&response_type=code&scope={}&access_type=offline&prompt=consent&include_granted_scopes=true&state={}&code_challenge={}&code_challenge_method=S256",
        enc(client_id),
        enc(redirect_uri),
        enc(YOUTUBE_READONLY_SCOPE),
        enc(state),
        enc(code_challenge),
    )
}

fn is_youtube_tv_scope(scope: &str) -> bool {
    scope.contains("gdata.youtube.com") || scope.contains("youtube-paid-content")
}

/// True when OAuth profile & subscription sync must route through YouTube InnerTube
/// (`youtubei/v1/...`) instead of YouTube Data API v3 (`googleapis.com/youtube/v3/...`).
pub fn should_use_tv_innertube(scope: &str, credential_source: &str) -> bool {
    is_youtube_tv_scope(scope) || credential_source == "youtube_tv"
}

/// Extract YouTube TV OAuth runtime bootstrap identity (`client_id`, `client_secret`,
/// `INNERTUBE_API_KEY`, `INNERTUBE_CLIENT_VERSION`) from `https://www.youtube.com/tv` HTML.
pub fn parse_youtube_tv_oauth_identity(html: &str) -> Result<YouTubeTvOAuthIdentity> {
    let re = Regex::new(
        r#""?clientId"?\s*:\s*"([0-9]+-[a-zA-Z0-9_-]+\.apps\.googleusercontent\.com)"\s*,\s*"?[a-zA-Z_$][a-zA-Z0-9_$]*"?\s*:\s*"([^"]+)""#,
    )
    .map_err(|e| MonarrError::Internal(format!("invalid TV identity regex: {e}")))?;
    let caps = re.captures(html).ok_or_else(|| {
        MonarrError::Parse(
            "youtube_tv: could not locate dynamic OAuth clientId/secret in TV bootstrap HTML"
                .into(),
        )
    })?;
    let client_id = caps
        .get(1)
        .map(|m| m.as_str().trim().to_string())
        .unwrap_or_default();
    let client_secret = caps
        .get(2)
        .map(|m| m.as_str().trim().to_string())
        .unwrap_or_default();
    if client_id.is_empty() || client_secret.is_empty() {
        return Err(MonarrError::Parse(
            "youtube_tv: extracted empty OAuth clientId or secret".into(),
        ));
    }
    let api_key = extract_ytcfg_str(html, "INNERTUBE_API_KEY");
    let client_version = extract_ytcfg_str(html, "INNERTUBE_CLIENT_VERSION")
        .unwrap_or_else(|| YOUTUBE_TV_DEFAULT_CLIENT_VERSION.to_string());
    Ok(YouTubeTvOAuthIdentity {
        client_id,
        client_secret,
        api_key,
        client_version,
    })
}

/// Classify a device token poll HTTP response. Checks `body.get("error")` BEFORE `http_success`
/// because `youtube.com/o/oauth2/token` returns HTTP 200 even for `authorization_pending` /
/// `slow_down` / `expired_token` / `access_denied`.
/// Returns `None` when the response represents a valid token payload.
pub fn classify_device_poll_response(
    http_success: bool,
    body: &Value,
    has_secret: bool,
) -> Option<Result<Value>> {
    let body_error = body
        .get("error")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if http_success && body_error.is_none() {
        return None;
    }
    let err_code = body_error.unwrap_or("unknown_error");
    let out = match err_code {
        "authorization_pending" => Ok(json!({
            "status": "pending",
            "slow_down": false,
        })),
        "slow_down" => Ok(json!({
            "status": "pending",
            "slow_down": true,
        })),
        "expired_token" => Ok(json!({
            "status": "expired",
            "error": "Device code expired; start a new sign-in.",
        })),
        "access_denied" => Ok(json!({
            "status": "denied",
            "error": "Authorization was denied. Click Sign in again to retry.",
        })),
        _ => {
            let desc = body
                .get("error_description")
                .and_then(Value::as_str)
                .unwrap_or(err_code);
            Err(MonarrError::Network(diagnose_google_oauth_error(
                "device", err_code, desc, has_secret,
            )))
        }
    };
    Some(out)
}

fn extract_yt_text(val: Option<&Value>) -> Option<String> {
    let v = val?;
    if let Some(s) = v.get("simpleText").and_then(Value::as_str) {
        let t = s.trim();
        if !t.is_empty() {
            return Some(t.to_string());
        }
    }
    if let Some(runs) = v.get("runs").and_then(Value::as_array) {
        let joined: String = runs
            .iter()
            .filter_map(|r| r.get("text").and_then(Value::as_str))
            .collect();
        let t = joined.trim();
        if !t.is_empty() {
            return Some(t.to_string());
        }
    }
    None
}

fn extract_yt_last_thumbnail(val: Option<&Value>) -> Option<String> {
    val?.get("thumbnails")
        .and_then(Value::as_array)
        .and_then(|arr| arr.last())
        .and_then(|t| t.get("url"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .map(|u| {
            if u.starts_with("//") {
                format!("https:{u}")
            } else {
                u.to_string()
            }
        })
}

fn find_account_header_obj(val: &Value) -> Option<&serde_json::Map<String, Value>> {
    match val {
        Value::Array(arr) => arr.iter().find_map(find_account_header_obj),
        Value::Object(map) => {
            for key in [
                "activeAccountHeaderRenderer",
                "googleAccountHeaderRenderer",
                "accountItemRenderer",
            ] {
                if let Some(obj) = map.get(key).and_then(Value::as_object) {
                    return Some(obj);
                }
            }
            map.values().find_map(find_account_header_obj)
        }
        _ => None,
    }
}

/// Extract signed-in channel profile from an InnerTube `/youtubei/v1/account/account_menu` response.
fn parse_tv_account_menu_profile(body: &Value) -> Option<MineChannelProfile> {
    let hdr = find_account_header_obj(body)?;
    let title = extract_yt_text(hdr.get("accountName"))
        .or_else(|| extract_yt_text(hdr.get("name")))
        .unwrap_or_else(|| "YouTube Account".to_string());
    let handle = extract_yt_text(hdr.get("channelHandle"))
        .or_else(|| extract_yt_text(hdr.get("email")))
        .filter(|s| !s.is_empty());
    let thumbnail_url = extract_yt_last_thumbnail(hdr.get("accountPhoto"));
    let channel_id = hdr
        .get("manageAccountTitle")
        .and_then(|m| m.get("runs"))
        .and_then(Value::as_array)
        .and_then(|r| r.first())
        .and_then(|x| x.get("navigationEndpoint"))
        .and_then(|n| n.get("browseEndpoint"))
        .and_then(|b| b.get("browseId"))
        .and_then(Value::as_str)
        .filter(|s| s.starts_with("UC"))
        .map(str::to_string)
        .or_else(|| {
            handle.as_ref().map(|h| {
                let clean: String = h
                    .chars()
                    .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
                    .collect();
                if clean.is_empty() {
                    "tv-account".to_string()
                } else {
                    format!("tv-{clean}")
                }
            })
        })
        .unwrap_or_else(|| "tv-account".to_string());
    Some(MineChannelProfile {
        channel_id,
        title,
        handle,
        thumbnail_url,
    })
}

/// Fail-closed check ensuring a Google device verification URL is HTTPS on `google.com` or `*.google.com`.
pub fn is_trusted_google_verification_url(raw: &str) -> bool {
    let Ok(parsed) = url::Url::parse(raw.trim()) else {
        return false;
    };
    if parsed.scheme() != "https" || !parsed.username().is_empty() || parsed.password().is_some() {
        return false;
    }
    match parsed.host() {
        Some(url::Host::Domain(domain)) => {
            let d = domain.to_ascii_lowercase();
            d == "google.com" || d.ends_with(".google.com")
        }
        _ => false,
    }
}

/// Synthesize `(verification_url, verification_url_complete)` from a Google device code response.
/// Both returned URLs are guaranteed to pass `is_trusted_google_verification_url`.
pub fn build_device_verification_urls(body: &Value) -> (String, String) {
    let verification_url = body
        .get("verification_url")
        .or_else(|| body.get("verification_uri"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|u| !u.is_empty() && is_trusted_google_verification_url(u))
        .unwrap_or(GOOGLE_DEVICE_VERIFICATION_URL)
        .to_string();

    let provided_complete = body
        .get("verification_url_complete")
        .or_else(|| body.get("verification_uri_complete"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|u| !u.is_empty() && is_trusted_google_verification_url(u))
        .map(str::to_string);

    let verification_url_complete = if let Some(complete) = provided_complete {
        complete
    } else if let Some(user_code) = body
        .get("user_code")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|c| !c.is_empty())
    {
        let encoded = utf8_percent_encode(user_code, USER_CODE_ENCODE_SET).to_string();
        let sep = if verification_url.contains('?') {
            '&'
        } else {
            '?'
        };
        format!("{verification_url}{sep}user_code={encoded}")
    } else {
        verification_url.clone()
    };

    (verification_url, verification_url_complete)
}

/// Normalize `verification_url` / `verification_url_complete` and encode `qr_matrix` from
/// `verification_url_complete` (so scanning the QR pre-fills the user code on mobile).
pub fn enrich_device_auth_response(body: &mut Value) {
    let (verification_url, verification_url_complete) = build_device_verification_urls(body);
    if let Some(obj) = body.as_object_mut() {
        obj.insert("verification_url".to_string(), json!(verification_url));
        obj.insert(
            "verification_url_complete".to_string(),
            json!(verification_url_complete),
        );
        let qr = youtube_qr::encode_qr_matrix(&verification_url_complete)
            .or_else(|| youtube_qr::encode_qr_matrix(&verification_url));
        if let Some(qr) = qr {
            if let Ok(val) = serde_json::to_value(qr) {
                obj.insert("qr_matrix".to_string(), val);
            }
        }
    }
}

fn is_non_public_ipv4(ip: std::net::Ipv4Addr) -> bool {
    let octets = ip.octets();
    let is_cgnat = octets[0] == 100 && (octets[1] & 0b1100_0000) == 64;
    ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_unspecified()
        || ip.is_multicast()
        || is_cgnat
}

fn is_non_public_ipv6(ip: std::net::Ipv6Addr) -> bool {
    let seg0 = ip.segments()[0];
    let is_ula = (seg0 & 0xfe00) == 0xfc00;
    let is_link_local = (seg0 & 0xffc0) == 0xfe80;
    let mapped_non_public = ip.to_ipv4_mapped().is_some_and(is_non_public_ipv4);
    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        || is_ula
        || is_link_local
        || mapped_non_public
}

/// Strictly validate an optional stateless YouTube OAuth broker base URL.
/// Enforces HTTPS-only, public host (rejects private/loopback/link-local IPs & local domains),
/// and rejects embedded credentials, query strings, and fragments.
pub fn validate_oauth_broker_url(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(MonarrError::Config("OAuth broker URL is empty".into()));
    }
    let parsed = url::Url::parse(trimmed)
        .map_err(|e| MonarrError::Config(format!("invalid OAuth broker URL: {e}")))?;
    if parsed.scheme() != "https" {
        return Err(MonarrError::Config(
            "OAuth broker URL must use https://".into(),
        ));
    }
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err(MonarrError::Config(
            "OAuth broker URL must not contain credentials, query, or fragment".into(),
        ));
    }
    match parsed.host() {
        Some(url::Host::Ipv4(ip)) => {
            if is_non_public_ipv4(ip) {
                return Err(MonarrError::Config(
                    "OAuth broker URL cannot target a private or loopback IP".into(),
                ));
            }
        }
        Some(url::Host::Ipv6(ip)) => {
            if is_non_public_ipv6(ip) {
                return Err(MonarrError::Config(
                    "OAuth broker URL cannot target a private or loopback IPv6 address".into(),
                ));
            }
        }
        Some(url::Host::Domain(domain)) => {
            let d = domain.to_ascii_lowercase();
            if d.is_empty()
                || !d.contains('.')
                || d == "localhost"
                || d.ends_with(".localhost")
                || d.ends_with(".local")
                || d.ends_with(".internal")
                || d.ends_with(".lan")
                || d.ends_with(".home.arpa")
            {
                return Err(MonarrError::Config(
                    "OAuth broker URL must use a public HTTPS domain".into(),
                ));
            }
        }
        None => {
            return Err(MonarrError::Config(
                "OAuth broker URL is missing a valid host".into(),
            ));
        }
    }
    Ok(parsed.as_str().trim_end_matches('/').to_string())
}

fn extract_best_thumbnail(snippet: Option<&Value>) -> Option<String> {
    let thumbs = snippet?.get("thumbnails")?;
    for key in ["high", "medium", "default"] {
        if let Some(url) = thumbs
            .get(key)
            .and_then(|t| t.get("url"))
            .and_then(Value::as_str)
        {
            if !url.is_empty() {
                return Some(url.to_string());
            }
        }
    }
    None
}

/// One ordered playlist snapshot split into membership occurrences and per-video discoveries.
#[derive(Debug, Default)]
struct PlaylistPollPlan {
    /// Distinct occurrences in playlist order as (occurrence ID, video ID). Repeated videos stay.
    occurrences: Vec<(String, String)>,
    /// First appearance of each video with its 1-based playlist position.
    discoveries: Vec<(YouTubeAtomEntry, Option<i32>)>,
    /// True only for a complete, untruncated snapshot without blank or repeated occurrence IDs.
    authoritative: bool,
}

impl PlaylistPollPlan {
    fn position_of(&self, video_id: &str) -> Option<i32> {
        self.discoveries
            .iter()
            .find(|(entry, _)| entry.video_id == video_id)
            .and_then(|(_, position)| *position)
    }
}

fn plan_playlist_snapshot(
    entries: Vec<(String, YouTubeAtomEntry)>,
    complete: bool,
    limit: usize,
) -> PlaylistPollPlan {
    let mut plan = PlaylistPollPlan {
        authoritative: complete && entries.len() < limit,
        ..Default::default()
    };
    let mut seen_occurrences = HashSet::new();
    let mut seen_videos = HashSet::new();
    for (occurrence_id, entry) in entries {
        if occurrence_id.trim().is_empty()
            || entry.video_id.trim().is_empty()
            || !seen_occurrences.insert(occurrence_id.clone())
        {
            // A replayed page token or malformed item makes the boundary untrustworthy.
            plan.authoritative = false;
            continue;
        }
        plan.occurrences
            .push((occurrence_id, entry.video_id.clone()));
        if seen_videos.insert(entry.video_id.clone()) {
            let position = i32::try_from(plan.occurrences.len()).ok();
            plan.discoveries.push((entry, position));
        }
    }
    plan
}

fn playlist_snapshot_digest(occurrences: &[(String, String)]) -> String {
    let mut hasher = Sha256::new();
    hasher.update((occurrences.len() as u64).to_le_bytes());
    for (occ_id, video_id) in occurrences {
        hasher.update((occ_id.len() as u64).to_le_bytes());
        hasher.update(occ_id.as_bytes());
        hasher.update((video_id.len() as u64).to_le_bytes());
        hasher.update(video_id.as_bytes());
    }
    hex::encode(hasher.finalize())
}

fn playlist_snapshot_page_token(digest: &str, page_idx: usize) -> String {
    format!("snap:{digest}:p{page_idx}")
}

/// Returns the chunk index to resume from only if `state` matches `digest`, has no
/// missing `seen_tokens`, and stages the exact prefix of `occurrences` up to that page.
fn resume_playlist_snapshot_page_index(
    state: &PlaylistPageState,
    digest: &str,
    occurrences: &[(String, String)],
    page_size: usize,
) -> usize {
    let Some(next_tok) = state.next_page_token.as_deref() else {
        return 0;
    };
    let prefix = format!("snap:{digest}:p");
    let Some(rest) = next_tok.strip_prefix(&prefix) else {
        return 0;
    };
    let Ok(idx) = rest.parse::<usize>() else {
        return 0;
    };
    let total_pages = occurrences.len().div_ceil(page_size);
    if idx == 0 || idx >= total_pages {
        return 0;
    }
    let Some(expected_staged_len) = idx.checked_mul(page_size) else {
        return 0;
    };
    if state.staged_entries.len() != expected_staged_len
        || state.staged_entries.as_slice() != &occurrences[..expected_staged_len]
    {
        return 0;
    }
    if state.seen_tokens.len() != idx - 1 {
        return 0;
    }
    for (k, tok) in state.seen_tokens.iter().enumerate() {
        if tok != &playlist_snapshot_page_token(digest, k + 1) {
            return 0;
        }
    }
    idx
}

/// The official subscriptions API is the only source that can establish absence.
#[derive(Default)]
struct SubscriptionSnapshot {
    rows: Vec<OAuthSubscriptionInput>,
    ids: HashSet<String>,
    tokens: HashSet<String>,
    total: Option<u64>,
}

impl SubscriptionSnapshot {
    fn consume(&mut self, body: &Value) -> Result<Option<String>> {
        let invalid = || {
            MonarrError::Network("youtube_api: invalid or incomplete subscription snapshot".into())
        };
        let total = body
            .pointer("/pageInfo/totalResults")
            .and_then(Value::as_u64)
            .ok_or_else(invalid)?;
        if body.get("error").is_some()
            || self.total.replace(total).is_some_and(|prev| prev != total)
        {
            return Err(invalid());
        }
        let items = body
            .get("items")
            .and_then(Value::as_array)
            .ok_or_else(invalid)?;
        for item in items {
            let row = parse_subscription_item(item).ok_or_else(invalid)?;
            if !self.ids.insert(row.channel_id.clone()) {
                return Err(invalid());
            }
            self.rows.push(row);
        }
        match body.get("nextPageToken") {
            Some(Value::String(token))
                if !token.trim().is_empty()
                    && !items.is_empty()
                    && self.rows.len() < total as usize
                    && self.tokens.insert(token.clone()) =>
            {
                Ok(Some(token.clone()))
            }
            None if self.rows.len() as u64 == total => Ok(None),
            _ => Err(invalid()),
        }
    }
}

fn parse_subscription_item(item: &Value) -> Option<OAuthSubscriptionInput> {
    let snippet = item.get("snippet")?;
    let channel_id = snippet
        .get("resourceId")
        .and_then(|r| r.get("channelId"))
        .and_then(Value::as_str)?
        .trim()
        .to_string();
    if channel_id.is_empty() {
        return None;
    }
    let title = snippet
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or(&channel_id)
        .to_string();
    let description = snippet
        .get("description")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let subscribed_at = snippet
        .get("publishedAt")
        .and_then(Value::as_str)
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|d| d.with_timezone(&Utc));
    Some(OAuthSubscriptionInput {
        channel_url: format!("https://www.youtube.com/channel/{channel_id}"),
        channel_id,
        title,
        handle: None,
        thumbnail_url: extract_best_thumbnail(Some(snippet)),
        description,
        subscribed_at,
    })
}

/// Parse a downloaded Google Cloud `client_secret_*.json` (Web, Installed/TV, or flat JSON).
pub fn parse_google_oauth_client_json(raw: &str) -> Result<ParsedGoogleClientJson> {
    let val: Value = serde_json::from_str(raw.trim())
        .map_err(|e| MonarrError::Parse(format!("invalid Google OAuth JSON: {e}")))?;

    let (client_type, obj) = if let Some(web) = val.get("web") {
        ("web".to_string(), web)
    } else if let Some(inst) = val.get("installed") {
        let has_redirects = inst
            .get("redirect_uris")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty());
        let ty = if has_redirects {
            "installed".to_string()
        } else {
            "device".to_string()
        };
        (ty, inst)
    } else {
        ("unknown".to_string(), &val)
    };

    let client_id = obj
        .get("client_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            MonarrError::Config("Google OAuth JSON is missing a non-empty 'client_id'".into())
        })?
        .to_string();

    let client_secret = obj
        .get("client_secret")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let redirect_uris: Vec<String> = obj
        .get("redirect_uris")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();

    let suggested_redirect_uri = redirect_uris
        .iter()
        .find(|u| u.ends_with("/api/v1/youtube/oauth/callback"))
        .cloned();

    Ok(ParsedGoogleClientJson {
        client_id,
        client_secret,
        client_type,
        redirect_uris,
        suggested_redirect_uri,
    })
}

fn diagnose_google_oauth_error(
    flow: &str,
    err_code: &str,
    err_desc: &str,
    has_secret: bool,
) -> String {
    let code_lc = err_code.to_ascii_lowercase();
    let desc_lc = err_desc.to_ascii_lowercase();

    if flow == "device"
        && (code_lc == "invalid_client"
            || code_lc == "unauthorized_client"
            || desc_lc.contains("client type")
            || desc_lc.contains("not allowed"))
    {
        return "google_oauth: Google rejected this Client ID for Device Sign-In. In Google Cloud Console, create an OAuth Client ID of type 'TVs and Limited Input devices' (Web Application client IDs cannot use Device Sign-In).".to_string();
    }
    if code_lc == "invalid_client" && !has_secret {
        return "google_oauth: invalid_client — Client Secret (GOCSPX-...) is missing. Paste your Client Secret or drop client_secret_*.json.".to_string();
    }
    if code_lc == "access_denied" {
        return "google_oauth: access_denied — If your Google Cloud OAuth Consent Screen is in 'Testing' mode, add your Google account email under Audience → Test users.".to_string();
    }
    if code_lc == "redirect_uri_mismatch" || desc_lc.contains("redirect_uri_mismatch") {
        return "google_oauth: redirect_uri_mismatch — Add your exact Monarr callback URL (/api/v1/youtube/oauth/callback) to Authorized redirect URIs in Google Cloud Console, or use Device Sign-In.".to_string();
    }
    let detail = if !err_desc.is_empty() {
        err_desc
    } else if !err_code.is_empty() {
        err_code
    } else {
        "Google OAuth request rejected"
    };
    format!("google_oauth: {detail}")
}

/// Parse Google Takeout `subscriptions.csv` or YouTube OPML XML into channel entries.
pub fn parse_youtube_takeout_subscriptions(raw: &str) -> Result<Vec<OAuthSubscriptionInput>> {
    if raw.len() > MAX_TAKEOUT_BYTES {
        return Err(MonarrError::Config(format!(
            "Takeout file exceeds max size ({} > {} bytes)",
            raw.len(),
            MAX_TAKEOUT_BYTES
        )));
    }
    let cleaned = raw.trim_start_matches('\u{feff}').trim();
    if cleaned.is_empty() {
        return Err(MonarrError::Config(
            "Takeout file is empty. Upload subscriptions.csv from Google Takeout.".into(),
        ));
    }

    let subs = if cleaned.starts_with('<') || cleaned.contains("<opml") {
        parse_takeout_opml(cleaned)?
    } else {
        parse_takeout_csv(cleaned)?
    };

    if subs.is_empty() {
        return Err(MonarrError::Config(
            "No YouTube channels (UC...) found in file. Expected Google Takeout subscriptions.csv or YouTube OPML XML.".into(),
        ));
    }
    Ok(subs)
}

fn extract_uc_channel_id(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i + 24 <= bytes.len() {
        if bytes[i] == b'U' && bytes[i + 1] == b'C' {
            let prev_ok = i == 0
                || !(bytes[i - 1].is_ascii_alphanumeric()
                    || bytes[i - 1] == b'_'
                    || bytes[i - 1] == b'-');
            let body = &bytes[i + 2..i + 24];
            let body_ok = body
                .iter()
                .all(|&b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
            let next_ok = i + 24 == bytes.len()
                || !(bytes[i + 24].is_ascii_alphanumeric()
                    || bytes[i + 24] == b'_'
                    || bytes[i + 24] == b'-');
            if prev_ok && body_ok && next_ok {
                return std::str::from_utf8(&bytes[i..i + 24])
                    .ok()
                    .map(str::to_string);
            }
        }
        i += 1;
    }
    None
}

fn parse_takeout_opml(xml: &str) -> Result<Vec<OAuthSubscriptionInput>> {
    use quick_xml::events::Event;
    use quick_xml::Reader;

    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut buf = Vec::new();
    let mut subs = Vec::new();
    let mut seen = HashSet::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Empty(e)) | Ok(Event::Start(e)) if e.name().as_ref() == b"outline" => {
                let mut title: Option<String> = None;
                let mut xml_url: Option<String> = None;
                let mut html_url: Option<String> = None;
                for attr in e.attributes().flatten() {
                    let key = attr.key.as_ref();
                    let val = attr
                        .decoded_and_normalized_value(
                            quick_xml::XmlVersion::Implicit1_0,
                            reader.decoder(),
                        )
                        .unwrap_or_default()
                        .trim()
                        .to_string();
                    if val.is_empty() {
                        continue;
                    }
                    match key {
                        b"title" => title = Some(val),
                        b"text" if title.is_none() => title = Some(val),
                        b"xmlUrl" => xml_url = Some(val),
                        b"htmlUrl" => html_url = Some(val),
                        _ => {}
                    }
                }
                let cid = xml_url
                    .as_deref()
                    .and_then(extract_uc_channel_id)
                    .or_else(|| html_url.as_deref().and_then(extract_uc_channel_id));
                if let Some(channel_id) = cid {
                    if seen.insert(channel_id.clone()) {
                        let channel_url = format!("https://www.youtube.com/channel/{channel_id}");
                        let title = title.unwrap_or_else(|| channel_id.clone());
                        subs.push(OAuthSubscriptionInput {
                            channel_id,
                            title,
                            handle: None,
                            channel_url,
                            thumbnail_url: None,
                            description: None,
                            subscribed_at: None,
                        });
                    }
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => return Err(MonarrError::Parse(format!("invalid Takeout OPML XML: {e}"))),
            _ => {}
        }
        buf.clear();
    }
    Ok(subs)
}

fn parse_csv_rows(raw: &str) -> Vec<Vec<String>> {
    let mut rows = Vec::new();
    let mut row = Vec::new();
    let mut field = String::new();
    let mut in_quotes = false;
    let mut chars = raw.chars().peekable();

    while let Some(c) = chars.next() {
        if in_quotes {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    field.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                field.push(c);
            }
        } else {
            match c {
                '"' if field.is_empty() => {
                    in_quotes = true;
                }
                ',' => {
                    row.push(std::mem::take(&mut field));
                }
                '\r' => {
                    if chars.peek() == Some(&'\n') {
                        chars.next();
                    }
                    row.push(std::mem::take(&mut field));
                    if row.iter().any(|s| !s.trim().is_empty()) {
                        rows.push(std::mem::take(&mut row));
                    } else {
                        row.clear();
                    }
                }
                '\n' => {
                    row.push(std::mem::take(&mut field));
                    if row.iter().any(|s| !s.trim().is_empty()) {
                        rows.push(std::mem::take(&mut row));
                    } else {
                        row.clear();
                    }
                }
                _ => field.push(c),
            }
        }
    }
    row.push(field);
    if row.iter().any(|s| !s.trim().is_empty()) {
        rows.push(row);
    }
    rows
}

fn parse_takeout_csv(raw: &str) -> Result<Vec<OAuthSubscriptionInput>> {
    let rows = parse_csv_rows(raw);
    if rows.is_empty() {
        return Ok(Vec::new());
    }

    let mut id_idx: Option<usize> = None;
    let mut url_idx: Option<usize> = None;
    let mut title_idx: Option<usize> = None;
    let mut start_row = 0usize;

    let first = &rows[0];
    let first_has_uc = first.iter().any(|c| extract_uc_channel_id(c).is_some());
    if !first_has_uc {
        start_row = 1;
        for (i, col) in first.iter().enumerate() {
            let lc = col.trim().to_ascii_lowercase();
            if lc == "channel id" || lc == "channel_id" || lc == "id" {
                id_idx = Some(i);
            } else if lc == "channel url" || lc == "channel_url" || lc == "url" {
                url_idx = Some(i);
            } else if lc == "channel title"
                || lc == "channel_title"
                || lc == "title"
                || lc == "name"
            {
                title_idx = Some(i);
            }
        }
    }

    let mut subs = Vec::new();
    let mut seen = HashSet::new();

    for cols in rows.iter().skip(start_row) {
        let mut cid = id_idx
            .and_then(|i| cols.get(i))
            .and_then(|v| extract_uc_channel_id(v));
        if cid.is_none() {
            cid = url_idx
                .and_then(|i| cols.get(i))
                .and_then(|v| extract_uc_channel_id(v));
        }
        if cid.is_none() {
            cid = cols.iter().find_map(|v| extract_uc_channel_id(v));
        }
        let Some(channel_id) = cid else {
            continue;
        };
        if !seen.insert(channel_id.clone()) {
            continue;
        }

        let title = title_idx
            .and_then(|i| cols.get(i))
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| {
                cols.iter()
                    .rev()
                    .map(|s| s.trim())
                    .find(|s| !s.is_empty() && extract_uc_channel_id(s).is_none())
                    .map(str::to_string)
            })
            .unwrap_or_else(|| channel_id.clone());

        let channel_url = url_idx
            .and_then(|i| cols.get(i))
            .map(|s| s.trim())
            .filter(|s| s.starts_with("http://") || s.starts_with("https://"))
            .map(str::to_string)
            .unwrap_or_else(|| format!("https://www.youtube.com/channel/{channel_id}"));

        subs.push(OAuthSubscriptionInput {
            channel_id,
            title,
            handle: None,
            channel_url,
            thumbnail_url: None,
            description: None,
            subscribed_at: None,
        });
    }
    Ok(subs)
}

#[derive(Debug, Clone)]
struct YouTubeCookieSession {
    cookie_header: String,
    sapisid: Option<String>,
    has_auth_cookie: bool,
}

fn extract_youtube_cookie_session(raw: &str) -> Result<YouTubeCookieSession> {
    let sanitized = validate_and_sanitize_netscape_cookies(raw)?;
    let now_secs = Utc::now().timestamp().max(0) as u64;
    let mut pairs: Vec<String> = Vec::new();
    let mut sapisid: Option<String> = None;
    let mut has_auth_cookie = false;

    for line in sanitized.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let body = if let Some(rest) = trimmed.strip_prefix("#HttpOnly_") {
            rest
        } else if trimmed.starts_with('#') {
            continue;
        } else {
            trimmed
        };
        let cols: Vec<&str> = body.split('\t').collect();
        if cols.len() != 7 {
            continue;
        }
        let domain = cols[0].trim().trim_start_matches('.').to_ascii_lowercase();
        if domain != "youtube.com" && !domain.ends_with(".youtube.com") {
            continue;
        }
        if let Ok(exp) = cols[4].trim().parse::<u64>() {
            if exp != 0 && exp < now_secs {
                continue;
            }
        }
        let name = cols[5].trim();
        let val = cols[6].trim();
        if name.is_empty() || val.is_empty() {
            continue;
        }
        if name == "SAPISID" || name == "__Secure-3PAPISID" {
            if sapisid.is_none() || name == "SAPISID" {
                sapisid = Some(val.to_string());
            }
            has_auth_cookie = true;
        }
        if matches!(
            name,
            "SID" | "HSID" | "SSID" | "__Secure-1PSID" | "__Secure-3PSID" | "LOGIN_INFO"
        ) {
            has_auth_cookie = true;
        }
        pairs.push(format!("{name}={val}"));
    }

    if pairs.is_empty() {
        return Err(MonarrError::Config(
            "cookies.txt contains no active youtube.com cookies.".into(),
        ));
    }

    Ok(YouTubeCookieSession {
        cookie_header: pairs.join("; "),
        sapisid,
        has_auth_cookie,
    })
}

fn compute_sapisidhash(sapisid: &str, origin: &str, timestamp_secs: i64) -> String {
    let payload = format!("{timestamp_secs} {sapisid} {origin}");
    let digest = ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, payload.as_bytes());
    let hex_digest = hex::encode(digest.as_ref());
    format!("SAPISIDHASH {timestamp_secs}_{hex_digest}")
}

fn extract_yt_initial_data_json(html: &str) -> Option<String> {
    let markers = [
        "var ytInitialData = ",
        "var ytInitialData=",
        "window[\"ytInitialData\"] = ",
        "window[\"ytInitialData\"]=",
    ];
    for marker in markers {
        if let Some(pos) = html.find(marker) {
            let after = &html[pos + marker.len()..];
            let trimmed = after.trim_start();
            if trimmed.starts_with('{') {
                if let Some(json_str) = extract_balanced_json_object(trimmed) {
                    return Some(json_str);
                }
            }
        }
    }
    None
}

fn extract_balanced_json_object(s: &str) -> Option<String> {
    let mut depth = 0usize;
    let mut in_str = false;
    let mut escaped = false;
    for (idx, ch) in s.char_indices() {
        if in_str {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_str = false;
            }
            continue;
        }
        match ch {
            '"' => in_str = true,
            '{' => depth += 1,
            '}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(s[..=idx].to_string());
                }
            }
            _ => {}
        }
    }
    None
}

fn extract_ytcfg_str(html: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\":\"");
    let pos = html.find(&needle)?;
    let rest = &html[pos + needle.len()..];
    let end = rest.find('"')?;
    let val = rest[..end].trim();
    if val.is_empty() {
        None
    } else {
        Some(val.to_string())
    }
}

fn extract_channel_from_renderer(
    cr: &serde_json::Map<String, Value>,
    out: &mut Vec<OAuthSubscriptionInput>,
    seen: &mut HashSet<String>,
) {
    let browse_ep = cr
        .get("navigationEndpoint")
        .and_then(|n| n.get("browseEndpoint"))
        .or_else(|| {
            cr.get("onSelectCommand")
                .and_then(|n| n.get("browseEndpoint"))
        });

    let cid = cr
        .get("channelId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| s.starts_with("UC"))
        .or_else(|| {
            browse_ep
                .and_then(|b| b.get("browseId"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| s.starts_with("UC"))
        });

    let Some(cid) = cid else {
        return;
    };
    if !seen.insert(cid.to_string()) {
        return;
    }

    let title = extract_yt_text(cr.get("title"))
        .or_else(|| extract_yt_text(cr.get("formattedTitle")))
        .or_else(|| {
            cr.get("metadata")
                .and_then(|m| m.get("tileMetadataRenderer"))
                .and_then(|r| extract_yt_text(r.get("title")))
        })
        .unwrap_or_else(|| cid.to_string());

    let handle = browse_ep
        .and_then(|b| b.get("canonicalBaseUrl"))
        .and_then(Value::as_str)
        .map(str::trim)
        .and_then(|u| u.strip_prefix('/'))
        .filter(|u| u.starts_with('@'))
        .map(str::to_string);

    let thumbnail_url = extract_yt_last_thumbnail(cr.get("thumbnail")).or_else(|| {
        cr.get("header")
            .and_then(|h| h.get("tileHeaderRenderer"))
            .and_then(|r| extract_yt_last_thumbnail(r.get("thumbnail")))
    });

    let description = extract_yt_text(cr.get("descriptionSnippet"));

    out.push(OAuthSubscriptionInput {
        channel_id: cid.to_string(),
        title,
        handle,
        channel_url: format!("https://www.youtube.com/channel/{cid}"),
        thumbnail_url,
        description,
        subscribed_at: None,
    });
}

fn collect_channel_renderers(
    val: &Value,
    out: &mut Vec<OAuthSubscriptionInput>,
    seen: &mut HashSet<String>,
    next_token: &mut Option<String>,
) {
    match val {
        Value::Array(arr) => {
            for item in arr {
                collect_channel_renderers(item, out, seen, next_token);
            }
        }
        Value::Object(map) => {
            for key in [
                "channelRenderer",
                "gridChannelRenderer",
                "compactChannelRenderer",
                "tileRenderer",
                "guideEntryRenderer",
                "pivotBarItemRenderer",
            ] {
                if let Some(cr) = map.get(key).and_then(Value::as_object) {
                    extract_channel_from_renderer(cr, out, seen);
                }
            }
            if next_token.is_none() {
                let tok = map
                    .get("continuationItemRenderer")
                    .and_then(|c| c.get("continuationEndpoint"))
                    .and_then(|e| e.get("continuationCommand"))
                    .and_then(|cmd| cmd.get("token"))
                    .and_then(Value::as_str)
                    .or_else(|| {
                        map.get("nextContinuationData")
                            .and_then(|c| c.get("continuation"))
                            .and_then(Value::as_str)
                    })
                    .or_else(|| {
                        map.get("reloadContinuationData")
                            .and_then(|c| c.get("continuation"))
                            .and_then(Value::as_str)
                    })
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if let Some(t) = tok {
                    *next_token = Some(t.to_string());
                }
            }
            for v in map.values() {
                collect_channel_renderers(v, out, seen, next_token);
            }
        }
        _ => {}
    }
}

pub fn validate_http_url(raw: &str) -> Result<url::Url> {
    validate_http_url_with_loopback(raw, false)
}

fn validate_http_url_with_loopback(raw: &str, allow_loopback: bool) -> Result<url::Url> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(MonarrError::Policy("URL cannot be empty".into()));
    }
    if allow_loopback {
        let parsed =
            validate_http_url_with_policy(trimmed, IpScopePolicy::AllowPrivateButBlockMetadata)?;
        if !parsed.username().is_empty() || parsed.password().is_some() {
            return Err(MonarrError::Policy(
                "URL cannot contain embedded credentials".into(),
            ));
        }
        return Ok(parsed);
    }
    FeedsDomain::validate_safe_feed_url(trimmed).map_err(MonarrError::Policy)
}

pub fn validate_wanted_youtube_url(raw: &str) -> Result<(String, String)> {
    let trimmed = raw.trim();
    let parsed = reqwest::Url::parse(trimmed)
        .map_err(|e| MonarrError::Policy(format!("invalid YouTube URL '{raw}': {e}")))?;
    if parsed.scheme() != "https" {
        return Err(MonarrError::Policy(
            "wanted YouTube URL must use https://".into(),
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() || parsed.port().is_some() {
        return Err(MonarrError::Policy(
            "wanted YouTube URL cannot contain credentials or custom ports".into(),
        ));
    }
    if !youtube_native_extractor::is_youtube_url(trimmed) {
        return Err(MonarrError::Policy(
            "wanted URL must target youtube.com or youtu.be".into(),
        ));
    }
    let vid = youtube_native_extractor::extract_video_id(trimmed).ok_or_else(|| {
        MonarrError::Policy("wanted YouTube URL must include a valid 11-character video ID".into())
    })?;
    Ok((format!("https://www.youtube.com/watch?v={vid}"), vid))
}

fn validate_catalog_root_path(root: &Path) -> Result<()> {
    if root.as_os_str().is_empty() || root.to_string_lossy().trim().is_empty() {
        return Err(MonarrError::Config(
            "catalog item has empty root_path".into(),
        ));
    }
    if root.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(MonarrError::Policy(
            "catalog item root_path cannot contain parent traversal ('..')".into(),
        ));
    }
    Ok(())
}

fn compute_wanted_item_status(
    item: &CatalogItem,
    nodes: &[CatalogNode],
    now: DateTime<Utc>,
) -> String {
    if item.kind == MediaKind::Tv {
        if nodes.is_empty() {
            return "available".to_string();
        }
        #[cfg(feature = "sonarr")]
        {
            return crate::domains::sonarr::SonarrDomain::compute_tv_item_status(
                nodes,
                item.monitored,
                now,
            )
            .to_string();
        }
        #[cfg(not(feature = "sonarr"))]
        {
            let eps: Vec<&CatalogNode> = nodes
                .iter()
                .filter(|n| n.node_kind == monarr_core::CatalogNodeKind::Episode)
                .collect();
            let any_avail = eps.iter().any(|e| e.status == NodeStatus::Available);
            let aired_mon: Vec<&CatalogNode> = eps
                .iter()
                .copied()
                .filter(|e| e.monitored && e.air_or_release_at.is_some_and(|dt| dt <= now))
                .collect();
            if !aired_mon.is_empty() && aired_mon.iter().all(|e| e.status == NodeStatus::Available)
            {
                return "available".to_string();
            }
            if any_avail {
                return "partial".to_string();
            }
            return if item.monitored {
                "wanted".to_string()
            } else {
                "unmonitored".to_string()
            };
        }
    }
    "available".to_string()
}

pub fn evaluate_channel_filters(
    cfg: &FeedsDomainConfig,
    channel: &YouTubeChannelRow,
    entry: &YouTubeAtomEntry,
    ignore_cutoff: bool,
) -> std::result::Result<(), String> {
    let skip_shorts = channel.skip_shorts.unwrap_or(cfg.skip_shorts_default);
    if skip_shorts && entry.is_short {
        return Err("short_filtered".to_string());
    }
    if !ignore_cutoff {
        if let (Some(cutoff), Some(pub_dt)) = (channel.download_after, entry.published_at) {
            if pub_dt < cutoff {
                return Err("before_cutoff".to_string());
            }
        }
    }
    if let Some(ref inc) = channel.title_include_regex {
        let pat = inc.trim();
        if !pat.is_empty() {
            match compile_cached_filter_regex(pat) {
                Ok(re) => {
                    if !re.is_match(&entry.title) {
                        return Err("include_regex_mismatch".to_string());
                    }
                }
                Err(_) => return Err("invalid_include_regex".to_string()),
            }
        }
    }
    if let Some(ref exc) = channel.title_exclude_regex {
        let pat = exc.trim();
        if !pat.is_empty() {
            match compile_cached_filter_regex(pat) {
                Ok(re) => {
                    if re.is_match(&entry.title) {
                        return Err("exclude_regex_matched".to_string());
                    }
                }
                Err(_) => return Err("invalid_exclude_regex".to_string()),
            }
        }
    }
    Ok(())
}

pub fn build_yt_dlp_args(
    cfg: &FeedsDomainConfig,
    quality: &str,
    container: &str,
    min_duration_secs: Option<u32>,
    max_duration_secs: Option<u32>,
    output_template: &str,
    url: &str,
) -> Result<Vec<String>> {
    validate_http_url(url)?;

    let mut args = vec![
        "--no-playlist".to_string(),
        "--no-warnings".to_string(),
        "--newline".to_string(),
        "--print-json".to_string(),
        "-o".to_string(),
        output_template.to_string(),
    ];

    if !cfg.ffmpeg_bin.trim().is_empty() && cfg.ffmpeg_bin != "ffmpeg" {
        if let Some(parent) = Path::new(&cfg.ffmpeg_bin).parent() {
            if !parent.as_os_str().is_empty() {
                args.push("--ffmpeg-location".to_string());
                args.push(parent.to_string_lossy().to_string());
            }
        }
    }

    let q_norm = quality.trim().to_ascii_lowercase();
    let format_sel = match q_norm.as_str() {
        "audio" | "audio-only" | "mp3" => "bestaudio/best".to_string(),
        "best" => "bestvideo+bestaudio/best".to_string(),
        "2160p" | "4k" => "bestvideo[height<=2160]+bestaudio/best[height<=2160]".to_string(),
        "1440p" => "bestvideo[height<=1440]+bestaudio/best[height<=1440]".to_string(),
        "720p" => "bestvideo[height<=720]+bestaudio/best[height<=720]".to_string(),
        "480p" => "bestvideo[height<=480]+bestaudio/best[height<=480]".to_string(),
        _ => "bestvideo[height<=1080]+bestaudio/best[height<=1080]".to_string(),
    };
    args.push("-f".to_string());
    args.push(format_sel);

    if q_norm == "audio" || q_norm == "audio-only" || q_norm == "mp3" {
        args.push("-x".to_string());
        args.push("--audio-format".to_string());
        args.push("mp3".to_string());
    } else {
        let merge_fmt = match container.trim().to_ascii_lowercase().as_str() {
            "mp4" => "mp4",
            "webm" => "webm",
            _ => "mkv",
        };
        args.push("--merge-output-format".to_string());
        args.push(merge_fmt.to_string());
    }

    let mut match_parts = vec!["!is_live".to_string(), "!is_upcoming".to_string()];
    if let Some(min_s) = min_duration_secs {
        match_parts.push(format!("duration >= {min_s}"));
    }
    if let Some(max_s) = max_duration_secs {
        match_parts.push(format!("duration <= {max_s}"));
    }
    args.push("--match-filter".to_string());
    args.push(match_parts.join(" & "));

    if cfg.embed_subtitles && q_norm != "audio" && q_norm != "audio-only" {
        args.push("--write-subs".to_string());
        args.push("--write-auto-subs".to_string());
        args.push("--embed-subs".to_string());
        if !cfg.subtitle_languages.is_empty() {
            args.push("--sub-langs".to_string());
            args.push(cfg.subtitle_languages.join(","));
        }
    }
    if cfg.embed_thumbnail {
        args.push("--embed-thumbnail".to_string());
    }
    if cfg.embed_chapters {
        args.push("--embed-chapters".to_string());
    }
    if !cfg.sponsorblock_categories.is_empty() {
        let cats = cfg.sponsorblock_categories.join(",");
        match cfg.sponsorblock_mode.trim().to_ascii_lowercase().as_str() {
            "mark" => {
                args.push("--sponsorblock-mark".to_string());
                args.push(cats);
            }
            "remove" => {
                args.push("--sponsorblock-remove".to_string());
                args.push(cats);
            }
            _ => {}
        }
    }
    if let Some(ref cp) = cfg.cookies_file {
        if cp.exists() {
            args.push("--cookies".to_string());
            args.push(cp.to_string_lossy().to_string());
        }
    }

    args.push("--".to_string());
    args.push(url.to_string());
    Ok(args)
}

pub fn plan_plex_output_path(
    root_path: &Path,
    channel_title: Option<&str>,
    video_title: &str,
    video_id: &str,
    published_at: Option<DateTime<Utc>>,
    ext: &str,
) -> PathBuf {
    let clean_ext = ext.trim_start_matches('.');
    let clean_vid = sanitize_path_segment(video_id);
    let clean_title = truncate_str(&sanitize_path_segment(video_title), 120);

    match channel_title {
        Some(ch) if !ch.trim().is_empty() => {
            let clean_ch = sanitize_path_segment(ch);
            let dt = published_at.unwrap_or_else(Utc::now);
            let year = dt.year();
            let mmdd = format!("{:02}{:02}", dt.month(), dt.day());
            root_path
                .join(&clean_ch)
                .join(format!("Season {year}"))
                .join(format!(
                    "{clean_ch} - S{year}E{mmdd} - {clean_title} [{clean_vid}].{clean_ext}"
                ))
        }
        _ => root_path
            .join("_AdHoc")
            .join(format!("{clean_title} [{clean_vid}].{clean_ext}")),
    }
}

pub fn render_tvshow_nfo(title: &str, channel_id: &str, plot: Option<&str>) -> String {
    let t = escape_xml(title);
    let cid = escape_xml(channel_id);
    let p = escape_xml(plot.unwrap_or("YouTube Channel"));
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<tvshow>\n  <title>{t}</title>\n  <plot>{p}</plot>\n  <uniqueid type=\"youtube\" default=\"true\">{cid}</uniqueid>\n</tvshow>\n"
    )
}

pub fn render_episode_nfo(
    title: &str,
    video_id: &str,
    published_at: Option<DateTime<Utc>>,
    plot: Option<&str>,
) -> String {
    let t = escape_xml(title);
    let vid = escape_xml(video_id);
    let dt = published_at.unwrap_or_else(Utc::now);
    let aired = dt.format("%Y-%m-%d");
    let year = dt.year();
    let mmdd = format!("{:02}{:02}", dt.month(), dt.day());
    let p = escape_xml(plot.unwrap_or(""));
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<episodedetails>\n  <title>{t}</title>\n  <season>{year}</season>\n  <episode>{mmdd}</episode>\n  <aired>{aired}</aired>\n  <plot>{p}</plot>\n  <uniqueid type=\"youtube\" default=\"true\">{vid}</uniqueid>\n</episodedetails>\n"
    )
}

fn parse_monarr_meta_line(raw: &str) -> Option<PrintedYtDlpMeta> {
    let trimmed = raw.trim();
    if !trimmed.starts_with('{') {
        return None;
    }
    let v = serde_json::from_str::<Value>(trimmed).ok()?;
    let upload_date = v
        .get("upload_date")
        .and_then(Value::as_str)
        .and_then(|s| NaiveDate::parse_from_str(s.trim(), "%Y%m%d").ok())
        .and_then(|d| d.and_hms_opt(0, 0, 0))
        .map(|ndt| DateTime::<Utc>::from_naive_utc_and_offset(ndt, Utc));
    Some(PrintedYtDlpMeta {
        title: v.get("title").and_then(Value::as_str).map(str::to_string),
        duration_secs: v
            .get("duration")
            .and_then(Value::as_f64)
            .map(|d| d.max(0.0).round() as u32),
        description: v
            .get("description")
            .and_then(Value::as_str)
            .map(str::to_string),
        vcodec: v
            .get("vcodec")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty() && *s != "NA")
            .map(str::to_string),
        acodec: v
            .get("acodec")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty() && *s != "NA")
            .map(str::to_string),
        width: v
            .get("width")
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok()),
        height: v
            .get("height")
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok()),
        fps: v.get("fps").and_then(Value::as_f64),
        tbr_kbps: v.get("tbr").and_then(Value::as_f64),
        audio_bitrate_bps: v
            .get("abr")
            .and_then(Value::as_f64)
            .filter(|k| *k > 0.0)
            .map(|k| (k * 1000.0).round() as u64),
        asr_hz: v
            .get("asr")
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok()),
        audio_channels: v
            .get("audio_channels")
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok()),
        language: v
            .get("language")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty() && *s != "NA")
            .map(str::to_string),
        upload_date,
        probe_source: Some("yt_dlp".to_string()),
        dynamic_range: v
            .get("dynamic_range")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty() && *s != "NA")
            .map(str::to_string),
    })
}

/// Only return fixed classes to the logs and scheduler. Helper diagnostics can
/// include URLs, cookie file locations, headers and user-controlled titles.
fn youtube_helper_cause(diagnostic: &str) -> &'static str {
    let message = diagnostic.to_ascii_lowercase();
    if message.contains("sign in to confirm") || message.contains("not a bot") {
        "Sign in to confirm the YouTube session."
    } else if message.contains("http error 429") || message.contains("too many requests") {
        if message.contains("unable to download video subtitles")
            && message.contains("http error 429")
        {
            "Unable to download video subtitles: HTTP Error 429."
        } else {
            "HTTP Error 429: Too many requests."
        }
    } else if message.contains("http error 403") {
        "HTTP Error 403: Forbidden."
    } else if message.contains("http error 401") {
        "HTTP Error 401: Unauthorized."
    } else if message.contains("private video") {
        "Private video."
    } else if message.contains("video is not available")
        || message.contains("video unavailable")
        || message.contains("video has been removed")
    {
        "This video is not available."
    } else if message.contains("timed out") || message.contains("timeout") {
        "YouTube request timed out."
    } else if message.contains("requested format is not available") {
        "The requested format is not available."
    } else if message.contains("postprocessing") || message.contains("ffmpeg") {
        "YouTube media postprocessing failed."
    } else if message.contains("cookies") {
        "YouTube authentication needs attention."
    } else {
        "YouTube helper failed."
    }
}

async fn run_bounded_yt_dlp_json(bin: &str, args: &[&str], timeout_secs: u64) -> Result<Vec<u8>> {
    const MAX_JSON_BYTES: usize = 8 * 1024 * 1024;
    let mut cmd = Command::new(bin);
    configure_clean_yt_helper_command(&mut cmd);
    let mut child = cmd
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| MonarrError::Network(format!("yt-dlp: failed launching yt-dlp: {e}")))?;

    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| MonarrError::Internal("missing yt-dlp stdout".into()))?;
    let mut stderr = child
        .stderr
        .take()
        .ok_or_else(|| MonarrError::Internal("missing yt-dlp stderr".into()))?;

    let out_task = tokio::spawn(async move {
        use tokio::io::AsyncReadExt;
        let mut buf = Vec::new();
        let mut exceeded = false;
        let mut chunk = [0u8; 8192];
        while let Ok(n) = stdout.read(&mut chunk).await {
            if n == 0 {
                break;
            }
            if buf.len().saturating_add(n) > MAX_JSON_BYTES {
                exceeded = true;
                let _ = tokio::io::copy(&mut stdout, &mut tokio::io::sink()).await;
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        (buf, exceeded)
    });
    let err_task = tokio::spawn(async move {
        use tokio::io::AsyncReadExt;
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        while let Ok(n) = stderr.read(&mut chunk).await {
            if n == 0 {
                break;
            }
            if buf.len() < 16 * 1024 {
                let take_n = n.min(16 * 1024 - buf.len());
                buf.extend_from_slice(&chunk[..take_n]);
            } else {
                let _ = tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await;
                break;
            }
        }
        String::from_utf8_lossy(&buf).trim().to_string()
    });

    let status = tokio::select! {
        res = child.wait() => {
            res.map_err(|e| MonarrError::Network(format!("yt-dlp wait failed: {e}")))?
        }
        _ = tokio::time::sleep(Duration::from_secs(timeout_secs.max(1))) => {
            kill_and_reap_yt_helper_group(&mut child).await;
            out_task.abort();
            err_task.abort();
            return Err(MonarrError::Network(format!(
                "yt-dlp metadata command timed out after {timeout_secs}s"
            )));
        }
    };
    let (out_bytes, exceeded) = out_task.await.unwrap_or_default();
    let err_str = err_task.await.unwrap_or_default();
    if exceeded {
        return Err(MonarrError::Policy(format!(
            "yt-dlp metadata JSON output exceeded {MAX_JSON_BYTES} byte cap"
        )));
    }
    if !status.success() {
        return Err(MonarrError::Network(format!(
            "yt-dlp: {}",
            truncate_str(&err_str, 400)
        )));
    }
    Ok(out_bytes)
}

fn compute_season_and_base_episode(
    published_at: DateTime<Utc>,
    playlist_index: Option<i32>,
    mode: &str,
) -> (i32, i32) {
    match mode.trim().to_ascii_lowercase().as_str() {
        "playlist_index" => (1, playlist_index.unwrap_or(1).max(1)),
        "upload_date_seq" => (published_at.year(), 1),
        _ => (
            published_at.year(),
            (published_at.month() * 100 + published_at.day()) as i32,
        ),
    }
}

fn youtube_policy_revision(spec: &presets::ResolvedDownloadSpec) -> String {
    let mut h = Sha256::new();
    h.update(b"monarr:youtube:policy:v1:");
    for part in [
        spec.quality.as_str(),
        spec.container.as_str(),
        spec.video_codec.as_str(),
        spec.audio_format.as_str(),
        if spec.write_sidecar_subtitles {
            "subs=1"
        } else {
            "subs=0"
        },
        if spec.download_artwork {
            "art=1"
        } else {
            "art=0"
        },
    ] {
        h.update(part.as_bytes());
        h.update(b"|");
    }
    hex::encode(&h.finalize()[..16])
}

#[allow(clippy::too_many_arguments)]
fn build_youtube_postprocess_v2_jobs(
    catalog_item_id: &str,
    media_file_id: &str,
    dest_path: &Path,
    source_revision: &str,
    policy_rev: &str,
    need_probe: bool,
    artwork_payload: Option<Value>,
    now: DateTime<Utc>,
) -> Vec<PostprocessJobV2Row> {
    let mut jobs = Vec::new();
    if need_probe {
        let op = PostProcessJobKind::FeedMediainfoProbe.as_str();
        let dedup = Database::postprocess_dedup_key(source_revision, op, policy_rev);
        jobs.push(PostprocessJobV2Row {
            id: format!("yt:{media_file_id}:probe:{}", &dedup[..16]),
            module_id: "media_feeds".to_string(),
            catalog_item_id: Some(catalog_item_id.to_string()),
            media_file_id: Some(media_file_id.to_string()),
            job_kind: op.to_string(),
            status: "queued".to_string(),
            priority: 50,
            attempts: 0,
            max_attempts: 5,
            next_run_at: now,
            started_at: None,
            finished_at: None,
            lease_owner: None,
            lease_expires_at: None,
            last_error: None,
            inode_lock_checked: true,
            dry_run: false,
            detail_json: json!({
                "path": dest_path.to_string_lossy(),
                "source_revision": source_revision,
                "operation": op,
                "policy_or_recipe_revision": policy_rev,
                "dedup_key": dedup,
            }),
            result_json: json!({}),
            created_at: now,
            updated_at: now,
        });
    }
    if let Some(mut art_detail) = artwork_payload {
        let op = PostProcessJobKind::FeedArtworkFetch.as_str();
        let dedup = Database::postprocess_dedup_key(source_revision, op, policy_rev);
        if let Some(obj) = art_detail.as_object_mut() {
            obj.insert("source_revision".into(), json!(source_revision));
            obj.insert("operation".into(), json!(op));
            obj.insert("policy_or_recipe_revision".into(), json!(policy_rev));
            obj.insert("dedup_key".into(), json!(dedup));
        }
        jobs.push(PostprocessJobV2Row {
            id: format!("yt:{media_file_id}:art:{}", &dedup[..16]),
            module_id: "media_feeds".to_string(),
            catalog_item_id: Some(catalog_item_id.to_string()),
            media_file_id: Some(media_file_id.to_string()),
            job_kind: op.to_string(),
            status: "queued".to_string(),
            priority: 40,
            attempts: 0,
            max_attempts: 5,
            next_run_at: now,
            started_at: None,
            finished_at: None,
            lease_owner: None,
            lease_expires_at: None,
            last_error: None,
            inode_lock_checked: true,
            dry_run: false,
            detail_json: art_detail,
            result_json: json!({}),
            created_at: now,
            updated_at: now,
        });
    }
    jobs
}

/// Validate and normalize a Netscape HTTP Cookie File (`cookies.txt`) before Vault storage.
pub fn validate_and_sanitize_netscape_cookies(raw: &str) -> Result<String> {
    if raw.len() > MAX_COOKIES_BYTES {
        return Err(MonarrError::Config(format!(
            "cookies.txt exceeds max size ({} > {} bytes)",
            raw.len(),
            MAX_COOKIES_BYTES
        )));
    }
    if raw.contains('\0') {
        return Err(MonarrError::Policy(
            "cookies.txt contains invalid null bytes".into(),
        ));
    }
    let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
    let mut out_lines = vec!["# Netscape HTTP Cookie File".to_string()];
    let mut valid_entries = 0usize;

    for (idx, line) in normalized.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with("#HttpOnly_") {
            // Standard Netscape HttpOnly prefix on a cookie line
            let rest = trimmed.trim_start_matches("#HttpOnly_");
            let cols: Vec<&str> = rest.split('\t').collect();
            if cols.len() != 7 {
                return Err(MonarrError::Config(format!(
                    "cookies.txt line {}: expected 7 tab-separated columns",
                    idx + 1
                )));
            }
            validate_cookie_columns(&cols, idx + 1)?;
            out_lines.push(trimmed.to_string());
            valid_entries += 1;
            continue;
        }
        if trimmed.starts_with('#') {
            continue;
        }
        let cols: Vec<&str> = line.split('\t').collect();
        if cols.len() != 7 {
            return Err(MonarrError::Config(format!(
                "cookies.txt line {}: expected 7 tab-separated columns",
                idx + 1
            )));
        }
        validate_cookie_columns(&cols, idx + 1)?;
        out_lines.push(cols.join("\t"));
        valid_entries += 1;
    }

    if valid_entries == 0 {
        return Err(MonarrError::Config(
            "cookies.txt contains zero valid Netscape cookie rows".into(),
        ));
    }
    out_lines.push(String::new());
    Ok(out_lines.join("\n"))
}

fn validate_cookie_columns(cols: &[&str], line_no: usize) -> Result<()> {
    let domain = cols[0].trim();
    let flag = cols[1].trim();
    let path = cols[2].trim();
    let secure = cols[3].trim();
    let expiry = cols[4].trim();
    let name = cols[5].trim();
    if domain.is_empty() || domain.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(MonarrError::Config(format!(
            "cookies.txt line {line_no}: invalid domain"
        )));
    }
    if flag != "TRUE" && flag != "FALSE" {
        return Err(MonarrError::Config(format!(
            "cookies.txt line {line_no}: domain flag must be TRUE or FALSE"
        )));
    }
    if !path.starts_with('/') {
        return Err(MonarrError::Config(format!(
            "cookies.txt line {line_no}: cookie path must start with '/'"
        )));
    }
    if secure != "TRUE" && secure != "FALSE" {
        return Err(MonarrError::Config(format!(
            "cookies.txt line {line_no}: secure flag must be TRUE or FALSE"
        )));
    }
    if expiry.parse::<u64>().is_err() {
        return Err(MonarrError::Config(format!(
            "cookies.txt line {line_no}: expiration must be a unix timestamp"
        )));
    }
    if name.is_empty() || name.chars().any(|c| c.is_control()) {
        return Err(MonarrError::Config(format!(
            "cookies.txt line {line_no}: invalid cookie name"
        )));
    }
    if cols[6].chars().any(|c| c.is_control()) {
        return Err(MonarrError::Config(format!(
            "cookies.txt line {line_no}: cookie value contains control characters"
        )));
    }
    Ok(())
}

async fn find_staged_media_file(staging_dir: &Path) -> Result<Option<PathBuf>> {
    let mut rd = tokio::fs::read_dir(staging_dir)
        .await
        .map_err(|e| MonarrError::Storage(format!("failed reading staging dir: {e}")))?;
    let mut best: Option<(u64, PathBuf)> = None;
    while let Some(entry) = rd
        .next_entry()
        .await
        .map_err(|e| MonarrError::Storage(e.to_string()))?
    {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if matches!(
            ext.as_str(),
            "part"
                | "ytdl"
                | "webp"
                | "jpg"
                | "jpeg"
                | "png"
                | "vtt"
                | "srt"
                | "ass"
                | "json"
                | "nfo"
                | "txt"
        ) {
            continue;
        }
        let size = entry.metadata().await.map(|m| m.len()).unwrap_or(0);
        if best.as_ref().is_none_or(|(b_sz, _)| size > *b_sz) {
            best = Some((size, path));
        }
    }
    Ok(best.map(|(_, p)| p))
}

fn is_valid_playlist_id(s: &str) -> bool {
    (s.starts_with("PL") || s.starts_with("UU") || s.starts_with("OLAK5uy_"))
        && s.len() >= 12
        && s.len() <= 64
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

pub fn extract_playlist_id(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if is_valid_playlist_id(trimmed) {
        return Some(trimmed.to_string());
    }
    let parsed = url::Url::parse(trimmed).ok()?;
    for (k, v) in parsed.query_pairs() {
        if k == "list" && is_valid_playlist_id(&v) {
            return Some(v.into_owned());
        }
    }
    None
}

fn extract_channel_id_from_url(raw: &str) -> Option<String> {
    let parsed = url::Url::parse(raw).ok()?;
    let mut segs = parsed.path_segments()?;
    while let Some(seg) = segs.next() {
        if seg == "channel" {
            if let Some(cid) = segs.next() {
                if is_valid_channel_id(cid) {
                    return Some(cid.to_string());
                }
            }
        }
    }
    None
}

fn extract_handle_from_url(raw: &str) -> Option<String> {
    let parsed = url::Url::parse(raw).ok()?;
    let seg = parsed.path_segments()?.next()?;
    if seg.starts_with('@') && seg.len() > 1 {
        Some(seg.to_string())
    } else {
        None
    }
}

fn extract_channel_from_html(html: &str, handle: Option<String>) -> Option<ResolvedChannel> {
    let re =
        Regex::new(r#"(?:"channelId"|"externalId"|channel_id=)\s*:?\s*"?(UC[A-Za-z0-9_-]{22})"#)
            .ok()?;
    let cid = re
        .captures(html)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_string())?;
    let title = Regex::new(r#"<meta\s+property="og:title"\s+content="([^"]+)""#)
        .ok()
        .and_then(|r| r.captures(html))
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_string())
        .unwrap_or_else(|| cid.clone());
    let thumbnail_url = Regex::new(r#"<meta\s+property="og:image"\s+content="([^"]+)""#)
        .ok()
        .and_then(|r| r.captures(html))
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_string());
    let fanart_url =
        Regex::new(r#""banner"\s*:\s*\{\s*"thumbnails"\s*:\s*\[\s*\{\s*"url"\s*:\s*"([^"]+)""#)
            .ok()
            .and_then(|r| r.captures(html))
            .and_then(|c| c.get(1))
            .map(|m| m.as_str().to_string());
    Some(ResolvedChannel {
        channel_url: format!("https://www.youtube.com/channel/{cid}"),
        channel_id: cid,
        title,
        handle,
        thumbnail_url,
        fanart_url,
        playlist_id: None,
    })
}

fn is_valid_youtube_video_id(id: &str) -> bool {
    id.len() == 11
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub fn derive_video_id_from_url(raw: &str) -> (String, String) {
    if let Ok(parsed) = url::Url::parse(raw) {
        let host = parsed
            .host_str()
            .unwrap_or("")
            .trim_end_matches('.')
            .to_ascii_lowercase();
        let is_youtube_host = matches!(
            host.as_str(),
            "youtube.com" | "www.youtube.com" | "m.youtube.com" | "music.youtube.com" | "youtu.be"
        );
        if is_youtube_host {
            if host == "youtu.be" {
                if let Some(seg) = parsed.path_segments().and_then(|mut s| s.next()) {
                    if is_valid_youtube_video_id(seg) {
                        return (seg.to_string(), "youtube".to_string());
                    }
                }
            }
            for (k, v) in parsed.query_pairs() {
                if k == "v" && is_valid_youtube_video_id(&v) {
                    return (v.into_owned(), "youtube".to_string());
                }
            }
            if let Some(mut segs) = parsed.path_segments() {
                if let Some(first) = segs.next() {
                    if matches!(first, "shorts" | "live" | "embed") {
                        if let Some(vid) = segs.next() {
                            if is_valid_youtube_video_id(vid) {
                                return (vid.to_string(), "youtube".to_string());
                            }
                        }
                    }
                }
            }
        }
    }
    let digest = Sha256::digest(raw.as_bytes());
    let hex_str: String = digest.iter().take(8).map(|b| format!("{b:02x}")).collect();
    (format!("ytdlp-{hex_str}"), "yt-dlp".to_string())
}

fn truncate_str(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        s.chars().take(max_chars).collect()
    }
}

pub mod presets {
    use super::*;

    const MAX_YAML_BYTES: usize = 1024 * 1024;
    const MAX_YAML_DEPTH: usize = 16;

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct ResolvedDownloadSpec {
        pub preset_id: Option<String>,
        pub output_root: PathBuf,
        pub folder_template: String,
        pub season_folder_template: String,
        pub filename_template: String,
        pub episode_numbering_mode: String,
        pub quality: String,
        pub video_codec: String,
        pub audio_format: String,
        pub container: String,
        pub custom_format_selector: Option<String>,
        pub embed_subtitles: bool,
        pub write_sidecar_subtitles: bool,
        pub subtitle_languages: Vec<String>,
        pub embed_thumbnail: bool,
        pub embed_chapters: bool,
        pub write_nfo: bool,
        pub download_artwork: bool,
        pub sponsorblock_mode: String,
        pub sponsorblock_categories: Vec<String>,
        pub skip_shorts: bool,
        pub min_duration_secs: Option<u32>,
        pub max_duration_secs: Option<u32>,
        pub retention_days: Option<u32>,
        pub max_videos_keep: Option<u32>,
        pub plex_section_key: Option<String>,
        pub extra_yt_dlp_args: Vec<String>,
        pub download_after: Option<DateTime<Utc>>,
        #[serde(skip)]
        pub explicit_container: bool,
        #[serde(skip)]
        pub explicit_embed_subtitles: bool,
    }

    impl ResolvedDownloadSpec {
        pub fn resolve(
            cfg: &FeedsDomainConfig,
            preset_chain_root_to_leaf: &[YouTubePresetRow],
            channel: Option<&YouTubeChannelRow>,
        ) -> Self {
            let mut spec = Self {
                preset_id: None,
                output_root: cfg.root_path.clone(),
                folder_template: "{channel}".to_string(),
                season_folder_template: "Season {year}".to_string(),
                filename_template:
                    "{channel} - S{year}E{month_padded}{day_padded} - {file_title} [{uid}]"
                        .to_string(),
                episode_numbering_mode: "date_mmdd".to_string(),
                quality: cfg.default_quality.clone(),
                video_codec: cfg.default_video_codec.clone(),
                audio_format: cfg.default_audio_format.clone(),
                container: cfg.container_format.clone(),
                custom_format_selector: None,
                embed_subtitles: cfg.embed_subtitles,
                write_sidecar_subtitles: false,
                subtitle_languages: cfg.subtitle_languages.clone(),
                embed_thumbnail: cfg.embed_thumbnail,
                embed_chapters: cfg.embed_chapters,
                write_nfo: cfg.write_nfo,
                download_artwork: cfg.download_artwork_default,
                sponsorblock_mode: cfg.sponsorblock_mode.clone(),
                sponsorblock_categories: cfg.sponsorblock_categories.clone(),
                skip_shorts: cfg.skip_shorts_default,
                min_duration_secs: cfg.min_duration_secs_default,
                max_duration_secs: None,
                retention_days: (cfg.retention_days > 0).then_some(cfg.retention_days),
                max_videos_keep: None,
                plex_section_key: None,
                extra_yt_dlp_args: Vec::new(),
                download_after: None,
                explicit_container: false,
                explicit_embed_subtitles: false,
            };

            for p in preset_chain_root_to_leaf {
                spec.preset_id = Some(p.id.clone());
                if let Some(ref v) = p.output_root {
                    if !v.trim().is_empty() {
                        spec.output_root = PathBuf::from(v.trim());
                    }
                }
                if let Some(ref v) = p.folder_template {
                    spec.folder_template = v.clone();
                }
                if let Some(ref v) = p.season_folder_template {
                    spec.season_folder_template = v.clone();
                }
                if let Some(ref v) = p.filename_template {
                    spec.filename_template = v.clone();
                }
                if let Some(ref v) = p.episode_numbering_mode {
                    spec.episode_numbering_mode = v.clone();
                }
                if let Some(ref v) = p.quality {
                    spec.quality = v.clone();
                }
                if let Some(ref v) = p.video_codec {
                    spec.video_codec = v.clone();
                }
                if let Some(ref v) = p.audio_format {
                    spec.audio_format = v.clone();
                }
                if let Some(ref v) = p.container {
                    if !v.trim().is_empty() {
                        spec.container = v.clone();
                        spec.explicit_container = true;
                    }
                }
                if let Some(ref v) = p.custom_format_selector {
                    if !v.trim().is_empty() {
                        spec.custom_format_selector = Some(v.clone());
                    }
                }
                if let Some(v) = p.embed_subtitles {
                    spec.embed_subtitles = v;
                    spec.explicit_embed_subtitles = true;
                }
                if let Some(v) = p.write_sidecar_subtitles {
                    spec.write_sidecar_subtitles = v;
                }
                if let Some(ref v) = p.subtitle_languages {
                    spec.subtitle_languages = v.clone();
                }
                if let Some(v) = p.embed_thumbnail {
                    spec.embed_thumbnail = v;
                }
                if let Some(v) = p.embed_chapters {
                    spec.embed_chapters = v;
                }
                if let Some(v) = p.write_nfo {
                    spec.write_nfo = v;
                }
                if let Some(v) = p.download_artwork {
                    spec.download_artwork = v;
                }
                if let Some(ref v) = p.sponsorblock_mode {
                    spec.sponsorblock_mode = v.clone();
                }
                if let Some(ref v) = p.sponsorblock_categories {
                    spec.sponsorblock_categories = v.clone();
                }
                if let Some(v) = p.skip_shorts {
                    spec.skip_shorts = v;
                }
                if let Some(v) = p.min_duration_secs {
                    spec.min_duration_secs = Some(v);
                }
                if let Some(v) = p.max_duration_secs {
                    spec.max_duration_secs = Some(v);
                }
                if let Some(v) = p.retention_days {
                    spec.retention_days = Some(v);
                }
                if let Some(v) = p.max_videos_keep {
                    spec.max_videos_keep = Some(v);
                }
                if let Some(ref v) = p.plex_section_key {
                    spec.plex_section_key = Some(v.clone());
                }
                if !p.extra_yt_dlp_args.is_empty() {
                    spec.extra_yt_dlp_args = p.extra_yt_dlp_args.clone();
                }
            }

            if let Some(ch) = channel {
                if let Some(ref v) = ch.root_path_override {
                    if !v.trim().is_empty() {
                        spec.output_root = PathBuf::from(v.trim());
                    }
                }
                if let Some(ref v) = ch.folder_template_override {
                    spec.folder_template = v.clone();
                }
                if let Some(ref v) = ch.season_folder_template_override {
                    spec.season_folder_template = v.clone();
                }
                if let Some(ref v) = ch.filename_template_override {
                    spec.filename_template = v.clone();
                }
                if let Some(ref v) = ch.episode_numbering_mode {
                    spec.episode_numbering_mode = v.clone();
                }
                if let Some(ref v) = ch.quality_override {
                    spec.quality = v.clone();
                }
                if let Some(ref v) = ch.video_codec_override {
                    spec.video_codec = v.clone();
                }
                if let Some(ref v) = ch.audio_format_override {
                    spec.audio_format = v.clone();
                }
                if let Some(ref v) = ch.container_override {
                    if !v.trim().is_empty() {
                        spec.container = v.clone();
                        spec.explicit_container = true;
                    }
                }
                if let Some(ref v) = ch.custom_format_selector {
                    if !v.trim().is_empty() {
                        spec.custom_format_selector = Some(v.clone());
                    }
                }
                if let Some(v) = ch.skip_shorts {
                    spec.skip_shorts = v;
                }
                if let Some(v) = ch.min_duration_secs {
                    spec.min_duration_secs = Some(v);
                }
                if let Some(v) = ch.max_duration_secs {
                    spec.max_duration_secs = Some(v);
                }
                if let Some(v) = ch.retention_days {
                    spec.retention_days = Some(v);
                }
                if let Some(v) = ch.max_videos_keep {
                    spec.max_videos_keep = Some(v);
                }
                if let Some(v) = ch.download_artwork {
                    spec.download_artwork = v;
                }
                if let Some(ref v) = ch.plex_section_key {
                    spec.plex_section_key = Some(v.clone());
                }
                spec.download_after = ch.download_after;
            }

            spec
        }
    }

    pub fn builtin_preset_row(id: &str) -> Option<YouTubePresetRow> {
        let now = Utc::now();
        match id {
            "preset-plex-tv-date" => Some(YouTubePresetRow {
                id: "preset-plex-tv-date".into(),
                name: "Plex TV Show (By Date)".into(),
                parent_preset_id: None,
                description: Some("Default Plex TV Show layout grouped by Season YYYY".into()),
                output_root: None,
                folder_template: Some("{channel}".into()),
                season_folder_template: Some("Season {year}".into()),
                filename_template: Some(
                    "{channel} - S{year}E{month_padded}{day_padded} - {file_title} [{uid}]".into(),
                ),
                episode_numbering_mode: Some("date_mmdd".into()),
                quality: Some("1080p".into()),
                video_codec: Some("any".into()),
                audio_format: Some("m4a".into()),
                container: Some("mkv".into()),
                custom_format_selector: None,
                embed_subtitles: Some(true),
                write_sidecar_subtitles: Some(false),
                subtitle_languages: Some(vec!["en".into()]),
                embed_thumbnail: Some(true),
                embed_chapters: Some(true),
                write_nfo: Some(true),
                download_artwork: Some(true),
                sponsorblock_mode: Some("mark".into()),
                sponsorblock_categories: Some(vec!["sponsor".into()]),
                skip_shorts: Some(true),
                min_duration_secs: Some(65),
                max_duration_secs: None,
                retention_days: None,
                max_videos_keep: None,
                plex_section_key: None,
                extra_yt_dlp_args: Vec::new(),
                created_at: now,
                updated_at: now,
            }),
            "preset-kids-tv-720p-h264" => Some(YouTubePresetRow {
                id: "preset-kids-tv-720p-h264".into(),
                name: "Direct Play TV 720p (H.264/MP4)".into(),
                parent_preset_id: Some("preset-plex-tv-date".into()),
                description: Some("720p AVC1/H.264 + M4A merged to MP4".into()),
                output_root: None,
                folder_template: Some("{channel}".into()),
                season_folder_template: Some("Season {season}".into()),
                filename_template: Some(
                    "s{season_padded}.e{episode_padded} - {file_title} [{uid}]".into(),
                ),
                episode_numbering_mode: Some("date_mmdd".into()),
                quality: Some("720p".into()),
                video_codec: Some("avc1".into()),
                audio_format: Some("m4a".into()),
                container: Some("mp4".into()),
                custom_format_selector: None,
                embed_subtitles: Some(true),
                write_sidecar_subtitles: Some(false),
                subtitle_languages: Some(vec!["en".into()]),
                embed_thumbnail: Some(true),
                embed_chapters: Some(true),
                write_nfo: Some(true),
                download_artwork: Some(true),
                sponsorblock_mode: Some("off".into()),
                sponsorblock_categories: Some(Vec::new()),
                skip_shorts: Some(true),
                min_duration_secs: Some(60),
                max_duration_secs: None,
                retention_days: None,
                max_videos_keep: None,
                plex_section_key: None,
                extra_yt_dlp_args: Vec::new(),
                created_at: now,
                updated_at: now,
            }),
            "preset-audio-podcast" => Some(YouTubePresetRow {
                id: "preset-audio-podcast".into(),
                name: "Audio Archive (M4A/Opus)".into(),
                parent_preset_id: None,
                description: Some("Audio-only extraction in M4A with cover art".into()),
                output_root: None,
                folder_template: Some("{channel}".into()),
                season_folder_template: Some(String::new()),
                filename_template: Some(
                    "{year}-{month_padded}-{day_padded} - {file_title} [{uid}]".into(),
                ),
                episode_numbering_mode: Some("date_mmdd".into()),
                quality: Some("audio".into()),
                video_codec: Some("any".into()),
                audio_format: Some("m4a".into()),
                container: Some("mp4".into()),
                custom_format_selector: None,
                embed_subtitles: Some(false),
                write_sidecar_subtitles: Some(false),
                subtitle_languages: Some(Vec::new()),
                embed_thumbnail: Some(true),
                embed_chapters: Some(true),
                write_nfo: Some(false),
                download_artwork: Some(true),
                sponsorblock_mode: Some("remove".into()),
                sponsorblock_categories: Some(vec!["sponsor".into()]),
                skip_shorts: Some(false),
                min_duration_secs: None,
                max_duration_secs: None,
                retention_days: None,
                max_videos_keep: None,
                plex_section_key: None,
                extra_yt_dlp_args: Vec::new(),
                created_at: now,
                updated_at: now,
            }),
            _ => None,
        }
    }

    pub fn builtin_preset_chain(id: &str) -> Vec<YouTubePresetRow> {
        let mut chain = Vec::new();
        let mut seen = HashSet::new();
        let mut cur = Some(id.to_string());
        while let Some(pid) = cur {
            if chain.len() >= 8 || !seen.insert(pid.clone()) {
                break;
            }
            let Some(row) = builtin_preset_row(&pid) else {
                break;
            };
            cur = row.parent_preset_id.clone();
            chain.push(row);
        }
        chain.reverse();
        chain
    }

    pub fn parse_yaml_bounded(yaml: &str) -> Result<serde_yaml_ng::Value> {
        if yaml.len() > MAX_YAML_BYTES {
            return Err(MonarrError::Config(format!(
                "YAML input exceeds max size ({} > {} bytes)",
                yaml.len(),
                MAX_YAML_BYTES
            )));
        }
        let val: serde_yaml_ng::Value = serde_yaml_ng::from_str(yaml)
            .map_err(|e| MonarrError::Parse(format!("invalid YAML: {e}")))?;
        check_yaml_depth(&val, 0)?;
        Ok(val)
    }

    fn check_yaml_depth(val: &serde_yaml_ng::Value, depth: usize) -> Result<()> {
        if depth > MAX_YAML_DEPTH {
            return Err(MonarrError::Policy(format!(
                "YAML nesting depth exceeds limit ({MAX_YAML_DEPTH})"
            )));
        }
        match val {
            serde_yaml_ng::Value::Sequence(seq) => {
                for item in seq {
                    check_yaml_depth(item, depth + 1)?;
                }
            }
            serde_yaml_ng::Value::Mapping(map) => {
                for (_, v) in map {
                    check_yaml_depth(v, depth + 1)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Parse user YAML presets (supports either a single preset mapping, a YAML sequence,
    /// or a `{ presets: { ... } }` mapping).
    pub fn parse_yaml_presets(yaml: &str) -> Result<Vec<YouTubePresetInput>> {
        let val = parse_yaml_bounded(yaml)?;
        if let Some(seq) = val.as_sequence() {
            let mut out = Vec::with_capacity(seq.len());
            for item in seq {
                let p: YouTubePresetInput = serde_yaml_ng::from_value(item.clone())
                    .map_err(|e| MonarrError::Parse(format!("invalid preset YAML item: {e}")))?;
                out.push(p);
            }
            return Ok(out);
        }
        if let Some(map) = val.as_mapping() {
            let key = serde_yaml_ng::Value::String("presets".into());
            if let Some(presets_val) = map.get(&key) {
                if let Some(pmap) = presets_val.as_mapping() {
                    let mut out = Vec::with_capacity(pmap.len());
                    for (k, v) in pmap {
                        let name = k.as_str().unwrap_or("preset").to_string();
                        let mut p: YouTubePresetInput = serde_yaml_ng::from_value(v.clone())
                            .map_err(|e| {
                                MonarrError::Parse(format!("invalid preset '{name}': {e}"))
                            })?;
                        if p.name.trim().is_empty() {
                            p.name = name.clone();
                        }
                        if p.id.trim().is_empty() {
                            p.id = slugify_preset_id(&p.name);
                        }
                        out.push(p);
                    }
                    return Ok(out);
                }
            }
            let single: YouTubePresetInput = serde_yaml_ng::from_value(val)
                .map_err(|e| MonarrError::Parse(format!("invalid preset YAML: {e}")))?;
            return Ok(vec![single]);
        }
        Err(MonarrError::Parse(
            "expected YAML preset object, sequence, or presets map".into(),
        ))
    }

    pub fn slugify_preset_id(name: &str) -> String {
        let mut slug = String::from("preset-");
        let mut prev_dash = false;
        for ch in name.trim().to_ascii_lowercase().chars() {
            if ch.is_ascii_alphanumeric() {
                slug.push(ch);
                prev_dash = false;
            } else if !prev_dash {
                slug.push('-');
                prev_dash = true;
            }
        }
        slug.trim_matches('-').to_string()
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct TemplateContext {
        pub subscription_name: String,
        pub uploader: String,
        pub title: String,
        pub uid: String,
        pub ext: String,
        pub published_at: DateTime<Utc>,
        pub season: i32,
        pub episode: i32,
        pub episode_numbering_mode: String,
        pub playlist_index: Option<i32>,
        pub playlist_title: Option<String>,
    }

    impl TemplateContext {
        pub fn evaluate_variables(&self) -> HashMap<String, String> {
            let mut vars = HashMap::new();
            let sub_clean = sanitize_path_segment(&self.subscription_name);
            let uploader_clean = sanitize_path_segment(&self.uploader);
            let title_clean = truncate_str(&sanitize_path_segment(&self.title), 120);
            let uid_clean = sanitize_path_segment(&self.uid);
            let ext_clean = self.ext.trim().trim_start_matches('.').to_ascii_lowercase();

            let year = self.published_at.year();
            let month = self.published_at.month();
            let day = self.published_at.day();
            let season_str = self.season.to_string();
            let season_padded = if self.season >= 1000 {
                format!("{:04}", self.season)
            } else {
                format!("{:02}", self.season.max(0))
            };
            let ep_str = self.episode.to_string();
            let ep_padded = if self.episode_numbering_mode == "date_mmdd" {
                format!("{:04}", self.episode.max(0))
            } else {
                format!("{:02}", self.episode.max(0))
            };
            let pl_idx = self.playlist_index.unwrap_or(1).max(1);

            vars.insert("subscription_name".into(), sub_clean.clone());
            vars.insert("channel".into(), sub_clean.clone());
            vars.insert("channel_sanitized".into(), sub_clean.clone());
            vars.insert("tv_show_name".into(), sub_clean);
            vars.insert("uploader".into(), uploader_clean);
            vars.insert("upload_year".into(), format!("{year:04}"));
            vars.insert("year".into(), format!("{year:04}"));
            vars.insert("upload_month".into(), month.to_string());
            vars.insert("month".into(), month.to_string());
            vars.insert("upload_month_padded".into(), format!("{month:02}"));
            vars.insert("month_padded".into(), format!("{month:02}"));
            vars.insert("upload_day".into(), day.to_string());
            vars.insert("day".into(), day.to_string());
            vars.insert("upload_day_padded".into(), format!("{day:02}"));
            vars.insert("day_padded".into(), format!("{day:02}"));
            vars.insert(
                "upload_date_standardized".into(),
                format!("{year:04}-{month:02}-{day:02}"),
            );
            vars.insert("season".into(), season_str.clone());
            vars.insert("season_number".into(), season_str);
            vars.insert("season_padded".into(), season_padded.clone());
            vars.insert("season_number_padded".into(), season_padded);
            vars.insert("episode".into(), ep_str.clone());
            vars.insert("episode_number".into(), ep_str);
            vars.insert("episode_padded".into(), ep_padded.clone());
            vars.insert("episode_number_padded".into(), ep_padded);
            vars.insert("title".into(), title_clean.clone());
            vars.insert("sanitized_title".into(), title_clean.clone());
            vars.insert("file_title".into(), title_clean);
            vars.insert("uid".into(), uid_clean.clone());
            vars.insert("video_id".into(), uid_clean);
            vars.insert("ext".into(), ext_clean);
            vars.insert("playlist_index".into(), pl_idx.to_string());
            vars.insert("playlist_index_padded".into(), format!("{pl_idx:02}"));
            vars.insert(
                "playlist_title".into(),
                sanitize_path_segment(self.playlist_title.as_deref().unwrap_or("")),
            );
            vars
        }
    }

    pub fn validate_template_string(tpl: &str) -> Result<()> {
        if tpl.contains('\0') || tpl.chars().any(|c| c.is_control()) {
            return Err(MonarrError::Policy(
                "template contains invalid control or null characters".into(),
            ));
        }
        if tpl.trim_start().starts_with('/') || tpl.trim_start().starts_with('\\') {
            return Err(MonarrError::Policy(
                "template cannot start with an absolute path separator".into(),
            ));
        }
        if tpl.contains("..") {
            return Err(MonarrError::Policy(
                "template cannot contain '..' path traversal".into(),
            ));
        }
        Ok(())
    }

    pub fn render_template_string(
        template: &str,
        vars: &HashMap<String, String>,
    ) -> Result<String> {
        validate_template_string(template)?;
        let mut out = template.to_string();
        for (k, v) in vars {
            let needle = format!("{{{k}}}");
            if out.contains(&needle) {
                let safe_v = v.replace("..", "_").replace(['/', '\\', '\0'], "_");
                out = out.replace(&needle, &safe_v);
            }
        }
        Ok(out)
    }

    pub fn render_output_path(
        spec: &ResolvedDownloadSpec,
        ctx: &TemplateContext,
    ) -> Result<PathBuf> {
        validate_template_string(&spec.folder_template)?;
        validate_template_string(&spec.season_folder_template)?;
        validate_template_string(&spec.filename_template)?;

        let vars = ctx.evaluate_variables();
        let folder = render_template_string(&spec.folder_template, &vars)?;
        let season_folder = if spec.season_folder_template.trim().is_empty() {
            String::new()
        } else {
            render_template_string(&spec.season_folder_template, &vars)?
        };
        let filename_stem = render_template_string(&spec.filename_template, &vars)?;

        let mut path = spec.output_root.clone();
        if !folder.trim().is_empty() {
            path.push(sanitize_path_segment(&folder));
        }
        if !season_folder.trim().is_empty() {
            path.push(sanitize_path_segment(&season_folder));
        }
        let clean_ext = ctx.ext.trim().trim_start_matches('.');
        let clean_stem = sanitize_path_segment(&filename_stem);
        let full_filename = if clean_ext.is_empty() {
            clean_stem
        } else {
            format!("{clean_stem}.{clean_ext}")
        };
        path.push(full_filename);

        if path.components().any(|c| matches!(c, Component::ParentDir)) {
            return Err(MonarrError::Policy(
                "rendered output path contains parent traversal".into(),
            ));
        }
        if !path.starts_with(&spec.output_root) {
            return Err(MonarrError::Policy(
                "rendered output path escaped configured output_root".into(),
            ));
        }
        Ok(path)
    }

    fn canonicalize_dir_or_missing_descendant(path: &Path) -> Result<PathBuf> {
        if path.as_os_str().is_empty() {
            return Err(MonarrError::Policy("invalid output_root".into()));
        }
        let mut cur = PathBuf::new();
        for comp in path.components() {
            match comp {
                Component::CurDir => {}
                Component::ParentDir => {
                    cur.pop();
                }
                other => cur.push(other.as_os_str()),
            }
        }
        if cur.as_os_str().is_empty() {
            cur.push(".");
        }

        let mut missing_suffix: Vec<std::ffi::OsString> = Vec::new();
        loop {
            match std::fs::symlink_metadata(&cur) {
                Ok(_) => break,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    let Some(name) = cur.file_name().map(|n| n.to_os_string()) else {
                        return Err(MonarrError::Policy(format!(
                            "output_root '{}' has no existing ancestor",
                            path.display()
                        )));
                    };
                    missing_suffix.push(name);
                    if !cur.pop() || cur.as_os_str().is_empty() {
                        cur = PathBuf::from(".");
                        if std::fs::symlink_metadata(&cur).is_err() {
                            return Err(MonarrError::Policy(format!(
                                "output_root '{}' has no existing ancestor",
                                path.display()
                            )));
                        }
                        break;
                    }
                }
                Err(err) => {
                    return Err(MonarrError::Policy(format!(
                        "output_root '{}' could not be inspected: {err}",
                        path.display()
                    )));
                }
            }
        }

        let mut canonical = std::fs::canonicalize(&cur).map_err(|err| {
            MonarrError::Policy(format!(
                "output_root '{}' has invalid or dangling ancestor '{}': {err}",
                path.display(),
                cur.display()
            ))
        })?;
        if !canonical.is_dir() {
            return Err(MonarrError::Policy(format!(
                "output_root '{}' ancestor '{}' is not a directory",
                path.display(),
                cur.display()
            )));
        }
        for comp in missing_suffix.into_iter().rev() {
            canonical.push(comp);
        }
        Ok(canonical)
    }

    pub fn validate_output_root(
        cfg: &FeedsDomainConfig,
        root: &Path,
        extra_allowed: &[PathBuf],
    ) -> Result<PathBuf> {
        let raw_s = root.to_string_lossy();
        if raw_s.trim().is_empty() || raw_s.contains('\0') {
            return Err(MonarrError::Policy("invalid output_root".into()));
        }
        if root.components().any(|c| matches!(c, Component::ParentDir)) {
            return Err(MonarrError::Policy(
                "output_root cannot contain '..' components".into(),
            ));
        }
        let mut allowed: Vec<PathBuf> = if !cfg.allowed_output_roots.is_empty() {
            cfg.allowed_output_roots.clone()
        } else {
            let mut defaults = vec![cfg.root_path.clone()];
            defaults.extend(extra_allowed.iter().cloned());
            defaults
        };
        if !allowed.iter().any(|p| p == &cfg.root_path) {
            allowed.push(cfg.root_path.clone());
        }
        let norm_target = canonicalize_dir_or_missing_descendant(root)?;
        for base in &allowed {
            if base.as_os_str().is_empty() {
                continue;
            }
            if let Ok(norm_base) = canonicalize_dir_or_missing_descendant(base) {
                if norm_target == norm_base || norm_target.starts_with(&norm_base) {
                    return Ok(root.to_path_buf());
                }
            }
        }
        Err(MonarrError::Policy(format!(
            "output_root '{}' is outside allowed_output_roots",
            root.display()
        )))
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct ArtworkSidecarPaths {
        pub poster: PathBuf,
        pub fanart: PathBuf,
        pub episode_thumb: PathBuf,
    }

    pub fn plan_artwork_paths(channel_dir: &Path, episode_dest_path: &Path) -> ArtworkSidecarPaths {
        let ep_parent = episode_dest_path.parent().unwrap_or(channel_dir);
        let ep_stem = episode_dest_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("episode");
        ArtworkSidecarPaths {
            poster: channel_dir.join("poster.jpg"),
            fanart: channel_dir.join("fanart.jpg"),
            episode_thumb: ep_parent.join(format!("{ep_stem}-thumb.jpg")),
        }
    }

    pub fn render_tvshow_nfo_detailed(
        title: &str,
        channel_id: &str,
        plot: Option<&str>,
        include_artwork_tags: bool,
    ) -> String {
        let t = escape_xml(title);
        let cid = escape_xml(channel_id);
        let p = escape_xml(plot.unwrap_or("YouTube Channel"));
        let art = if include_artwork_tags {
            "  <thumb aspect=\"poster\">poster.jpg</thumb>\n  <fanart>\n    <thumb>fanart.jpg</thumb>\n  </fanart>\n"
        } else {
            ""
        };
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<tvshow>\n  <title>{t}</title>\n  <plot>{p}</plot>\n{art}  <uniqueid type=\"youtube\" default=\"true\">{cid}</uniqueid>\n</tvshow>\n"
        )
    }

    pub fn render_episode_nfo_detailed(
        title: &str,
        video_id: &str,
        published_at: Option<DateTime<Utc>>,
        season: i32,
        episode: i32,
        plot: Option<&str>,
        thumb_filename: Option<&str>,
    ) -> String {
        let t = escape_xml(title);
        let vid = escape_xml(video_id);
        let dt = published_at.unwrap_or_else(Utc::now);
        let aired = dt.format("%Y-%m-%d");
        let p = escape_xml(plot.unwrap_or(""));
        let thumb_tag = thumb_filename
            .map(|f| format!("  <thumb>{}</thumb>\n", escape_xml(f)))
            .unwrap_or_default();
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<episodedetails>\n  <title>{t}</title>\n  <season>{season}</season>\n  <episode>{episode}</episode>\n  <aired>{aired}</aired>\n  <plot>{p}</plot>\n{thumb_tag}  <uniqueid type=\"youtube\" default=\"true\">{vid}</uniqueid>\n</episodedetails>\n"
        )
    }

    pub fn validate_custom_format_selector(sel: &str) -> Result<()> {
        let trimmed = sel.trim();
        if trimmed.is_empty() {
            return Ok(());
        }
        if trimmed.len() > 256 {
            return Err(MonarrError::Policy(
                "custom_format_selector exceeds 256 characters".into(),
            ));
        }
        let re = Regex::new(r"^[A-Za-z0-9\[\]<>=+\-_/.,*^$!()? \t]+$").expect("valid format regex");
        // Admit '?' only inside a fully parsed optional numeric filter.
        if !re.is_match(trimmed)
            || (trimmed.contains('?')
                && youtube_native_extractor::FormatSelector::parse(trimmed).is_none())
        {
            return Err(MonarrError::Policy(
                "custom_format_selector contains disallowed characters".into(),
            ));
        }
        Ok(())
    }

    pub fn validate_extra_yt_dlp_args(args: &[String]) -> Result<()> {
        const FORBIDDEN_PREFIXES: &[&str] = &[
            "--exec",
            "--config-location",
            "--batch-file",
            "-a",
            "--paths",
            "-p",
            "-o",
            "--output",
            "--print",
            "--progress-template",
            "--cookies",
        ];
        const BOOLEAN_FLAGS: &[&str] = &[
            "--geo-bypass",
            "--force-ipv4",
            "--force-ipv6",
            "--ignore-errors",
            "--embed-metadata",
            "--add-metadata",
        ];
        const VALUE_FLAGS: &[&str] = &[
            "--retries",
            "--fragment-retries",
            "--sleep-interval",
            "--max-sleep-interval",
            "--limit-rate",
            "-r",
            "--concurrent-fragments",
            "-N",
            "--remux-video",
            "--recode-video",
            "--audio-quality",
            "--sponsorblock-api",
        ];
        fn check_token(raw: &str) -> Result<&str> {
            let trimmed = raw.trim();
            if trimmed.is_empty() || trimmed.contains('\0') || trimmed.chars().any(char::is_control)
            {
                return Err(MonarrError::Policy("invalid extra yt-dlp argument".into()));
            }
            Ok(trimmed)
        }
        let validate_option_value = |flag: &str, val: &str| -> Result<()> {
            if flag == "--sponsorblock-api" {
                validate_http_url_with_policy(val, IpScopePolicy::PublicOnly).map_err(|e| {
                    MonarrError::Policy(format!("disallowed --sponsorblock-api URL: {e}"))
                })?;
            }
            Ok(())
        };

        let mut i = 0usize;
        while i < args.len() {
            let trimmed = check_token(&args[i])?;
            if !trimmed.starts_with('-') {
                return Err(MonarrError::Policy(
                    "positional extra yt-dlp arguments are not allowed".into(),
                ));
            }
            if let Some((flag_raw, val_raw)) = trimmed.split_once('=') {
                let flag_name = flag_raw.trim();
                if FORBIDDEN_PREFIXES.contains(&flag_name) {
                    return Err(MonarrError::Policy(format!(
                        "forbidden yt-dlp flag '{flag_name}'"
                    )));
                }
                if BOOLEAN_FLAGS.contains(&flag_name) {
                    return Err(MonarrError::Policy(format!(
                        "extra yt-dlp flag '{flag_name}' does not accept a value"
                    )));
                }
                if !VALUE_FLAGS.contains(&flag_name) {
                    return Err(MonarrError::Policy(format!(
                        "extra yt-dlp flag '{flag_name}' is not in allowlist"
                    )));
                }
                let val = check_token(val_raw)?;
                validate_option_value(flag_name, val)?;
                i += 1;
                continue;
            }
            if FORBIDDEN_PREFIXES.contains(&trimmed) {
                return Err(MonarrError::Policy(format!(
                    "forbidden yt-dlp flag '{trimmed}'"
                )));
            }
            if BOOLEAN_FLAGS.contains(&trimmed) {
                i += 1;
                continue;
            }
            if VALUE_FLAGS.contains(&trimmed) {
                let next = args.get(i + 1).ok_or_else(|| {
                    MonarrError::Policy(format!("extra yt-dlp flag '{trimmed}' requires a value"))
                })?;
                let val = check_token(next)?;
                if val.starts_with('-') {
                    return Err(MonarrError::Policy(format!(
                        "extra yt-dlp flag '{trimmed}' requires a non-flag value"
                    )));
                }
                validate_option_value(trimmed, val)?;
                i += 2;
                continue;
            }
            return Err(MonarrError::Policy(format!(
                "extra yt-dlp flag '{trimmed}' is not in allowlist"
            )));
        }
        Ok(())
    }

    pub fn build_format_selector(spec: &ResolvedDownloadSpec) -> Result<String> {
        if let Some(ref custom) = spec.custom_format_selector {
            let trimmed = custom.trim();
            if !trimmed.is_empty() {
                validate_custom_format_selector(trimmed)?;
                return Ok(trimmed.to_string());
            }
        }
        let q_norm = spec.quality.trim().to_ascii_lowercase();
        if matches!(
            q_norm.as_str(),
            "audio" | "audio-only" | "mp3" | "m4a" | "opus" | "flac"
        ) {
            return Ok("bestaudio/best".to_string());
        }
        let vcodec_filter = match spec.video_codec.trim().to_ascii_lowercase().as_str() {
            "avc1" | "h264" => "[vcodec^=avc1]",
            "vp9" => "[vcodec^=vp09]",
            "av1" => "[vcodec^=av01]",
            "hevc" | "h265" => "[vcodec^=hev1]",
            _ => "",
        };
        let height_filter = match q_norm.as_str() {
            "best" => String::new(),
            "2160p" | "4k" => "[height<=2160]".to_string(),
            "1440p" => "[height<=1440]".to_string(),
            "720p" => "[height<=720]".to_string(),
            "480p" => "[height<=480]".to_string(),
            _ => "[height<=1080]".to_string(),
        };
        let container_norm = spec.container.trim().to_ascii_lowercase();
        if container_norm == "mp4" && !vcodec_filter.is_empty() {
            let audio_ext = match spec.audio_format.trim().to_ascii_lowercase().as_str() {
                "m4a" | "aac" => "[ext=m4a]",
                _ => "",
            };
            if height_filter.is_empty() {
                return Ok(format!(
                    "bestvideo{vcodec_filter}+bestaudio{audio_ext}/best[ext=mp4]/best"
                ));
            }
            return Ok(format!(
                "bestvideo{height_filter}{vcodec_filter}+bestaudio{audio_ext}/best{height_filter}[ext=mp4]/best"
            ));
        }
        if height_filter.is_empty() {
            Ok(format!("bestvideo{vcodec_filter}+bestaudio/best"))
        } else {
            Ok(format!(
                "bestvideo{height_filter}{vcodec_filter}+bestaudio/best{height_filter}"
            ))
        }
    }

    pub fn build_yt_dlp_args_from_spec(
        cfg: &FeedsDomainConfig,
        spec: &ResolvedDownloadSpec,
        output_template: &str,
        url: &str,
        cookies_path: Option<&Path>,
        is_playlist: bool,
        streaming_templates: bool,
    ) -> Result<Vec<String>> {
        build_yt_dlp_args_from_spec_with_policy(
            cfg,
            spec,
            output_template,
            url,
            cookies_path,
            is_playlist,
            streaming_templates,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn build_yt_dlp_args_from_spec_with_policy(
        cfg: &FeedsDomainConfig,
        spec: &ResolvedDownloadSpec,
        output_template: &str,
        url: &str,
        cookies_path: Option<&Path>,
        is_playlist: bool,
        streaming_templates: bool,
        allow_loopback: bool,
    ) -> Result<Vec<String>> {
        super::validate_http_url_with_loopback(url, allow_loopback)?;
        validate_extra_yt_dlp_args(&spec.extra_yt_dlp_args)?;

        let mut args = Vec::new();
        if !is_playlist {
            args.push("--no-playlist".to_string());
        }
        args.push("--no-warnings".to_string());
        args.push("--newline".to_string());
        if streaming_templates {
            args.push("--progress-template".to_string());
            args.push("download:MONARR_PROG|%(progress.status)s|%(progress.downloaded_bytes)s|%(progress.total_bytes)s|%(progress.total_bytes_estimate)s|%(progress.speed)s|%(progress.eta)s".to_string());
            args.push("--progress-template".to_string());
            args.push(
                "postprocess:MONARR_POST|%(progress.status)s|%(progress.postprocessor)s"
                    .to_string(),
            );
            args.push("--print".to_string());
            args.push("after_move:MONARR_META|%(.{title,id,duration,vcodec,acodec,width,height,fps,tbr,asr,audio_channels,language,upload_date,description})j".to_string());
        } else {
            args.push("--print-json".to_string());
        }
        args.push("-o".to_string());
        args.push(output_template.to_string());

        if !cfg.ffmpeg_bin.trim().is_empty() && cfg.ffmpeg_bin != "ffmpeg" {
            if let Some(parent) = Path::new(&cfg.ffmpeg_bin).parent() {
                if !parent.as_os_str().is_empty() {
                    args.push("--ffmpeg-location".to_string());
                    args.push(parent.to_string_lossy().to_string());
                }
            }
        }

        let format_sel = build_format_selector(spec)?;
        args.push("-f".to_string());
        args.push(format_sel);

        let q_norm = spec.quality.trim().to_ascii_lowercase();
        let is_audio = matches!(
            q_norm.as_str(),
            "audio" | "audio-only" | "mp3" | "m4a" | "opus" | "flac"
        );
        if is_audio {
            let audio_fmt = match spec.audio_format.trim().to_ascii_lowercase().as_str() {
                "opus" => "opus",
                "flac" => "flac",
                "mp3" => "mp3",
                "best" => "best",
                _ => "m4a",
            };
            args.push("-x".to_string());
            args.push("--audio-format".to_string());
            args.push(audio_fmt.to_string());
        } else {
            let merge_fmt = match spec.container.trim().to_ascii_lowercase().as_str() {
                "mp4" => "mp4",
                "webm" => "webm",
                _ => "mkv",
            };
            args.push("--merge-output-format".to_string());
            args.push(merge_fmt.to_string());
        }

        let mut match_parts = vec!["!is_live".to_string(), "!is_upcoming".to_string()];
        if let Some(min_s) = spec.min_duration_secs {
            match_parts.push(format!("duration >= {min_s}"));
        }
        if let Some(max_s) = spec.max_duration_secs {
            match_parts.push(format!("duration <= {max_s}"));
        }
        args.push("--match-filter".to_string());
        args.push(match_parts.join(" & "));

        if let Some(after) = spec.download_after {
            args.push("--dateafter".to_string());
            args.push(after.format("%Y%m%d").to_string());
        }

        if !is_audio {
            if spec.embed_subtitles {
                args.push("--write-subs".to_string());
                args.push("--write-auto-subs".to_string());
                args.push("--embed-subs".to_string());
                if !spec.subtitle_languages.is_empty() {
                    args.push("--sub-langs".to_string());
                    args.push(spec.subtitle_languages.join(","));
                }
            } else if spec.write_sidecar_subtitles {
                args.push("--write-subs".to_string());
                args.push("--write-auto-subs".to_string());
                args.push("--convert-subs".to_string());
                args.push("vtt".to_string());
                if !spec.subtitle_languages.is_empty() {
                    args.push("--sub-langs".to_string());
                    args.push(spec.subtitle_languages.join(","));
                }
            }
        }
        if spec.embed_thumbnail {
            args.push("--embed-thumbnail".to_string());
        }
        if spec.embed_chapters {
            args.push("--embed-chapters".to_string());
        }
        if !spec.sponsorblock_categories.is_empty() {
            let cats = spec.sponsorblock_categories.join(",");
            match spec.sponsorblock_mode.trim().to_ascii_lowercase().as_str() {
                "mark" => {
                    args.push("--sponsorblock-mark".to_string());
                    args.push(cats);
                }
                "remove" => {
                    args.push("--sponsorblock-remove".to_string());
                    args.push(cats);
                }
                _ => {}
            }
        }
        if let Some(cp) = cookies_path {
            if cp.exists() {
                args.push("--cookies".to_string());
                args.push(cp.to_string_lossy().to_string());
            }
        }
        for extra in &spec.extra_yt_dlp_args {
            args.push(extra.trim().to_string());
        }

        args.push("--".to_string());
        args.push(url.to_string());
        Ok(args)
    }

    pub fn build_ffmpeg_remux_args(
        input: &Path,
        output: &Path,
        container: &str,
        embed_subs: Option<&Path>,
    ) -> Vec<String> {
        let mut args = vec![
            "-y".to_string(),
            "-i".to_string(),
            input.to_string_lossy().to_string(),
        ];
        if let Some(sub_path) = embed_subs {
            args.push("-i".to_string());
            args.push(sub_path.to_string_lossy().to_string());
            args.push("-c:s".to_string());
            args.push(if container.eq_ignore_ascii_case("mp4") {
                "mov_text".to_string()
            } else {
                "srt".to_string()
            });
        }
        args.push("-c".to_string());
        args.push("copy".to_string());
        if container.eq_ignore_ascii_case("mp4") {
            args.push("-movflags".to_string());
            args.push("+faststart".to_string());
        }
        args.push(output.to_string_lossy().to_string());
        args
    }
}

pub mod ytdl_sub_import {
    use super::presets::*;
    use super::*;

    #[derive(Debug, Clone, Default, Deserialize)]
    #[serde(default)]
    pub struct YtdlSubImportRequest {
        pub config_yaml: String,
        pub subscriptions_yaml: String,
        pub archive_dir: Option<PathBuf>,
        pub scan_existing_root: Option<PathBuf>,
        pub dry_run: bool,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct ImportedChannelSpec {
        pub preset_name: String,
        pub resolved_preset_id: String,
        pub display_name: String,
        pub source_input: String,
        pub channel_id: String,
        pub is_playlist: bool,
        pub output_root: Option<String>,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct MatchedDiskFile {
        pub video_id: String,
        pub channel_folder: String,
        pub file_path: PathBuf,
        pub file_size_bytes: u64,
        pub season_number: Option<i32>,
        pub episode_number: Option<i32>,
    }

    #[derive(Debug, Clone, Default, Serialize, Deserialize)]
    pub struct DiskSeedScan {
        pub matched_files: Vec<MatchedDiskFile>,
        pub unresolved_files: Vec<PathBuf>,
    }

    #[derive(Debug, Clone, Default, Serialize, Deserialize)]
    pub struct ParsedYtdlSubBundle {
        pub presets: Vec<YouTubePresetInput>,
        pub channels: Vec<ImportedChannelSpec>,
        pub warnings: Vec<String>,
    }

    #[derive(Debug, Clone, Default, Serialize, Deserialize)]
    pub struct YtdlSubImportReport {
        pub dry_run: bool,
        pub applied: bool,
        pub presets_to_create: Vec<YouTubePresetInput>,
        pub channels_to_upsert: Vec<ImportedChannelSpec>,
        pub existing_files_matched: usize,
        pub archive_uids_seeded: usize,
        pub unresolved_files: usize,
        pub warnings: Vec<String>,
    }

    fn map_ytdl_sub_tokens(raw: &str) -> String {
        raw.replace("{tv_show_name}", "{subscription_name}")
            .replace("{tv_show_name_sanitized}", "{subscription_name}")
            .replace("{season_number_padded}", "{season_padded}")
            .replace("{season_number}", "{season}")
            .replace("{episode_number_padded}", "{episode_padded}")
            .replace("{episode_number}", "{episode}")
            .replace("{episode_title}", "{file_title}")
            .replace("{episode_title_sanitized}", "{sanitized_title}")
    }

    fn apply_imported_format(input: &mut YouTubePresetInput, fmt: &str) -> Result<()> {
        let fmt = fmt.trim();
        validate_custom_format_selector(fmt)?;
        if fmt.is_empty() {
            return Ok(());
        }
        // Keep the expression intact for both engines. The extracted hints
        // cannot represent ordering, all filters or per-alternative limits.
        input.custom_format_selector = Some(fmt.to_owned());
        let lower = fmt.to_ascii_lowercase();
        let first = lower.split('/').next().unwrap_or_default();
        let name = first.split('[').next().unwrap_or_default().trim();
        let audio = youtube_native_extractor::FormatSelector::parse(fmt)
            .map(|selector| selector.prefers_audio())
            .unwrap_or_else(|| matches!(name, "ba" | "bestaudio") && !first.contains('+'));
        input.quality = if audio {
            Some("audio".into())
        } else if lower.contains("2160") {
            Some("2160p".into())
        } else if lower.contains("1440") {
            Some("1440p".into())
        } else if lower.contains("720") {
            Some("720p".into())
        } else if lower.contains("480") {
            Some("480p".into())
        } else if lower.contains("1080") {
            Some("1080p".into())
        } else {
            None
        };
        input.video_codec = if lower.contains("avc1") || lower.contains("h264") {
            Some("avc1".into())
        } else if lower.contains("vp9") || lower.contains("vp09") {
            Some("vp9".into())
        } else if lower.contains("av01") || lower.contains("av1") {
            Some("av1".into())
        } else if lower.contains("hev1") || lower.contains("hevc") {
            Some("hevc".into())
        } else {
            None
        };
        input.audio_format = if lower.contains("ext=m4a") || lower.contains("m4a") {
            Some("m4a".into())
        } else if lower.contains("opus") {
            Some("opus".into())
        } else if lower.contains("flac") {
            Some("flac".into())
        } else if lower.contains("mp3") {
            Some("mp3".into())
        } else {
            None
        };
        input.container = if lower.contains("ext=mp4") || lower.contains("mp4") {
            Some("mp4".into())
        } else if lower.contains("webm") {
            Some("webm".into())
        } else {
            None
        };
        Ok(())
    }

    #[derive(Clone)]
    enum ParentRef {
        Builtin(&'static str),
        User(usize),
    }

    struct RawPresetEntry {
        name: String,
        parents: Vec<ParentRef>,
        local: YouTubePresetInput,
    }

    fn resolve_builtin_preset_id(name: &str) -> Option<&'static str> {
        match name.trim().to_ascii_lowercase().as_str() {
            "preset-plex-tv-date" | "plex tv show by date" | "plex tv show (by date)" => {
                Some("preset-plex-tv-date")
            }
            "preset-kids-tv-720p-h264"
            | "kids tv"
            | "kids tv | 720p"
            | "kids tv 720p h.264 mp4 (direct play)" => Some("preset-kids-tv-720p-h264"),
            "preset-audio-podcast"
            | "audio"
            | "audio podcast"
            | "audio archive (m4a/opus)"
            | "podcast" => Some("preset-audio-podcast"),
            _ => None,
        }
    }

    fn parse_parent_preset_names(pname: &str, v: &serde_yaml_ng::Value) -> Result<Vec<String>> {
        let Some(pfield) = v.get("preset") else {
            return Ok(Vec::new());
        };
        match pfield {
            serde_yaml_ng::Value::Null => Ok(Vec::new()),
            serde_yaml_ng::Value::String(s) => {
                let trimmed = s.trim();
                if trimmed.is_empty() {
                    return Err(MonarrError::Config(format!(
                        "preset '{pname}' has an empty parent preset name"
                    )));
                }
                Ok(vec![trimmed.to_string()])
            }
            serde_yaml_ng::Value::Sequence(seq) => {
                let mut out = Vec::with_capacity(seq.len());
                for item in seq {
                    let Some(s) = item.as_str() else {
                        return Err(MonarrError::Config(format!(
                            "preset '{pname}' has a non-string parent preset entry"
                        )));
                    };
                    let trimmed = s.trim();
                    if trimmed.is_empty() {
                        return Err(MonarrError::Config(format!(
                            "preset '{pname}' has an empty parent preset entry"
                        )));
                    }
                    out.push(trimmed.to_string());
                }
                Ok(out)
            }
            _ => Err(MonarrError::Config(format!(
                "preset '{pname}' has an invalid 'preset' field; expected string or list"
            ))),
        }
    }

    fn preset_row_to_input(row: &YouTubePresetRow) -> YouTubePresetInput {
        YouTubePresetInput {
            id: row.id.clone(),
            name: row.name.clone(),
            parent_preset_id: row.parent_preset_id.clone(),
            description: row.description.clone(),
            output_root: row.output_root.clone(),
            folder_template: row.folder_template.clone(),
            season_folder_template: row.season_folder_template.clone(),
            filename_template: row.filename_template.clone(),
            episode_numbering_mode: row.episode_numbering_mode.clone(),
            quality: row.quality.clone(),
            video_codec: row.video_codec.clone(),
            audio_format: row.audio_format.clone(),
            container: row.container.clone(),
            custom_format_selector: row.custom_format_selector.clone(),
            embed_subtitles: row.embed_subtitles,
            write_sidecar_subtitles: row.write_sidecar_subtitles,
            subtitle_languages: row.subtitle_languages.clone(),
            embed_thumbnail: row.embed_thumbnail,
            embed_chapters: row.embed_chapters,
            write_nfo: row.write_nfo,
            download_artwork: row.download_artwork,
            sponsorblock_mode: row.sponsorblock_mode.clone(),
            sponsorblock_categories: row.sponsorblock_categories.clone(),
            skip_shorts: row.skip_shorts,
            min_duration_secs: row.min_duration_secs,
            max_duration_secs: row.max_duration_secs,
            retention_days: row.retention_days,
            max_videos_keep: row.max_videos_keep,
            plex_section_key: row.plex_section_key.clone(),
            extra_yt_dlp_args: row.extra_yt_dlp_args.clone(),
        }
    }

    fn merge_preset_input(dst: &mut YouTubePresetInput, src: &YouTubePresetInput) {
        macro_rules! take_opt {
            ($field:ident) => {
                if let Some(ref val) = src.$field {
                    dst.$field = Some(val.clone());
                }
            };
        }
        take_opt!(description);
        if let Some(ref val) = src.output_root {
            if !val.trim().is_empty() {
                dst.output_root = Some(val.clone());
            }
        }
        take_opt!(folder_template);
        take_opt!(season_folder_template);
        take_opt!(filename_template);
        take_opt!(episode_numbering_mode);
        take_opt!(quality);
        take_opt!(video_codec);
        take_opt!(audio_format);
        take_opt!(container);
        if let Some(ref val) = src.custom_format_selector {
            if !val.trim().is_empty() {
                dst.custom_format_selector = Some(val.clone());
            }
        }
        take_opt!(embed_subtitles);
        take_opt!(write_sidecar_subtitles);
        take_opt!(subtitle_languages);
        take_opt!(embed_thumbnail);
        take_opt!(embed_chapters);
        take_opt!(write_nfo);
        take_opt!(download_artwork);
        take_opt!(sponsorblock_mode);
        take_opt!(sponsorblock_categories);
        take_opt!(skip_shorts);
        take_opt!(min_duration_secs);
        take_opt!(max_duration_secs);
        take_opt!(retention_days);
        take_opt!(max_videos_keep);
        take_opt!(plex_section_key);
        if !src.extra_yt_dlp_args.is_empty() {
            dst.extra_yt_dlp_args = src.extra_yt_dlp_args.clone();
        }
    }

    fn parse_preset_local_fields(
        pname: &str,
        pid: String,
        v: &serde_yaml_ng::Value,
    ) -> Result<YouTubePresetInput> {
        let mut input = YouTubePresetInput {
            id: pid,
            name: pname.to_string(),
            ..Default::default()
        };

        if let Some(ov) = v.get("overrides").and_then(|x| x.as_mapping()) {
            let root_k = serde_yaml_ng::Value::String("tv_show_directory".into());
            if let Some(r) = ov.get(&root_k).and_then(|x| x.as_str()) {
                input.output_root = Some(r.to_string());
            }
            let music_k = serde_yaml_ng::Value::String("music_directory".into());
            if input.output_root.is_none() {
                if let Some(r) = ov.get(&music_k).and_then(|x| x.as_str()) {
                    input.output_root = Some(r.to_string());
                }
            }
        }
        if let Some(oo) = v.get("output_options").and_then(|x| x.as_mapping()) {
            let out_dir_k = serde_yaml_ng::Value::String("output_directory".into());
            if input.output_root.is_none() {
                if let Some(r) = oo.get(&out_dir_k).and_then(|x| x.as_str()) {
                    input.output_root = Some(r.to_string());
                }
            }
            let file_k = serde_yaml_ng::Value::String("file_name".into());
            if let Some(fname) = oo.get(&file_k).and_then(|x| x.as_str()) {
                let mapped = map_ytdl_sub_tokens(fname);
                let clean_tpl = mapped.trim_end_matches(".{ext}").to_string();
                if let Some((dir_part, file_part)) = clean_tpl.rsplit_once('/') {
                    input.season_folder_template = Some(dir_part.to_string());
                    input.filename_template = Some(file_part.to_string());
                } else {
                    input.filename_template = Some(clean_tpl);
                }
            }
        }
        if let Some(yo) = v.get("ytdl_options").and_then(|x| x.as_mapping()) {
            let fmt_k = serde_yaml_ng::Value::String("format".into());
            if let Some(fmt_s) = yo.get(&fmt_k).and_then(|x| x.as_str()) {
                apply_imported_format(&mut input, fmt_s)?;
            }
            let merge_k = serde_yaml_ng::Value::String("merge_output_format".into());
            if let Some(m) = yo.get(&merge_k).and_then(|x| x.as_str()) {
                input.container = Some(m.to_ascii_lowercase());
            }
        }
        if let Some(subs) = v.get("subtitles").and_then(|x| x.as_mapping()) {
            let embed_k = serde_yaml_ng::Value::String("embed_subtitles".into());
            if let Some(b) = subs.get(&embed_k).and_then(|x| x.as_bool()) {
                input.embed_subtitles = Some(b);
            }
            let langs_k = serde_yaml_ng::Value::String("languages".into());
            if let Some(seq) = subs.get(&langs_k).and_then(|x| x.as_sequence()) {
                let ls: Vec<String> = seq
                    .iter()
                    .filter_map(|x| x.as_str().map(str::to_string))
                    .collect();
                if !ls.is_empty() {
                    input.subtitle_languages = Some(ls);
                }
            }
        }
        if let Some(chap) = v.get("chapters").and_then(|x| x.as_mapping()) {
            let embed_k = serde_yaml_ng::Value::String("embed_chapters".into());
            if let Some(b) = chap.get(&embed_k).and_then(|x| x.as_bool()) {
                input.embed_chapters = Some(b);
            }
            let sb_k = serde_yaml_ng::Value::String("sponsorblock_categories".into());
            if let Some(seq) = chap.get(&sb_k).and_then(|x| x.as_sequence()) {
                let cats: Vec<String> = seq
                    .iter()
                    .filter_map(|x| x.as_str().map(str::to_string))
                    .collect();
                if !cats.is_empty() {
                    input.sponsorblock_categories = Some(cats);
                    input.sponsorblock_mode = Some("remove".into());
                }
            }
        }
        if let Some(nfo) = v.get("nfo_tags").and_then(|x| x.as_mapping()) {
            let nfo_k = serde_yaml_ng::Value::String("nfo_name".into());
            if nfo.contains_key(&nfo_k) {
                input.write_nfo = Some(true);
            }
        }

        Ok(input)
    }

    const MAX_PRESET_ANCESTRY_DEPTH: usize = 32;

    fn visit_preset_topo(
        idx: usize,
        entries: &[RawPresetEntry],
        state: &mut [u8],
        topo_order: &mut Vec<usize>,
        depth: usize,
    ) -> Result<()> {
        if depth > MAX_PRESET_ANCESTRY_DEPTH {
            return Err(MonarrError::Config(format!(
                "preset '{}' inheritance depth exceeds limit ({MAX_PRESET_ANCESTRY_DEPTH})",
                entries[idx].name
            )));
        }
        match state[idx] {
            1 => {
                return Err(MonarrError::Config(format!(
                    "cyclic preset inheritance detected for '{}'",
                    entries[idx].name
                )));
            }
            2 => return Ok(()),
            _ => {}
        }
        state[idx] = 1;
        for parent in &entries[idx].parents {
            if let ParentRef::User(p_idx) = parent {
                visit_preset_topo(*p_idx, entries, state, topo_order, depth + 1)?;
            }
        }
        state[idx] = 2;
        topo_order.push(idx);
        Ok(())
    }

    fn collect_ordered_ancestors(
        parent: &ParentRef,
        entries: &[RawPresetEntry],
        visited_ids: &mut HashSet<String>,
        out: &mut Vec<YouTubePresetInput>,
        depth: usize,
    ) -> Result<()> {
        if depth > MAX_PRESET_ANCESTRY_DEPTH {
            return Err(MonarrError::Config(format!(
                "preset inheritance depth exceeds limit ({MAX_PRESET_ANCESTRY_DEPTH})"
            )));
        }
        match parent {
            ParentRef::Builtin(bid) => {
                for row in builtin_preset_chain(bid) {
                    if visited_ids.insert(row.id.clone()) {
                        out.push(preset_row_to_input(&row));
                    }
                }
            }
            ParentRef::User(u_idx) => {
                let entry = &entries[*u_idx];
                if visited_ids.contains(&entry.local.id) {
                    return Ok(());
                }
                for grand_parent in &entry.parents {
                    collect_ordered_ancestors(grand_parent, entries, visited_ids, out, depth + 1)?;
                }
                if visited_ids.insert(entry.local.id.clone()) {
                    out.push(entry.local.clone());
                }
            }
        }
        Ok(())
    }

    pub fn parse_ytdl_sub_yaml_bundle(
        config_yaml: &str,
        subscriptions_yaml: &str,
    ) -> Result<ParsedYtdlSubBundle> {
        let mut bundle = ParsedYtdlSubBundle::default();
        let cfg_val = if config_yaml.trim().is_empty() {
            serde_yaml_ng::Value::Null
        } else {
            parse_yaml_bounded(config_yaml)?
        };
        let subs_val = parse_yaml_bounded(subscriptions_yaml)?;

        let mut preset_name_to_id: HashMap<String, String> = HashMap::new();
        preset_name_to_id.insert("plex tv show by date".into(), "preset-plex-tv-date".into());
        preset_name_to_id.insert("kids tv".into(), "preset-kids-tv-720p-h264".into());
        preset_name_to_id.insert("kids tv | 720p".into(), "preset-kids-tv-720p-h264".into());
        preset_name_to_id.insert("audio".into(), "preset-audio-podcast".into());

        if let Some(presets_map) = cfg_val.get("presets").and_then(|v| v.as_mapping()) {
            let mut raw_items: Vec<(&str, String, &serde_yaml_ng::Value)> = Vec::new();
            let mut user_name_to_idx: HashMap<String, usize> = HashMap::new();

            for (k, v) in presets_map {
                let Some(pname) = k.as_str() else {
                    continue;
                };
                if pname.trim().is_empty() {
                    continue;
                }
                let pid = slugify_preset_id(pname);
                let low = pname.trim().to_ascii_lowercase();
                preset_name_to_id.insert(low.clone(), pid.clone());
                let idx = raw_items.len();
                user_name_to_idx.insert(low, idx);
                raw_items.push((pname, pid, v));
            }

            let mut entries: Vec<RawPresetEntry> = Vec::with_capacity(raw_items.len());
            for (pname, pid, v) in raw_items {
                let parent_names = parse_parent_preset_names(pname, v)?;
                let mut parents = Vec::with_capacity(parent_names.len());
                for pn in parent_names {
                    let low = pn.to_ascii_lowercase();
                    if let Some(&u_idx) = user_name_to_idx.get(&low) {
                        parents.push(ParentRef::User(u_idx));
                    } else if let Some(bid) = resolve_builtin_preset_id(&pn) {
                        parents.push(ParentRef::Builtin(bid));
                    } else {
                        return Err(MonarrError::Config(format!(
                            "preset '{pname}' references unknown parent preset '{pn}'"
                        )));
                    }
                }
                let local = parse_preset_local_fields(pname, pid, v)?;
                entries.push(RawPresetEntry {
                    name: pname.to_string(),
                    parents,
                    local,
                });
            }

            let mut state = vec![0u8; entries.len()];
            let mut topo_order = Vec::with_capacity(entries.len());
            for idx in 0..entries.len() {
                visit_preset_topo(idx, &entries, &mut state, &mut topo_order, 0)?;
            }

            let mut depths = vec![1usize; entries.len()];
            for &idx in &topo_order {
                let entry = &entries[idx];
                let mut ordered_ancestors = Vec::new();
                let mut visited_ids = HashSet::new();
                for parent in &entry.parents {
                    collect_ordered_ancestors(
                        parent,
                        &entries,
                        &mut visited_ids,
                        &mut ordered_ancestors,
                        1,
                    )?;
                }

                let mut resolved = YouTubePresetInput {
                    id: entry.local.id.clone(),
                    name: entry.local.name.clone(),
                    ..Default::default()
                };
                for anc in &ordered_ancestors {
                    merge_preset_input(&mut resolved, anc);
                }
                merge_preset_input(&mut resolved, &entry.local);

                let last_parent_id = match entry.parents.last() {
                    Some(ParentRef::Builtin(bid)) => Some((*bid).to_string()),
                    Some(ParentRef::User(p_idx)) => Some(entries[*p_idx].local.id.clone()),
                    None => None,
                };
                let max_parent_depth = entry
                    .parents
                    .iter()
                    .map(|parent| match parent {
                        ParentRef::Builtin(bid) => builtin_preset_chain(bid).len().max(1),
                        ParentRef::User(p_idx) => depths[*p_idx],
                    })
                    .max()
                    .unwrap_or(0);
                depths[idx] = max_parent_depth + 1;
                if depths[idx] > MAX_PRESET_ANCESTRY_DEPTH {
                    return Err(MonarrError::Config(format!(
                        "preset '{}' inheritance depth exceeds limit ({MAX_PRESET_ANCESTRY_DEPTH})",
                        entry.name
                    )));
                }
                if depths[idx] <= 8 {
                    resolved.parent_preset_id = last_parent_id;
                }

                bundle.presets.push(resolved);
            }
        }

        // Parse top-level __preset__ overrides in subscriptions.yaml if provided
        let mut global_preset_id: Option<String> = None;
        if let Some(sub_preset) = subs_val.get("__preset__").and_then(|v| v.as_mapping()) {
            let mut input = YouTubePresetInput {
                id: "ytdlsub-global-preset".into(),
                name: "ytdl-sub __preset__".into(),
                ..Default::default()
            };
            if let Some(ov) = sub_preset
                .get(serde_yaml_ng::Value::String("overrides".into()))
                .and_then(|x| x.as_mapping())
            {
                if let Some(r) = ov
                    .get(serde_yaml_ng::Value::String("tv_show_directory".into()))
                    .or_else(|| ov.get(serde_yaml_ng::Value::String("music_directory".into())))
                    .and_then(|x| x.as_str())
                {
                    input.output_root = Some(r.to_string());
                }
                if let Some(fn_tpl) = ov
                    .get(serde_yaml_ng::Value::String("episode_file_name".into()))
                    .and_then(|x| x.as_str())
                {
                    input.filename_template = Some(map_ytdl_sub_tokens(fn_tpl));
                }
            }
            if let Some(yo) = sub_preset
                .get(serde_yaml_ng::Value::String("ytdl_options".into()))
                .and_then(|x| x.as_mapping())
            {
                if let Some(fmt_s) = yo
                    .get(serde_yaml_ng::Value::String("format".into()))
                    .and_then(|x| x.as_str())
                {
                    apply_imported_format(&mut input, fmt_s)?;
                }
                if let Some(m) = yo
                    .get(serde_yaml_ng::Value::String("merge_output_format".into()))
                    .and_then(|x| x.as_str())
                {
                    input.container = Some(m.to_ascii_lowercase());
                }
            }
            global_preset_id = Some(input.id.clone());
            input.parent_preset_id = Some("preset-plex-tv-date".into());
            bundle.presets.push(input);
        }

        // Parse subscriptions.yaml (supports both flat 2-level and 3+ level nested tag/preset maps,
        // plus YAML sequence URLs like `["https://..."]`):
        fn resolve_preset_from_labels(
            labels: &[String],
            preset_name_to_id: &HashMap<String, String>,
            global_preset_id: Option<&str>,
        ) -> (String, String) {
            let joined = labels.join(" | ");
            if let Some(gid) = global_preset_id {
                return (joined, gid.to_string());
            }
            for lbl in labels.iter().rev() {
                let clean = lbl.trim().trim_start_matches('=').trim();
                let low = clean.to_ascii_lowercase();
                if let Some(pid) = preset_name_to_id.get(&low) {
                    return (joined, pid.clone());
                }
                let clean_no_colon = clean.trim_end_matches(':').trim().to_ascii_lowercase();
                if let Some(pid) = preset_name_to_id.get(&clean_no_colon) {
                    return (joined, pid.clone());
                }
            }
            let low = joined.to_ascii_lowercase();
            let pid = if low.contains("kids") || low.contains("720") {
                "preset-kids-tv-720p-h264".into()
            } else if low.contains("audio") || low.contains("podcast") {
                "preset-audio-podcast".into()
            } else {
                "preset-plex-tv-date".into()
            };
            (joined, pid)
        }

        #[allow(clippy::too_many_arguments)]
        fn walk_subscription_node(
            key: &str,
            val: &serde_yaml_ng::Value,
            ancestors: &[String],
            preset_name_to_id: &HashMap<String, String>,
            global_preset_id: Option<&str>,
            bundle: &mut ParsedYtdlSubBundle,
            depth: usize,
        ) {
            if depth > 6 {
                return;
            }
            let first_url = |v: &serde_yaml_ng::Value| -> Option<String> {
                if let Some(s) = v.as_str() {
                    let t = s.trim();
                    if !t.is_empty() {
                        return Some(t.to_string());
                    }
                } else if let Some(seq) = v.as_sequence() {
                    for item in seq {
                        if let Some(s) = item.as_str() {
                            let t = s.trim();
                            if t.starts_with("http://") || t.starts_with("https://") {
                                return Some(t.to_string());
                            }
                        }
                    }
                }
                None
            };

            if let Some(source_input) = first_url(val) {
                let (preset_name, resolved_preset_id) =
                    resolve_preset_from_labels(ancestors, preset_name_to_id, global_preset_id);
                let inherited_root = bundle
                    .presets
                    .iter()
                    .find(|p| p.id == resolved_preset_id)
                    .and_then(|p| p.output_root.clone());
                let pl_id = extract_playlist_id(&source_input);
                let cid = pl_id
                    .clone()
                    .or_else(|| extract_channel_id_from_url(&source_input))
                    .unwrap_or_else(|| {
                        let digest = Sha256::digest(source_input.as_bytes());
                        let h: String =
                            digest.iter().take(10).map(|b| format!("{b:02x}")).collect();
                        format!("ytdlsub-{h}")
                    });
                bundle.channels.push(ImportedChannelSpec {
                    preset_name,
                    resolved_preset_id,
                    display_name: key.to_string(),
                    source_input,
                    channel_id: cid,
                    is_playlist: pl_id.is_some(),
                    output_root: inherited_root,
                });
                return;
            }

            if let Some(m) = val.as_mapping() {
                if let Some(url_v) = m
                    .get(serde_yaml_ng::Value::String("url".into()))
                    .or_else(|| m.get(serde_yaml_ng::Value::String("subscription_value".into())))
                    .and_then(first_url)
                {
                    let (preset_name, resolved_preset_id) =
                        resolve_preset_from_labels(ancestors, preset_name_to_id, global_preset_id);
                    let inherited_root = bundle
                        .presets
                        .iter()
                        .find(|p| p.id == resolved_preset_id)
                        .and_then(|p| p.output_root.clone());
                    let ov_root = m
                        .get(serde_yaml_ng::Value::String("overrides".into()))
                        .and_then(|x| x.as_mapping())
                        .and_then(|ov| {
                            ov.get(serde_yaml_ng::Value::String("tv_show_directory".into()))
                                .or_else(|| {
                                    ov.get(serde_yaml_ng::Value::String("music_directory".into()))
                                })
                        })
                        .or_else(|| {
                            m.get(serde_yaml_ng::Value::String("output_options".into()))
                                .and_then(|x| x.as_mapping())
                                .and_then(|oo| {
                                    oo.get(serde_yaml_ng::Value::String("output_directory".into()))
                                })
                        })
                        .and_then(|x| x.as_str())
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .or(inherited_root);
                    let pl_id = extract_playlist_id(&url_v);
                    let cid = pl_id
                        .clone()
                        .or_else(|| extract_channel_id_from_url(&url_v))
                        .unwrap_or_else(|| {
                            let digest = Sha256::digest(url_v.as_bytes());
                            let h: String =
                                digest.iter().take(10).map(|b| format!("{b:02x}")).collect();
                            format!("ytdlsub-{h}")
                        });
                    bundle.channels.push(ImportedChannelSpec {
                        preset_name,
                        resolved_preset_id,
                        display_name: key.to_string(),
                        source_input: url_v,
                        channel_id: cid,
                        is_playlist: pl_id.is_some(),
                        output_root: ov_root,
                    });
                    return;
                }

                // Nested group/preset container (e.g. `Plex TV Show by Date:` -> `= Kids | = TV-Y:`)
                let mut next_ancestors = ancestors.to_vec();
                next_ancestors.push(key.trim().trim_start_matches('=').trim().to_string());
                for (ck, cv) in m {
                    if let Some(child_key) = ck.as_str() {
                        if !child_key.trim_start().starts_with("__") {
                            walk_subscription_node(
                                child_key,
                                cv,
                                &next_ancestors,
                                preset_name_to_id,
                                global_preset_id,
                                bundle,
                                depth + 1,
                            );
                        }
                    }
                }
            }
        }

        if let Some(root_map) = subs_val.as_mapping() {
            for (header_k, val) in root_map {
                let Some(header) = header_k.as_str() else {
                    continue;
                };
                if header.trim_start().starts_with("__") {
                    continue;
                }
                walk_subscription_node(
                    header,
                    val,
                    &[],
                    &preset_name_to_id,
                    global_preset_id.as_deref(),
                    &mut bundle,
                    0,
                );
            }
        }

        Ok(bundle)
    }

    const MAX_ARCHIVE_FILE_BYTES: u64 = 4 * 1024 * 1024;

    pub fn scan_existing_library_for_uids(root: &Path, max_entries: usize) -> Result<DiskSeedScan> {
        let mut scan = DiskSeedScan::default();
        let Ok(root_meta) = std::fs::symlink_metadata(root) else {
            return Ok(scan);
        };
        if root_meta.file_type().is_symlink() {
            return Err(MonarrError::Policy("scan root cannot be a symlink".into()));
        }
        if !root_meta.is_dir() {
            return Ok(scan);
        }
        let uid_re =
            Regex::new(r"\[([A-Za-z0-9_-]{11})\]\.([A-Za-z0-9]{2,5})$").expect("valid uid regex");
        let se_re = Regex::new(r"[sS](\d{2,4})[\.\s]?[eE](\d{2,4})").expect("valid S/E regex");

        let mut stack = vec![root.to_path_buf()];
        let mut visited = 0usize;
        while let Some(dir) = stack.pop() {
            let Ok(rd) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in rd.flatten() {
                visited += 1;
                if visited > max_entries {
                    return Ok(scan);
                }
                let path = entry.path();
                let name = entry.file_name();
                let name_str = name.to_string_lossy();
                if matches!(
                    name_str.to_ascii_lowercase().as_str(),
                    ".staging"
                        | ".recyclebin"
                        | "@recycle"
                        | ".@upload_cache"
                        | ".streams"
                        | ".trash"
                        | ".trashes"
                        | "#recycle"
                        | "tdarr_library"
                        | ".appledouble"
                        | ".ds_store"
                        | "@eadir"
                ) {
                    continue;
                }
                let Ok(meta) = std::fs::symlink_metadata(&path) else {
                    continue;
                };
                if meta.file_type().is_symlink() {
                    continue;
                }
                if meta.is_dir() {
                    stack.push(path);
                    continue;
                }
                if !meta.is_file() {
                    continue;
                }
                let ext = path
                    .extension()
                    .and_then(|e| e.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if !matches!(
                    ext.as_str(),
                    "mp4" | "mkv" | "webm" | "m4a" | "mp3" | "opus" | "flac"
                ) {
                    continue;
                }
                if let Some(caps) = uid_re.captures(&name_str) {
                    let uid = caps[1].to_string();
                    let rel = path.strip_prefix(root).unwrap_or(&path);
                    let channel_folder = rel
                        .components()
                        .next()
                        .map(|c| c.as_os_str().to_string_lossy().to_string())
                        .unwrap_or_default();
                    let (season_number, episode_number) = se_re
                        .captures(&name_str)
                        .map(|c| (c[1].parse::<i32>().ok(), c[2].parse::<i32>().ok()))
                        .unwrap_or((None, None));
                    let file_size_bytes = meta.len();
                    scan.matched_files.push(MatchedDiskFile {
                        video_id: uid,
                        channel_folder,
                        file_path: path,
                        file_size_bytes,
                        season_number,
                        episode_number,
                    });
                } else {
                    scan.unresolved_files.push(path);
                }
            }
        }
        Ok(scan)
    }

    pub fn parse_ytdl_sub_archive_dir(archive_dir: &Path) -> Vec<String> {
        let mut uids = Vec::new();
        let Ok(dir_meta) = std::fs::symlink_metadata(archive_dir) else {
            return uids;
        };
        if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
            return uids;
        }
        let Ok(rd) = std::fs::read_dir(archive_dir) else {
            return uids;
        };
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with(".ytdl-sub-") && name.ends_with("-download-archive.json") {
                let path = entry.path();
                let Ok(meta) = std::fs::symlink_metadata(&path) else {
                    continue;
                };
                if meta.file_type().is_symlink()
                    || !meta.is_file()
                    || meta.len() > MAX_ARCHIVE_FILE_BYTES
                {
                    continue;
                }
                let Ok(file) = std::fs::File::open(&path) else {
                    continue;
                };
                use std::io::Read;
                let mut raw = Vec::new();
                if file
                    .take(MAX_ARCHIVE_FILE_BYTES + 1)
                    .read_to_end(&mut raw)
                    .is_err()
                    || (raw.len() as u64) > MAX_ARCHIVE_FILE_BYTES
                {
                    continue;
                }
                if let Ok(val) = serde_json::from_slice::<Value>(&raw) {
                    if let Some(obj) = val.as_object() {
                        for (k, _) in obj {
                            let uid = k.rsplit_once(' ').map(|(_, u)| u).unwrap_or(k.as_str());
                            if is_valid_youtube_video_id(uid) {
                                uids.push(uid.to_string());
                            }
                        }
                    } else if let Some(arr) = val.as_array() {
                        for item in arr {
                            if let Some(s) = item.as_str() {
                                let uid = s.rsplit_once(' ').map(|(_, u)| u).unwrap_or(s);
                                if is_valid_youtube_video_id(uid) {
                                    uids.push(uid.to_string());
                                }
                            }
                        }
                    }
                }
            }
        }
        uids
    }

    pub async fn execute_import(
        db: &Database,
        cfg: &FeedsDomainConfig,
        req: YtdlSubImportRequest,
    ) -> Result<YtdlSubImportReport> {
        let bundle = parse_ytdl_sub_yaml_bundle(&req.config_yaml, &req.subscriptions_yaml)?;
        let warnings = bundle.warnings.clone();

        for p in &bundle.presets {
            if let Some(ref root) = p.output_root {
                validate_output_root(cfg, Path::new(root), &[])?;
            }
            if let Some(ref tpl) = p.folder_template {
                validate_template_string(tpl)?;
            }
            if let Some(ref tpl) = p.season_folder_template {
                validate_template_string(tpl)?;
            }
            if let Some(ref tpl) = p.filename_template {
                validate_template_string(tpl)?;
            }
            if let Some(ref sel) = p.custom_format_selector {
                validate_custom_format_selector(sel)?;
            }
            validate_extra_yt_dlp_args(&p.extra_yt_dlp_args)?;
        }
        for ch in &bundle.channels {
            if let Some(ref root) = ch.output_root {
                validate_output_root(cfg, Path::new(root), &[])?;
            }
            validate_http_url_with_loopback(&ch.source_input, false)?;
        }

        let disk_scan = if let Some(ref root) = req.scan_existing_root {
            validate_output_root(cfg, root, &[])?;
            let root_owned = root.clone();
            tokio::task::spawn_blocking(move || scan_existing_library_for_uids(&root_owned, 50_000))
                .await
                .map_err(|e| MonarrError::Internal(format!("scan task failed: {e}")))??
        } else {
            DiskSeedScan::default()
        };

        let archive_uids = if let Some(ref dir) = req.archive_dir {
            validate_output_root(cfg, dir, &[])?;
            let dir_owned = dir.clone();
            tokio::task::spawn_blocking(move || parse_ytdl_sub_archive_dir(&dir_owned))
                .await
                .map_err(|e| MonarrError::Internal(format!("archive scan task failed: {e}")))?
        } else {
            Vec::new()
        };

        if req.dry_run {
            return Ok(YtdlSubImportReport {
                dry_run: true,
                applied: false,
                presets_to_create: bundle.presets,
                channels_to_upsert: bundle.channels,
                existing_files_matched: disk_scan.matched_files.len(),
                archive_uids_seeded: archive_uids.len(),
                unresolved_files: disk_scan.unresolved_files.len(),
                warnings,
            });
        }

        for p in &bundle.presets {
            if db.get_youtube_preset(&p.id).await?.is_none() {
                db.upsert_youtube_preset(p).await?;
            }
        }

        let mut folder_to_channel_id: HashMap<String, String> = HashMap::new();
        for ch in &bundle.channels {
            folder_to_channel_id.insert(
                sanitize_path_segment(&ch.display_name).to_ascii_lowercase(),
                ch.channel_id.clone(),
            );
            if ch.is_playlist {
                let pl_id =
                    extract_playlist_id(&ch.source_input).unwrap_or_else(|| ch.channel_id.clone());
                db.upsert_manual_youtube_playlist(
                    &ch.channel_id,
                    &pl_id,
                    &ch.source_input,
                    &ch.display_name,
                    None,
                    Some(&ch.resolved_preset_id),
                    true,
                    None,
                )
                .await?;
            } else {
                db.upsert_manual_youtube_channel(
                    &ch.channel_id,
                    &ch.display_name,
                    None,
                    &ch.source_input,
                    None,
                    true,
                    None,
                )
                .await?;
                db.update_youtube_channel(
                    &ch.channel_id,
                    YouTubeChannelPatch {
                        preset_id: Some(Some(ch.resolved_preset_id.clone())),
                        root_path_override: ch.output_root.as_ref().map(|r| Some(r.clone())),
                        ..Default::default()
                    },
                )
                .await?;
            }
        }

        let mut seed_rows = Vec::with_capacity(disk_scan.matched_files.len() + archive_uids.len());
        let mut seen_uids = HashSet::new();
        for f in &disk_scan.matched_files {
            if !seen_uids.insert(f.video_id.clone()) {
                continue;
            }
            let ch_id = folder_to_channel_id
                .get(&f.channel_folder.to_ascii_lowercase())
                .cloned();
            seed_rows.push(SeedDownloadedVideoInput {
                video_id: f.video_id.clone(),
                channel_id: ch_id,
                title: f
                    .file_path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or(&f.video_id)
                    .to_string(),
                webpage_url: format!("https://www.youtube.com/watch?v={}", f.video_id),
                status: "downloaded".into(),
                file_path: Some(f.file_path.to_string_lossy().to_string()),
                file_size_bytes: Some(f.file_size_bytes),
                season_number: f.season_number,
                episode_number: f.episode_number,
                ..Default::default()
            });
        }
        for uid in &archive_uids {
            if seen_uids.insert(uid.clone()) {
                seed_rows.push(SeedDownloadedVideoInput {
                    video_id: uid.clone(),
                    channel_id: None,
                    title: uid.clone(),
                    webpage_url: format!("https://www.youtube.com/watch?v={uid}"),
                    status: "downloaded".into(),
                    skip_reason: Some("ytdl_sub_archive".into()),
                    ..Default::default()
                });
            }
        }
        let seeded_count = db.seed_existing_downloaded_videos_batch(&seed_rows).await?;

        Ok(YtdlSubImportReport {
            dry_run: false,
            applied: true,
            presets_to_create: bundle.presets,
            channels_to_upsert: bundle.channels,
            existing_files_matched: disk_scan.matched_files.len(),
            archive_uids_seeded: seeded_count,
            unresolved_files: disk_scan.unresolved_files.len(),
            warnings,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn youtube_subscription_snapshot_requires_complete_unique_pages() {
        let mut snapshot = SubscriptionSnapshot::default();
        let item = |id: &str| json!({"snippet": {"resourceId": {"channelId": id}}});
        let first =
            json!({"pageInfo":{"totalResults":2},"items":[item("UC_A")],"nextPageToken":"next"});
        assert_eq!(snapshot.consume(&first).unwrap().as_deref(), Some("next"));
        assert!(snapshot
            .consume(&json!({"pageInfo":{"totalResults":2},"items":[item("UC_B")]}))
            .unwrap()
            .is_none());
        for invalid in [
            json!({}),
            json!({"items":[]}),
            json!({"pageInfo":{"totalResults":1},"items":[{}]}),
            json!({"pageInfo":{"totalResults":3},"items":[item("UC_A")]}),
            json!({"pageInfo":{"totalResults":2},"items":[item("UC_A"),item("UC_A")]}),
        ] {
            assert!(SubscriptionSnapshot::default().consume(&invalid).is_err());
        }
        assert!(SubscriptionSnapshot::default()
            .consume(&json!({"pageInfo":{"totalResults":0},"items":[]}))
            .unwrap()
            .is_none());
    }

    #[test]
    fn playlist_snapshot_plan_keeps_ordered_duplicates_and_one_download_per_video() {
        let entry = |vid: &str| YouTubeAtomEntry {
            video_id: vid.to_string(),
            title: vid.to_string(),
            url: format!("https://www.youtube.com/watch?v={vid}"),
            published_at: None,
            thumbnail_url: None,
            description: None,
            is_short: false,
        };
        let occ = |id: &str, vid: &str| (id.to_string(), vid.to_string());
        let discovered = |plan: &PlaylistPollPlan| -> Vec<(String, Option<i32>)> {
            plan.discoveries
                .iter()
                .map(|(e, p)| (e.video_id.clone(), *p))
                .collect()
        };
        let snapshot = vec![
            ("occ-1".to_string(), entry("vidAAAAAAAA")),
            ("occ-2".to_string(), entry("vidBBBBBBBB")),
            ("occ-3".to_string(), entry("vidAAAAAAAA")),
        ];

        let plan = plan_playlist_snapshot(snapshot.clone(), true, PLAYLIST_SNAPSHOT_LIMIT);
        assert!(plan.authoritative);
        assert_eq!(
            plan.occurrences,
            vec![
                occ("occ-1", "vidAAAAAAAA"),
                occ("occ-2", "vidBBBBBBBB"),
                occ("occ-3", "vidAAAAAAAA"),
            ]
        );
        assert_eq!(
            discovered(&plan),
            vec![
                ("vidAAAAAAAA".to_string(), Some(1)),
                ("vidBBBBBBBB".to_string(), Some(2)),
            ]
        );
        assert_eq!(plan.position_of("vidBBBBBBBB"), Some(2));
        assert_eq!(plan.position_of("vidCCCCCCCC"), None);

        // Reordering two appearances of one video keeps both occurrences and one discovery.
        let reordered = vec![
            ("occ-2".to_string(), entry("vidBBBBBBBB")),
            ("occ-3".to_string(), entry("vidAAAAAAAA")),
            ("occ-1".to_string(), entry("vidAAAAAAAA")),
        ];
        let plan = plan_playlist_snapshot(reordered, true, PLAYLIST_SNAPSHOT_LIMIT);
        assert!(plan.authoritative);
        assert_eq!(
            plan.occurrences,
            vec![
                occ("occ-2", "vidBBBBBBBB"),
                occ("occ-3", "vidAAAAAAAA"),
                occ("occ-1", "vidAAAAAAAA"),
            ]
        );
        assert_eq!(
            discovered(&plan),
            vec![
                ("vidBBBBBBBB".to_string(), Some(1)),
                ("vidAAAAAAAA".to_string(), Some(2)),
            ]
        );

        // A replayed page token repeats occurrence IDs and loses authority without duplicates.
        let mut replayed = snapshot.clone();
        replayed.extend(snapshot.clone());
        let plan = plan_playlist_snapshot(replayed, true, PLAYLIST_SNAPSHOT_LIMIT);
        assert!(!plan.authoritative);
        assert_eq!(plan.occurrences.len(), 3);
        assert_eq!(plan.discoveries.len(), 2);

        // Interrupted, truncated or malformed snapshots are never authoritative.
        let interrupted = plan_playlist_snapshot(snapshot.clone(), false, PLAYLIST_SNAPSHOT_LIMIT);
        assert!(!interrupted.authoritative);
        assert_eq!(interrupted.occurrences.len(), 3);
        assert!(!plan_playlist_snapshot(snapshot, true, 3).authoritative);
        let blank = plan_playlist_snapshot(
            vec![(" ".to_string(), entry("vidCCCCCCCC"))],
            true,
            PLAYLIST_SNAPSHOT_LIMIT,
        );
        assert!(!blank.authoritative);
        assert!(blank.occurrences.is_empty());
    }

    #[test]
    fn youtube_atom_xml_parses_entries_and_shorts() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
        <feed xmlns:yt="http://www.youtube.com/xml/schemas/2015" xmlns:media="http://search.yahoo.com/mrss/">
          <entry>
            <yt:videoId>dQw4w9WgXcQ</yt:videoId>
            <title>Full Video &amp; Demo</title>
            <link rel="alternate" href="https://www.youtube.com/watch?v=dQw4w9WgXcQ"/>
            <published>2026-12-01T12:00:00+00:00</published>
            <media:group>
              <media:thumbnail url="https://i.ytimg.com/vi/dQw4w9WgXcQ/hqdefault.jpg"/>
              <media:description>Line 1</media:description>
            </media:group>
          </entry>
          <entry>
            <yt:videoId>abc12345678</yt:videoId>
            <title>Quick Short</title>
            <link rel="alternate" href="https://www.youtube.com/shorts/abc12345678"/>
            <published>2026-12-02T10:00:00+00:00</published>
          </entry>
        </feed>"#;

        let parsed = FeedsDomain::parse_youtube_atom_xml(xml);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].video_id, "dQw4w9WgXcQ");
        assert_eq!(parsed[0].title, "Full Video & Demo");
        assert!(!parsed[0].is_short);
        assert_eq!(
            parsed[0].thumbnail_url.as_deref(),
            Some("https://i.ytimg.com/vi/dQw4w9WgXcQ/hqdefault.jpg")
        );
        assert_eq!(parsed[1].video_id, "abc12345678");
        assert!(parsed[1].is_short);
    }

    #[test]
    fn channel_filters_enforce_shorts_cutoff_and_regex() {
        let cfg = FeedsDomainConfig::default();
        let now = Utc::now();
        let ch = YouTubeChannelRow {
            channel_id: "UC1234567890123456789012".into(),
            account_id: None,
            source: "oauth_subscription".into(),
            title: "Tech".into(),
            handle: None,
            channel_url: "https://www.youtube.com/channel/UC1234567890123456789012".into(),
            thumbnail_url: None,
            description: None,
            subscribed_at: None,
            download_enabled: true,
            still_subscribed: true,
            catalog_item_id: None,
            quality_override: None,
            container_override: None,
            root_path_override: None,
            skip_shorts: Some(true),
            min_duration_secs: None,
            max_duration_secs: None,
            title_include_regex: Some("(?i)rust".into()),
            title_exclude_regex: Some("(?i)teaser".into()),
            retention_days: None,
            max_videos_keep: None,
            download_after: Some(now - ChronoDuration::days(1)),
            last_polled_at: None,
            last_video_published_at: None,
            last_error: None,
            downloaded_count: 0,
            queued_count: 0,
            created_at: now,
            updated_at: now,
            preset_id: None,
            source_kind: "channel".into(),
            playlist_id: None,
            playlist_url: None,
            video_codec_override: None,
            audio_format_override: None,
            folder_template_override: None,
            season_folder_template_override: None,
            filename_template_override: None,
            episode_numbering_mode: None,
            download_artwork: None,
            fanart_url: None,
            plex_section_key: None,
            custom_format_selector: None,
            bucket_id: None,
        };

        let short_entry = YouTubeAtomEntry {
            video_id: "1".into(),
            title: "Rust Short".into(),
            url: "https://www.youtube.com/shorts/1".into(),
            published_at: Some(now),
            thumbnail_url: None,
            description: None,
            is_short: true,
        };
        assert_eq!(
            evaluate_channel_filters(&cfg, &ch, &short_entry, false).unwrap_err(),
            "short_filtered"
        );

        let old_entry = YouTubeAtomEntry {
            video_id: "2".into(),
            title: "Rust Old".into(),
            url: "https://www.youtube.com/watch?v=2".into(),
            published_at: Some(now - ChronoDuration::days(5)),
            thumbnail_url: None,
            description: None,
            is_short: false,
        };
        assert_eq!(
            evaluate_channel_filters(&cfg, &ch, &old_entry, false).unwrap_err(),
            "before_cutoff"
        );
        assert!(evaluate_channel_filters(&cfg, &ch, &old_entry, true).is_ok());

        let excluded_entry = YouTubeAtomEntry {
            video_id: "3".into(),
            title: "Rust Teaser".into(),
            url: "https://www.youtube.com/watch?v=3".into(),
            published_at: Some(now),
            thumbnail_url: None,
            description: None,
            is_short: false,
        };
        assert_eq!(
            evaluate_channel_filters(&cfg, &ch, &excluded_entry, false).unwrap_err(),
            "exclude_regex_matched"
        );

        let good_entry = YouTubeAtomEntry {
            video_id: "4".into(),
            title: "Rust Deep Dive".into(),
            url: "https://www.youtube.com/watch?v=4".into(),
            published_at: Some(now),
            thumbnail_url: None,
            description: None,
            is_short: false,
        };
        assert!(evaluate_channel_filters(&cfg, &ch, &good_entry, false).is_ok());
    }

    #[test]
    fn build_yt_dlp_args_enforces_url_safety_and_quality_profiles() {
        let cfg = FeedsDomainConfig::default();
        assert!(build_yt_dlp_args(
            &cfg,
            "1080p",
            "mkv",
            Some(65),
            None,
            "/tmp/%(id)s.%(ext)s",
            "file:///etc/passwd"
        )
        .is_err());

        let args = build_yt_dlp_args(
            &cfg,
            "2160p",
            "mkv",
            Some(65),
            None,
            "/tmp/%(id)s.%(ext)s",
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
        )
        .unwrap();
        assert!(args.contains(&"bestvideo[height<=2160]+bestaudio/best[height<=2160]".to_string()));
        assert!(args.contains(&"--sponsorblock-mark".to_string()));
        assert!(args.contains(&"!is_live & !is_upcoming & duration >= 65".to_string()));
        let len = args.len();
        assert_eq!(args[len - 2], "--");
        assert_eq!(args[len - 1], "https://www.youtube.com/watch?v=dQw4w9WgXcQ");

        let audio_args = build_yt_dlp_args(
            &cfg,
            "audio",
            "mp4",
            None,
            None,
            "/tmp/%(id)s.%(ext)s",
            "https://youtu.be/dQw4w9WgXcQ",
        )
        .unwrap();
        assert!(audio_args.contains(&"-x".to_string()));
        assert!(audio_args.contains(&"mp3".to_string()));
    }

    #[test]
    fn pkce_challenge_and_plex_paths_are_deterministic_and_xml_safe() {
        let challenge = pkce_s256_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk");
        assert_eq!(challenge, "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");

        let dt = DateTime::parse_from_rfc3339("2026-12-02T15:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let p = plan_plex_output_path(
            Path::new("/media/feeds"),
            Some("Veritasium"),
            "Why <Physics> & Math?",
            "abc123",
            Some(dt),
            "mkv",
        );
        assert!(p.to_string_lossy().contains("Season 2026"));
        assert!(p.to_string_lossy().contains("S2026E1202"));
        assert!(p.to_string_lossy().ends_with("[abc123].mkv"));

        let nfo = render_episode_nfo("A & B <test>", "vid1", Some(dt), Some("Plot \"quote\""));
        assert!(nfo.contains("A &amp; B &lt;test&gt;"));
        assert!(nfo.contains("Plot &quot;quote&quot;"));
    }

    #[test]
    fn derive_video_id_parses_youtube_variants_and_generic_urls() {
        assert_eq!(
            derive_video_id_from_url("https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=10"),
            ("dQw4w9WgXcQ".into(), "youtube".into())
        );
        assert_eq!(
            derive_video_id_from_url("https://youtu.be/abc12345678"),
            ("abc12345678".into(), "youtube".into())
        );
        assert_eq!(
            derive_video_id_from_url("https://www.youtube.com/shorts/xyz98765432"),
            ("xyz98765432".into(), "youtube".into())
        );
        let (gid, gext) = derive_video_id_from_url("https://vimeo.com/123456");
        assert!(gid.starts_with("ytdlp-"));
        assert_eq!(gext, "yt-dlp");
    }

    #[tokio::test]
    async fn youtube_grab_queues_unsaved_search_results_and_preserves_existing_metadata() {
        let db = Database::open_in_memory().unwrap();
        let engine = YouTubeEngine::new(
            FeedsDomainConfig::default(),
            db.clone(),
            EventBus::default(),
        );
        let grab = |v| engine.grab_video_or_url(serde_json::from_value(v).unwrap());
        let vid = "Ho8329UT1PU";
        let url = format!("https://www.youtube.com/watch?v={vid}");
        assert!(matches!(
            grab(json!({"video_id":vid})).await,
            Err(MonarrError::NotFound(_))
        ));
        for invalid in [
            "https://youtu.be/abc12345678",
            "https://notyoutube.com/watch?v=Ho8329UT1PU",
            "http://127.0.0.1/watch?v=Ho8329UT1PU",
        ] {
            assert!(grab(json!({"video_id":vid,"url":invalid})).await.is_err());
        }
        assert_eq!(
            db.list_youtube_videos(None, None, None, 10, 0)
                .await
                .unwrap()
                .1,
            0
        );
        let response =
            grab(json!({"video_id":vid, "url":url, "title":"Selected upload", "quality":"720p"}))
                .await
                .unwrap();
        assert_eq!(response["queued"], true);
        let video = &response["video"];
        assert_eq!(video["video_id"], vid);
        assert_eq!(video["status"], "queued");
        assert_eq!(video["title"], "Selected upload");
        assert_eq!(video["webpage_url"], url);
        assert!(video["channel_id"].is_null());
        let again =
            grab(json!({"video_id":vid, "url":format!("https://youtu.be/{vid}"), "title":"Other"}))
                .await
                .unwrap();
        assert_eq!(again["video"]["webpage_url"], url);
        assert_eq!(again["video"]["quality_label"], "720p");
        assert_eq!(again["video"]["title"], "Selected upload");
        let quick = grab(json!({"url":"https://vimeo.com/123456"}))
            .await
            .unwrap();
        assert_eq!(quick["video"]["extractor"], "yt-dlp");
    }

    #[tokio::test]
    async fn oauth_client_secret_uses_vault_and_migrates_legacy_kv_plaintext() {
        let db = Database::open_in_memory().unwrap();
        let vault = SecretVault::ephemeral();
        let events = EventBus::default();
        let engine = YouTubeEngine::with_vault(
            FeedsDomainConfig::default(),
            db.clone(),
            events,
            vault.clone(),
        );

        // Save OAuth config via engine -> must encrypt in vault and NOT store plaintext in kv_settings.
        let saved = engine
            .save_oauth_config(OAuthConfigSaveReq {
                client_id: "cid-123".into(),
                client_secret: Some("super-secret-oauth".into()),
                redirect_uri: Some("http://localhost:8080/cb".into()),
                default_download_enabled: Some(true),
                auto_poll_enabled: Some(false),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(saved["client_secret_configured"], true);

        let saved_from_json = engine
            .save_oauth_config(OAuthConfigSaveReq {
                client_json: Some(
                    r#"{"web":{"client_id":"cid-json","client_secret":"GOCSPX-jsonsec","redirect_uris":["http://localhost:8787/api/v1/youtube/oauth/callback"]}}"#.into(),
                ),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(saved_from_json["client_id"], "cid-json");
        assert_eq!(saved_from_json["client_type"], "web");
        assert_eq!(saved_from_json["client_secret_configured"], true);
        let resolved_json = engine.resolve_oauth_creds().await;
        assert_eq!(resolved_json.client_id, "cid-json");
        assert_eq!(resolved_json.client_secret, "GOCSPX-jsonsec");
        assert_eq!(resolved_json.client_type.as_deref(), Some("web"));

        // Restore original for remaining assertions in this test
        engine
            .save_oauth_config(OAuthConfigSaveReq {
                client_id: "cid-123".into(),
                client_secret: Some("super-secret-oauth".into()),
                redirect_uri: Some("http://localhost:8080/cb".into()),
                default_download_enabled: Some(true),
                auto_poll_enabled: Some(false),
                ..Default::default()
            })
            .await
            .unwrap();

        let raw_kv = db.get_kv(KV_OAUTH_CFG_KEY).await.unwrap().unwrap();
        assert!(!raw_kv.to_string().contains("super-secret-oauth"));
        assert!(db
            .get_vault_secret_blob(VAULT_OAUTH_SECRET_KEY)
            .await
            .unwrap()
            .is_some());

        let resolved = engine.resolve_oauth_creds().await;
        assert_eq!(resolved.client_id, "cid-123");
        assert_eq!(resolved.client_secret, "super-secret-oauth");

        // Legacy plaintext in kv_settings -> fallback read + auto-scrub to vault.
        let db2 = Database::open_in_memory().unwrap();
        db2.set_kv(
            KV_OAUTH_CFG_KEY,
            &json!({
                "client_id": "legacy-cid",
                "client_secret": "legacy-plaintext-secret",
                "redirect_uri": null
            }),
        )
        .await
        .unwrap();
        let engine2 = YouTubeEngine::with_vault(
            FeedsDomainConfig::default(),
            db2.clone(),
            EventBus::default(),
            vault,
        );
        let resolved2 = engine2.resolve_oauth_creds().await;
        assert_eq!(resolved2.client_id, "legacy-cid");
        assert_eq!(resolved2.client_secret, "legacy-plaintext-secret");

        let scrubbed_kv = db2.get_kv(KV_OAUTH_CFG_KEY).await.unwrap().unwrap();
        assert!(!scrubbed_kv.to_string().contains("legacy-plaintext-secret"));
        assert!(db2
            .get_vault_secret_blob(VAULT_OAUTH_SECRET_KEY)
            .await
            .unwrap()
            .is_some());
    }

    #[test]
    fn preset_inheritance_template_variables_and_codec_builder_match_nas_contract() {
        let cfg = FeedsDomainConfig {
            allowed_output_roots: vec![PathBuf::from("/data/Library/kids/tv")],
            ..Default::default()
        };

        let chain = presets::builtin_preset_chain("preset-kids-tv-720p-h264");
        assert_eq!(chain.len(), 2);
        let mut spec = presets::ResolvedDownloadSpec::resolve(&cfg, &chain, None);
        spec.output_root = PathBuf::from("/data/Library/kids/tv");

        presets::validate_output_root(&cfg, &spec.output_root, &[]).unwrap();
        assert!(presets::validate_output_root(&cfg, Path::new("/etc/evil"), &[]).is_err());

        let dt = DateTime::parse_from_rfc3339("2026-04-15T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let ctx = presets::TemplateContext {
            subscription_name: "Ms Rachel".into(),
            uploader: "Ms Rachel".into(),
            title: "Learn to Talk with Ms Rachel".into(),
            uid: "dQw4w9WgXcQ".into(),
            ext: "mp4".into(),
            published_at: dt,
            season: 2026,
            episode: 415,
            episode_numbering_mode: spec.episode_numbering_mode.clone(),
            playlist_index: None,
            playlist_title: None,
        };
        let vars = ctx.evaluate_variables();
        assert_eq!(
            vars.get("subscription_name").map(String::as_str),
            Some("Ms Rachel")
        );
        assert_eq!(vars.get("upload_year").map(String::as_str), Some("2026"));
        assert_eq!(
            vars.get("upload_month_padded").map(String::as_str),
            Some("04")
        );
        assert_eq!(
            vars.get("upload_day_padded").map(String::as_str),
            Some("15")
        );
        assert_eq!(
            vars.get("upload_date_standardized").map(String::as_str),
            Some("2026-04-15")
        );
        assert_eq!(vars.get("season_padded").map(String::as_str), Some("2026"));
        assert_eq!(vars.get("episode_padded").map(String::as_str), Some("0415"));
        assert_eq!(vars.get("uploader").map(String::as_str), Some("Ms Rachel"));

        let out_path = presets::render_output_path(&spec, &ctx).unwrap();
        assert_eq!(
            out_path,
            PathBuf::from(
                "/data/Library/kids/tv/Ms Rachel/Season 2026/s2026.e0415 - Learn to Talk with Ms Rachel [dQw4w9WgXcQ].mp4"
            )
        );

        let args = presets::build_yt_dlp_args_from_spec(
            &cfg,
            &spec,
            "/data/Library/kids/tv/.staging/%(id)s.%(ext)s",
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            None,
            false,
            true,
        )
        .unwrap();
        assert!(args.contains(
            &"bestvideo[height<=720][vcodec^=avc1]+bestaudio[ext=m4a]/best[height<=720][ext=mp4]/best"
                .to_string()
        ));
        assert!(args.contains(&"--merge-output-format".to_string()));
        assert!(args.contains(&"mp4".to_string()));
        assert!(args
            .iter()
            .any(|a| a.starts_with("after_move:MONARR_META|")));

        // Audio podcast preset supports m4a/opus/flac/mp3
        let audio_chain = presets::builtin_preset_chain("preset-audio-podcast");
        let mut audio_spec = presets::ResolvedDownloadSpec::resolve(&cfg, &audio_chain, None);
        audio_spec.audio_format = "opus".into();
        let audio_args = presets::build_yt_dlp_args_from_spec(
            &cfg,
            &audio_spec,
            "/tmp/%(id)s.%(ext)s",
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            None,
            false,
            false,
        )
        .unwrap();
        assert!(audio_args.contains(&"--audio-format".to_string()));
        assert!(audio_args.contains(&"opus".to_string()));

        // Path traversal & dangerous flags rejected
        let mut bad_spec = spec.clone();
        bad_spec.filename_template = "../../etc/passwd".into();
        assert!(presets::render_output_path(&bad_spec, &ctx).is_err());

        let mut bad_args_spec = spec.clone();
        bad_args_spec.extra_yt_dlp_args = vec!["--exec".into(), "rm -rf /".into()];
        assert!(presets::build_yt_dlp_args_from_spec(
            &cfg,
            &bad_args_spec,
            "/tmp/%(id)s.%(ext)s",
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            None,
            false,
            false,
        )
        .is_err());

        for rejected in [
            vec!["https://evil.example/payload".to_string()],
            vec!["/etc/passwd".to_string()],
            vec!["--ignore-errors".to_string(), "/etc/passwd".to_string()],
            vec!["--ignore-errors=true".to_string()],
            vec!["--limit-rate".to_string()],
            vec!["--limit-rate".to_string(), "--exec=id".to_string()],
            vec!["--sponsorblock-api=http://127.0.0.1:8080/".to_string()],
            vec![
                "--sponsorblock-api".to_string(),
                "http://169.254.169.254/latest/meta-data/".to_string(),
            ],
            vec!["--sponsorblock-api=file:///etc/passwd".to_string()],
        ] {
            let mut rejected_spec = spec.clone();
            rejected_spec.extra_yt_dlp_args = rejected.clone();
            assert!(
                presets::build_yt_dlp_args_from_spec(
                    &cfg,
                    &rejected_spec,
                    "/tmp/%(id)s.%(ext)s",
                    "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
                    None,
                    false,
                    false,
                )
                .is_err(),
                "expected extra_yt_dlp_args to fail closed: {rejected:?}"
            );
        }

        let mut ok_args_spec = spec.clone();
        ok_args_spec.extra_yt_dlp_args = vec![
            "--limit-rate".into(),
            "2M".into(),
            "--retries=3".into(),
            "--ignore-errors".into(),
            "--sponsorblock-api=https://sponsor.ajay.app".into(),
        ];
        let ok_args = presets::build_yt_dlp_args_from_spec(
            &cfg,
            &ok_args_spec,
            "/tmp/%(id)s.%(ext)s",
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            None,
            false,
            false,
        )
        .unwrap();
        assert!(ok_args.contains(&"--retries=3".to_string()));
        assert!(ok_args.contains(&"--sponsorblock-api=https://sponsor.ajay.app".to_string()));

        // YAML preset loader & ffmpeg remux args
        let yaml = r#"
presets:
  My Custom 720p:
    name: My Custom 720p
    parent_preset_id: preset-kids-tv-720p-h264
    audio_format: m4a
    container: mp4
"#;
        let parsed_yaml = presets::parse_yaml_presets(yaml).unwrap();
        assert_eq!(parsed_yaml.len(), 1);
        assert_eq!(parsed_yaml[0].name, "My Custom 720p");

        let ff_args = presets::build_ffmpeg_remux_args(
            Path::new("/tmp/in.mkv"),
            Path::new("/tmp/out.mp4"),
            "mp4",
            Some(Path::new("/tmp/sub.vtt")),
        );
        assert!(ff_args.contains(&"+faststart".to_string()));
        assert!(ff_args.contains(&"mov_text".to_string()));

        // Detailed NFO XML & artwork sidecars
        let tvshow_nfo = presets::render_tvshow_nfo_detailed(
            "Ms Rachel & Friends",
            "UC123",
            Some("Kids <Show>"),
            true,
        );
        assert!(tvshow_nfo.contains("<thumb aspect=\"poster\">poster.jpg</thumb>"));
        assert!(tvshow_nfo.contains("<fanart>\n    <thumb>fanart.jpg</thumb>"));
        let ep_nfo = presets::render_episode_nfo_detailed(
            "Ep 1",
            "dQw4w9WgXcQ",
            Some(dt),
            2026,
            415,
            Some("Description"),
            Some("ep1-thumb.jpg"),
        );
        assert!(ep_nfo.contains("<season>2026</season>"));
        assert!(ep_nfo.contains("<episode>415</episode>"));
        assert!(ep_nfo.contains("<thumb>ep1-thumb.jpg</thumb>"));

        let sidecars =
            presets::plan_artwork_paths(Path::new("/data/Library/kids/tv/Ms Rachel"), &out_path);
        assert!(sidecars.poster.ends_with("poster.jpg"));
        assert!(sidecars.fanart.ends_with("fanart.jpg"));
        assert!(sidecars
            .episode_thumb
            .to_string_lossy()
            .ends_with("-thumb.jpg"));
    }

    #[tokio::test]
    async fn netscape_cookies_validation_and_vault_storage_work() {
        let valid_cookies = "# Netscape HTTP Cookie File\r\n\
            .youtube.com\tTRUE\t/\tTRUE\t1893456000\tSID\tabc123\r\n\
            #HttpOnly_.youtube.com\tTRUE\t/\tTRUE\t1893456000\tHSID\txyz789\r\n";
        let clean = validate_and_sanitize_netscape_cookies(valid_cookies).unwrap();
        assert!(clean.starts_with("# Netscape HTTP Cookie File\n"));
        assert!(clean.contains(".youtube.com\tTRUE\t/\tTRUE\t1893456000\tSID\tabc123"));
        assert!(!clean.contains('\r'));

        assert!(validate_and_sanitize_netscape_cookies("not a cookie file").is_err());
        assert!(
            validate_and_sanitize_netscape_cookies(".youtube.com\tBAD\t/\tTRUE\t123\tA\tB")
                .is_err()
        );
        assert!(validate_and_sanitize_netscape_cookies(
            ".youtube.com\tTRUE\t/\tTRUE\tnotnum\tA\tB"
        )
        .is_err());

        let db = Database::open_in_memory().unwrap();
        let engine = YouTubeEngine::with_vault(
            FeedsDomainConfig::default(),
            db.clone(),
            EventBus::default(),
            SecretVault::ephemeral(),
        );
        assert!(!engine.cookies_configured().await);
        let saved = engine.save_cookies_txt(valid_cookies).await.unwrap();
        assert_eq!(saved["entries"], 2);
        assert!(engine.cookies_configured().await);
        let loaded = engine.load_vault_cookies_txt().await.unwrap();
        assert!(loaded.contains("SID\tabc123"));
        engine.clear_cookies_txt().await.unwrap();
        assert!(!engine.cookies_configured().await);
    }

    #[tokio::test]
    async fn hardlink_safety_blocks_delete_and_retention_prunes_max_keep() {
        let db = Database::open_in_memory().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let ch_dir = root.join("KidsShow").join("Season 2026");
        std::fs::create_dir_all(&ch_dir).unwrap();

        let file_a = ch_dir.join("s2026.e0101 - Ep1 [vid11111111].mp4");
        let file_b = ch_dir.join("s2026.e0102 - Ep2 [vid22222222].mp4");
        let file_b_seed = root.join("seed_link.mp4");
        std::fs::write(&file_a, b"video-a").unwrap();
        std::fs::write(&file_b, b"video-b").unwrap();
        std::fs::hard_link(&file_b, &file_b_seed).unwrap();

        // Hardlinked file (nlink=2) must be refused by Policy
        let now_seed = Utc::now();
        db.seed_existing_downloaded_videos_batch(&[
            SeedDownloadedVideoInput {
                video_id: "vid11111111".into(),
                title: "Ep1".into(),
                status: "downloaded".into(),
                file_path: Some(file_a.to_string_lossy().to_string()),
                downloaded_at: Some(now_seed),
                ..Default::default()
            },
            SeedDownloadedVideoInput {
                video_id: "vid22222222".into(),
                title: "Ep2".into(),
                status: "downloaded".into(),
                file_path: Some(file_b.to_string_lossy().to_string()),
                downloaded_at: Some(now_seed),
                ..Default::default()
            },
        ])
        .await
        .unwrap();

        let err = recycle_and_commit_feed_output(
            &db,
            root,
            FeedSource::YouTube,
            "vid22222222",
            &file_b.to_string_lossy(),
            None,
            "manual_delete",
        )
        .await
        .map_err(FeedRemovalError::into_error)
        .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)));
        assert!(file_b.exists());

        // Unlinked file (nlink=1) is safely removed along with NFO
        let nfo_a = file_a.with_extension("nfo");
        std::fs::write(&nfo_a, "<episodedetails/>").unwrap();
        recycle_and_commit_feed_output(
            &db,
            root,
            FeedSource::YouTube,
            "vid11111111",
            &file_a.to_string_lossy(),
            None,
            "manual_delete",
        )
        .await
        .map_err(FeedRemovalError::into_error)
        .unwrap();
        assert!(!file_a.exists());
        assert!(!nfo_a.exists());

        // Retention max_videos_keep = 1 prunes older unlinked episode while keeping newest
        let cfg = FeedsDomainConfig {
            root_path: root.to_path_buf(),
            retention_days: 0,
            ..Default::default()
        };
        let engine = YouTubeEngine::new(cfg, db.clone(), EventBus::default());

        db.upsert_manual_youtube_channel(
            "UC_RET",
            "KidsShow",
            None,
            "https://www.youtube.com/channel/UC_RET",
            None,
            true,
            None,
        )
        .await
        .unwrap();
        db.update_youtube_channel(
            "UC_RET",
            YouTubeChannelPatch {
                max_videos_keep: Some(Some(1)),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        let ep_new = ch_dir.join("s2026.e0202 - New [vid33333333].mp4");
        let ep_old = ch_dir.join("s2026.e0201 - Old [vid44444444].mp4");
        std::fs::write(&ep_new, b"new").unwrap();
        std::fs::write(&ep_old, b"old").unwrap();

        let now = Utc::now();
        db.seed_existing_downloaded_videos_batch(&[
            SeedDownloadedVideoInput {
                video_id: "vid33333333".into(),
                channel_id: Some("UC_RET".into()),
                title: "New".into(),
                status: "downloaded".into(),
                file_path: Some(ep_new.to_string_lossy().to_string()),
                downloaded_at: Some(now),
                ..Default::default()
            },
            SeedDownloadedVideoInput {
                video_id: "vid44444444".into(),
                channel_id: Some("UC_RET".into()),
                title: "Old".into(),
                status: "downloaded".into(),
                file_path: Some(ep_old.to_string_lossy().to_string()),
                downloaded_at: Some(now - ChronoDuration::days(10)),
                ..Default::default()
            },
        ])
        .await
        .unwrap();

        let pruned = engine.apply_retention().await.unwrap();
        assert_eq!(pruned, 1);
        assert!(ep_new.exists());
        assert!(!ep_old.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn removal_refuses_in_root_aliases_without_touching_the_owner() {
        let db = Database::open_in_memory().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let real = root.join("protected");
        std::fs::create_dir(&real).unwrap();
        let media = real.join("episode.mp4");
        let info = real.join("episode.nfo");
        std::fs::write(&media, b"other subscription").unwrap();
        std::fs::write(&info, b"owned elsewhere").unwrap();
        let alias = root.join("episode.mp4");
        let redirect = root.join("other");
        std::os::unix::fs::symlink(&media, &alias).unwrap();
        std::os::unix::fs::symlink(&real, &redirect).unwrap();
        let redirect_ep = redirect.join("episode.mp4");
        let now = Utc::now();
        db.seed_existing_downloaded_videos_batch(&[
            SeedDownloadedVideoInput {
                video_id: "vidalias0001".into(),
                title: "Alias".into(),
                status: "downloaded".into(),
                file_path: Some(alias.to_string_lossy().to_string()),
                downloaded_at: Some(now),
                ..Default::default()
            },
            SeedDownloadedVideoInput {
                video_id: "vidredir0001".into(),
                title: "Redirect".into(),
                status: "downloaded".into(),
                file_path: Some(redirect_ep.to_string_lossy().to_string()),
                downloaded_at: Some(now),
                ..Default::default()
            },
        ])
        .await
        .unwrap();
        for (vid, candidate) in [("vidalias0001", alias), ("vidredir0001", redirect_ep)] {
            assert!(recycle_and_commit_feed_output(
                &db,
                root,
                FeedSource::YouTube,
                vid,
                &candidate.to_string_lossy(),
                None,
                "manual_delete",
            )
            .await
            .map_err(FeedRemovalError::into_error)
            .is_err());
            assert_eq!(std::fs::read(&media).unwrap(), b"other subscription");
            assert_eq!(std::fs::read(&info).unwrap(), b"owned elsewhere");
        }
    }

    #[tokio::test]
    async fn removal_refuses_missing_root_or_target_and_keeps_similar_prefix_sidecars() {
        let db = Database::open_in_memory().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let dir = root.join("Show").join("Season 2026");
        std::fs::create_dir_all(&dir).unwrap();
        let ep1 = dir.join("Ep1.mp4");
        std::fs::write(&ep1, b"ep1").unwrap();
        let owned = ["Ep1.nfo", "Ep1-thumb.jpg", "Ep1.en.vtt", "Ep1.de.srt"];
        let unowned = [
            "Ep10.mp4",
            "Ep10.nfo",
            "Ep10-thumb.jpg",
            "Ep10.en.vtt",
            "Ep1.part2.en.vtt",
            "Ep1 commentary.en.srt",
            "Ep1.en.vtt.bak",
            "Ep1.fr.vtt",
        ];
        for name in owned.iter().chain(unowned.iter()) {
            std::fs::write(dir.join(name), name.as_bytes()).unwrap();
        }
        // An owned name whose inode is shared elsewhere stays put.
        std::fs::hard_link(dir.join("Ep1.fr.vtt"), root.join("shared.fr.vtt")).unwrap();

        let gone = dir.join("Gone.mp4");
        let now = Utc::now();
        db.seed_existing_downloaded_videos_batch(&[
            SeedDownloadedVideoInput {
                video_id: "videp1_rm001".into(),
                title: "Ep1".into(),
                status: "downloaded".into(),
                file_path: Some(ep1.to_string_lossy().to_string()),
                downloaded_at: Some(now),
                ..Default::default()
            },
            SeedDownloadedVideoInput {
                video_id: "vidgone00001".into(),
                title: "Gone".into(),
                status: "downloaded".into(),
                file_path: Some(gone.to_string_lossy().to_string()),
                downloaded_at: Some(now),
                ..Default::default()
            },
        ])
        .await
        .unwrap();

        // Lost mount means the configured root is absent.
        let err = recycle_and_commit_feed_output(
            &db,
            &root.join("unmounted"),
            FeedSource::YouTube,
            "videp1_rm001",
            &ep1.to_string_lossy(),
            None,
            "manual_delete",
        )
        .await
        .map_err(FeedRemovalError::into_error)
        .unwrap_err();
        assert!(matches!(err, MonarrError::Storage(_)));
        // A missing target under a present root (an empty mountpoint) also errors and
        // must not sweep sidecars that share its stem.
        std::fs::write(dir.join("Gone.nfo"), b"gone").unwrap();
        let err = recycle_and_commit_feed_output(
            &db,
            root,
            FeedSource::YouTube,
            "vidgone00001",
            &gone.to_string_lossy(),
            None,
            "manual_delete",
        )
        .await
        .map_err(FeedRemovalError::into_error)
        .unwrap_err();
        assert!(matches!(err, MonarrError::Storage(_)));
        assert!(dir.join("Gone.nfo").exists());
        assert!(ep1.exists());
        for name in owned {
            assert!(
                dir.join(name).exists(),
                "{name} touched by a failed removal"
            );
        }

        recycle_and_commit_feed_output(
            &db,
            root,
            FeedSource::YouTube,
            "videp1_rm001",
            &ep1.to_string_lossy(),
            None,
            "manual_delete",
        )
        .await
        .map_err(FeedRemovalError::into_error)
        .unwrap();
        assert!(!ep1.exists());
        for name in owned {
            assert!(!dir.join(name).exists(), "{name} should be removed");
        }
        for name in unowned {
            assert_eq!(
                std::fs::read(dir.join(name)).unwrap(),
                name.as_bytes(),
                "{name} must survive"
            );
        }
    }

    #[tokio::test]
    async fn retention_and_manual_delete_count_only_recorded_removals() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let dir = root.join("Show").join("Season 2026");
        std::fs::create_dir_all(&dir).unwrap();
        let db = Database::open_in_memory().unwrap();
        db.upsert_manual_youtube_channel(
            "UC_MISS",
            "Show",
            None,
            "https://www.youtube.com/channel/UC_MISS",
            None,
            true,
            None,
        )
        .await
        .unwrap();
        let old = Utc::now() - ChronoDuration::days(90);
        let seed = |id: &str, path: &Path| SeedDownloadedVideoInput {
            video_id: id.into(),
            channel_id: Some("UC_MISS".into()),
            title: id.into(),
            status: "downloaded".into(),
            file_path: Some(path.to_string_lossy().to_string()),
            downloaded_at: Some(old),
            ..Default::default()
        };
        let missing = dir.join("missing [vidmissing01].mp4");
        let present = dir.join("present [vidpresent01].mp4");
        std::fs::write(&present, b"present").unwrap();
        db.seed_existing_downloaded_videos_batch(&[
            seed("vidmissing01", &missing),
            seed("vidpresent01", &present),
        ])
        .await
        .unwrap();
        let status = |id: &'static str| {
            let db = db.clone();
            async move { db.get_youtube_video(id).await.unwrap().unwrap().status }
        };
        let engine_at = |root_path: PathBuf| {
            YouTubeEngine::new(
                FeedsDomainConfig {
                    root_path,
                    retention_days: 30,
                    ..Default::default()
                },
                db.clone(),
                EventBus::default(),
            )
        };

        // Lost mount prunes nothing and relabels nothing.
        let unmounted = engine_at(root.join("unmounted"));
        assert_eq!(unmounted.apply_retention().await.unwrap(), 0);
        assert_eq!(std::fs::read(&present).unwrap(), b"present");

        let engine = engine_at(root.to_path_buf());
        let err = engine
            .video_action("vidmissing01", "delete_file")
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Storage(_)));
        assert_eq!(status("vidmissing01").await, "downloaded");

        // A second subscription can refer to the very same single-link file.
        db.seed_existing_downloaded_videos_batch(&[seed("vidshared001", &present)])
            .await
            .unwrap();
        assert_eq!(engine.apply_retention().await.unwrap(), 0);
        assert!(engine
            .video_action("vidpresent01", "delete_file")
            .await
            .is_err());
        assert_eq!(std::fs::read(&present).unwrap(), b"present");
        assert_eq!(status("vidpresent01").await, "downloaded");
        assert_eq!(status("vidshared001").await, "downloaded");
        assert!(db
            .set_youtube_video_status("vidshared001", "deleted", Some("fixture released"))
            .await
            .unwrap());

        // Only the file that was really removed counts.
        assert_eq!(engine.apply_retention().await.unwrap(), 1);
        assert!(!present.exists());
        assert_eq!(status("vidpresent01").await, "deleted");
        assert_eq!(status("vidmissing01").await, "downloaded");

        // A catalog write failure after the unlink surfaces as an error, not a prune.
        // Restoring the unlinked bytes is P14-B staging work.
        let later = dir.join("later [vidlater0001].mp4");
        std::fs::write(&later, b"later").unwrap();
        db.seed_existing_downloaded_videos_batch(&[seed("vidlater0001", &later)])
            .await
            .unwrap();
        db.with_conn(|conn| {
            conn.execute_batch(
                "CREATE TRIGGER inject_fail BEFORE UPDATE ON youtube_videos
                 BEGIN SELECT RAISE(ABORT, 'injected'); END;",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();
        assert!(engine.apply_retention().await.is_err());
        assert_eq!(status("vidlater0001").await, "downloaded");
        assert_eq!(status("vidmissing01").await, "downloaded");
        assert_eq!(std::fs::read(&later).unwrap(), b"later");
    }

    #[tokio::test]
    async fn legacy_feed_path_without_media_id_is_blocked_when_in_media_files_or_subtitle_tracks() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let dir = root.join("Show").join("Season 2026");
        std::fs::create_dir_all(&dir).unwrap();
        let db = Database::open_in_memory().unwrap();
        let now = Utc::now();

        db.upsert_catalog_item(&CatalogItem {
            id: "cat-owned".into(),
            kind: MediaKind::Tv,
            title: "Owned Show".into(),
            year: Some(2026),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: root.to_path_buf(),
            status: "available".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();

        let active_path = dir.join("active.mp4");
        let superseded_path = dir.join("superseded.mp4");
        let held_path = dir.join("held.mp4");
        let sub_path = dir.join("tracked.en.vtt");
        for (p, bytes) in [
            (&active_path, b"active".as_slice()),
            (&superseded_path, b"superseded".as_slice()),
            (&held_path, b"held".as_slice()),
            (&sub_path, b"WEBVTT".as_slice()),
        ] {
            std::fs::write(p, bytes).unwrap();
        }

        let now_str = now.to_rfc3339();
        let active_str = active_path.to_string_lossy().to_string();
        let superseded_str = superseded_path.to_string_lossy().to_string();
        let held_str = held_path.to_string_lossy().to_string();
        let sub_str = sub_path.to_string_lossy().to_string();

        db.with_conn(move |conn| {
            for (mf_id, p, sup) in [
                ("mf-active", &active_str, 0i64),
                ("mf-sup", &superseded_str, 1i64),
                ("mf-held", &held_str, 2i64),
            ] {
                conn.execute(
                    "INSERT INTO media_files (id, catalog_item_id, path, size_bytes, dev, ino, quality_label, score, imported_at, superseded)
                     VALUES (?1, 'cat-owned', ?2, 6, 0, 0, '720p', 0, ?3, ?4)",
                    monarr_db::rusqlite::params![mf_id, p, now_str, sup],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            }
            conn.execute(
                "INSERT INTO subtitle_tracks (id, media_file_id, catalog_item_id, path, language, format, created_at, updated_at)
                 VALUES ('sub-1', 'mf-active', 'cat-owned', ?1, 'en', 'vtt', ?2, ?2)",
                monarr_db::rusqlite::params![sub_str, now_str],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            conn.execute(
                "INSERT INTO rss_feeds (id, title, feed_url, feed_kind, enabled, created_at, updated_at)
                 VALUES ('rss-f1', 'Feed 1', 'https://example.org/rss.xml', 'video_rss', 1, ?1, ?1)",
                monarr_db::rusqlite::params![now_str],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            conn.execute(
                "INSERT INTO rss_feed_items (id, feed_id, item_guid, title, media_url, status, file_path, media_file_id, created_at, updated_at)
                 VALUES ('rss-i-held', 'rss-f1', 'guid-held', 'Held', 'https://example.org/held.mp4', 'downloaded', ?1, NULL, ?2, ?2)",
                monarr_db::rusqlite::params![held_str, now_str],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            conn.execute(
                "INSERT INTO rss_feed_items (id, feed_id, item_guid, title, media_url, status, file_path, media_file_id, created_at, updated_at)
                 VALUES ('rss-i-sub', 'rss-f1', 'guid-sub', 'Sub', 'https://example.org/sub.vtt', 'downloaded', ?1, NULL, ?2, ?2)",
                monarr_db::rusqlite::params![sub_str, now_str],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        db.seed_existing_downloaded_videos_batch(&[
            SeedDownloadedVideoInput {
                video_id: "vidactive001".into(),
                title: "Active".into(),
                status: "downloaded".into(),
                file_path: Some(active_path.to_string_lossy().to_string()),
                downloaded_at: Some(now),
                ..Default::default()
            },
            SeedDownloadedVideoInput {
                video_id: "vidsup000001".into(),
                title: "Superseded".into(),
                status: "downloaded".into(),
                file_path: Some(superseded_path.to_string_lossy().to_string()),
                downloaded_at: Some(now),
                ..Default::default()
            },
        ])
        .await
        .unwrap();

        for (source, id, p) in [
            (FeedSource::YouTube, "vidactive001", &active_path),
            (FeedSource::YouTube, "vidsup000001", &superseded_path),
            (FeedSource::Rss, "rss-i-held", &held_path),
            (FeedSource::Rss, "rss-i-sub", &sub_path),
        ] {
            let err = recycle_and_commit_feed_output(
                &db,
                root,
                source,
                id,
                &p.to_string_lossy(),
                None,
                "manual_delete",
            )
            .await
            .map_err(FeedRemovalError::into_error)
            .unwrap_err();
            assert!(
                matches!(err, MonarrError::Policy(_)),
                "expected Policy error for {id}, got {err:?}"
            );
            assert!(p.exists(), "{} should not be deleted", p.display());
        }
    }

    #[tokio::test]
    async fn exact_sidecar_cleanup_guards_against_different_catalog_or_feed_owner() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let dir = root.join("Show").join("Season 2026");
        std::fs::create_dir_all(&dir).unwrap();
        let db = Database::open_in_memory().unwrap();
        let now = Utc::now();
        let now_str = now.to_rfc3339();

        db.upsert_catalog_item(&CatalogItem {
            id: "cat-other".into(),
            kind: MediaKind::Tv,
            title: "Other Show".into(),
            year: Some(2026),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: root.to_path_buf(),
            status: "available".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();

        // Case 1: Ep1.en.vtt (subtitle_tracks) and Ep1-thumb.jpg (catalog_artwork) belong to cat-other,
        // while Ep1.nfo and Ep1.de.srt are unowned sidecars of Ep1.mp4.
        let ep1 = dir.join("Ep1.mp4");
        let ep1_nfo = dir.join("Ep1.nfo");
        let ep1_srt = dir.join("Ep1.de.srt");
        let ep1_vtt = dir.join("Ep1.en.vtt");
        let ep1_thumb = dir.join("Ep1-thumb.jpg");
        for p in [&ep1, &ep1_nfo, &ep1_srt, &ep1_vtt, &ep1_thumb] {
            std::fs::write(p, b"data").unwrap();
        }

        // Case 2: Ep2.mp4 (youtube) shares stem Ep2 with Ep2.mkv (rss_feed_items, still downloaded).
        let ep2_yt = dir.join("Ep2.mp4");
        let ep2_rss = dir.join("Ep2.mkv");
        let ep2_nfo = dir.join("Ep2.nfo");
        let ep2_vtt = dir.join("Ep2.en.vtt");
        for p in [&ep2_yt, &ep2_rss, &ep2_nfo, &ep2_vtt] {
            std::fs::write(p, b"ep2").unwrap();
        }

        // Case 3: Ep3.mp4 (youtube) shares stem Ep3 with Ep3.mkv (media_files).
        let ep3_yt = dir.join("Ep3.mp4");
        let ep3_cat = dir.join("Ep3.mkv");
        let ep3_nfo = dir.join("Ep3.nfo");
        for p in [&ep3_yt, &ep3_cat, &ep3_nfo] {
            std::fs::write(p, b"ep3").unwrap();
        }

        let ep1_vtt_str = ep1_vtt.to_string_lossy().to_string();
        let ep1_thumb_str = ep1_thumb.to_string_lossy().to_string();
        let ep2_rss_str = ep2_rss.to_string_lossy().to_string();
        let ep3_cat_str = ep3_cat.to_string_lossy().to_string();
        let dummy_cat_str = dir.join("OtherShow.mp4").to_string_lossy().to_string();

        db.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO media_files (id, catalog_item_id, path, size_bytes, dev, ino, quality_label, score, imported_at, superseded)
                 VALUES ('mf-other-1', 'cat-other', ?1, 4, 0, 0, '720p', 0, ?2, 0)",
                monarr_db::rusqlite::params![dummy_cat_str, now_str],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            conn.execute(
                "INSERT INTO media_files (id, catalog_item_id, path, size_bytes, dev, ino, quality_label, score, imported_at, superseded)
                 VALUES ('mf-other-ep3', 'cat-other', ?1, 3, 0, 0, '720p', 0, ?2, 0)",
                monarr_db::rusqlite::params![ep3_cat_str, now_str],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            conn.execute(
                "INSERT INTO subtitle_tracks (id, media_file_id, catalog_item_id, path, language, format, created_at, updated_at)
                 VALUES ('sub-other-1', 'mf-other-1', 'cat-other', ?1, 'en', 'vtt', ?2, ?2)",
                monarr_db::rusqlite::params![ep1_vtt_str, now_str],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            conn.execute(
                "INSERT INTO catalog_artwork (catalog_item_id, kind, season_number, source, source_ref, updated_at)
                 VALUES ('cat-other', 'poster', -1, 'sidecar', ?1, ?2)",
                monarr_db::rusqlite::params![ep1_thumb_str, now_str],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            conn.execute(
                "INSERT INTO rss_feeds (id, title, feed_url, feed_kind, enabled, created_at, updated_at)
                 VALUES ('rss-f2', 'Feed 2', 'https://example.org/rss2.xml', 'video_rss', 1, ?1, ?1)",
                monarr_db::rusqlite::params![now_str],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            conn.execute(
                "INSERT INTO rss_feed_items (id, feed_id, item_guid, title, media_url, status, file_path, media_file_id, created_at, updated_at)
                 VALUES ('rss-i-ep2', 'rss-f2', 'guid-ep2', 'Ep2 RSS', 'https://example.org/ep2.mkv', 'downloaded', ?1, NULL, ?2, ?2)",
                monarr_db::rusqlite::params![ep2_rss_str, now_str],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        db.seed_existing_downloaded_videos_batch(&[
            SeedDownloadedVideoInput {
                video_id: "videp1000001".into(),
                title: "Ep1".into(),
                status: "downloaded".into(),
                file_path: Some(ep1.to_string_lossy().to_string()),
                downloaded_at: Some(now),
                ..Default::default()
            },
            SeedDownloadedVideoInput {
                video_id: "videp2000001".into(),
                title: "Ep2".into(),
                status: "downloaded".into(),
                file_path: Some(ep2_yt.to_string_lossy().to_string()),
                downloaded_at: Some(now),
                ..Default::default()
            },
            SeedDownloadedVideoInput {
                video_id: "videp3000001".into(),
                title: "Ep3".into(),
                status: "downloaded".into(),
                file_path: Some(ep3_yt.to_string_lossy().to_string()),
                downloaded_at: Some(now),
                ..Default::default()
            },
        ])
        .await
        .unwrap();

        recycle_and_commit_feed_output(
            &db,
            root,
            FeedSource::YouTube,
            "videp1000001",
            &ep1.to_string_lossy(),
            None,
            "manual_delete",
        )
        .await
        .map_err(FeedRemovalError::into_error)
        .unwrap();
        assert!(!ep1.exists());
        assert!(!ep1_nfo.exists());
        assert!(!ep1_srt.exists());
        assert!(
            ep1_vtt.exists(),
            "catalog subtitle_tracks sidecar must survive"
        );
        assert!(ep1_thumb.exists(), "catalog_artwork sidecar must survive");

        recycle_and_commit_feed_output(
            &db,
            root,
            FeedSource::YouTube,
            "videp2000001",
            &ep2_yt.to_string_lossy(),
            None,
            "manual_delete",
        )
        .await
        .map_err(FeedRemovalError::into_error)
        .unwrap();
        assert!(!ep2_yt.exists());
        assert!(ep2_rss.exists());
        assert!(
            ep2_nfo.exists(),
            "sidecar shared with live RSS owner must survive"
        );
        assert!(
            ep2_vtt.exists(),
            "sidecar shared with live RSS owner must survive"
        );

        recycle_and_commit_feed_output(
            &db,
            root,
            FeedSource::YouTube,
            "videp3000001",
            &ep3_yt.to_string_lossy(),
            None,
            "manual_delete",
        )
        .await
        .map_err(FeedRemovalError::into_error)
        .unwrap();
        assert!(!ep3_yt.exists());
        assert!(ep3_cat.exists());
        assert!(
            ep3_nfo.exists(),
            "sidecar shared with catalog media_files owner must survive"
        );
    }

    #[tokio::test]
    async fn retention_preview_reaches_disabled_channel_1001_without_mutation() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let db = Database::open_in_memory().unwrap();
        db.with_conn(|conn| {
            conn.execute_batch(
                "WITH RECURSIVE ids(n) AS (VALUES(0) UNION ALL SELECT n+1 FROM ids WHERE n<999)
                 INSERT INTO youtube_channels(channel_id,title,channel_url,download_enabled,created_at,updated_at)
                 SELECT printf('%04d',n),'same','https://example.org/'||n,n%2,'','' FROM ids;",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();
        // Sorts after the 1,000 numeric IDs and is disabled, so enabled polling never sees it.
        db.upsert_manual_youtube_channel(
            "UC_RET_1001",
            "Target",
            None,
            "https://www.youtube.com/channel/UC_RET_1001",
            None,
            false,
            None,
        )
        .await
        .unwrap();

        let dir = root.join("Target").join("Season 2026");
        std::fs::create_dir_all(&dir).unwrap();
        let fresh = dir.join("fresh [vidfresh0001].mp4");
        let expired = dir.join("expired [videxpired01].mp4");
        std::fs::write(&fresh, b"fresh").unwrap();
        std::fs::write(&expired, b"expired").unwrap();
        let now = Utc::now();
        db.seed_existing_downloaded_videos_batch(&[
            SeedDownloadedVideoInput {
                video_id: "vidfresh0001".into(),
                channel_id: Some("UC_RET_1001".into()),
                title: "Fresh".into(),
                status: "downloaded".into(),
                file_path: Some(fresh.to_string_lossy().to_string()),
                downloaded_at: Some(now - ChronoDuration::days(1)),
                ..Default::default()
            },
            SeedDownloadedVideoInput {
                video_id: "videxpired01".into(),
                channel_id: Some("UC_RET_1001".into()),
                title: "Expired".into(),
                status: "downloaded".into(),
                file_path: Some(expired.to_string_lossy().to_string()),
                downloaded_at: Some(now - ChronoDuration::days(90)),
                ..Default::default()
            },
        ])
        .await
        .unwrap();

        let cfg = FeedsDomainConfig {
            root_path: root.to_path_buf(),
            retention_days: 30,
            ..Default::default()
        };
        let engine = YouTubeEngine::new(cfg, db.clone(), EventBus::default());
        let expected = vec![("UC_RET_1001".to_string(), "videxpired01".to_string())];
        assert_eq!(engine.preview_retention().await.unwrap(), expected);
        // No cursor or catalog state carries over, so a second full preview matches.
        assert_eq!(engine.preview_retention().await.unwrap(), expected);

        assert_eq!(std::fs::read(&expired).unwrap(), b"expired");
        assert_eq!(std::fs::read(&fresh).unwrap(), b"fresh");
        for id in ["videxpired01", "vidfresh0001"] {
            let row = db.get_youtube_video(id).await.unwrap().unwrap();
            assert_eq!(row.status, "downloaded");
            assert_eq!(row.skip_reason, None);
        }
    }

    #[tokio::test]
    async fn apply_retention_reaches_channel_after_1000_and_preserves_unrelated() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let db = Database::open_in_memory().unwrap();
        db.with_conn(|conn| {
            conn.execute_batch(
                "WITH RECURSIVE ids(n) AS (VALUES(0) UNION ALL SELECT n+1 FROM ids WHERE n<999)
                 INSERT INTO youtube_channels(channel_id,title,channel_url,download_enabled,created_at,updated_at)
                 SELECT printf('%04d',n),'same','https://example.org/'||n,n%2,'','' FROM ids;",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();
        db.upsert_manual_youtube_channel(
            "UC_RET_1001",
            "Target",
            None,
            "https://www.youtube.com/channel/UC_RET_1001",
            None,
            false,
            None,
        )
        .await
        .unwrap();

        let target_dir = root.join("Target").join("Season 2026");
        let other_dir = root.join("0000").join("Season 2026");
        std::fs::create_dir_all(&target_dir).unwrap();
        std::fs::create_dir_all(&other_dir).unwrap();

        let fresh = target_dir.join("fresh [vidfresh1001].mp4");
        let expired = target_dir.join("expired [videxpir1001].mp4");
        let unrelated_video = other_dir.join("other [vidother0001].mp4");
        let unrelated_file = root.join("unrelated-note.txt");
        std::fs::write(&fresh, b"fresh-1001").unwrap();
        std::fs::write(&expired, b"expired-1001").unwrap();
        std::fs::write(&unrelated_video, b"other-0000").unwrap();
        std::fs::write(&unrelated_file, b"keep-me").unwrap();

        let now = Utc::now();
        db.seed_existing_downloaded_videos_batch(&[
            SeedDownloadedVideoInput {
                video_id: "vidfresh1001".into(),
                channel_id: Some("UC_RET_1001".into()),
                title: "Fresh 1001".into(),
                status: "downloaded".into(),
                file_path: Some(fresh.to_string_lossy().to_string()),
                downloaded_at: Some(now - ChronoDuration::days(1)),
                ..Default::default()
            },
            SeedDownloadedVideoInput {
                video_id: "videxpir1001".into(),
                channel_id: Some("UC_RET_1001".into()),
                title: "Expired 1001".into(),
                status: "downloaded".into(),
                file_path: Some(expired.to_string_lossy().to_string()),
                downloaded_at: Some(now - ChronoDuration::days(90)),
                ..Default::default()
            },
            SeedDownloadedVideoInput {
                video_id: "vidother0001".into(),
                channel_id: Some("0000".into()),
                title: "Other Fresh".into(),
                status: "downloaded".into(),
                file_path: Some(unrelated_video.to_string_lossy().to_string()),
                downloaded_at: Some(now - ChronoDuration::days(1)),
                ..Default::default()
            },
        ])
        .await
        .unwrap();

        let cfg = FeedsDomainConfig {
            root_path: root.to_path_buf(),
            retention_days: 30,
            ..Default::default()
        };
        let engine = YouTubeEngine::new(cfg, db.clone(), EventBus::default());

        assert_eq!(engine.apply_retention().await.unwrap(), 1);
        assert_eq!(engine.apply_retention().await.unwrap(), 0);

        assert!(!expired.exists());
        assert_eq!(std::fs::read(&fresh).unwrap(), b"fresh-1001");
        assert_eq!(std::fs::read(&unrelated_video).unwrap(), b"other-0000");
        assert_eq!(std::fs::read(&unrelated_file).unwrap(), b"keep-me");

        let pruned = db.get_youtube_video("videxpir1001").await.unwrap().unwrap();
        assert_eq!(pruned.status, "deleted");
        assert_eq!(pruned.skip_reason.as_deref(), Some("retention_pruned"));
        assert!(pruned.file_path.is_none());

        for (id, expected_path) in [("vidfresh1001", &fresh), ("vidother0001", &unrelated_video)] {
            let row = db.get_youtube_video(id).await.unwrap().unwrap();
            assert_eq!(row.status, "downloaded");
            assert_eq!(row.skip_reason, None);
            assert_eq!(row.file_path.as_deref(), expected_path.to_str());
        }
    }

    #[tokio::test]
    async fn ytdl_sub_yaml_importer_seeds_9_channels_without_redownload() {
        let tmp = tempfile::tempdir().unwrap();
        let kids_root = tmp.path().join("kids/tv");
        let ms_rachel_dir = kids_root.join("Ms Rachel").join("Season 2026");
        std::fs::create_dir_all(&ms_rachel_dir).unwrap();
        let existing_ep = ms_rachel_dir.join("s2026.e0415 - Learn to Talk [dQw4w9WgXcQ].mp4");
        std::fs::write(&existing_ep, b"existing-mp4").unwrap();

        let archive_dir = tmp.path().join("archives");
        std::fs::create_dir_all(&archive_dir).unwrap();
        std::fs::write(
            archive_dir.join(".ytdl-sub-kids-download-archive.json"),
            r#"{"youtube dQw4w9WgXcQ": {}, "youtube abc12345678": {}}"#,
        )
        .unwrap();

        let config_yaml = format!(
            r#"
presets:
  Kids TV | 720p:
    preset: "Kids TV"
    overrides:
      tv_show_directory: "{}"
    ytdl_options:
      format: "bestvideo[height<=720][vcodec^=avc1]+bestaudio[ext=m4a]/best[height<=720][ext=mp4]/best"
      merge_output_format: "mp4"
"#,
            kids_root.to_string_lossy()
        );
        let subscriptions_yaml = r#"
"= Kids TV | 720p:":
  "Ms Rachel": "https://www.youtube.com/@msrachel"
  "Blippi": "https://www.youtube.com/@blippi"
  "Masha and the Bear": "https://www.youtube.com/@MashaBearEN"
  "Tuttle Twins": "https://www.youtube.com/@tuttletwins"
  "Super Simple Songs": "https://www.youtube.com/@SuperSimpleSongs"
  "Numberblocks": "https://www.youtube.com/@Numberblocks"
  "Bluey": "https://www.youtube.com/@BlueyOfficialChannel"
  "Sesame Street": "https://www.youtube.com/@SesameStreet"
  "Daniel Tiger": "https://www.youtube.com/@DanielTiger"
"#;

        let db = Database::open_in_memory().unwrap();
        let cfg = FeedsDomainConfig {
            root_path: tmp.path().to_path_buf(),
            allowed_output_roots: vec![kids_root.clone()],
            ..Default::default()
        };
        let engine = YouTubeEngine::new(cfg, db.clone(), EventBus::default());

        let dry = engine
            .import_ytdl_sub(ytdl_sub_import::YtdlSubImportRequest {
                config_yaml: config_yaml.clone(),
                subscriptions_yaml: subscriptions_yaml.into(),
                archive_dir: Some(archive_dir.clone()),
                scan_existing_root: Some(kids_root.clone()),
                dry_run: true,
            })
            .await
            .unwrap();
        assert!(dry.dry_run);
        assert!(!dry.applied);
        assert_eq!(dry.channels_to_upsert.len(), 9);
        assert_eq!(dry.existing_files_matched, 1);
        assert_eq!(dry.archive_uids_seeded, 2);
        assert_eq!(dry.unresolved_files, 0);

        let applied = engine
            .import_ytdl_sub(ytdl_sub_import::YtdlSubImportRequest {
                config_yaml,
                subscriptions_yaml: subscriptions_yaml.into(),
                archive_dir: Some(archive_dir),
                scan_existing_root: Some(kids_root),
                dry_run: false,
            })
            .await
            .unwrap();
        assert!(applied.applied);
        assert_eq!(applied.archive_uids_seeded, 2);

        // Verify previously archived [uid] is marked downloaded and NOT re-queued on discovery
        let v = db.get_youtube_video("dQw4w9WgXcQ").await.unwrap().unwrap();
        assert_eq!(v.status, "downloaded");
        assert_eq!(v.season_number, Some(2026));
        assert_eq!(v.episode_number, Some(415));
    }

    #[test]
    fn imported_selectors_preserve_filters_and_validate_the_entire_expression() {
        let parse = |expr: &str| {
            let cfg = format!("presets:\n  fixture:\n    ytdl_options:\n      format: '{expr}'");
            ytdl_sub_import::parse_ytdl_sub_yaml_bundle(&cfg, "{}")
        };
        for (expr, quality) in [
            (
                "bv[height<=720][fps<=30][ext=mp4]+bestaudio[ext=m4a]/18",
                Some("720p"),
            ),
            ("ba[ext=m4a]/best", Some("audio")),
            ("(ba.2[ext=m4a]/worstaudio)/best", Some("audio")),
            ("(bv.2[height<=?720]/wv)+(ba.2/140)/18", Some("720p")),
            ("137+bestaudio", None),
            ("bv*[height<=720][ext=mp4]+ba/b", Some("720p")),
            ("bv[height<=720][fps<=?30]+ba/b", Some("720p")),
        ] {
            let parsed = parse(expr).unwrap();
            assert_eq!(
                parsed.presets[0].custom_format_selector.as_deref(),
                Some(expr)
            );
            assert_eq!(parsed.presets[0].quality.as_deref(), quality);
        }
        assert!(parse("best[height<=720][ext=mp4];invalid").is_err());
        for raw in ["best?", "best[height?=720]", "best[height<=?720]/bad?"] {
            assert!(parse(raw).is_err(), "{raw}");
        }
    }

    #[test]
    fn imports_three_level_ytdl_sub_yaml_with_preset_block_and_sequence_urls() {
        let cfg_yaml = "configuration:\n  working_directory: \".ytdl-sub-working-directory\"\n";
        let sub_yaml = r#"
__preset__:
  overrides:
    tv_show_directory: "/data/Library/kids/tv"
    episode_file_name: "s{season_number_padded}.e{episode_number_padded} - {file_title} [{uid}]"
  ytdl_options:
    format: "bestvideo[height<=720][vcodec^=avc1]+bestaudio[ext=m4a]/best[height<=720][ext=mp4]/best"
    merge_output_format: "mp4"

Plex TV Show by Date:
  = Kids | = TV-Y:
    "Blippi":
      - "https://www.youtube.com/channel/UC5PYHgAzJ1wLEidB58SK6Xw/videos"
    "Blippi Wonders":
      - "https://www.youtube.com/channel/UC_dpB5SImaseMZpLu8s-r7w/videos"
    "Blippi's Vehicle Adventures":
      - "https://www.youtube.com/channel/UCjL3lA1cygbQuSrarxWxQ4A/videos"
    "Blippi and Meekah":
      - "https://www.youtube.com/channel/UCj-GAUi7XDsAF2BJ7IBqLdg/videos"
    "Blippi Songs":
      - "https://www.youtube.com/channel/UC-cqh4Vn_MtV_wbuK2PtS4Q/videos"
    "Ms Rachel - Songs for Littles":
      - "https://www.youtube.com/channel/UCG2CL6EUjG8TVT1Tpl9nJdg/videos"
    "Masha and the Bear":
      - "https://www.youtube.com/channel/UCu59yAFE8fM0sVNTipR4edw/videos"
    "Masha and the Bear (RU)":
      - "https://www.youtube.com/channel/UCRv76wLBC73jiP7LX4C3l8Q/videos"
    "Tuttle Twins":
      - "https://www.youtube.com/channel/UCEtlXZzzllBh9x-kEiENMLg/videos"
"#;
        let bundle = ytdl_sub_import::parse_ytdl_sub_yaml_bundle(cfg_yaml, sub_yaml).unwrap();
        assert!(bundle.warnings.is_empty(), "warnings={:?}", bundle.warnings);
        assert_eq!(bundle.channels.len(), 9);
        assert_eq!(bundle.presets.len(), 1);
        let gp = &bundle.presets[0];
        assert_eq!(gp.output_root.as_deref(), Some("/data/Library/kids/tv"));
        assert_eq!(gp.quality.as_deref(), Some("720p"));
        assert_eq!(gp.video_codec.as_deref(), Some("avc1"));
        assert_eq!(gp.audio_format.as_deref(), Some("m4a"));
        assert_eq!(gp.container.as_deref(), Some("mp4"));
        assert_eq!(gp.custom_format_selector.as_deref(), Some(
            "bestvideo[height<=720][vcodec^=avc1]+bestaudio[ext=m4a]/best[height<=720][ext=mp4]/best"
        ));
        assert!(bundle.channels.iter().all(|c| c.output_root.as_deref()
            == Some("/data/Library/kids/tv")
            && c.channel_id.starts_with("UC")));
    }

    #[test]
    fn ytdl_sub_multi_parent_inheritance_resolves_ordered_ancestry_and_overrides() {
        let cfg_yaml = r#"
presets:
  Child:
    preset:
      - "Parent B"
      - "Parent A"
    output_options:
      file_name: "S{season_number}/E{episode_number} - {episode_title}.{ext}"
  Parent B:
    preset: "Base Root"
    ytdl_options:
      merge_output_format: "mp4"
    subtitles:
      embed_subtitles: false
      languages:
        - "es"
  Parent A:
    preset: "Base Root"
    ytdl_options:
      format: "bestvideo[height<=720][vcodec^=avc1]+bestaudio[ext=m4a]/best"
    chapters:
      embed_chapters: true
      sponsorblock_categories:
        - "sponsor"
  Base Root:
    overrides:
      tv_show_directory: "/data/Library/shows"
    ytdl_options:
      format: "bestvideo[height<=1080]+bestaudio/best"
      merge_output_format: "mkv"
    subtitles:
      embed_subtitles: true
    nfo_tags:
      nfo_name: "tvshow.nfo"
"#;
        let sub_yaml = r#"
"= Child:":
  "Show One": "https://www.youtube.com/channel/UC1111111111111111111111"
"#;
        let bundle = ytdl_sub_import::parse_ytdl_sub_yaml_bundle(cfg_yaml, sub_yaml).unwrap();
        let pos = |name: &str| {
            bundle
                .presets
                .iter()
                .position(|p| p.name == name)
                .unwrap_or_else(|| panic!("missing preset {name}"))
        };
        assert!(pos("Base Root") < pos("Parent A"));
        assert!(pos("Base Root") < pos("Parent B"));
        assert!(pos("Parent A") < pos("Child"));
        assert!(pos("Parent B") < pos("Child"));

        let child = &bundle.presets[pos("Child")];
        assert_eq!(child.output_root.as_deref(), Some("/data/Library/shows"));
        assert_eq!(child.quality.as_deref(), Some("720p"));
        assert_eq!(child.video_codec.as_deref(), Some("avc1"));
        assert_eq!(child.container.as_deref(), Some("mp4"));
        assert_eq!(child.embed_chapters, Some(true));
        assert_eq!(
            child.sponsorblock_categories.as_deref(),
            Some(&["sponsor".to_string()][..])
        );
        assert_eq!(child.sponsorblock_mode.as_deref(), Some("remove"));
        assert_eq!(child.embed_subtitles, Some(false));
        assert_eq!(
            child.subtitle_languages.as_deref(),
            Some(&["es".to_string()][..])
        );
        assert_eq!(child.write_nfo, Some(true));
        assert_eq!(child.season_folder_template.as_deref(), Some("S{season}"));
        assert_eq!(
            child.filename_template.as_deref(),
            Some("E{episode} - {file_title}")
        );

        assert_eq!(bundle.channels.len(), 1);
        assert_eq!(bundle.channels[0].resolved_preset_id, child.id);
        assert_eq!(
            bundle.channels[0].output_root.as_deref(),
            Some("/data/Library/shows")
        );
    }

    #[tokio::test]
    async fn ytdl_sub_multi_parent_rejects_cycles_and_unknown_parents_fail_closed() {
        let db = Database::open_in_memory().unwrap();
        let before_presets = db.list_youtube_presets().await.unwrap().len();
        let engine = YouTubeEngine::new(
            FeedsDomainConfig::default(),
            db.clone(),
            EventBus::default(),
        );
        let subs = r#"
"= A:":
  "Show": "https://www.youtube.com/channel/UC1111111111111111111111"
"#;

        let bad_configs = [
            // Direct self-cycle
            "presets:\n  A:\n    preset: \"A\"\n",
            // Multi-node cycle
            "presets:\n  A:\n    preset: [\"Kids TV\", \"B\"]\n  B:\n    preset: \"C\"\n  C:\n    preset: \"A\"\n",
            // Unknown parent in ordered list
            "presets:\n  A:\n    preset: [\"Kids TV\", \"Does Not Exist\"]\n",
            // Empty parent entry
            "presets:\n  A:\n    preset: [\"Kids TV\", \"\"]\n",
            // Invalid preset field type
            "presets:\n  A:\n    preset: 42\n",
        ];

        for cfg_yaml in bad_configs {
            assert!(
                ytdl_sub_import::parse_ytdl_sub_yaml_bundle(cfg_yaml, subs).is_err(),
                "expected parse error for:\n{cfg_yaml}"
            );
            for dry_run in [true, false] {
                let err = engine
                    .import_ytdl_sub(ytdl_sub_import::YtdlSubImportRequest {
                        config_yaml: cfg_yaml.into(),
                        subscriptions_yaml: subs.into(),
                        archive_dir: None,
                        scan_existing_root: None,
                        dry_run,
                    })
                    .await;
                assert!(
                    err.is_err(),
                    "expected fail-closed import (dry_run={dry_run})"
                );
            }
        }

        assert_eq!(
            db.list_youtube_presets().await.unwrap().len(),
            before_presets
        );
        let (channels, total) = db
            .list_youtube_channels(None, None, None, 50, 0)
            .await
            .unwrap();
        assert_eq!(total, 0);
        assert!(channels.is_empty());
    }

    #[tokio::test]
    async fn ytdl_sub_multi_parent_import_persists_flattened_ancestry_and_is_idempotent() {
        let tmp = tempfile::tempdir().unwrap();
        let tv_root = tmp.path().join("shows");
        std::fs::create_dir_all(&tv_root).unwrap();
        let archive_dir = tmp.path().join("archives");
        std::fs::create_dir_all(&archive_dir).unwrap();
        std::fs::write(
            archive_dir.join(".ytdl-sub-multi-download-archive.json"),
            r#"{"youtube dQw4w9WgXcQ": {}}"#,
        )
        .unwrap();

        let config_yaml = format!(
            r#"
presets:
  Child:
    preset:
      - "Parent B"
      - "Parent A"
  Parent A:
    chapters:
      sponsorblock_categories:
        - "sponsor"
  Parent B:
    preset: "Kids TV"
    overrides:
      tv_show_directory: "{}"
"#,
            tv_root.to_string_lossy()
        );
        let subscriptions_yaml = r#"
"= Child:":
  "Show One": "https://www.youtube.com/channel/UC1111111111111111111111"
"#;

        let db = Database::open_in_memory().unwrap();
        let cfg = FeedsDomainConfig {
            root_path: tmp.path().to_path_buf(),
            allowed_output_roots: vec![tv_root.clone()],
            ..Default::default()
        };
        let engine = YouTubeEngine::new(cfg.clone(), db.clone(), EventBus::default());

        let first = engine
            .import_ytdl_sub(ytdl_sub_import::YtdlSubImportRequest {
                config_yaml: config_yaml.clone(),
                subscriptions_yaml: subscriptions_yaml.into(),
                archive_dir: Some(archive_dir.clone()),
                scan_existing_root: None,
                dry_run: false,
            })
            .await
            .unwrap();
        assert!(first.applied);
        assert_eq!(first.archive_uids_seeded, 1);

        let ch = db
            .get_youtube_channel("UC1111111111111111111111")
            .await
            .unwrap()
            .unwrap();
        let pid = ch.preset_id.as_deref().unwrap();
        let chain = db.resolve_preset_chain(pid).await.unwrap();
        let spec = presets::ResolvedDownloadSpec::resolve(&cfg, &chain, Some(&ch));
        assert_eq!(spec.output_root, tv_root);
        assert_eq!(spec.quality, "720p");
        assert_eq!(spec.container, "mp4");
        assert_eq!(spec.sponsorblock_mode, "remove");
        assert_eq!(spec.sponsorblock_categories, vec!["sponsor".to_string()]);

        let second = engine
            .import_ytdl_sub(ytdl_sub_import::YtdlSubImportRequest {
                config_yaml,
                subscriptions_yaml: subscriptions_yaml.into(),
                archive_dir: Some(archive_dir),
                scan_existing_root: None,
                dry_run: false,
            })
            .await
            .unwrap();
        assert_eq!(second.archive_uids_seeded, 0);
        assert_eq!(
            db.get_youtube_video("dQw4w9WgXcQ")
                .await
                .unwrap()
                .unwrap()
                .status,
            "downloaded"
        );
    }

    #[test]
    fn ytdl_sub_explicit_channel_output_override_beats_preset_and_enforces_containment() {
        let tmp = tempfile::tempdir().unwrap();
        let default_root = tmp.path().join("default");
        let inherited_root = tmp.path().join("shows");
        let explicit_root = tmp.path().join("explicit_shows");
        let outside_root = tmp.path().join("outside");
        std::fs::create_dir_all(&default_root).unwrap();
        std::fs::create_dir_all(&inherited_root).unwrap();
        std::fs::create_dir_all(&explicit_root).unwrap();
        std::fs::create_dir_all(&outside_root).unwrap();

        let cfg_yaml = format!(
            r#"
presets:
  Base:
    overrides:
      tv_show_directory: "{}"
  Child:
    preset: "Base"
"#,
            inherited_root.to_string_lossy()
        );
        let sub_yaml = format!(
            r#"
"= Child:":
  "Inherited Show": "https://www.youtube.com/channel/UC1111111111111111111111"
  "Override Show":
    url: "https://www.youtube.com/channel/UC2222222222222222222222"
    overrides:
      tv_show_directory: "{}"
"#,
            explicit_root.to_string_lossy()
        );

        let bundle = ytdl_sub_import::parse_ytdl_sub_yaml_bundle(&cfg_yaml, &sub_yaml).unwrap();
        assert_eq!(bundle.channels.len(), 2);
        assert_eq!(bundle.channels[0].resolved_preset_id, "preset-child");
        assert_eq!(
            bundle.channels[0].output_root.as_deref(),
            Some(inherited_root.to_string_lossy().as_ref())
        );
        assert_eq!(bundle.channels[1].resolved_preset_id, "preset-child");
        assert_eq!(
            bundle.channels[1].output_root.as_deref(),
            Some(explicit_root.to_string_lossy().as_ref())
        );

        let cfg = FeedsDomainConfig {
            root_path: default_root,
            allowed_output_roots: vec![inherited_root.clone(), explicit_root.clone()],
            ..Default::default()
        };
        assert!(presets::validate_output_root(&cfg, &explicit_root, &[]).is_ok());
        assert!(presets::validate_output_root(&cfg, &outside_root, &[]).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn validate_output_root_rejects_symlink_escape_for_missing_child_dangling_and_non_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let default_root = tmp.path().join("default");
        let allowed_root = tmp.path().join("allowed");
        let outside_root = tmp.path().join("outside");
        std::fs::create_dir_all(&default_root).unwrap();
        std::fs::create_dir_all(&allowed_root).unwrap();
        std::fs::create_dir_all(&outside_root).unwrap();

        std::os::unix::fs::symlink(&outside_root, allowed_root.join("escape")).unwrap();
        std::os::unix::fs::symlink(
            tmp.path().join("does_not_exist"),
            allowed_root.join("dangling"),
        )
        .unwrap();
        std::fs::write(allowed_root.join("not_a_dir"), b"payload").unwrap();

        let cfg = FeedsDomainConfig {
            root_path: default_root,
            allowed_output_roots: vec![allowed_root.clone()],
            ..Default::default()
        };

        assert!(presets::validate_output_root(
            &cfg,
            &allowed_root.join("escape/missing_child"),
            &[]
        )
        .is_err());
        assert!(presets::validate_output_root(&cfg, &allowed_root.join("dangling"), &[]).is_err());
        assert!(presets::validate_output_root(
            &cfg,
            &allowed_root.join("dangling/missing_child"),
            &[]
        )
        .is_err());
        assert!(presets::validate_output_root(&cfg, &allowed_root.join("not_a_dir"), &[]).is_err());
        assert!(presets::validate_output_root(
            &cfg,
            &allowed_root.join("not_a_dir/missing_child"),
            &[]
        )
        .is_err());
        assert!(
            presets::validate_output_root(&cfg, &allowed_root.join("../outside"), &[]).is_err()
        );
    }

    #[test]
    fn validate_output_root_accepts_valid_new_nested_target() {
        let tmp = tempfile::tempdir().unwrap();
        let default_root = tmp.path().join("default");
        let allowed_root = tmp.path().join("allowed");
        std::fs::create_dir_all(&default_root).unwrap();
        std::fs::create_dir_all(&allowed_root).unwrap();

        let cfg = FeedsDomainConfig {
            root_path: default_root.clone(),
            allowed_output_roots: vec![allowed_root.clone()],
            ..Default::default()
        };

        let nested_allowed = allowed_root.join("new_series/season_01");
        let nested_default = default_root.join("new_series/season_01");
        assert!(presets::validate_output_root(&cfg, &nested_allowed, &[]).is_ok());
        assert!(presets::validate_output_root(&cfg, &nested_default, &[]).is_ok());
    }

    #[tokio::test]
    async fn ytdl_sub_deep_preset_ancestry_fails_closed_without_stack_overflow() {
        let mut top_down = String::from("presets:\n");
        for i in (0..40).rev() {
            top_down.push_str(&format!("  P{i}:\n"));
            if i > 0 {
                top_down.push_str(&format!("    preset: \"P{}\"\n", i - 1));
            }
        }
        let mut bottom_up = String::from("presets:\n");
        for i in 0..40 {
            bottom_up.push_str(&format!("  P{i}:\n"));
            if i > 0 {
                bottom_up.push_str(&format!("    preset: \"P{}\"\n", i - 1));
            }
        }
        let subs = r#"
"= P39:":
  "Show": "https://www.youtube.com/channel/UC1111111111111111111111"
"#;

        assert!(ytdl_sub_import::parse_ytdl_sub_yaml_bundle(&top_down, subs).is_err());
        assert!(ytdl_sub_import::parse_ytdl_sub_yaml_bundle(&bottom_up, subs).is_err());

        let db = Database::open_in_memory().unwrap();
        let before_presets = db.list_youtube_presets().await.unwrap().len();
        let engine = YouTubeEngine::new(
            FeedsDomainConfig::default(),
            db.clone(),
            EventBus::default(),
        );
        let err = engine
            .import_ytdl_sub(ytdl_sub_import::YtdlSubImportRequest {
                config_yaml: bottom_up,
                subscriptions_yaml: subs.into(),
                archive_dir: None,
                scan_existing_root: None,
                dry_run: false,
            })
            .await;
        assert!(err.is_err());
        assert_eq!(
            db.list_youtube_presets().await.unwrap().len(),
            before_presets
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn streaming_yt_dlp_mock_emits_progress_and_caches_mediainfo() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("feeds");
        std::fs::create_dir_all(&root).unwrap();
        let mock_bin = tmp.path().join("mock-yt-dlp.sh");
        let script = r#"#!/bin/sh
OUT=""
while [ $# -gt 0 ]; do
  case "$1" in
    -o) OUT="$2"; shift 2 ;;
    *) shift ;;
  esac
done
TARGET=$(echo "$OUT" | sed 's/%(id)s/dQw4w9WgXcQ/; s/%(ext)s/mp4/')
mkdir -p "$(dirname "$TARGET")"
printf "fake-mp4-payload" > "$TARGET"
echo "MONARR_PROG|downloading|512|1024|1024|256|2"
echo "MONARR_PROG|finished|1024|1024|1024|512|0"
echo "MONARR_POST|started|FFmpegEmbedSubtitle"
echo 'MONARR_META|{"title":"Mock Episode","id":"dQw4w9WgXcQ","duration":125.0,"vcodec":"avc1.4d401f","acodec":"mp4a.40.2","width":1280,"height":720,"fps":30.0,"tbr":1500.0,"asr":44100,"audio_channels":2,"language":"en","upload_date":"20260415","description":"Test desc"}'
"#;
        std::fs::write(&mock_bin, script).unwrap();
        std::fs::set_permissions(&mock_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let db = Database::open_in_memory().unwrap();
        let events = EventBus::default();
        let mut rx = events.subscribe();

        let cfg = FeedsDomainConfig {
            root_path: root.clone(),
            yt_dlp_bin: mock_bin.to_string_lossy().to_string(),
            sleep_between_downloads_secs: 0,
            ..Default::default()
        };

        let engine = YouTubeEngine::new(cfg, db.clone(), events);
        db.upsert_manual_youtube_channel(
            "UC_MOCK",
            "Mock Channel",
            None,
            "https://www.youtube.com/channel/UC_MOCK",
            None,
            true,
            None,
        )
        .await
        .unwrap();
        db.update_youtube_channel(
            "UC_MOCK",
            YouTubeChannelPatch {
                preset_id: Some(Some("preset-kids-tv-720p-h264".into())),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        db.upsert_youtube_video_queued(&NewYouTubeVideoInput {
            video_id: "dQw4w9WgXcQ".into(),
            channel_id: Some("UC_MOCK".into()),
            extractor: "youtube".into(),
            title: "Mock Episode".into(),
            webpage_url: "https://media.example.test/watch?v=dQw4w9WgXcQ".into(),
            status: "queued".into(),
            ..Default::default()
        })
        .await
        .unwrap();

        let batch = engine.process_queue_batch(1).await.unwrap();
        assert_eq!(batch["succeeded"], 1);

        let vid = db.get_youtube_video("dQw4w9WgXcQ").await.unwrap().unwrap();
        assert_eq!(vid.status, "downloaded");
        assert_eq!(vid.season_number, Some(2026));
        assert_eq!(vid.episode_number, Some(415));
        assert_eq!(vid.video_codec.as_deref(), Some("avc1.4d401f"));
        assert_eq!(vid.audio_codec.as_deref(), Some("mp4a.40.2"));
        let dest = PathBuf::from(vid.file_path.as_ref().unwrap());
        assert!(dest.exists());
        assert!(dest
            .to_string_lossy()
            .ends_with("s2026.e0415 - Mock Episode [dQw4w9WgXcQ].mp4"));

        let mut saw_progress = false;
        let mut saw_imported = false;
        while let Ok(ev) = rx.try_recv() {
            match ev {
                MonarrEvent::FeedDownloadProgress { item_id, .. } if item_id == "dQw4w9WgXcQ" => {
                    saw_progress = true;
                }
                MonarrEvent::FileImported {
                    kind: MediaKind::ChannelFeed,
                    season: Some(2026),
                    episode: Some(415),
                    ..
                } => {
                    saw_imported = true;
                }
                _ => {}
            }
        }
        assert!(saw_progress);
        assert!(saw_imported);
    }

    #[test]
    fn google_client_json_parser_handles_web_device_desktop_and_flat() {
        let web_json = r#"{
            "web": {
                "client_id": "123-web.apps.googleusercontent.com",
                "client_secret": "GOCSPX-websecret",
                "redirect_uris": ["http://localhost:8787/api/v1/youtube/oauth/callback"]
            }
        }"#;
        let parsed_web = parse_google_oauth_client_json(web_json).unwrap();
        assert_eq!(parsed_web.client_type, "web");
        assert_eq!(parsed_web.client_id, "123-web.apps.googleusercontent.com");
        assert_eq!(
            parsed_web.client_secret.as_deref(),
            Some("GOCSPX-websecret")
        );
        assert_eq!(
            parsed_web.suggested_redirect_uri.as_deref(),
            Some("http://localhost:8787/api/v1/youtube/oauth/callback")
        );

        let tv_json = r#"{
            "installed": {
                "client_id": "123-tv.apps.googleusercontent.com",
                "client_secret": "GOCSPX-tvsecret"
            }
        }"#;
        let parsed_tv = parse_google_oauth_client_json(tv_json).unwrap();
        assert_eq!(parsed_tv.client_type, "device");
        assert!(parsed_tv.suggested_redirect_uri.is_none());

        let desktop_json = r#"{
            "installed": {
                "client_id": "123-desk.apps.googleusercontent.com",
                "redirect_uris": ["http://localhost"]
            }
        }"#;
        assert_eq!(
            parse_google_oauth_client_json(desktop_json)
                .unwrap()
                .client_type,
            "installed"
        );

        let flat_json = r#"{"client_id":"flat-id"}"#;
        assert_eq!(
            parse_google_oauth_client_json(flat_json)
                .unwrap()
                .client_type,
            "unknown"
        );
        assert!(parse_google_oauth_client_json(r#"{"web":{}}"#).is_err());
    }

    #[test]
    fn oauth_error_diagnostics_surface_actionable_fixes() {
        let dev_mismatch =
            diagnose_google_oauth_error("device", "invalid_client", "Invalid client type", true);
        assert!(dev_mismatch.contains("TVs and Limited Input devices"));

        let missing_sec =
            diagnose_google_oauth_error("web", "invalid_client", "Unauthorized", false);
        assert!(missing_sec.contains("Client Secret"));

        let test_user = diagnose_google_oauth_error("web", "access_denied", "Access blocked", true);
        assert!(test_user.contains("Test users"));

        let redir = diagnose_google_oauth_error("web", "redirect_uri_mismatch", "Mismatch", true);
        assert!(redir.contains("Authorized redirect URIs"));
    }

    #[test]
    fn takeout_parser_supports_csv_localized_csv_and_opml() {
        let csv = "\u{feff}Channel Id,Channel Url,Channel Title\r\n\
            UC_x5XG1OV2P6uZZ5FSM9Ttw,http://www.youtube.com/channel/UC_x5XG1OV2P6uZZ5FSM9Ttw,\"Google, Inc.\"\r\n\
            UC_x5XG1OV2P6uZZ5FSM9Ttw,http://www.youtube.com/channel/UC_x5XG1OV2P6uZZ5FSM9Ttw,Duplicate\r\n\
            UCBJycsmduvYEL83R_U4JriQ,http://www.youtube.com/channel/UCBJycsmduvYEL83R_U4JriQ,MKBHD\r\n";
        let parsed = parse_youtube_takeout_subscriptions(csv).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].channel_id, "UC_x5XG1OV2P6uZZ5FSM9Ttw");
        assert_eq!(parsed[0].title, "Google, Inc.");
        assert_eq!(parsed[1].channel_id, "UCBJycsmduvYEL83R_U4JriQ");
        assert_eq!(parsed[1].title, "MKBHD");

        let localized = "ID de la chaîne,URL de la chaîne,Titre de la chaîne\n\
            UCVHFbw7woebKtffvU3d_Jqg,https://www.youtube.com/channel/UCVHFbw7woebKtffvU3d_Jqg,Android Developers\n";
        let loc_parsed = parse_youtube_takeout_subscriptions(localized).unwrap();
        assert_eq!(loc_parsed.len(), 1);
        assert_eq!(loc_parsed[0].title, "Android Developers");

        let opml = r#"<opml version="1.1"><body><outline text="YouTube Subscriptions" title="YouTube Subscriptions">
            <outline type="rss" text="Veritasium" title="Veritasium" xmlUrl="https://www.youtube.com/feeds/videos.xml?channel_id=UCHnyfMqiRRG1u-2MsSQLbXA" />
        </outline></body></opml>"#;
        let opml_parsed = parse_youtube_takeout_subscriptions(opml).unwrap();
        assert_eq!(opml_parsed.len(), 1);
        assert_eq!(opml_parsed[0].channel_id, "UCHnyfMqiRRG1u-2MsSQLbXA");
        assert_eq!(opml_parsed[0].title, "Veritasium");

        assert!(
            parse_youtube_takeout_subscriptions("Channel Id,Channel Url,Channel Title\n").is_err()
        );
    }

    #[test]
    fn cookie_session_sapisidhash_and_yt_initial_data_extraction_work() {
        let cookies = "# Netscape HTTP Cookie File\n\
            .youtube.com\tTRUE\t/\tTRUE\t1999999999\tSAPISID\tsecret_sapisid\n\
            #HttpOnly_.youtube.com\tTRUE\t/\tTRUE\t1999999999\tSID\tsecret_sid\n\
            .example.com\tTRUE\t/\tFALSE\t1999999999\tOTHER\tignored\n";
        let sess = extract_youtube_cookie_session(cookies).unwrap();
        assert!(sess.has_auth_cookie);
        assert_eq!(sess.sapisid.as_deref(), Some("secret_sapisid"));
        assert!(sess.cookie_header.contains("SAPISID=secret_sapisid"));
        assert!(!sess.cookie_header.contains("OTHER=ignored"));

        let auth = compute_sapisidhash("secret_sapisid", "https://www.youtube.com", 1700000000);
        assert!(auth.starts_with("SAPISIDHASH 1700000000_"));
        assert_eq!(auth.len(), "SAPISIDHASH 1700000000_".len() + 40);

        let html = r#"<html><script>var ytInitialData = {"contents":{"items":[{"channelRenderer":{"channelId":"UC_x5XG1OV2P6uZZ5FSM9Ttw","title":{"simpleText":"Google for Developers"},"navigationEndpoint":{"browseEndpoint":{"canonicalBaseUrl":"/@GoogleDevelopers"}},"thumbnail":{"thumbnails":[{"url":"//yt3.ggpht.com/a=s88"},{"url":"//yt3.ggpht.com/a=s176"}]},"descriptionSnippet":{"runs":[{"text":"Build with Google"}]}}},{"continuationItemRenderer":{"continuationEndpoint":{"continuationCommand":{"token":"CONT_123"}}}}]}};</script></html>"#;
        let json_str = extract_yt_initial_data_json(html).unwrap();
        let val: Value = serde_json::from_str(&json_str).unwrap();
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        let mut next = None;
        collect_channel_renderers(&val, &mut out, &mut seen, &mut next);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].channel_id, "UC_x5XG1OV2P6uZZ5FSM9Ttw");
        assert_eq!(out[0].title, "Google for Developers");
        assert_eq!(out[0].handle.as_deref(), Some("@GoogleDevelopers"));
        assert_eq!(
            out[0].thumbnail_url.as_deref(),
            Some("https://yt3.ggpht.com/a=s176")
        );
        assert_eq!(next.as_deref(), Some("CONT_123"));
    }

    #[test]
    fn build_engine_status_reports_builtin_ready_with_and_without_external_fallback() {
        let missing = BinaryStatus {
            available: false,
            version: None,
            bin: "yt-dlp".into(),
            builtin: false,
        };
        let missing_mux = BinaryStatus {
            available: false,
            version: None,
            bin: "ffmpeg".into(),
            builtin: false,
        };
        let builtin_only = build_engine_status(&missing, &missing_mux);
        assert!(builtin_only.ready);
        assert_eq!(builtin_only.mode, "builtin");
        assert!(builtin_only.downloader.ready);
        assert!(builtin_only.downloader.builtin);
        assert!(builtin_only.muxer.ready);
        assert!(builtin_only.muxer.builtin);
        assert!(!builtin_only.downloader.external_fallback.available);
        assert!(!builtin_only.muxer.external_fallback.available);
        assert!(!builtin_only
            .downloader
            .name
            .to_lowercase()
            .contains("yt-dlp"));
        assert!(!builtin_only.muxer.name.to_lowercase().contains("ffmpeg"));
        assert!(!builtin_only.summary.to_lowercase().contains("yt-dlp"));
        assert!(!builtin_only.summary.to_lowercase().contains("ffmpeg"));

        let present_dl = BinaryStatus {
            available: true,
            version: Some("2026.01.01".into()),
            bin: "yt-dlp".into(),
            builtin: false,
        };
        let with_fallback = build_engine_status(&present_dl, &missing_mux);
        assert!(with_fallback.ready);
        assert_eq!(with_fallback.mode, "builtin_with_fallback");
        assert!(with_fallback.downloader.external_fallback.available);
        assert_eq!(
            with_fallback
                .downloader
                .external_fallback
                .version
                .as_deref(),
            Some("2026.01.01")
        );
        assert!(!with_fallback.muxer.external_fallback.available);
    }

    #[test]
    fn should_prefer_native_youtube_download_prioritizes_builtin_engine() {
        let cfg = FeedsDomainConfig::default();
        let base_spec = presets::ResolvedDownloadSpec::resolve(&cfg, &[], None);

        // Standard YouTube URL prefers built-in engine even when external fallback exists.
        assert!(should_prefer_native_youtube_download(
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            &base_spec,
            true,
        ));
        assert!(should_prefer_native_youtube_download(
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            &base_spec,
            false,
        ));

        // Non-YouTube URLs always defer to external downloader.
        assert!(!should_prefer_native_youtube_download(
            "https://vimeo.com/123456",
            &base_spec,
            true,
        ));

        // External-only preset options defer only when external fallback is available.
        let mut with_extra = base_spec.clone();
        with_extra.extra_yt_dlp_args = vec!["--limit-rate".into(), "2M".into()];
        assert!(!should_prefer_native_youtube_download(
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            &with_extra,
            true,
        ));
        assert!(should_prefer_native_youtube_download(
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            &with_extra,
            false,
        ));

        let mut with_custom_fmt = base_spec.clone();
        with_custom_fmt.custom_format_selector = Some("bestvideo+bestaudio".into());
        assert!(!should_prefer_native_youtube_download(
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            &with_custom_fmt,
            true,
        ));

        let url = "https://www.youtube-nocookie.com/embed/dQw4w9WgXcQ";
        with_custom_fmt.custom_format_selector = Some("137+140".into());
        assert!(!should_prefer_native_youtube_download(
            url,
            &with_custom_fmt,
            true
        ));
        with_custom_fmt.container = "mp4".into();
        with_custom_fmt.embed_subtitles = false;
        with_custom_fmt.embed_thumbnail = false;
        with_custom_fmt.embed_chapters = false;
        with_custom_fmt.sponsorblock_mode = "none".into();
        assert!(should_prefer_native_youtube_download(
            url,
            &with_custom_fmt,
            true
        ));
        let mut ranked = with_custom_fmt.clone();
        ranked.custom_format_selector = None;
        ranked.quality = "720p".into();
        ranked.video_codec = "avc1".into();
        ranked.audio_format = "m4a".into();
        let preset = presets::build_format_selector(&ranked).unwrap();
        ranked.custom_format_selector = Some(preset.clone());
        assert!(should_prefer_native_youtube_download(url, &ranked, true));
        assert_eq!(presets::build_format_selector(&ranked).unwrap(), preset);
        ranked.custom_format_selector = Some("(bv.2[height<=720]/wv)+(ba.2/140)/18".into());
        assert!(should_prefer_native_youtube_download(url, &ranked, true));
        ranked.custom_format_selector = Some("bv*+ba/b".into());
        assert!(should_prefer_native_youtube_download(url, &ranked, true));
        for expression in [
            "bv*+ba*/b",
            "(bv+ba)[height<=720]/b",
            "((bv.2+ba)/b)",
            "137+140/18,22",
            "best[protocol=https]",
            "bestaudio",
        ] {
            ranked.custom_format_selector = Some(expression.into());
            assert!(!should_prefer_native_youtube_download(url, &ranked, true));
            let args = presets::build_yt_dlp_args_from_spec(
                &cfg,
                &ranked,
                "%(id)s.%(ext)s",
                url,
                None,
                false,
                false,
            )
            .unwrap();
            assert!(args
                .windows(2)
                .any(|pair| pair[0] == "-f" && pair[1] == expression));
        }

        with_custom_fmt.write_sidecar_subtitles = true;
        assert!(!should_prefer_native_youtube_download(
            url,
            &with_custom_fmt,
            true
        ));
        with_custom_fmt.quality = "audio".into();
        with_custom_fmt.custom_format_selector = Some("140".into());
        assert!(should_prefer_native_youtube_download(
            url,
            &with_custom_fmt,
            true
        ));
        with_custom_fmt.audio_format = "mp3".into();
        assert!(!should_prefer_native_youtube_download(
            url,
            &with_custom_fmt,
            true
        ));

        let mut with_sponsorblock = base_spec;
        with_sponsorblock.sponsorblock_mode = "remove".into();
        assert!(!should_prefer_native_youtube_download(
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            &with_sponsorblock,
            true,
        ));

        // Explicit MKV, embedded/sidecar captions, and non-m4a audio on non-custom selectors
        // must never silently fall back to native MP4 even when external fallback is absent.
        let yt_url = "https://www.youtube.com/watch?v=dQw4w9WgXcQ";
        let explicit_mkv_preset = YouTubePresetRow {
            id: "preset-explicit-mkv".into(),
            name: "Explicit MKV".into(),
            container: Some("mkv".into()),
            ..Default::default()
        };
        let explicit_mkv_spec =
            presets::ResolvedDownloadSpec::resolve(&cfg, &[explicit_mkv_preset], None);
        assert!(explicit_mkv_spec.explicit_container);
        assert!(!should_prefer_native_youtube_download(
            yt_url,
            &explicit_mkv_spec,
            true
        ));
        assert!(!should_prefer_native_youtube_download(
            yt_url,
            &explicit_mkv_spec,
            false
        ));

        let explicit_embed_subs_preset = YouTubePresetRow {
            id: "preset-explicit-embed-subs".into(),
            name: "Explicit Embed Subs".into(),
            container: Some("mp4".into()),
            embed_subtitles: Some(true),
            ..Default::default()
        };
        let explicit_embed_subs_spec =
            presets::ResolvedDownloadSpec::resolve(&cfg, &[explicit_embed_subs_preset], None);
        assert!(explicit_embed_subs_spec.explicit_embed_subtitles);
        assert!(!should_prefer_native_youtube_download(
            yt_url,
            &explicit_embed_subs_spec,
            true
        ));
        assert!(!should_prefer_native_youtube_download(
            yt_url,
            &explicit_embed_subs_spec,
            false
        ));

        let explicit_sidecar_preset = YouTubePresetRow {
            id: "preset-explicit-sidecar".into(),
            name: "Explicit Sidecar".into(),
            container: Some("mp4".into()),
            embed_subtitles: Some(false),
            write_sidecar_subtitles: Some(true),
            ..Default::default()
        };
        let explicit_sidecar_spec =
            presets::ResolvedDownloadSpec::resolve(&cfg, &[explicit_sidecar_preset], None);
        assert!(!should_prefer_native_youtube_download(
            yt_url,
            &explicit_sidecar_spec,
            true
        ));
        assert!(!should_prefer_native_youtube_download(
            yt_url,
            &explicit_sidecar_spec,
            false
        ));

        // Actual user MP4 preset without explicit caption policy preserves native playback.
        let user_mp4_preset = YouTubePresetRow {
            id: "preset-user-mp4".into(),
            name: "User MP4".into(),
            quality: Some("720p".into()),
            video_codec: Some("avc1".into()),
            audio_format: Some("m4a".into()),
            container: Some("mp4".into()),
            ..Default::default()
        };
        let user_mp4_spec = presets::ResolvedDownloadSpec::resolve(&cfg, &[user_mp4_preset], None);
        assert!(should_prefer_native_youtube_download(
            yt_url,
            &user_mp4_spec,
            true
        ));
        assert!(should_prefer_native_youtube_download(
            yt_url,
            &user_mp4_spec,
            false
        ));

        // Audio-only non-custom preset: m4a stays native-capable, opus requires external fallback.
        let mut audio_m4a_preset = YouTubePresetRow {
            id: "preset-audio-m4a".into(),
            name: "Audio M4A".into(),
            quality: Some("audio".into()),
            audio_format: Some("m4a".into()),
            ..Default::default()
        };
        let audio_m4a_spec =
            presets::ResolvedDownloadSpec::resolve(&cfg, &[audio_m4a_preset.clone()], None);
        assert!(should_prefer_native_youtube_download(
            yt_url,
            &audio_m4a_spec,
            true
        ));
        assert!(should_prefer_native_youtube_download(
            yt_url,
            &audio_m4a_spec,
            false
        ));
        audio_m4a_preset.audio_format = Some("opus".into());
        let audio_opus_spec =
            presets::ResolvedDownloadSpec::resolve(&cfg, &[audio_m4a_preset], None);
        assert!(!should_prefer_native_youtube_download(
            yt_url,
            &audio_opus_spec,
            true
        ));
        assert!(!should_prefer_native_youtube_download(
            yt_url,
            &audio_opus_spec,
            false
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn explicit_mkv_and_caption_policies_route_to_authorized_fallback_or_hold_before_fetch() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let root_no_fallback = tmp.path().join("feeds-no-fallback");
        std::fs::create_dir_all(&root_no_fallback).unwrap();

        let db = Database::open_in_memory().unwrap();
        db.upsert_youtube_preset(&YouTubePresetInput {
            id: "preset-user-mkv-subs".into(),
            name: "User MKV + Sidecar Subs".into(),
            quality: Some("1080p".into()),
            container: Some("mkv".into()),
            embed_subtitles: Some(false),
            write_sidecar_subtitles: Some(true),
            subtitle_languages: Some(vec!["en".into()]),
            ..Default::default()
        })
        .await
        .unwrap();

        db.upsert_manual_youtube_channel(
            "UC_EXPLICIT_MKV",
            "Explicit MKV Channel",
            None,
            "https://www.youtube.com/channel/UC_EXPLICIT_MKV",
            None,
            true,
            None,
        )
        .await
        .unwrap();
        db.update_youtube_channel(
            "UC_EXPLICIT_MKV",
            YouTubeChannelPatch {
                preset_id: Some(Some("preset-user-mkv-subs".into())),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        // 1. Without configured/available fallback, unsupported explicit policy is held before fetch.
        let cfg_missing = FeedsDomainConfig {
            root_path: root_no_fallback.clone(),
            yt_dlp_bin: tmp
                .path()
                .join("missing-yt-dlp")
                .to_string_lossy()
                .to_string(),
            sleep_between_downloads_secs: 0,
            ..Default::default()
        };
        let engine_missing = YouTubeEngine::new(cfg_missing, db.clone(), EventBus::default());
        db.upsert_youtube_video_queued(&NewYouTubeVideoInput {
            video_id: "dQw4w9WgXcQ".into(),
            channel_id: Some("UC_EXPLICIT_MKV".into()),
            extractor: "youtube".into(),
            title: "Explicit Policy Video".into(),
            webpage_url: "https://www.youtube.com/watch?v=dQw4w9WgXcQ".into(),
            status: "queued".into(),
            ..Default::default()
        })
        .await
        .unwrap();

        let held_batch = engine_missing.process_queue_batch(1).await.unwrap();
        assert_eq!(held_batch["failed"], 1);
        assert_eq!(held_batch["succeeded"], 0);
        let held_row = db.get_youtube_video("dQw4w9WgXcQ").await.unwrap().unwrap();
        assert_eq!(held_row.status, "failed");
        assert!(
            held_row
                .error_message
                .as_deref()
                .unwrap_or("")
                .contains("authorized external fallback"),
            "unexpected error_message: {:?}",
            held_row.error_message
        );
        assert!(!root_no_fallback
            .join(".staging")
            .join("dQw4w9WgXcQ")
            .exists());

        // 2. With configured authorized fallback, helper identity is recorded and fallback executes.
        let root_with_fallback = tmp.path().join("feeds-with-fallback");
        std::fs::create_dir_all(&root_with_fallback).unwrap();
        let mock_bin = tmp.path().join("mock-yt-dlp-helper.sh");
        let script = r#"#!/bin/sh
if [ "$1" = "--version" ]; then
  echo "2026.12.12"
  exit 0
fi
OUT=""
while [ $# -gt 0 ]; do
  case "$1" in
    -o) OUT="$2"; shift 2 ;;
    *) shift ;;
  esac
done
TARGET=$(echo "$OUT" | sed 's/%(id)s/dQw4w9WgXcQ/; s/%(ext)s/mkv/')
SUB=$(dirname "$TARGET")/dQw4w9WgXcQ.en.vtt
mkdir -p "$(dirname "$TARGET")"
printf "fake-mkv-payload" > "$TARGET"
printf "WEBVTT\n\n00:00:00.000 --> 00:00:01.000\nHello\n" > "$SUB"
echo 'MONARR_META|{"title":"Explicit Policy Video","id":"dQw4w9WgXcQ","duration":125.0,"vcodec":"vp09.00.41.08","acodec":"opus","width":1920,"height":1080,"fps":30.0,"upload_date":"20261212"}'
"#;
        std::fs::write(&mock_bin, script).unwrap();
        std::fs::set_permissions(&mock_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let cfg_fallback = FeedsDomainConfig {
            root_path: root_with_fallback.clone(),
            yt_dlp_bin: mock_bin.to_string_lossy().to_string(),
            sleep_between_downloads_secs: 0,
            ..Default::default()
        };
        let engine_fallback =
            YouTubeEngine::new(cfg_fallback.clone(), db.clone(), EventBus::default());
        let (engine_status, yt_dlp_status, _) = engine_fallback.probe_engine_and_binaries().await;
        let helper = authorized_external_fallback(&cfg_fallback, &engine_status, &yt_dlp_status)
            .expect("configured fallback helper identity should be recorded");
        assert_eq!(helper.bin, mock_bin.to_string_lossy().as_ref());
        assert_eq!(helper.version, "2026.12.12");

        db.set_youtube_video_status("dQw4w9WgXcQ", "queued", None)
            .await
            .unwrap();
        let ok_batch = engine_fallback.process_queue_batch(1).await.unwrap();
        assert_eq!(ok_batch["succeeded"], 1);
        assert_eq!(ok_batch["failed"], 0);

        let done_row = db.get_youtube_video("dQw4w9WgXcQ").await.unwrap().unwrap();
        assert_eq!(done_row.status, "downloaded");
        let dest = PathBuf::from(done_row.file_path.as_ref().unwrap());
        assert_eq!(dest.extension().and_then(|e| e.to_str()), Some("mkv"));
        assert!(dest.exists());
        assert!(dest.with_extension("en.vtt").exists());
    }

    #[tokio::test]
    async fn native_output_ext_uses_truthful_mp4_m4a_for_implicit_mkv_webm_and_holds_explicit_unsupported(
    ) {
        let yt_url = "https://www.youtube.com/watch?v=dQw4w9WgXcQ";
        let dummy_fmt = |mime: &str, is_video: bool, is_audio: bool, is_prog: bool| {
            youtube_native_extractor::NativeStreamFormat {
                itag: 137,
                url: "https://example.invalid/stream".into(),
                mime_type: mime.into(),
                codecs: "avc1.640028".into(),
                is_video,
                is_audio,
                is_progressive: is_prog,
                width: is_video.then_some(1920),
                height: is_video.then_some(1080),
                fps: is_video.then_some(30),
                bitrate: 1_000_000,
                content_length: Some(1024),
                audio_channels: is_audio.then_some(2),
                average_bitrate: None,
                quality_rank: None,
            }
        };

        for implicit_container in ["mkv", "webm"] {
            let cfg = FeedsDomainConfig {
                container_format: implicit_container.into(),
                ..Default::default()
            };
            let spec = presets::ResolvedDownloadSpec::resolve(&cfg, &[], None);
            assert!(!spec.explicit_container);
            assert_eq!(unsupported_native_explicit_policy(yt_url, &spec), None);
            assert!(should_prefer_native_youtube_download(yt_url, &spec, false));

            let sep = youtube_native_extractor::SelectedStreams::SeparateAv {
                video: dummy_fmt("video/mp4; codecs=\"avc1.640028\"", true, false, false),
                audio: dummy_fmt("audio/mp4; codecs=\"mp4a.40.2\"", false, true, false),
                user_agent: "ua".into(),
            };
            assert_eq!(native_output_ext(&sep, &spec).unwrap(), "mp4");

            let prog_mp4 = youtube_native_extractor::SelectedStreams::Progressive {
                stream: dummy_fmt(
                    "video/mp4; codecs=\"avc1.42001E, mp4a.40.2\"",
                    true,
                    true,
                    true,
                ),
                user_agent: "ua".into(),
            };
            assert_eq!(native_output_ext(&prog_mp4, &spec).unwrap(), "mp4");

            let prog_webm = youtube_native_extractor::SelectedStreams::Progressive {
                stream: dummy_fmt("video/webm; codecs=\"vp9, opus\"", true, true, true),
                user_agent: "ua".into(),
            };
            assert_eq!(native_output_ext(&prog_webm, &spec).unwrap(), "webm");

            let audio = youtube_native_extractor::SelectedStreams::AudioOnly {
                audio: dummy_fmt("audio/mp4; codecs=\"mp4a.40.2\"", false, true, false),
                user_agent: "ua".into(),
            };
            assert_eq!(native_output_ext(&audio, &spec).unwrap(), "m4a");
        }

        // Explicit MP4 preset must reject progressive WebM stream instead of mislabeling it.
        let explicit_mp4_preset = YouTubePresetRow {
            id: "preset-exp-mp4".into(),
            name: "Explicit MP4".into(),
            container: Some("mp4".into()),
            ..Default::default()
        };
        let explicit_mp4_spec = presets::ResolvedDownloadSpec::resolve(
            &FeedsDomainConfig::default(),
            &[explicit_mp4_preset],
            None,
        );
        let prog_webm = youtube_native_extractor::SelectedStreams::Progressive {
            stream: dummy_fmt("video/webm; codecs=\"vp9, opus\"", true, true, true),
            user_agent: "ua".into(),
        };
        assert!(native_output_ext(&prog_webm, &explicit_mp4_spec).is_err());

        // Explicit unsupported container (webm) without external fallback is held before fetch.
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("feeds-explicit-webm");
        std::fs::create_dir_all(&root).unwrap();
        let db = Database::open_in_memory().unwrap();
        db.upsert_youtube_preset(&YouTubePresetInput {
            id: "preset-explicit-webm".into(),
            name: "Explicit WebM".into(),
            quality: Some("1080p".into()),
            container: Some("webm".into()),
            ..Default::default()
        })
        .await
        .unwrap();
        db.upsert_manual_youtube_channel(
            "UC_EXP_WEBM",
            "Explicit WebM Channel",
            None,
            "https://www.youtube.com/channel/UC_EXP_WEBM",
            None,
            true,
            None,
        )
        .await
        .unwrap();
        db.update_youtube_channel(
            "UC_EXP_WEBM",
            YouTubeChannelPatch {
                preset_id: Some(Some("preset-explicit-webm".into())),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        db.upsert_youtube_video_queued(&NewYouTubeVideoInput {
            video_id: "vidExpWebm1".into(),
            channel_id: Some("UC_EXP_WEBM".into()),
            extractor: "youtube".into(),
            title: "Explicit WebM Video".into(),
            webpage_url: "https://www.youtube.com/watch?v=vidExpWebm1".into(),
            status: "queued".into(),
            ..Default::default()
        })
        .await
        .unwrap();

        let cfg = FeedsDomainConfig {
            root_path: root.clone(),
            yt_dlp_bin: tmp
                .path()
                .join("missing-yt-dlp")
                .to_string_lossy()
                .to_string(),
            sleep_between_downloads_secs: 0,
            ..Default::default()
        };
        let engine = YouTubeEngine::new(cfg, db.clone(), EventBus::default());
        let batch = engine.process_queue_batch(1).await.unwrap();
        assert_eq!(batch["failed"], 1);
        assert_eq!(batch["succeeded"], 0);
        let row = db.get_youtube_video("vidExpWebm1").await.unwrap().unwrap();
        assert_eq!(row.status, "failed");
        assert!(row
            .error_message
            .as_deref()
            .unwrap_or("")
            .contains("explicit container 'webm'"));
        assert!(!root.join(".staging").join("vidExpWebm1").exists());
    }

    #[tokio::test]
    async fn wanted_youtube_url_validation_and_finalize_import_work() {
        assert_eq!(
            validate_wanted_youtube_url("https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=5").unwrap(),
            (
                "https://www.youtube.com/watch?v=dQw4w9WgXcQ".into(),
                "dQw4w9WgXcQ".into()
            )
        );
        assert_eq!(
            validate_wanted_youtube_url("https://youtu.be/RH9qr5iXpIA?si=test").unwrap(),
            (
                "https://www.youtube.com/watch?v=RH9qr5iXpIA".into(),
                "RH9qr5iXpIA".into()
            )
        );
        assert!(validate_wanted_youtube_url("http://www.youtube.com/watch?v=dQw4w9WgXcQ").is_err());
        assert!(validate_wanted_youtube_url("https://evil.com/watch?v=dQw4w9WgXcQ").is_err());
        assert!(validate_wanted_youtube_url("https://www.youtube.com/channel/UC123").is_err());
        assert!(validate_wanted_youtube_url("file:///etc/passwd").is_err());

        let tmp = tempfile::tempdir().unwrap();
        let show_root = tmp.path().join("youtube").join("Blippi");
        std::fs::create_dir_all(&show_root).unwrap();
        let staging = show_root.join(".staging");
        std::fs::create_dir_all(&staging).unwrap();
        let staged_file = staging.join("RH9qr5iXpIA.mp4");
        std::fs::write(&staged_file, b"muxed-mp4-bytes").unwrap();

        let db = Database::open_in_memory().unwrap();
        let engine = YouTubeEngine::new(
            FeedsDomainConfig::default(),
            db.clone(),
            EventBus::default(),
        );
        let now = Utc::now();
        let item = CatalogItem {
            id: "sonarr:blippi".into(),
            kind: MediaKind::Tv,
            title: "Blippi".into(),
            year: Some(2014),
            external_id: Some("tvdb:999111".into()),
            monitored: true,
            quality_profile: "default".into(),
            root_path: show_root.clone(),
            status: "wanted".into(),
            metadata_json: json!({ "network": "YouTube" }),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_item(&item).await.unwrap();

        let ep1 = CatalogNode {
            id: "ep-1".into(),
            catalog_item_id: item.id.clone(),
            parent_node_id: None,
            node_kind: monarr_core::CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(2),
            title: "Fire Truck".into(),
            monitored: true,
            air_or_release_at: Some(now - ChronoDuration::days(2)),
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        };
        let ep2 = CatalogNode {
            id: "ep-2".into(),
            catalog_item_id: item.id.clone(),
            parent_node_id: None,
            node_kind: monarr_core::CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(3),
            title: "Garbage Truck".into(),
            monitored: true,
            air_or_release_at: Some(now - ChronoDuration::days(1)),
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_nodes_batch(&[ep1.clone(), ep2])
            .await
            .unwrap();

        // Reject missing item / missing node / non-youtube URL cleanly before network.
        assert!(engine
            .grab_wanted_video("missing-id", None, "https://youtu.be/RH9qr5iXpIA")
            .await
            .is_err());
        assert!(engine
            .grab_wanted_video(
                &item.id,
                Some("missing-node"),
                "https://youtu.be/RH9qr5iXpIA"
            )
            .await
            .is_err());
        assert!(engine
            .grab_wanted_video(&item.id, Some("ep-1"), "http://youtu.be/RH9qr5iXpIA")
            .await
            .is_err());

        // Verify post-download finalization places S01E02 in Season 01, inserts MediaFile, updates node & item.
        let out = engine
            .finalize_wanted_download(
                item.clone(),
                Some(ep1),
                "RH9qr5iXpIA",
                &staged_file,
                None,
                "720p",
            )
            .await
            .unwrap();
        assert_eq!(out["ok"], true);
        assert_eq!(out["node_status"], "available");
        assert_eq!(out["item_status"], "partial");
        let dest = PathBuf::from(out["file_path"].as_str().unwrap());
        assert!(dest.exists());
        assert!(dest
            .to_string_lossy()
            .ends_with("Season 01/Blippi - S01E02 - Fire Truck [RH9qr5iXpIA].mp4"));

        let files = db.list_media_files(Some(item.id.clone())).await.unwrap();
        assert_eq!(files.len(), 1);
        let nodes_after = db.list_catalog_nodes(&item.id).await.unwrap();
        assert_eq!(
            nodes_after.iter().find(|n| n.id == "ep-1").unwrap().status,
            NodeStatus::Available
        );
    }

    #[test]
    fn device_verification_url_complete_synthesis_and_qr() {
        // 1. Standard Google response without verification_url_complete synthesizes pre-filled URL + QR.
        let mut body = json!({
            "device_code": "dev-123",
            "user_code": "ABCD-EFGH",
            "verification_url": "https://www.google.com/device",
            "expires_in": 1800,
            "interval": 5,
        });
        enrich_device_auth_response(&mut body);
        assert_eq!(body["verification_url"], "https://www.google.com/device");
        assert_eq!(
            body["verification_url_complete"],
            "https://www.google.com/device?user_code=ABCD-EFGH"
        );
        assert!(body["qr_matrix"]["size"].as_u64().unwrap_or(0) >= 21);

        // 2. Existing query parameters are preserved with '&' and unsafe chars are percent-encoded.
        let mut body_with_query = json!({
            "user_code": "AB&C= D",
            "verification_uri": "https://www.google.com/device?hl=en",
        });
        enrich_device_auth_response(&mut body_with_query);
        assert_eq!(
            body_with_query["verification_url_complete"],
            "https://www.google.com/device?hl=en&user_code=AB%26C%3D%20D"
        );

        // 3. Trusted Google verification_url_complete is preserved as-is.
        let mut body_google_complete = json!({
            "user_code": "WXYZ-1234",
            "verification_url": "https://www.google.com/device",
            "verification_url_complete": "https://accounts.google.com/o/oauth2/device/usercode?user_code=WXYZ-1234",
        });
        enrich_device_auth_response(&mut body_google_complete);
        assert_eq!(
            body_google_complete["verification_url_complete"],
            "https://accounts.google.com/o/oauth2/device/usercode?user_code=WXYZ-1234"
        );

        // 4. Fail-closed: untrusted/phishing verification_url_complete or http:// is rejected and replaced.
        let mut body_phishing = json!({
            "user_code": "SAFE-9999",
            "verification_url": "https://evil-google.com/phish",
            "verification_url_complete": "http://www.google.com/device?user_code=SAFE-9999",
        });
        enrich_device_auth_response(&mut body_phishing);
        assert_eq!(
            body_phishing["verification_url"],
            "https://www.google.com/device"
        );
        assert_eq!(
            body_phishing["verification_url_complete"],
            "https://www.google.com/device?user_code=SAFE-9999"
        );
    }

    #[test]
    fn oauth_broker_url_validation_fail_closed() {
        assert_eq!(
            validate_oauth_broker_url("https://oauth.getmonarr.com/").unwrap(),
            "https://oauth.getmonarr.com"
        );
        assert_eq!(
            validate_oauth_broker_url("https://getmonarr.com/api/yt-oauth/").unwrap(),
            "https://getmonarr.com/api/yt-oauth"
        );

        for bad in [
            "",
            "http://oauth.getmonarr.com",
            "https://127.0.0.1:8787",
            "https://192.168.1.50:8787",
            "https://10.0.0.1",
            "https://172.16.0.5",
            "https://169.254.169.254/latest",
            "https://100.64.0.1",
            "https://[::1]/broker",
            "https://[fe80::1]/broker",
            "https://[fc00::1]/broker",
            "https://localhost/broker",
            "https://nas.local/broker",
            "https://broker.internal",
            "https://intranet",
            "https://user:pass@oauth.getmonarr.com",
            "https://oauth.getmonarr.com?foo=bar",
            "https://oauth.getmonarr.com#frag",
            "file:///etc/passwd",
        ] {
            assert!(
                validate_oauth_broker_url(bad).is_err(),
                "expected broker URL to be rejected: {bad}"
            );
        }
    }

    #[tokio::test]
    async fn youtube_status_exposes_one_click_fields_and_setup_links() {
        let db = Database::open_in_memory().unwrap();
        let engine = YouTubeEngine::new(
            FeedsDomainConfig::default(),
            db.clone(),
            EventBus::default(),
        );

        let st_unconfigured = engine.status().await.unwrap();
        let oauth_u = &st_unconfigured["oauth"];
        assert_eq!(oauth_u["ready_for_one_click"], true);
        assert_eq!(oauth_u["credential_source"], "youtube_tv");
        assert_eq!(oauth_u["broker_configured"], false);
        assert_eq!(oauth_u["recommended_flow"], "device");
        assert_eq!(
            oauth_u["setup_links"]["enable_youtube_api"],
            SETUP_LINK_ENABLE_YOUTUBE_API
        );
        assert_eq!(
            oauth_u["setup_links"]["create_oauth_client"],
            SETUP_LINK_CREATE_OAUTH_CLIENT
        );
        assert_eq!(oauth_u["setup_links"]["test_users"], SETUP_LINK_TEST_USERS);
        assert_eq!(
            oauth_u["setup_links"]["takeout_youtube"],
            SETUP_LINK_TAKEOUT_YOUTUBE
        );

        // Saving a TV/Device client_secret JSON overrides to BYO vault with recommended_flow="device".
        engine
            .save_oauth_config(OAuthConfigSaveReq {
                client_json: Some(
                    r#"{"installed":{"client_id":"123-tv.apps.googleusercontent.com","client_secret":"GOCSPX-test-secret"}}"#
                        .to_string(),
                ),
                ..Default::default()
            })
            .await
            .unwrap();
        let st_device = engine.status().await.unwrap();
        assert_eq!(st_device["oauth"]["ready_for_one_click"], true);
        assert_eq!(st_device["oauth"]["credential_source"], "config");
        assert_eq!(st_device["oauth"]["recommended_flow"], "device");
        assert_eq!(st_device["oauth"]["client_type"], "device");

        // Saving a Web client_secret JSON sets recommended_flow="web".
        engine
            .save_oauth_config(OAuthConfigSaveReq {
                client_json: Some(
                    r#"{"web":{"client_id":"456-web.apps.googleusercontent.com","client_secret":"GOCSPX-web-secret","redirect_uris":["https://monarr.example.com/api/v1/youtube/oauth/callback"]}}"#
                        .to_string(),
                ),
                ..Default::default()
            })
            .await
            .unwrap();
        let st_web = engine.status().await.unwrap();
        assert_eq!(st_web["oauth"]["ready_for_one_click"], true);
        assert_eq!(st_web["oauth"]["recommended_flow"], "web");
        assert_eq!(st_web["oauth"]["client_type"], "web");
    }

    #[test]
    fn youtube_tv_html_identity_parser_extracts_dynamic_creds() {
        let html = r#"
            <script>
            ytcfg.set({"INNERTUBE_API_KEY":"fake-api-key-123","INNERTUBE_CLIENT_VERSION":"7.20261208.15.00","INNERTUBE_CLIENT_NAME":"TVHTML5"});
            var auth = {clientId:"123456789-testtvclient.apps.googleusercontent.com",jU:"test-tv-secret-placeholder"};
            </script>
        "#;
        let id = parse_youtube_tv_oauth_identity(html).unwrap();
        assert_eq!(
            id.client_id,
            "123456789-testtvclient.apps.googleusercontent.com"
        );
        assert_eq!(id.client_secret, "test-tv-secret-placeholder");
        assert_eq!(id.api_key.as_deref(), Some("fake-api-key-123"));
        assert_eq!(id.client_version, "7.20261208.15.00");

        assert!(parse_youtube_tv_oauth_identity("<html>no creds</html>").is_err());
    }

    #[test]
    fn device_poll_handles_http_200_error_bodies() {
        // youtube.com/o/oauth2/token returns HTTP 200 even on authorization_pending / slow_down / etc.
        let pending = classify_device_poll_response(
            true,
            &json!({"error": "authorization_pending", "error_description": "Precondition Required"}),
            true,
        )
        .unwrap()
        .unwrap();
        assert_eq!(pending["status"], "pending");
        assert_eq!(pending["slow_down"], false);

        let slow = classify_device_poll_response(true, &json!({"error": "slow_down"}), true)
            .unwrap()
            .unwrap();
        assert_eq!(slow["status"], "pending");
        assert_eq!(slow["slow_down"], true);

        let expired = classify_device_poll_response(true, &json!({"error": "expired_token"}), true)
            .unwrap()
            .unwrap();
        assert_eq!(expired["status"], "expired");

        let denied = classify_device_poll_response(true, &json!({"error": "access_denied"}), true)
            .unwrap()
            .unwrap();
        assert_eq!(denied["status"], "denied");

        // Valid token response returns None (proceed to persist_token_response).
        assert!(classify_device_poll_response(
            true,
            &json!({"access_token": "ya29.test", "expires_in": 3600}),
            true
        )
        .is_none());
    }

    #[test]
    fn tv_account_menu_and_fechannels_parsers_extract_profile_and_subscriptions() {
        let menu = json!({
            "actions": [{
                "openPopupAction": {
                    "popup": {
                        "multiPageMenuRenderer": {
                            "header": {
                                "activeAccountHeaderRenderer": {
                                    "accountName": {"simpleText": "Alex"},
                                    "channelHandle": {"simpleText": "@alex_tv"},
                                    "accountPhoto": {"thumbnails": [{"url": "//yt3.ggpht.com/avatar.jpg"}]}
                                }
                            }
                        }
                    }
                }
            }]
        });
        let profile = parse_tv_account_menu_profile(&menu).unwrap();
        assert_eq!(profile.title, "Alex");
        assert_eq!(profile.handle.as_deref(), Some("@alex_tv"));
        assert_eq!(
            profile.thumbnail_url.as_deref(),
            Some("https://yt3.ggpht.com/avatar.jpg")
        );

        let fechannels = json!({
            "contents": {
                "tvBrowseRenderer": {
                    "items": [
                        {
                            "gridChannelRenderer": {
                                "channelId": "UC1111111111111111111111",
                                "title": {"simpleText": "Channel One"},
                                "navigationEndpoint": {"browseEndpoint": {"browseId": "UC1111111111111111111111", "canonicalBaseUrl": "/@chanone"}},
                                "thumbnail": {"thumbnails": [{"url": "//yt3.ggpht.com/one.jpg"}]}
                            }
                        },
                        {
                            "tileRenderer": {
                                "onSelectCommand": {"browseEndpoint": {"browseId": "UC2222222222222222222222", "canonicalBaseUrl": "/@chantwo"}},
                                "metadata": {"tileMetadataRenderer": {"title": {"simpleText": "Channel Two"}}},
                                "header": {"tileHeaderRenderer": {"thumbnail": {"thumbnails": [{"url": "https://yt3.ggpht.com/two.jpg"}]}}}
                            }
                        },
                        {
                            "guideEntryRenderer": {
                                "formattedTitle": {"simpleText": "Channel Three"},
                                "navigationEndpoint": {"browseEndpoint": {"browseId": "UC3333333333333333333333"}}
                            }
                        }
                    ],
                    "continuations": [
                        {"nextContinuationData": {"continuation": "next-page-token-42"}}
                    ]
                }
            }
        });
        let mut subs = Vec::new();
        let mut seen = HashSet::new();
        let mut next = None;
        collect_channel_renderers(&fechannels, &mut subs, &mut seen, &mut next);
        assert_eq!(subs.len(), 3);
        assert_eq!(subs[0].channel_id, "UC1111111111111111111111");
        assert_eq!(subs[0].handle.as_deref(), Some("@chanone"));
        assert_eq!(subs[1].channel_id, "UC2222222222222222222222");
        assert_eq!(subs[1].title, "Channel Two");
        assert_eq!(subs[2].channel_id, "UC3333333333333333333333");
        assert_eq!(subs[2].title, "Channel Three");
        assert_eq!(next.as_deref(), Some("next-page-token-42"));
    }

    #[test]
    fn tv_innertube_routing_applies_even_when_stored_scope_is_youtube_readonly() {
        // Built-in youtube_tv credential_source ALWAYS routes to InnerTube, even if an
        // already-connected account row had youtube.readonly or canonicalized Google scope stored.
        assert!(should_use_tv_innertube(
            YOUTUBE_READONLY_SCOPE,
            "youtube_tv"
        ));
        assert!(should_use_tv_innertube(
            "https://www.googleapis.com/auth/youtube https://www.googleapis.com/auth/youtube-paid-content",
            "config"
        ));
        assert!(should_use_tv_innertube(YOUTUBE_TV_OAUTH_SCOPE, "vault"));

        // BYO Google Cloud OAuth with youtube.readonly continues using YouTube Data API v3.
        assert!(!should_use_tv_innertube(YOUTUBE_READONLY_SCOPE, "config"));
        assert!(!should_use_tv_innertube(YOUTUBE_READONLY_SCOPE, "vault"));
        assert!(!should_use_tv_innertube(YOUTUBE_READONLY_SCOPE, "broker"));
    }

    #[tokio::test]
    async fn recycle_requires_exclusive_feed_owner() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let dir = root.join("Show").join("Season 2026");
        std::fs::create_dir_all(&dir).unwrap();
        let media = dir.join("shared [videxcl00001].mp4");
        std::fs::write(&media, b"shared-payload").unwrap();
        let path_str = media.to_string_lossy().to_string();

        let db = Database::open_in_memory().unwrap();
        let now = Utc::now();
        db.seed_existing_downloaded_videos_batch(&[
            SeedDownloadedVideoInput {
                video_id: "videxcl00001".into(),
                title: "Owner 1".into(),
                status: "downloaded".into(),
                file_path: Some(path_str.clone()),
                downloaded_at: Some(now),
                ..Default::default()
            },
            SeedDownloadedVideoInput {
                video_id: "videxcl00002".into(),
                title: "Owner 2".into(),
                status: "downloaded".into(),
                file_path: Some(path_str.clone()),
                downloaded_at: Some(now),
                ..Default::default()
            },
        ])
        .await
        .unwrap();

        let non_owner = recycle_and_commit_feed_output(
            &db,
            root,
            FeedSource::YouTube,
            "vidother0001",
            &path_str,
            None,
            "manual_delete",
        )
        .await
        .map_err(FeedRemovalError::into_error)
        .unwrap_err();
        assert!(matches!(non_owner, MonarrError::Policy(_)));
        assert!(media.exists());

        let shared_err = recycle_and_commit_feed_output(
            &db,
            root,
            FeedSource::YouTube,
            "videxcl00001",
            &path_str,
            None,
            "manual_delete",
        )
        .await
        .map_err(FeedRemovalError::into_error)
        .unwrap_err();
        assert!(matches!(shared_err, MonarrError::Policy(_)));
        assert!(media.exists());
        assert_eq!(
            db.get_youtube_video("videxcl00001")
                .await
                .unwrap()
                .unwrap()
                .status,
            "downloaded"
        );

        assert!(db
            .set_youtube_video_status("videxcl00002", "deleted", Some("released"))
            .await
            .unwrap());

        recycle_and_commit_feed_output(
            &db,
            root,
            FeedSource::YouTube,
            "videxcl00001",
            &path_str,
            None,
            "manual_delete",
        )
        .await
        .map_err(FeedRemovalError::into_error)
        .unwrap();
        assert!(!media.exists());
        assert_eq!(
            db.get_youtube_video("videxcl00001")
                .await
                .unwrap()
                .unwrap()
                .status,
            "deleted"
        );
    }

    #[tokio::test]
    async fn recycle_simultaneous_calls_on_same_row_have_one_winner_only() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let dir = root.join("Show").join("Season 2026");
        std::fs::create_dir_all(&dir).unwrap();
        let media = dir.join("race [vidsimul0001].mp4");
        std::fs::write(&media, b"race-payload").unwrap();
        let path_str = media.to_string_lossy().to_string();

        let db = Database::open_in_memory().unwrap();
        db.seed_existing_downloaded_videos_batch(&[SeedDownloadedVideoInput {
            video_id: "vidsimul0001".into(),
            title: "Race".into(),
            status: "downloaded".into(),
            file_path: Some(path_str.clone()),
            downloaded_at: Some(Utc::now()),
            ..Default::default()
        }])
        .await
        .unwrap();

        let (res_a, res_b) = tokio::join!(
            async {
                recycle_and_commit_feed_output(
                    &db,
                    root,
                    FeedSource::YouTube,
                    "vidsimul0001",
                    &path_str,
                    None,
                    "manual_delete",
                )
                .await
                .map_err(FeedRemovalError::into_error)
            },
            async {
                recycle_and_commit_feed_output(
                    &db,
                    root,
                    FeedSource::YouTube,
                    "vidsimul0001",
                    &path_str,
                    None,
                    "manual_delete",
                )
                .await
                .map_err(FeedRemovalError::into_error)
            }
        );

        let winners = [res_a.is_ok(), res_b.is_ok()]
            .into_iter()
            .filter(|&ok| ok)
            .count();
        assert_eq!(winners, 1);
        assert!(!media.exists());
        let row = db.get_youtube_video("vidsimul0001").await.unwrap().unwrap();
        assert_eq!(row.status, "deleted");
        assert!(row.file_path.is_none());
    }

    #[tokio::test]
    async fn apply_retention_trigger_rejection_after_staging_and_reopen_restores_original_bytes() {
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("youtube-retention.db");
        let db = Database::open(&db_path).unwrap();
        let root = tmp.path().join("youtube");
        let dir = root.join("Show").join("Season 2026");
        std::fs::create_dir_all(&dir).unwrap();

        let expired_path = dir.join("expired [vidretfail01].mp4");
        let recent_path = dir.join("recent [vidretkeep01].mp4");
        let original_bytes = b"original-video-payload";
        let recent_bytes = b"recent-video-payload";
        std::fs::write(&expired_path, original_bytes).unwrap();
        std::fs::write(&recent_path, recent_bytes).unwrap();

        db.upsert_manual_youtube_channel(
            "UC_RET_FAIL",
            "Show",
            None,
            "https://www.youtube.com/channel/UC_RET_FAIL",
            None,
            true,
            None,
        )
        .await
        .unwrap();

        let now = Utc::now();
        db.seed_existing_downloaded_videos_batch(&[
            SeedDownloadedVideoInput {
                video_id: "vidretfail01".into(),
                channel_id: Some("UC_RET_FAIL".into()),
                title: "Expired".into(),
                status: "downloaded".into(),
                file_path: Some(expired_path.to_string_lossy().to_string()),
                downloaded_at: Some(now - ChronoDuration::days(40)),
                ..Default::default()
            },
            SeedDownloadedVideoInput {
                video_id: "vidretkeep01".into(),
                channel_id: Some("UC_RET_FAIL".into()),
                title: "Recent".into(),
                status: "downloaded".into(),
                file_path: Some(recent_path.to_string_lossy().to_string()),
                downloaded_at: Some(now - ChronoDuration::days(2)),
                ..Default::default()
            },
        ])
        .await
        .unwrap();

        db.with_conn(|conn| {
            conn.execute_batch(
                "CREATE TRIGGER inject_yt_fail BEFORE UPDATE ON youtube_videos
                 BEGIN SELECT RAISE(ABORT, 'injected'); END;",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();

        let cfg = FeedsDomainConfig {
            root_path: root,
            retention_days: 30,
            ..Default::default()
        };
        let engine = YouTubeEngine::new(cfg.clone(), db.clone(), EventBus::default());
        assert!(engine.apply_retention().await.is_err());

        drop(engine);
        drop(db);
        let db = Database::open(&db_path).unwrap();
        for (id, path, bytes) in [
            ("vidretfail01", &expired_path, original_bytes.as_slice()),
            ("vidretkeep01", &recent_path, recent_bytes.as_slice()),
        ] {
            let row = db.get_youtube_video(id).await.unwrap().unwrap();
            assert_eq!(row.status, "downloaded");
            assert!(row.skip_reason.is_none());
            assert_eq!(row.file_path.as_deref(), path.to_str());
            assert_eq!(std::fs::read(path).unwrap(), bytes);
            assert!(db
                .get_kv(&format!("feed.recycle.intent.v1.youtube.{id}"))
                .await
                .unwrap()
                .is_none());
        }

        db.with_conn(|conn| {
            conn.execute_batch("DROP TRIGGER inject_yt_fail;")
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();
        let engine = YouTubeEngine::new(cfg, db.clone(), EventBus::default());
        assert_eq!(engine.apply_retention().await.unwrap(), 1);
        assert!(!expired_path.exists());
        assert_eq!(std::fs::read(&recent_path).unwrap(), recent_bytes);

        let pruned = db.get_youtube_video("vidretfail01").await.unwrap().unwrap();
        assert_eq!(pruned.status, "deleted");
        assert_eq!(pruned.skip_reason.as_deref(), Some("retention_pruned"));
        assert!(pruned.file_path.is_none());
    }

    #[tokio::test]
    async fn apply_retention_independent_subscription_sharing_file_prevents_removal() {
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("youtube-shared.db");
        let db = Database::open(&db_path).unwrap();
        let root = tmp.path().join("youtube");
        let dir = root.join("SharedShow").join("Season 2026");
        std::fs::create_dir_all(&dir).unwrap();

        let shared_path = dir.join("shared [vidshare_a01].mp4");
        let payload = b"shared-subscription-bytes";
        std::fs::write(&shared_path, payload).unwrap();
        let path_str = shared_path.to_string_lossy().to_string();

        for (cid, title) in [("UC_SUB_A", "Sub A"), ("UC_SUB_B", "Sub B")] {
            db.upsert_manual_youtube_channel(
                cid,
                title,
                None,
                &format!("https://www.youtube.com/channel/{cid}"),
                None,
                true,
                None,
            )
            .await
            .unwrap();
        }

        let now = Utc::now();
        db.seed_existing_downloaded_videos_batch(&[
            SeedDownloadedVideoInput {
                video_id: "vidshare_a01".into(),
                channel_id: Some("UC_SUB_A".into()),
                title: "Shared A".into(),
                status: "downloaded".into(),
                file_path: Some(path_str.clone()),
                downloaded_at: Some(now - ChronoDuration::days(40)),
                ..Default::default()
            },
            SeedDownloadedVideoInput {
                video_id: "vidshare_b01".into(),
                channel_id: Some("UC_SUB_B".into()),
                title: "Shared B".into(),
                status: "downloaded".into(),
                file_path: Some(path_str.clone()),
                downloaded_at: Some(now),
                ..Default::default()
            },
        ])
        .await
        .unwrap();

        let cfg = FeedsDomainConfig {
            root_path: root,
            retention_days: 30,
            ..Default::default()
        };
        let engine = YouTubeEngine::new(cfg, db.clone(), EventBus::default());

        assert_eq!(engine.apply_retention().await.unwrap(), 0);
        assert_eq!(std::fs::read(&shared_path).unwrap(), payload);
        for id in ["vidshare_a01", "vidshare_b01"] {
            let row = db.get_youtube_video(id).await.unwrap().unwrap();
            assert_eq!(row.status, "downloaded");
            assert_eq!(row.file_path.as_deref(), Some(path_str.as_str()));
        }

        assert!(db
            .set_youtube_video_status("vidshare_b01", "deleted", Some("released"))
            .await
            .unwrap());
        assert_eq!(engine.apply_retention().await.unwrap(), 1);
        assert!(!shared_path.exists());
        let pruned = db.get_youtube_video("vidshare_a01").await.unwrap().unwrap();
        assert_eq!(pruned.status, "deleted");
        assert_eq!(pruned.skip_reason.as_deref(), Some("retention_pruned"));
        assert!(pruned.file_path.is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn apply_retention_e2e_rss_shared_mount_hardlink_inode_swap_and_similar_prefix() {
        use std::os::unix::fs::MetadataExt;

        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("youtube-retention-e2e.db");
        let db = Database::open(&db_path).unwrap();
        let root = tmp.path().join("youtube");
        let offline_root = tmp.path().join("youtube-offline");
        let dir = root.join("SharedShow").join("Season 2026");
        std::fs::create_dir_all(&dir).unwrap();

        let shared_path = dir.join("Shared [vidcross0001].mp4");
        let shared_bytes = b"cross-sub-shared-bytes";
        std::fs::write(&shared_path, shared_bytes).unwrap();

        let owned_path = dir.join("Owned [vidowned0001].mp4");
        let owned_bytes = b"owned-video-bytes";
        std::fs::write(&owned_path, owned_bytes).unwrap();

        let owned_sub = dir.join("Owned [vidowned0001].en.vtt");
        let owned_sub_bytes = b"WEBVTT\n\n00:00:00.000 --> 00:00:01.000\nOwned\n";
        std::fs::write(&owned_sub, owned_sub_bytes).unwrap();

        let similar_sub_suffix = dir.join("Owned [vidowned0001]2.en.vtt");
        let similar_sub_suffix_bytes = b"WEBVTT\n\nsuffix\n";
        std::fs::write(&similar_sub_suffix, similar_sub_suffix_bytes).unwrap();

        let similar_sub_extra = dir.join("Owned [vidowned0001]_extra.srt");
        let similar_sub_extra_bytes = b"1\n00:00:00,000 --> 00:00:01,000\nextra\n";
        std::fs::write(&similar_sub_extra, similar_sub_extra_bytes).unwrap();

        let similar_sub_long_lang = dir.join("Owned [vidowned0001].english.vtt");
        let similar_sub_long_lang_bytes = b"WEBVTT\n\nlonglang\n";
        std::fs::write(&similar_sub_long_lang, similar_sub_long_lang_bytes).unwrap();

        let unrelated_video = dir.join("Owned [vidowned0001] - Bonus.mp4");
        let unrelated_video_bytes = b"unrelated-bonus-bytes";
        std::fs::write(&unrelated_video, unrelated_video_bytes).unwrap();

        let swapped_path = dir.join("Swapped [vidswap00001].mp4");
        std::fs::write(&swapped_path, b"original-swapped-bytes").unwrap();

        let now = Utc::now();
        let yt_cat_id = "yt-ch-UC_E2E_RET".to_string();
        db.upsert_manual_youtube_channel(
            "UC_E2E_RET",
            "SharedShow",
            None,
            "https://www.youtube.com/channel/UC_E2E_RET",
            None,
            true,
            None,
        )
        .await
        .unwrap();
        db.upsert_catalog_item(&CatalogItem {
            id: yt_cat_id.clone(),
            kind: MediaKind::ChannelFeed,
            title: "SharedShow".into(),
            year: None,
            external_id: Some("UC_E2E_RET".into()),
            monitored: true,
            quality_profile: "feeds-video".into(),
            root_path: root.join("SharedShow"),
            status: "continuing".into(),
            metadata_json: json!({ "source": "youtube" }),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
        db.set_youtube_channel_catalog_item("UC_E2E_RET", &yt_cat_id)
            .await
            .unwrap();

        let owned_meta = std::fs::metadata(&owned_path).unwrap();
        let owned_sha = Sha256::digest(owned_bytes).to_vec();
        let swapped_meta = std::fs::metadata(&swapped_path).unwrap();
        let swapped_sha = Sha256::digest(b"original-swapped-bytes").to_vec();

        let shared_str = shared_path.to_string_lossy().to_string();
        let owned_str = owned_path.to_string_lossy().to_string();
        let swapped_str = swapped_path.to_string_lossy().to_string();
        let root_str = root.to_string_lossy().to_string();

        db.with_conn({
            let yt_cat_id = yt_cat_id.clone();
            let owned_str = owned_str.clone();
            let swapped_str = swapped_str.clone();
            let shared_str = shared_str.clone();
            let root_str = root_str.clone();
            let now_str = now.to_rfc3339();
            move |conn| {
                for (mf_id, path_str, dev, ino, size_bytes, sha) in [
                    (
                        "mf-owned-1",
                        &owned_str,
                        owned_meta.dev() as i64,
                        owned_meta.ino() as i64,
                        owned_meta.len() as i64,
                        &owned_sha,
                    ),
                    (
                        "mf-swap-1",
                        &swapped_str,
                        swapped_meta.dev() as i64,
                        swapped_meta.ino() as i64,
                        swapped_meta.len() as i64,
                        &swapped_sha,
                    ),
                ] {
                    conn.execute(
                        "INSERT INTO media_files(id,catalog_item_id,path,size_bytes,dev,ino,quality_label,score,imported_at,superseded)
                         VALUES (?1,?2,?3,?4,?5,?6,'1080p',100,?7,0)",
                        monarr_db::rusqlite::params![
                            mf_id,
                            yt_cat_id,
                            path_str,
                            size_bytes,
                            dev,
                            ino,
                            now_str
                        ],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                    conn.execute(
                        "INSERT INTO media_file_revisions(media_file_id,sha256,stat_token) VALUES (?1,?2,'')",
                        monarr_db::rusqlite::params![mf_id, sha],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                    conn.execute(
                        "INSERT INTO inode_index(path,dev,ino,nlink,size_bytes,modified_at) VALUES (?1,?2,?3,1,?4,?5)",
                        monarr_db::rusqlite::params![path_str, dev, ino, size_bytes, now_str],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                }

                conn.execute(
                    "INSERT INTO catalog_items(id,kind,title,monitored,quality_profile,root_path,status,metadata_json,created_at,updated_at)
                     VALUES ('cat-rss-shared','channel_feed','RSS Feed',1,'default',?1,'continuing','{}',?2,?2)",
                    monarr_db::rusqlite::params![root_str, now_str],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                conn.execute(
                    "INSERT INTO rss_feeds(id,title,feed_url,enabled,output_root,retention_days,catalog_item_id,created_at,updated_at)
                     VALUES ('rss-feed-shared','RSS Feed','https://example.org/feed.xml',1,?1,30,'cat-rss-shared',?2,?2)",
                    monarr_db::rusqlite::params![root_str, now_str],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                conn.execute(
                    "INSERT INTO rss_feed_items(id,feed_id,item_guid,title,media_url,published_at,status,file_path,created_at,updated_at)
                     VALUES ('rss-item-shared','rss-feed-shared','guid-shared','Shared RSS','https://example.org/shared.mp4',?1,'downloaded',?2,?1,?1)",
                    monarr_db::rusqlite::params![now_str, shared_str],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            }
        })
        .await
        .unwrap();

        let expired_at = now - ChronoDuration::days(40);
        db.seed_existing_downloaded_videos_batch(&[
            SeedDownloadedVideoInput {
                video_id: "vidcross0001".into(),
                channel_id: Some("UC_E2E_RET".into()),
                title: "Cross Subscription Shared".into(),
                status: "downloaded".into(),
                file_path: Some(shared_str.clone()),
                downloaded_at: Some(expired_at),
                ..Default::default()
            },
            SeedDownloadedVideoInput {
                video_id: "vidowned0001".into(),
                channel_id: Some("UC_E2E_RET".into()),
                title: "Owned".into(),
                status: "downloaded".into(),
                file_path: Some(owned_str.clone()),
                media_file_id: Some("mf-owned-1".into()),
                downloaded_at: Some(expired_at),
                ..Default::default()
            },
            SeedDownloadedVideoInput {
                video_id: "vidswap00001".into(),
                channel_id: Some("UC_E2E_RET".into()),
                title: "Swapped".into(),
                status: "downloaded".into(),
                file_path: Some(swapped_str.clone()),
                media_file_id: Some("mf-swap-1".into()),
                downloaded_at: Some(expired_at),
                ..Default::default()
            },
        ])
        .await
        .unwrap();

        let cfg = FeedsDomainConfig {
            root_path: root.clone(),
            retention_days: 30,
            ..Default::default()
        };
        let engine = YouTubeEngine::new(cfg.clone(), db.clone(), EventBus::default());

        // 1. Mount disappearance must not prune any files or mutate rows.
        std::fs::rename(&root, &offline_root).unwrap();
        assert_eq!(engine.apply_retention().await.unwrap(), 0);
        std::fs::rename(&offline_root, &root).unwrap();
        assert_eq!(std::fs::read(&shared_path).unwrap(), shared_bytes);
        assert_eq!(std::fs::read(&owned_path).unwrap(), owned_bytes);

        // 2. Cross-subscription RSS sharing, added hardlink, and inode swap all prevent pruning.
        let hardlink_path = dir.join("Owned-hardlink.mp4");
        std::fs::hard_link(&owned_path, &hardlink_path).unwrap();
        std::fs::remove_file(&swapped_path).unwrap();
        std::fs::write(&swapped_path, b"swapped-new-inode-bytes").unwrap();

        assert_eq!(engine.apply_retention().await.unwrap(), 0);
        assert!(matches!(
            engine.video_action("vidcross0001", "delete_file").await,
            Err(MonarrError::Policy(_))
        ));
        assert_eq!(std::fs::read(&shared_path).unwrap(), shared_bytes);
        assert_eq!(std::fs::read(&owned_path).unwrap(), owned_bytes);
        assert_eq!(std::fs::read(&hardlink_path).unwrap(), owned_bytes);
        assert_eq!(
            std::fs::read(&swapped_path).unwrap(),
            b"swapped-new-inode-bytes"
        );
        for id in ["vidcross0001", "vidowned0001", "vidswap00001"] {
            assert_eq!(
                db.get_youtube_video(id).await.unwrap().unwrap().status,
                "downloaded"
            );
        }
        assert_eq!(
            db.get_rss_feed_item("rss-item-shared")
                .await
                .unwrap()
                .unwrap()
                .status,
            "downloaded"
        );

        // 3. Reopen DB, remove hardlink: only owned video and exact companion subtitle are pruned;
        //    similar subtitle prefixes and unrelated files remain untouched.
        drop(engine);
        drop(db);
        let db = Database::open(&db_path).unwrap();
        let engine = YouTubeEngine::new(cfg, db.clone(), EventBus::default());

        std::fs::remove_file(&hardlink_path).unwrap();
        assert_eq!(engine.apply_retention().await.unwrap(), 1);

        assert!(!owned_path.exists());
        assert!(!owned_sub.exists());
        let owned_row = db.get_youtube_video("vidowned0001").await.unwrap().unwrap();
        assert_eq!(owned_row.status, "deleted");
        assert_eq!(owned_row.skip_reason.as_deref(), Some("retention_pruned"));
        assert!(owned_row.file_path.is_none());
        assert!(owned_row.media_file_id.is_none());

        assert_eq!(
            std::fs::read(&similar_sub_suffix).unwrap(),
            similar_sub_suffix_bytes
        );
        assert_eq!(
            std::fs::read(&similar_sub_extra).unwrap(),
            similar_sub_extra_bytes
        );
        assert_eq!(
            std::fs::read(&similar_sub_long_lang).unwrap(),
            similar_sub_long_lang_bytes
        );
        assert_eq!(
            std::fs::read(&unrelated_video).unwrap(),
            unrelated_video_bytes
        );
        assert_eq!(std::fs::read(&shared_path).unwrap(), shared_bytes);
        assert_eq!(
            std::fs::read(&swapped_path).unwrap(),
            b"swapped-new-inode-bytes"
        );

        // 4. Releasing the RSS subscription lock allows cross-subscription pruning; swapped-inode remains held.
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE rss_feed_items SET status='deleted', file_path=NULL WHERE id='rss-item-shared'",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        assert_eq!(engine.apply_retention().await.unwrap(), 1);
        assert!(!shared_path.exists());
        let cross_row = db.get_youtube_video("vidcross0001").await.unwrap().unwrap();
        assert_eq!(cross_row.status, "deleted");
        assert_eq!(cross_row.skip_reason.as_deref(), Some("retention_pruned"));
        assert!(cross_row.file_path.is_none());

        assert_eq!(
            std::fs::read(&swapped_path).unwrap(),
            b"swapped-new-inode-bytes"
        );
        assert_eq!(
            db.get_youtube_video("vidswap00001")
                .await
                .unwrap()
                .unwrap()
                .status,
            "downloaded"
        );
    }

    #[tokio::test]
    async fn playlist_snapshot_pages_over_64_items_resume_restart_and_reject_changed_or_gapped_state(
    ) {
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("playlist-paged.db");
        let db = Database::open(&db_path).unwrap();
        let engine = YouTubeEngine::new(
            FeedsDomainConfig::default(),
            db.clone(),
            EventBus::default(),
        );

        let playlist_id = "PL_INTEGRATED_64";
        let account_id = Some("acct-main");
        db.upsert_manual_youtube_playlist(
            playlist_id,
            playlist_id,
            "https://www.youtube.com/playlist?list=PL_INTEGRATED_64",
            "Paged Playlist",
            None,
            None,
            true,
            None,
        )
        .await
        .unwrap();

        let make_entry = |vid: &str| YouTubeAtomEntry {
            video_id: vid.to_string(),
            title: format!("Title {vid}"),
            url: format!("https://www.youtube.com/watch?v={vid}"),
            published_at: None,
            thumbnail_url: None,
            description: None,
            is_short: false,
        };
        let make_snapshot =
            |items: &[(&str, &str)], complete: bool| youtube_native_extractor::PlaylistSnapshot {
                entries: items
                    .iter()
                    .map(|(occ, vid)| ((*occ).to_string(), make_entry(vid)))
                    .collect(),
                complete,
            };

        // 130 occurrences (64 + 64 + 2) with a video repeated across page boundaries.
        let mut pairs_1: Vec<(String, String)> = (0..130)
            .map(|i| {
                let vid = if i == 0 || i == 65 {
                    "vid_repeat1".to_string()
                } else if i == 10 || i == 129 {
                    "vid_repeat2".to_string()
                } else {
                    format!("vid_{i:07}")
                };
                (format!("occ-{i:03}"), vid)
            })
            .collect();
        let refs_1: Vec<(&str, &str)> = pairs_1
            .iter()
            .map(|(o, v)| (o.as_str(), v.as_str()))
            .collect();

        let plan_1 = engine
            .record_playlist_snapshot(account_id, playlist_id, make_snapshot(&refs_1, true))
            .await
            .unwrap()
            .unwrap();
        assert!(plan_1.authoritative);
        assert_eq!(plan_1.occurrences.len(), 130);
        assert_eq!(plan_1.discoveries.len(), 128);
        assert_eq!(
            db.active_playlist_entries(account_id, PLAYLIST_MEMBERSHIP_PROVIDER, playlist_id)
                .await
                .unwrap(),
            pairs_1
        );
        assert_eq!(
            db.playlist_page_state(account_id, PLAYLIST_MEMBERSHIP_PROVIDER, playlist_id)
                .await
                .unwrap(),
            None
        );

        // Discovery persistence for the snapshot enqueues each distinct video once.
        let mut inserted_count = 0usize;
        for (entry, playlist_index) in &plan_1.discoveries {
            if db
                .upsert_youtube_video_discovered(&NewYouTubeVideoInput {
                    video_id: entry.video_id.clone(),
                    channel_id: Some(playlist_id.to_string()),
                    extractor: "youtube".to_string(),
                    title: entry.title.clone(),
                    webpage_url: entry.url.clone(),
                    status: "queued".to_string(),
                    playlist_index: *playlist_index,
                    ..Default::default()
                })
                .await
                .unwrap()
            {
                inserted_count += 1;
            }
        }
        assert_eq!(inserted_count, 128);

        // Reorder two appearances of vid_repeat1 across pages and interrupt after page 0.
        pairs_1.swap(0, 65);
        let refs_reordered: Vec<(&str, &str)> = pairs_1
            .iter()
            .map(|(o, v)| (o.as_str(), v.as_str()))
            .collect();
        db.with_conn(|conn| {
            conn.execute_batch(
                "CREATE TRIGGER fail_playlist_page_2 BEFORE UPDATE ON kv_settings
                 WHEN NEW.value_json LIKE '%:p2%'
                 BEGIN SELECT RAISE(ABORT, 'injected_page_2_failure'); END;",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();

        assert!(engine
            .record_playlist_snapshot(
                account_id,
                playlist_id,
                make_snapshot(&refs_reordered, true),
            )
            .await
            .is_err());

        // Simulate process restart/reopen: page 0 state survived, zero active entries disappeared.
        drop(engine);
        drop(db);
        let db = Database::open(&db_path).unwrap();
        let engine = YouTubeEngine::new(
            FeedsDomainConfig::default(),
            db.clone(),
            EventBus::default(),
        );

        let paused_state = db
            .playlist_page_state(account_id, PLAYLIST_MEMBERSHIP_PROVIDER, playlist_id)
            .await
            .unwrap()
            .expect("persisted page 0 state after interrupt");
        assert_eq!(paused_state.staged_entries.len(), 64);
        assert_eq!(
            db.active_playlist_entries(account_id, PLAYLIST_MEMBERSHIP_PROVIDER, playlist_id)
                .await
                .unwrap()
                .len(),
            130
        );

        // Verify conservative gap refusal on corrupted/gapped page state.
        let digest_reordered = playlist_snapshot_digest(&pairs_1);
        assert_eq!(
            resume_playlist_snapshot_page_index(
                &paused_state,
                &digest_reordered,
                &pairs_1,
                PLAYLIST_DB_PAGE_SIZE,
            ),
            1
        );
        let mut gapped_state = paused_state.clone();
        gapped_state.next_page_token = Some(playlist_snapshot_page_token(&digest_reordered, 2));
        assert_eq!(
            resume_playlist_snapshot_page_index(
                &gapped_state,
                &digest_reordered,
                &pairs_1,
                PLAYLIST_DB_PAGE_SIZE,
            ),
            0
        );
        let mut altered_prefix = paused_state.clone();
        altered_prefix.staged_entries[0].1 = "vid_tampered".to_string();
        assert_eq!(
            resume_playlist_snapshot_page_index(
                &altered_prefix,
                &digest_reordered,
                &pairs_1,
                PLAYLIST_DB_PAGE_SIZE,
            ),
            0
        );

        // Resume the exact same snapshot after clearing the injected failure.
        db.with_conn(|conn| {
            conn.execute_batch("DROP TRIGGER fail_playlist_page_2;")
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();

        let plan_resumed = engine
            .record_playlist_snapshot(
                account_id,
                playlist_id,
                make_snapshot(&refs_reordered, true),
            )
            .await
            .unwrap()
            .unwrap();
        assert!(plan_resumed.authoritative);
        assert_eq!(
            db.active_playlist_entries(account_id, PLAYLIST_MEMBERSHIP_PROVIDER, playlist_id)
                .await
                .unwrap(),
            pairs_1
        );
        assert_eq!(
            db.playlist_page_state(account_id, PLAYLIST_MEMBERSHIP_PROVIDER, playlist_id)
                .await
                .unwrap(),
            None
        );

        // Interrupt again after page 0, restart, then supply a CHANGED snapshot:
        // the old snapshot must not resume or prune against the stale token.
        db.with_conn(|conn| {
            conn.execute_batch(
                "CREATE TRIGGER fail_playlist_page_2 BEFORE UPDATE ON kv_settings
                 WHEN NEW.value_json LIKE '%:p2%'
                 BEGIN SELECT RAISE(ABORT, 'injected_page_2_failure'); END;",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();
        assert!(engine
            .record_playlist_snapshot(
                account_id,
                playlist_id,
                make_snapshot(&refs_reordered, true),
            )
            .await
            .is_err());

        drop(engine);
        drop(db);
        let db = Database::open(&db_path).unwrap();
        let engine = YouTubeEngine::new(
            FeedsDomainConfig::default(),
            db.clone(),
            EventBus::default(),
        );
        db.with_conn(|conn| {
            conn.execute_batch("DROP TRIGGER fail_playlist_page_2;")
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();

        let changed_pairs: Vec<(String, String)> = (0..70)
            .map(|i| (format!("chg-{i:03}"), format!("vid_chg_{i:03}")))
            .collect();
        let refs_changed: Vec<(&str, &str)> = changed_pairs
            .iter()
            .map(|(o, v)| (o.as_str(), v.as_str()))
            .collect();
        engine
            .record_playlist_snapshot(account_id, playlist_id, make_snapshot(&refs_changed, true))
            .await
            .unwrap();
        assert_eq!(
            db.active_playlist_entries(account_id, PLAYLIST_MEMBERSHIP_PROVIDER, playlist_id)
                .await
                .unwrap(),
            changed_pairs
        );
        assert_eq!(
            db.playlist_page_state(account_id, PLAYLIST_MEMBERSHIP_PROVIDER, playlist_id)
                .await
                .unwrap(),
            None
        );

        // An incomplete snapshot never retires existing active occurrences.
        let partial_refs = [("partial-001", "vid_partial1")];
        let partial_plan = engine
            .record_playlist_snapshot(account_id, playlist_id, make_snapshot(&partial_refs, false))
            .await
            .unwrap()
            .unwrap();
        assert!(!partial_plan.authoritative);
        let active_after_partial = db
            .active_playlist_entries(account_id, PLAYLIST_MEMBERSHIP_PROVIDER, playlist_id)
            .await
            .unwrap();
        assert_eq!(active_after_partial.len(), 71);
        assert_eq!(active_after_partial[..70], changed_pairs);
        assert_eq!(
            active_after_partial[70],
            ("partial-001".to_string(), "vid_partial1".to_string())
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn sidecar_publication_two_languages_persists_mapping_and_cleans_staging() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("feeds-two-langs");
        std::fs::create_dir_all(&root).unwrap();

        let db = Database::open_in_memory().unwrap();
        db.upsert_youtube_preset(&YouTubePresetInput {
            id: "preset-two-lang-subs".into(),
            name: "MKV + Two Sidecar Subs".into(),
            quality: Some("1080p".into()),
            container: Some("mkv".into()),
            embed_subtitles: Some(false),
            write_sidecar_subtitles: Some(true),
            subtitle_languages: Some(vec!["en".into(), "es".into()]),
            ..Default::default()
        })
        .await
        .unwrap();

        db.upsert_manual_youtube_channel(
            "UC_TWO_LANGS",
            "Two Langs Channel",
            None,
            "https://www.youtube.com/channel/UC_TWO_LANGS",
            None,
            true,
            None,
        )
        .await
        .unwrap();
        db.update_youtube_channel(
            "UC_TWO_LANGS",
            YouTubeChannelPatch {
                preset_id: Some(Some("preset-two-lang-subs".into())),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        let mock_bin = tmp.path().join("mock-yt-dlp-two-subs.sh");
        let script = r#"#!/bin/sh
if [ "$1" = "--version" ]; then
  echo "2026.12.12"
  exit 0
fi
OUT=""
while [ $# -gt 0 ]; do
  case "$1" in
    -o) OUT="$2"; shift 2 ;;
    *) shift ;;
  esac
done
TARGET=$(echo "$OUT" | sed 's/%(id)s/vidTwoSubs1/; s/%(ext)s/mkv/')
DIR=$(dirname "$TARGET")
mkdir -p "$DIR"
printf "fake-mkv-payload" > "$TARGET"
printf "WEBVTT\n\n00:00:00.000 --> 00:00:01.000\nHello\n" > "$DIR/vidTwoSubs1.en.vtt"
printf "1\n00:00:00,000 --> 00:00:01,000\nHola\n" > "$DIR/vidTwoSubs1.es.srt"
echo 'MONARR_META|{"title":"Two Langs Video","id":"vidTwoSubs1","duration":90.0,"vcodec":"vp09.00.41.08","acodec":"opus","width":1920,"height":1080,"fps":30.0,"upload_date":"20261212"}'
"#;
        std::fs::write(&mock_bin, script).unwrap();
        std::fs::set_permissions(&mock_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let cfg = FeedsDomainConfig {
            root_path: root.clone(),
            yt_dlp_bin: mock_bin.to_string_lossy().to_string(),
            sleep_between_downloads_secs: 0,
            ..Default::default()
        };
        let engine = YouTubeEngine::new(cfg, db.clone(), EventBus::default());
        db.upsert_youtube_video_queued(&NewYouTubeVideoInput {
            video_id: "vidTwoSubs1".into(),
            channel_id: Some("UC_TWO_LANGS".into()),
            extractor: "youtube".into(),
            title: "Two Langs Video".into(),
            webpage_url: "https://www.youtube.com/watch?v=vidTwoSubs1".into(),
            status: "queued".into(),
            ..Default::default()
        })
        .await
        .unwrap();

        let batch = engine.process_queue_batch(1).await.unwrap();
        assert_eq!(batch["succeeded"], 1);
        assert_eq!(batch["failed"], 0);

        let row = db.get_youtube_video("vidTwoSubs1").await.unwrap().unwrap();
        assert_eq!(row.status, "downloaded");
        let dest = PathBuf::from(row.file_path.as_ref().unwrap());
        let en_dst = dest.with_extension("en.vtt");
        let es_dst = dest.with_extension("es.srt");
        assert!(en_dst.exists());
        assert!(es_dst.exists());
        assert!(!root.join(".staging").join("vidTwoSubs1").exists());

        let mf_id = row.media_file_id.clone().unwrap();
        let persisted: Vec<(String, String, String, Option<String>)> = db
            .with_conn(move |conn| {
                let mut stmt = conn
                    .prepare(
                        "SELECT path, language, format, sha256
                         FROM subtitle_tracks
                         WHERE media_file_id = ?1
                         ORDER BY language ASC",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map(monarr_db::rusqlite::params![mf_id], |r| {
                        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                    })
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut out = Vec::new();
                for r in rows {
                    out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                }
                Ok(out)
            })
            .await
            .unwrap();
        assert_eq!(persisted.len(), 2);
        assert_eq!(persisted[0].0, en_dst.to_string_lossy().as_ref());
        assert_eq!(persisted[0].1, "en");
        assert_eq!(persisted[0].2, "vtt");
        assert!(persisted[0].3.is_some());
        assert_eq!(persisted[1].0, es_dst.to_string_lossy().as_ref());
        assert_eq!(persisted[1].1, "es");
        assert_eq!(persisted[1].2, "srt");
        assert!(persisted[1].3.is_some());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn sidecar_publication_rejects_missing_invalid_symlink_unsafe_and_conflict_preserving_staging(
    ) {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        db.upsert_youtube_preset(&YouTubePresetInput {
            id: "preset-strict-subs".into(),
            name: "MKV + Strict Sidecars".into(),
            quality: Some("1080p".into()),
            container: Some("mkv".into()),
            embed_subtitles: Some(false),
            write_sidecar_subtitles: Some(true),
            subtitle_languages: Some(vec!["en".into()]),
            ..Default::default()
        })
        .await
        .unwrap();
        db.upsert_manual_youtube_channel(
            "UC_STRICT_SUB",
            "Strict Sub Channel",
            None,
            "https://www.youtube.com/channel/UC_STRICT_SUB",
            None,
            true,
            None,
        )
        .await
        .unwrap();
        db.update_youtube_channel(
            "UC_STRICT_SUB",
            YouTubeChannelPatch {
                preset_id: Some(Some("preset-strict-subs".into())),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        // 1. Missing required sidecar fails download_single_video and preserves staging media.
        let root_missing = tmp.path().join("feeds-missing-sub");
        std::fs::create_dir_all(&root_missing).unwrap();
        let bin_missing = tmp.path().join("mock-yt-dlp-missing-sub.sh");
        std::fs::write(
            &bin_missing,
            r#"#!/bin/sh
if [ "$1" = "--version" ]; then echo "2026.12.12"; exit 0; fi
OUT=""
while [ $# -gt 0 ]; do case "$1" in -o) OUT="$2"; shift 2 ;; *) shift ;; esac; done
TARGET=$(echo "$OUT" | sed 's/%(id)s/vidMissSub1/; s/%(ext)s/mkv/')
mkdir -p "$(dirname "$TARGET")"
printf "media-evidence" > "$TARGET"
echo 'MONARR_META|{"title":"Missing Sub","id":"vidMissSub1","duration":60.0}'
"#,
        )
        .unwrap();
        std::fs::set_permissions(&bin_missing, std::fs::Permissions::from_mode(0o755)).unwrap();

        let engine_missing = YouTubeEngine::new(
            FeedsDomainConfig {
                root_path: root_missing.clone(),
                yt_dlp_bin: bin_missing.to_string_lossy().to_string(),
                sleep_between_downloads_secs: 0,
                ..Default::default()
            },
            db.clone(),
            EventBus::default(),
        );
        db.upsert_youtube_video_queued(&NewYouTubeVideoInput {
            video_id: "vidMissSub1".into(),
            channel_id: Some("UC_STRICT_SUB".into()),
            extractor: "youtube".into(),
            title: "Missing Sub".into(),
            webpage_url: "https://www.youtube.com/watch?v=vidMissSub1".into(),
            status: "queued".into(),
            ..Default::default()
        })
        .await
        .unwrap();
        let res_missing = engine_missing.process_queue_batch(1).await.unwrap();
        assert_eq!(res_missing["failed"], 1);
        assert_eq!(res_missing["succeeded"], 0);
        let row_missing = db.get_youtube_video("vidMissSub1").await.unwrap().unwrap();
        assert_eq!(row_missing.status, "failed");
        assert!(root_missing
            .join(".staging")
            .join("vidMissSub1")
            .join("vidMissSub1.mkv")
            .exists());

        // 2. Unit-level checks for invalid suffix, symlink, unsafe bytes, and stale/conflict target.
        let staging = tmp.path().join("unit-staging");
        let dest_dir = tmp.path().join("unit-dest");
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::create_dir_all(&dest_dir).unwrap();
        let dest_video = dest_dir.join("Ep [vidUnit0001].mkv");

        // Invalid language suffix
        let bad_lang = staging.join("vidUnit0001.bogus.vtt");
        std::fs::write(&bad_lang, b"WEBVTT\n\n00:00:00.000 --> 00:00:01.000\nhi\n").unwrap();
        assert!(sidecar_publication::plan_sidecar_publication(
            &db,
            &staging,
            &dest_video,
            "cat-unit",
            &["en".into()],
            true,
        )
        .await
        .is_err());
        std::fs::remove_file(&bad_lang).unwrap();

        // Symlinked sidecar rejected
        let secret_target = tmp.path().join("secret.txt");
        std::fs::write(&secret_target, b"WEBVTT\n\nsecret\n").unwrap();
        let sym_sub = staging.join("vidUnit0001.en.vtt");
        std::os::unix::fs::symlink(&secret_target, &sym_sub).unwrap();
        assert!(sidecar_publication::plan_sidecar_publication(
            &db,
            &staging,
            &dest_video,
            "cat-unit",
            &["en".into()],
            true,
        )
        .await
        .is_err());
        std::fs::remove_file(&sym_sub).unwrap();

        // Unsafe bytes (NUL / script) rejected
        let unsafe_sub = staging.join("vidUnit0001.en.vtt");
        std::fs::write(&unsafe_sub, b"WEBVTT\0\n<script>alert(1)</script>\n").unwrap();
        assert!(sidecar_publication::plan_sidecar_publication(
            &db,
            &staging,
            &dest_video,
            "cat-unit",
            &["en".into()],
            true,
        )
        .await
        .is_err());

        // Stale / conflicting destination file is never overwritten or deleted
        std::fs::write(
            &unsafe_sub,
            b"WEBVTT\n\n00:00:00.000 --> 00:00:01.000\nFresh\n",
        )
        .unwrap();
        let existing_dst = dest_dir.join("Ep [vidUnit0001].en.vtt");
        std::fs::write(&existing_dst, b"WEBVTT\n\nOld Different Bytes\n").unwrap();
        assert!(sidecar_publication::plan_sidecar_publication(
            &db,
            &staging,
            &dest_video,
            "cat-unit",
            &["en".into()],
            true,
        )
        .await
        .is_err());
        assert_eq!(
            std::fs::read(&existing_dst).unwrap(),
            b"WEBVTT\n\nOld Different Bytes\n"
        );
        assert!(unsafe_sub.exists());
    }

    #[tokio::test]
    async fn sidecar_publication_replay_after_interrupted_publication_accepts_owned_matching_bytes_and_rejects_foreign(
    ) {
        let tmp = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let now = Utc::now();

        let root_a = tmp.path().join("show-a");
        let root_b = tmp.path().join("show-b");
        let staging = tmp.path().join("staging-replay");
        std::fs::create_dir_all(&root_a).unwrap();
        std::fs::create_dir_all(&root_b).unwrap();
        std::fs::create_dir_all(&staging).unwrap();

        for (id, title, root) in [("cat-a", "Show A", &root_a), ("cat-b", "Show B", &root_b)] {
            db.upsert_catalog_item(&CatalogItem {
                id: id.into(),
                kind: MediaKind::Tv,
                title: title.into(),
                year: Some(2026),
                external_id: None,
                monitored: true,
                quality_profile: "default".into(),
                root_path: root.clone(),
                status: "wanted".into(),
                metadata_json: json!({}),
                created_at: now,
                updated_at: now,
            })
            .await
            .unwrap();
        }

        let en_bytes = b"WEBVTT\n\n00:00:00.000 --> 00:00:01.000\nHello\n";
        let es_bytes = b"1\n00:00:00,000 --> 00:00:01,000\nHola\n";
        std::fs::write(staging.join("vidReplay1.en.vtt"), en_bytes).unwrap();
        std::fs::write(staging.join("vidReplay1.es.srt"), es_bytes).unwrap();

        let dest_video = root_a.join("Show A - S01E01 [vidReplay1].mkv");
        let preinstalled_en = root_a.join("Show A - S01E01 [vidReplay1].en.vtt");
        // Simulate interrupted prior publication where en.vtt was installed before DB persist.
        std::fs::write(&preinstalled_en, en_bytes).unwrap();

        let plan = sidecar_publication::plan_sidecar_publication(
            &db,
            &staging,
            &dest_video,
            "cat-a",
            &["en".into(), "es".into()],
            true,
        )
        .await
        .unwrap();
        let published = sidecar_publication::publish_planned_sidecars(&plan)
            .await
            .unwrap();
        assert_eq!(published.len(), 2);
        assert_eq!(std::fs::read(&preinstalled_en).unwrap(), en_bytes);
        assert_eq!(
            std::fs::read(root_a.join("Show A - S01E01 [vidReplay1].es.srt")).unwrap(),
            es_bytes
        );

        let mf_a = db
            .insert_media_file(&MediaFileEntry {
                id: "mf-replay-a".into(),
                catalog_item_id: "cat-a".into(),
                path: dest_video.clone(),
                size_bytes: 10,
                dev: 0,
                ino: 0,
                quality_label: "1080p".into(),
                score: 100,
                source_info_hash: None,
                imported_at: now,
            })
            .await
            .unwrap();
        sidecar_publication::persist_published_sidecars(&db, "cat-a", &mf_a, &published)
            .await
            .unwrap();

        // Idempotent replay by the same owner succeeds.
        let replay_plan = sidecar_publication::plan_sidecar_publication(
            &db,
            &staging,
            &dest_video,
            "cat-a",
            &["en".into(), "es".into()],
            true,
        )
        .await
        .unwrap();
        let replayed = sidecar_publication::publish_planned_sidecars(&replay_plan)
            .await
            .unwrap();
        sidecar_publication::persist_published_sidecars(&db, "cat-a", &mf_a, &replayed)
            .await
            .unwrap();

        // Foreign catalog item cannot claim the already-owned sidecar destination.
        assert!(sidecar_publication::plan_sidecar_publication(
            &db,
            &staging,
            &dest_video,
            "cat-b",
            &["en".into(), "es".into()],
            true,
        )
        .await
        .is_err());
    }

    #[tokio::test]
    async fn wanted_finalize_with_sidecars_preserves_staging_on_error_and_publishes_on_retry() {
        let tmp = tempfile::tempdir().unwrap();
        let show_root = tmp.path().join("youtube").join("Blippi");
        let staging = show_root.join(".staging").join("wanted-vidWantSub01");
        std::fs::create_dir_all(&staging).unwrap();
        let staged_video = staging.join("vidWantSub01.mp4");
        std::fs::write(&staged_video, b"wanted-mp4-bytes").unwrap();

        let db = Database::open_in_memory().unwrap();
        let cfg = FeedsDomainConfig {
            root_path: tmp.path().join("youtube"),
            ..Default::default()
        };
        let engine = YouTubeEngine::new(cfg.clone(), db.clone(), EventBus::default());
        let now = Utc::now();
        let item = CatalogItem {
            id: "sonarr:blippi-subs".into(),
            kind: MediaKind::Tv,
            title: "Blippi".into(),
            year: Some(2014),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: show_root.clone(),
            status: "wanted".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_item(&item).await.unwrap();
        let ep1 = CatalogNode {
            id: "ep-sub-1".into(),
            catalog_item_id: item.id.clone(),
            parent_node_id: None,
            node_kind: monarr_core::CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(1),
            title: "Subtitles Episode".into(),
            monitored: true,
            air_or_release_at: Some(now),
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_nodes_batch(std::slice::from_ref(&ep1))
            .await
            .unwrap();

        let mut spec = presets::ResolvedDownloadSpec::resolve(&cfg, &[], None);
        spec.write_sidecar_subtitles = true;
        spec.embed_subtitles = false;
        spec.subtitle_languages = vec!["en".into()];

        // Missing sidecar must fail and preserve staged_video.
        assert!(engine
            .finalize_wanted_download_with_spec(
                item.clone(),
                Some(ep1.clone()),
                "vidWantSub01",
                &staged_video,
                None,
                "720p",
                Some(&staging),
                &spec,
            )
            .await
            .is_err());
        assert!(staged_video.exists());
        assert_eq!(
            db.list_catalog_nodes(&item.id).await.unwrap()[0].status,
            NodeStatus::Wanted
        );

        // Add valid sidecar and retry -> succeeds and installs sidecar.
        std::fs::write(
            staging.join("vidWantSub01.en.vtt"),
            b"WEBVTT\n\n00:00:00.000 --> 00:00:01.000\nReady\n",
        )
        .unwrap();
        let out = engine
            .finalize_wanted_download_with_spec(
                item.clone(),
                Some(ep1),
                "vidWantSub01",
                &staged_video,
                None,
                "720p",
                Some(&staging),
                &spec,
            )
            .await
            .unwrap();
        assert_eq!(out["ok"], true);
        let dest = PathBuf::from(out["file_path"].as_str().unwrap());
        assert!(dest.exists());
        assert!(dest.with_extension("en.vtt").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn youtube_publish_rejects_foreign_or_different_destination_preserving_staging_and_target(
    ) {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let show_root = tmp.path().join("youtube").join("ForeignShow");
        let staging = show_root.join(".staging").join("wanted-vidForeign01");
        std::fs::create_dir_all(&staging).unwrap();
        let staged_video = staging.join("vidForeign01.mp4");
        std::fs::write(&staged_video, b"fresh-staged-mp4").unwrap();
        std::fs::write(
            staging.join("vidForeign01.en.vtt"),
            b"WEBVTT\n\n00:00:00.000 --> 00:00:01.000\nSub\n",
        )
        .unwrap();

        let db = Database::open_in_memory().unwrap();
        let cfg = FeedsDomainConfig {
            root_path: tmp.path().join("youtube"),
            ..Default::default()
        };
        let engine = YouTubeEngine::new(cfg.clone(), db.clone(), EventBus::default());
        let now = Utc::now();
        let item = CatalogItem {
            id: "sonarr:foreign-show".into(),
            kind: MediaKind::Tv,
            title: "ForeignShow".into(),
            year: Some(2026),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: show_root.clone(),
            status: "wanted".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_item(&item).await.unwrap();
        let ep1 = CatalogNode {
            id: "ep-foreign-1".into(),
            catalog_item_id: item.id.clone(),
            parent_node_id: None,
            node_kind: monarr_core::CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(1),
            title: "Foreign Ep".into(),
            monitored: true,
            air_or_release_at: Some(now),
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_nodes_batch(std::slice::from_ref(&ep1))
            .await
            .unwrap();

        let season_dir = show_root.join("Season 01");
        std::fs::create_dir_all(&season_dir).unwrap();
        let foreign_dest = season_dir.join("ForeignShow - S01E01 - Foreign Ep [vidForeign01].mp4");
        std::fs::write(&foreign_dest, b"foreign-existing-bytes").unwrap();

        let mut spec = presets::ResolvedDownloadSpec::resolve(&cfg, &[], None);
        spec.write_sidecar_subtitles = true;
        spec.embed_subtitles = false;
        spec.subtitle_languages = vec!["en".into()];

        assert!(engine
            .finalize_wanted_download_with_spec(
                item,
                Some(ep1),
                "vidForeign01",
                &staged_video,
                None,
                "720p",
                Some(&staging),
                &spec,
            )
            .await
            .is_err());
        assert_eq!(
            std::fs::read(&foreign_dest).unwrap(),
            b"foreign-existing-bytes"
        );
        assert!(staged_video.exists());
        assert!(!foreign_dest.with_extension("en.vtt").exists());

        // Also verify download_single_video rejects a foreign destination without clobbering.
        let ch_root = tmp.path().join("feeds-foreign-ch");
        std::fs::create_dir_all(&ch_root).unwrap();
        db.upsert_manual_youtube_channel(
            "UC_FOREIGN_CH",
            "ForeignCh",
            None,
            "https://www.youtube.com/channel/UC_FOREIGN_CH",
            None,
            true,
            None,
        )
        .await
        .unwrap();
        let ch_row = db
            .get_youtube_channel("UC_FOREIGN_CH")
            .await
            .unwrap()
            .unwrap();
        let mock_bin = tmp.path().join("mock-yt-dlp-foreign.sh");
        std::fs::write(
            &mock_bin,
            r#"#!/bin/sh
if [ "$1" = "--version" ]; then echo "2026.12.12"; exit 0; fi
OUT=""
while [ $# -gt 0 ]; do case "$1" in -o) OUT="$2"; shift 2 ;; *) shift ;; esac; done
TARGET=$(echo "$OUT" | sed 's/%(id)s/vidForCh001/; s/%(ext)s/mp4/')
mkdir -p "$(dirname "$TARGET")"
printf "new-channel-bytes" > "$TARGET"
echo 'MONARR_META|{"title":"Foreign Video","id":"vidForCh001","duration":60.0,"upload_date":"20261212"}'
"#,
        )
        .unwrap();
        std::fs::set_permissions(&mock_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let ch_cfg = FeedsDomainConfig {
            root_path: ch_root.clone(),
            yt_dlp_bin: mock_bin.to_string_lossy().to_string(),
            sleep_between_downloads_secs: 0,
            ..Default::default()
        };
        let ch_spec = presets::ResolvedDownloadSpec::resolve(&ch_cfg, &[], Some(&ch_row));
        let ch_ctx = presets::TemplateContext {
            subscription_name: ch_row.title.clone(),
            uploader: ch_row.title.clone(),
            title: "Foreign Video".into(),
            uid: "vidForCh001".into(),
            ext: "mp4".into(),
            published_at: DateTime::parse_from_rfc3339("2026-12-12T00:00:00Z")
                .unwrap()
                .with_timezone(&Utc),
            season: 2026,
            episode: 1212,
            episode_numbering_mode: ch_spec.episode_numbering_mode.clone(),
            playlist_index: None,
            playlist_title: None,
        };
        let ch_dest = presets::render_output_path(&ch_spec, &ch_ctx).unwrap();
        std::fs::create_dir_all(ch_dest.parent().unwrap()).unwrap();
        std::fs::write(&ch_dest, b"existing-ch-target").unwrap();

        let ch_engine = YouTubeEngine::new(ch_cfg, db.clone(), EventBus::default());
        db.upsert_youtube_video_queued(&NewYouTubeVideoInput {
            video_id: "vidForCh001".into(),
            channel_id: Some("UC_FOREIGN_CH".into()),
            extractor: "youtube".into(),
            title: "Foreign Video".into(),
            webpage_url: "https://www.youtube.com/watch?v=vidForCh001".into(),
            status: "queued".into(),
            ..Default::default()
        })
        .await
        .unwrap();

        let batch = ch_engine.process_queue_batch(1).await.unwrap();
        assert_eq!(batch["failed"], 1);
        assert_eq!(std::fs::read(&ch_dest).unwrap(), b"existing-ch-target");
        assert!(ch_root
            .join(".staging")
            .join("vidForCh001")
            .join("vidForCh001.mp4")
            .exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn youtube_publish_rejects_symlink_ancestor_without_clobbering_or_publishing_sidecars() {
        let tmp = tempfile::tempdir().unwrap();
        let outside = tmp.path().join("outside");
        let show_root = tmp.path().join("youtube").join("SymlinkShow");
        let staging = show_root.join(".staging").join("wanted-vidSymAnc01");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::create_dir_all(&staging).unwrap();
        std::os::unix::fs::symlink(&outside, show_root.join("Season 01")).unwrap();

        let staged_video = staging.join("vidSymAnc01.mp4");
        std::fs::write(&staged_video, b"staged-mp4-bytes").unwrap();
        std::fs::write(
            staging.join("vidSymAnc01.en.vtt"),
            b"WEBVTT\n\n00:00:00.000 --> 00:00:01.000\nSub\n",
        )
        .unwrap();

        let db = Database::open_in_memory().unwrap();
        let cfg = FeedsDomainConfig {
            root_path: tmp.path().join("youtube"),
            ..Default::default()
        };
        let engine = YouTubeEngine::new(cfg.clone(), db.clone(), EventBus::default());
        let now = Utc::now();
        let item = CatalogItem {
            id: "sonarr:symlink-show".into(),
            kind: MediaKind::Tv,
            title: "SymlinkShow".into(),
            year: Some(2026),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: show_root.clone(),
            status: "wanted".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_item(&item).await.unwrap();
        let ep1 = CatalogNode {
            id: "ep-sym-1".into(),
            catalog_item_id: item.id.clone(),
            parent_node_id: None,
            node_kind: monarr_core::CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(1),
            title: "Symlink Ep".into(),
            monitored: true,
            air_or_release_at: Some(now),
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_nodes_batch(std::slice::from_ref(&ep1))
            .await
            .unwrap();

        let mut spec = presets::ResolvedDownloadSpec::resolve(&cfg, &[], None);
        spec.write_sidecar_subtitles = true;
        spec.embed_subtitles = false;
        spec.subtitle_languages = vec!["en".into()];

        assert!(engine
            .finalize_wanted_download_with_spec(
                item,
                Some(ep1),
                "vidSymAnc01",
                &staged_video,
                None,
                "720p",
                Some(&staging),
                &spec,
            )
            .await
            .is_err());
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
        assert!(staged_video.exists());
    }

    #[tokio::test]
    async fn youtube_publish_rejects_same_target_race_without_clobbering_or_deleting_staged_source()
    {
        let tmp = tempfile::tempdir().unwrap();
        let dest_root = tmp.path().join("library");
        let staging = tmp.path().join("staging");
        std::fs::create_dir_all(&dest_root).unwrap();
        std::fs::create_dir_all(&staging).unwrap();

        let src_file = staging.join("vidRace01.mp4");
        std::fs::write(&src_file, b"our-staged-bytes").unwrap();
        let dest_path = dest_root.join("Season 01").join("Race [vidRace01].mp4");

        let staged = publication::prepare_media_publication(
            &src_file,
            &dest_path,
            Some(&staging),
            &dest_root,
        )
        .await
        .unwrap();

        // Simulate a concurrent writer creating the destination after preflight/prepare.
        std::fs::write(&dest_path, b"raced-foreign-bytes").unwrap();

        assert!(staged.commit_staged_media().await.is_err());
        assert_eq!(std::fs::read(&dest_path).unwrap(), b"raced-foreign-bytes");
        assert_eq!(std::fs::read(&src_file).unwrap(), b"our-staged-bytes");
    }

    #[tokio::test]
    async fn youtube_publish_success_retains_stage_before_commit_and_retires_after_db_commit() {
        let tmp = tempfile::tempdir().unwrap();
        let show_root = tmp.path().join("youtube").join("RetainShow");
        let staging = show_root.join(".staging").join("wanted-vidRetain01");
        std::fs::create_dir_all(&staging).unwrap();
        let staged_video = staging.join("vidRetain01.mp4");
        std::fs::write(&staged_video, b"retain-mp4-bytes").unwrap();

        let db = Database::open_in_memory().unwrap();
        let cfg = FeedsDomainConfig {
            root_path: tmp.path().join("youtube"),
            ..Default::default()
        };
        let engine = YouTubeEngine::new(cfg.clone(), db.clone(), EventBus::default());
        let now = Utc::now();
        let item = CatalogItem {
            id: "sonarr:retain-show".into(),
            kind: MediaKind::Tv,
            title: "RetainShow".into(),
            year: Some(2026),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: show_root.clone(),
            status: "wanted".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_item(&item).await.unwrap();
        let ep1 = CatalogNode {
            id: "ep-retain-1".into(),
            catalog_item_id: item.id.clone(),
            parent_node_id: None,
            node_kind: monarr_core::CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(1),
            title: "Retain Ep".into(),
            monitored: true,
            air_or_release_at: Some(now),
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_nodes_batch(std::slice::from_ref(&ep1))
            .await
            .unwrap();

        let mut spec = presets::ResolvedDownloadSpec::resolve(&cfg, &[], None);
        spec.write_sidecar_subtitles = false;

        // Fail media_files DB insert -> staged_video must be retained and uncommitted dest rolled back.
        db.with_conn(|conn| {
            conn.execute_batch(
                "CREATE TRIGGER fail_yt_media_insert BEFORE INSERT ON media_files
                 BEGIN SELECT RAISE(ABORT, 'injected_media_insert_failure'); END;",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();

        assert!(engine
            .finalize_wanted_download_with_spec(
                item.clone(),
                Some(ep1.clone()),
                "vidRetain01",
                &staged_video,
                None,
                "720p",
                Some(&staging),
                &spec,
            )
            .await
            .is_err());
        assert_eq!(std::fs::read(&staged_video).unwrap(), b"retain-mp4-bytes");

        db.with_conn(|conn| {
            conn.execute_batch("DROP TRIGGER fail_yt_media_insert;")
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();

        // Retry succeeds, installs destination, and retires staged source only after DB commit.
        let out = engine
            .finalize_wanted_download_with_spec(
                item.clone(),
                Some(ep1),
                "vidRetain01",
                &staged_video,
                None,
                "720p",
                Some(&staging),
                &spec,
            )
            .await
            .unwrap();
        let dest = PathBuf::from(out["file_path"].as_str().unwrap());
        assert_eq!(std::fs::read(&dest).unwrap(), b"retain-mp4-bytes");
        assert!(!staged_video.exists());

        // Separate tmpdir staging without explicit staging_dir also works safely.
        let sep_tmp = tempfile::tempdir().unwrap();
        let sep_src = sep_tmp.path().join("vidSep01.mp4");
        std::fs::write(&sep_src, b"separate-tmp-bytes").unwrap();
        let ep2 = CatalogNode {
            id: "ep-retain-2".into(),
            catalog_item_id: item.id.clone(),
            parent_node_id: None,
            node_kind: monarr_core::CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(2),
            title: "Separate Ep".into(),
            monitored: true,
            air_or_release_at: Some(now),
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_nodes_batch(std::slice::from_ref(&ep2))
            .await
            .unwrap();
        let out2 = engine
            .finalize_wanted_download_with_spec(
                item,
                Some(ep2),
                "vidSep01",
                &sep_src,
                None,
                "720p",
                None,
                &spec,
            )
            .await
            .unwrap();
        let dest2 = PathBuf::from(out2["file_path"].as_str().unwrap());
        assert_eq!(std::fs::read(&dest2).unwrap(), b"separate-tmp-bytes");
        assert!(!sep_src.exists());
    }

    #[tokio::test]
    async fn youtube_publish_inject_fail_import_effects_no_partial_rows_and_replay_no_duplicate() {
        let tmp = tempfile::tempdir().unwrap();
        let show_root = tmp.path().join("youtube").join("AtomicShow");
        let staging = show_root.join(".staging").join("wanted-vidAtomic01");
        std::fs::create_dir_all(&staging).unwrap();
        let staged_video = staging.join("vidAtomic01.mp4");
        std::fs::write(&staged_video, b"atomic-mp4-bytes").unwrap();
        std::fs::write(
            staging.join("vidAtomic01.en.vtt"),
            b"WEBVTT\n\n00:00:00.000 --> 00:00:01.000\nAtomic\n",
        )
        .unwrap();

        let db = Database::open_in_memory().unwrap();
        let cfg = FeedsDomainConfig {
            root_path: tmp.path().join("youtube"),
            ..Default::default()
        };
        let engine = YouTubeEngine::new(cfg.clone(), db.clone(), EventBus::default());
        let now = Utc::now();
        let item = CatalogItem {
            id: "sonarr:atomic-show".into(),
            kind: MediaKind::Tv,
            title: "AtomicShow".into(),
            year: Some(2026),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: show_root.clone(),
            status: "wanted".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_item(&item).await.unwrap();
        let ep1 = CatalogNode {
            id: "ep-atomic-1".into(),
            catalog_item_id: item.id.clone(),
            parent_node_id: None,
            node_kind: monarr_core::CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(1),
            title: "Atomic Ep".into(),
            monitored: true,
            air_or_release_at: Some(now),
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_nodes_batch(std::slice::from_ref(&ep1))
            .await
            .unwrap();

        let mut spec = presets::ResolvedDownloadSpec::resolve(&cfg, &[], None);
        spec.write_sidecar_subtitles = true;
        spec.embed_subtitles = false;
        spec.subtitle_languages = vec!["en".into()];

        db.with_conn(|conn| {
            conn.execute_batch(
                "CREATE TRIGGER fail_yt_import_effects AFTER INSERT ON import_effects
                 BEGIN SELECT RAISE(ABORT, 'injected_import_effects_failure'); END;",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();

        assert!(engine
            .finalize_wanted_download_with_spec(
                item.clone(),
                Some(ep1.clone()),
                "vidAtomic01",
                &staged_video,
                None,
                "720p",
                Some(&staging),
                &spec,
            )
            .await
            .is_err());

        // Staged source remains intact and no partial DB rows were committed.
        assert_eq!(std::fs::read(&staged_video).unwrap(), b"atomic-mp4-bytes");
        let (mf_cnt, ie_cnt, sub_cnt, pending_cnt): (i64, i64, i64, i64) = db
            .with_conn(|conn| {
                let mf = conn
                    .query_row(
                        "SELECT COUNT(*) FROM media_files WHERE catalog_item_id='sonarr:atomic-show'",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let ie = conn
                    .query_row(
                        "SELECT COUNT(*) FROM import_effects WHERE catalog_item_id='sonarr:atomic-show'",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let sub = conn
                    .query_row(
                        "SELECT COUNT(*) FROM subtitle_tracks WHERE catalog_item_id='sonarr:atomic-show'",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let pend = conn
                    .query_row(
                        "SELECT COUNT(*) FROM kv_settings WHERE key LIKE 'publication.youtube.v1.%'",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok((mf, ie, sub, pend))
            })
            .await
            .unwrap();
        assert_eq!(mf_cnt, 0);
        assert_eq!(ie_cnt, 0);
        assert_eq!(sub_cnt, 0);
        assert_eq!(pending_cnt, 1);
        assert_eq!(
            db.list_catalog_nodes(&item.id).await.unwrap()[0].status,
            NodeStatus::Wanted
        );

        db.with_conn(|conn| {
            conn.execute_batch("DROP TRIGGER fail_yt_import_effects;")
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();

        let out = engine
            .finalize_wanted_download_with_spec(
                item.clone(),
                Some(ep1),
                "vidAtomic01",
                &staged_video,
                None,
                "720p",
                Some(&staging),
                &spec,
            )
            .await
            .unwrap();
        let dest = PathBuf::from(out["file_path"].as_str().unwrap());
        assert_eq!(std::fs::read(&dest).unwrap(), b"atomic-mp4-bytes");
        assert!(!staged_video.exists());

        let (mf_cnt, ie_cnt, sub_cnt, pending_cnt): (i64, i64, i64, i64) = db
            .with_conn(|conn| {
                let mf = conn
                    .query_row(
                        "SELECT COUNT(*) FROM media_files WHERE catalog_item_id='sonarr:atomic-show'",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let ie = conn
                    .query_row(
                        "SELECT COUNT(*) FROM import_effects WHERE catalog_item_id='sonarr:atomic-show'",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let sub = conn
                    .query_row(
                        "SELECT COUNT(*) FROM subtitle_tracks WHERE catalog_item_id='sonarr:atomic-show'",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let pend = conn
                    .query_row(
                        "SELECT COUNT(*) FROM kv_settings WHERE key LIKE 'publication.youtube.v1.%'",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok((mf, ie, sub, pend))
            })
            .await
            .unwrap();
        assert_eq!(mf_cnt, 1);
        assert_eq!(ie_cnt, 1);
        assert_eq!(sub_cnt, 1);
        assert_eq!(pending_cnt, 0);
        assert_eq!(
            db.list_catalog_nodes(&item.id).await.unwrap()[0].status,
            NodeStatus::Available
        );
    }

    #[tokio::test]
    async fn youtube_wanted_finalize_emits_file_imported_with_staging_source_path() {
        let tmp = tempfile::tempdir().unwrap();
        let show_root = tmp.path().join("youtube").join("SourcePathShow");
        let staging = show_root.join(".staging").join("wanted-vidSrcPath01");
        std::fs::create_dir_all(&staging).unwrap();
        let staged_video = staging.join("vidSrcPath01.mp4");
        std::fs::write(&staged_video, b"source-path-mp4-bytes").unwrap();

        let db = Database::open_in_memory().unwrap();
        let cfg = FeedsDomainConfig {
            root_path: tmp.path().join("youtube"),
            ..Default::default()
        };
        let events = EventBus::default();
        let engine = YouTubeEngine::new(cfg.clone(), db.clone(), events.clone());
        let now = Utc::now();
        let item = CatalogItem {
            id: "sonarr:src-path-show".into(),
            kind: MediaKind::Tv,
            title: "SourcePathShow".into(),
            year: Some(2026),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: show_root.clone(),
            status: "wanted".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_item(&item).await.unwrap();
        let ep1 = CatalogNode {
            id: "ep-src-path-1".into(),
            catalog_item_id: item.id.clone(),
            parent_node_id: None,
            node_kind: monarr_core::CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(1),
            title: "Source Path Ep".into(),
            monitored: true,
            air_or_release_at: Some(now),
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_nodes_batch(std::slice::from_ref(&ep1))
            .await
            .unwrap();

        let mut spec = presets::ResolvedDownloadSpec::resolve(&cfg, &[], None);
        spec.write_sidecar_subtitles = false;

        let out = engine
            .finalize_wanted_download_with_spec(
                item.clone(),
                Some(ep1),
                "vidSrcPath01",
                &staged_video,
                None,
                "720p",
                Some(&staging),
                &spec,
            )
            .await
            .unwrap();
        let dest = PathBuf::from(out["file_path"].as_str().unwrap());
        assert_ne!(staged_video, dest);

        let imported = events
            .recent(10)
            .into_iter()
            .find_map(|ev| match ev {
                MonarrEvent::FileImported {
                    catalog_item_id,
                    source_path,
                    dest_path,
                    ..
                } if catalog_item_id == item.id => Some((source_path, dest_path)),
                _ => None,
            })
            .expect("expected FileImported event for wanted finalization");
        assert_eq!(imported.0, staged_video);
        assert_eq!(imported.1, dest);
    }

    #[test]
    fn youtube_ssrf_blocks_private_loopback_metadata_credentials_and_schemes() {
        let blocked = [
            "file:///etc/passwd",
            "ftp://example.com/video.mp4",
            "javascript:alert(1)",
            "http://127.0.0.1:8080/watch",
            "http://[::1]:8080/watch",
            "http://localhost/watch",
            "http://10.0.0.5/internal",
            "http://192.168.1.10/private",
            "http://169.254.169.254/latest/meta-data/",
            "https://user:pass@www.youtube.com/watch?v=dQw4w9WgXcQ",
            "https://www.youtube.com:0/watch?v=dQw4w9WgXcQ",
        ];
        for bad in blocked {
            assert!(
                validate_http_url(bad).is_err(),
                "expected validate_http_url to reject '{bad}'"
            );
        }
        assert!(validate_http_url("https://www.youtube.com/watch?v=dQw4w9WgXcQ").is_ok());
        // Even with test loopback enabled, cloud metadata & embedded credentials remain blocked.
        assert!(
            validate_http_url_with_loopback("http://169.254.169.254/latest/meta-data/", true)
                .is_err()
        );
        assert!(
            validate_http_url_with_loopback("http://user:pass@127.0.0.1:8080/watch", true).is_err()
        );
    }

    #[tokio::test]
    async fn youtube_channel_download_quarantines_catalog_target_and_blocks_restricted_kind() {
        let tmp = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let cfg = FeedsDomainConfig {
            root_path: tmp.path().to_path_buf(),
            ..Default::default()
        };
        let engine = YouTubeEngine::new(cfg.clone(), db.clone(), EventBus::default());
        let now = Utc::now();

        let movie_item = CatalogItem {
            id: "movie-quarantine-target".into(),
            kind: MediaKind::Movie,
            title: "Main Movie".into(),
            year: Some(2025),
            external_id: None,
            monitored: true,
            quality_profile: "hd".into(),
            root_path: tmp.path().join("movies"),
            status: "wanted".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_item(&movie_item).await.unwrap();
        db.upsert_manual_youtube_channel(
            "UC_QUARANTINE_1",
            "Quarantine Channel",
            None,
            "https://www.youtube.com/channel/UC_QUARANTINE_1",
            None,
            true,
            None,
        )
        .await
        .unwrap();
        db.set_youtube_channel_catalog_item("UC_QUARANTINE_1", &movie_item.id)
            .await
            .unwrap();
        let ch = db
            .get_youtube_channel("UC_QUARANTINE_1")
            .await
            .unwrap()
            .unwrap();
        db.upsert_youtube_video_queued(&NewYouTubeVideoInput {
            video_id: "vidQuar0001".into(),
            channel_id: Some("UC_QUARANTINE_1".into()),
            extractor: "youtube".into(),
            title: "Clip".into(),
            webpage_url: "https://www.youtube.com/watch?v=vidQuar0001".into(),
            published_at: Some(now),
            duration_secs: Some(60),
            status: "queued".into(),
            ..Default::default()
        })
        .await
        .unwrap();
        let video = db.get_youtube_video("vidQuar0001").await.unwrap().unwrap();
        let err = engine
            .ensure_catalog_item_for_download(tmp.path(), Some(&ch), &video)
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)));

        // Restricted catalog kind must fail closed before finalizing any YouTube download.
        let staging = tmp.path().join(".staging");
        std::fs::create_dir_all(&staging).unwrap();
        let staged_video = staging.join("restricted.mp4");
        std::fs::write(&staged_video, b"not-published").unwrap();
        let restricted_item = CatalogItem {
            id: "restricted-yt-target".into(),
            kind: MediaKind::Adult,
            title: "Restricted Target".into(),
            year: Some(2025),
            external_id: None,
            monitored: false,
            quality_profile: "hd".into(),
            root_path: tmp.path().join("restricted"),
            status: "wanted".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        let spec = presets::ResolvedDownloadSpec::resolve(&cfg, &[], None);
        let res = engine
            .finalize_wanted_download_with_spec(
                restricted_item,
                None,
                "vidRestr001",
                &staged_video,
                None,
                "720p",
                Some(&staging),
                &spec,
            )
            .await;
        assert!(matches!(res, Err(MonarrError::Policy(_))));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn w09_youtube_repeated_playlist_crash_job_rollback_reopen_tamper_lease_and_delivery_hold(
    ) {
        use std::os::unix::fs::PermissionsExt as _;

        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("w09-yt-playlist-e2e.db");
        let feeds_root = tmp.path().join("feeds");
        let video_id = "vidPlW09";
        let staging_dir = feeds_root
            .join(".staging")
            .join(sanitize_path_segment(video_id));
        std::fs::create_dir_all(&staging_dir).unwrap();
        let payload = b"w09-youtube-repeated-playlist-mp4-bytes";
        let src_file = staging_dir.join(format!("{video_id}.mp4"));
        std::fs::write(&src_file, payload).unwrap();

        let stub_bin = tmp.path().join("stub-yt-dlp-w09.sh");
        let fallback_invoked = tmp.path().join("fallback-invoked-w09.marker");
        let marker_str = fallback_invoked.to_string_lossy().to_string();
        std::fs::write(
            &stub_bin,
            format!(
                "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo \"2026.12.12\"; exit 0; fi\nprintf invoked > \"{marker_str}\"\nexit 1\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&stub_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let cfg = FeedsDomainConfig {
            root_path: feeds_root.clone(),
            yt_dlp_bin: stub_bin.to_string_lossy().to_string(),
            sleep_between_downloads_secs: 0,
            ..Default::default()
        };
        let playlist_id = "PL_W09_REPEATED";
        let owner_id = format!("yt-pl-{playlist_id}");
        let published_at = DateTime::parse_from_rfc3339("2026-12-13T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc);

        let file_id = {
            let db1 = Database::open(&db_path).unwrap();
            db1.upsert_manual_youtube_channel(
                playlist_id,
                "Repeated Playlist Show",
                None,
                &format!("https://www.youtube.com/playlist?list={playlist_id}"),
                None,
                true,
                None,
            )
            .await
            .unwrap();
            db1.with_conn({
                let pl = playlist_id.to_string();
                move |conn| {
                    conn.execute(
                        "UPDATE youtube_channels
                         SET source_kind = 'playlist',
                             playlist_id = ?1,
                             playlist_url = ?2,
                             thumbnail_url = 'https://feeds.example.invalid/pl-thumb.jpg'
                         WHERE channel_id = ?1",
                        params![pl, format!("https://www.youtube.com/playlist?list={pl}")],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                    Ok(())
                }
            })
            .await
            .unwrap();
            let ch_row = db1.get_youtube_channel(playlist_id).await.unwrap().unwrap();
            let now = Utc::now();
            db1.upsert_catalog_item(&CatalogItem {
                id: owner_id.clone(),
                kind: MediaKind::ChannelFeed,
                title: ch_row.title.clone(),
                year: None,
                external_id: Some(playlist_id.into()),
                monitored: true,
                quality_profile: "feeds-video".into(),
                root_path: feeds_root.join(sanitize_path_segment(&ch_row.title)),
                status: "continuing".into(),
                metadata_json: json!({ "source": "youtube" }),
                created_at: now,
                updated_at: now,
            })
            .await
            .unwrap();
            db1.set_youtube_channel_catalog_item(playlist_id, &owner_id)
                .await
                .unwrap();

            // Record repeated occurrences for the same video_id (`occ-1` @ pos 0, `occ-2` @ pos 2).
            let occs = vec![
                ("occ-1".to_string(), video_id.to_string()),
                ("occ-mid".to_string(), "vidOtherW09".to_string()),
                ("occ-2".to_string(), video_id.to_string()),
            ];
            let outcome = db1
                .observe_playlist_page(
                    None,
                    PLAYLIST_MEMBERSHIP_PROVIDER,
                    playlist_id,
                    None,
                    None,
                    &occs,
                )
                .await
                .unwrap();
            assert_eq!(outcome, PlaylistPageOutcome::Completed);

            db1.upsert_youtube_video_queued(&NewYouTubeVideoInput {
                video_id: video_id.into(),
                channel_id: Some(playlist_id.into()),
                extractor: "youtube".into(),
                title: "Repeated Occ Video".into(),
                webpage_url: format!("https://www.youtube.com/watch?v={video_id}"),
                published_at: Some(published_at),
                status: "queued".into(),
                playlist_index: Some(1),
                ..Default::default()
            })
            .await
            .unwrap();

            let spec = presets::ResolvedDownloadSpec::resolve(&cfg, &[], Some(&ch_row));
            let ctx = presets::TemplateContext {
                subscription_name: ch_row.title.clone(),
                uploader: ch_row.title.clone(),
                title: "Repeated Occ Video".into(),
                uid: video_id.into(),
                ext: "mp4".into(),
                published_at,
                season: 2026,
                episode: 1,
                episode_numbering_mode: spec.episode_numbering_mode.clone(),
                playlist_index: Some(1),
                playlist_title: Some(ch_row.title.clone()),
            };
            let dest = presets::render_output_path(&spec, &ctx).unwrap();

            // Reserve + place file BEFORE commit, then inject postprocess_jobs failure.
            let pub_handle = publication::reserve_publication(
                &db1,
                video_id,
                &owner_id,
                None,
                &src_file,
                &dest,
                Some(&staging_dir),
                &feeds_root,
            )
            .await
            .unwrap();
            pub_handle.publish().await.unwrap();

            db1.with_conn(|conn| {
                conn.execute_batch(
                    "CREATE TEMP TRIGGER fail_yt_pp_jobs BEFORE INSERT ON postprocess_jobs
                     BEGIN SELECT RAISE(ABORT, 'injected_yt_job_insert_fail'); END;",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .unwrap();

            let bus1 = EventBus::default();
            let yt1 = YouTubeEngine::new(cfg.clone(), db1.clone(), bus1.clone());
            assert!(yt1.reconcile_pending_publications().await.is_err());

            // 0 partial rows and 0 completion announcements!
            assert!(bus1.recent(20).is_empty());
            assert!(db1.list_media_files(None).await.unwrap().is_empty());
            assert!(db1.list_postprocess_jobs_v2(None).await.unwrap().is_empty());
            assert_eq!(
                db1.get_youtube_video(video_id)
                    .await
                    .unwrap()
                    .unwrap()
                    .status,
                "downloading"
            );
            assert!(!fallback_invoked.exists());

            // Both repeated playlist occurrences stayed intact!
            let occ_cnt: i64 = db1
                .with_conn({
                    let pl = playlist_id.to_string();
                    move |conn| {
                        conn.query_row(
                            "SELECT COUNT(*) FROM playlist_occurrences WHERE source = ?1 AND video_id = ?2",
                            params![pl, video_id],
                            |r| r.get(0),
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))
                    }
                })
                .await
                .unwrap();
            assert_eq!(occ_cnt, 2);
            pub_handle.file_id
        };

        // Reopen #1: expired RecoveryWork lease control fails closed,
        // then recovery commits cleanly with 0 redownloads and preserves repeated occurrences.
        {
            let db2 = Database::open(&db_path).unwrap();
            let bus2 = EventBus::default();
            let mut rx2 = bus2.subscribe();

            // Control B: Expired RecoveryWork lease -> fails closed!
            db2.with_conn(|conn| {
                conn.execute(
                    "INSERT INTO transfer_recovery(kind, id, info_hash, attempt_id, revision, due_ms, lease_until_ms, created_at)
                     VALUES('receipt', 'yt-lease-bind', 'fedcba9876543210fedcba9876543210fedcba98', 'att-yt', 1, 0, 1, '2026-01-01T00:00:00Z')",
                    [],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await
            .unwrap();
            let exp_work = db2
                .transfer_work(true)
                .await
                .unwrap()
                .into_iter()
                .find(|w| w.id == "yt-lease-bind")
                .unwrap();
            let claimed = db2.claim_transfer_work(exp_work).await.unwrap().unwrap();
            db2.with_conn(|conn| {
                conn.execute(
                    "UPDATE transfer_recovery SET lease_until_ms = 1 WHERE id = 'yt-lease-bind'",
                    [],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await
            .unwrap();
            let yt_expired =
                YouTubeEngine::new(cfg.clone(), db2.for_recovery(&claimed), bus2.clone());
            assert!(yt_expired.reconcile_pending_publications().await.is_err());
            assert!(bus2.recent(10).is_empty());
            assert!(rx2.try_recv().is_err());
            assert!(db2.list_media_files(None).await.unwrap().is_empty());

            // Recover cleanly with valid handle -> 0 yt-dlp calls!
            let yt2 = YouTubeEngine::new(cfg.clone(), db2.clone(), bus2.clone());
            assert_eq!(yt2.reconcile_pending_publications().await.unwrap(), 1);
            assert!(!fallback_invoked.exists());
            assert!(!src_file.exists());
            assert!(db2
                .pending_publication_receipts("publication.youtube.v1.")
                .await
                .unwrap()
                .is_empty());

            assert_eq!(db2.list_media_files(None).await.unwrap().len(), 1);
            let done_row = db2.get_youtube_video(video_id).await.unwrap().unwrap();
            assert_eq!(done_row.status, "downloaded");
            assert_eq!(done_row.media_file_id.as_deref(), Some(file_id.as_str()));

            // Both repeated playlist occurrences preserved!
            let occ_positions: Vec<(String, Option<i64>)> = db2
                .with_conn({
                    let pl = playlist_id.to_string();
                    move |conn| {
                        let mut stmt = conn
                            .prepare(
                                "SELECT occurrence_id, position FROM playlist_occurrences
                                 WHERE source = ?1 AND video_id = ?2 ORDER BY position ASC",
                            )
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        let rows = stmt
                            .query_map(params![pl, video_id], |r| Ok((r.get(0)?, r.get(1)?)))
                            .map_err(|e| MonarrError::Database(e.to_string()))?
                            .collect::<std::result::Result<Vec<_>, _>>()
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        Ok(rows)
                    }
                })
                .await
                .unwrap();
            assert_eq!(
                occ_positions,
                vec![
                    ("occ-1".to_string(), Some(0)),
                    ("occ-2".to_string(), Some(2))
                ]
            );

            // Intended jobs created once per revision and deduplicated!
            let jobs = db2.list_postprocess_jobs_v2(None).await.unwrap();
            assert_eq!(jobs.len(), 2);
            assert!(jobs
                .iter()
                .any(|j| j.job_kind == PostProcessJobKind::FeedMediainfoProbe.as_str()));
            assert!(jobs
                .iter()
                .any(|j| j.job_kind == PostProcessJobKind::FeedArtworkFetch.as_str()));
            db2.with_conn({
                let jobs_clone = jobs.clone();
                move |conn| {
                    assert_eq!(Database::enqueue_postprocess_jobs_tx(conn, &jobs_clone)?, 0);
                    Ok(())
                }
            })
            .await
            .unwrap();

            let mut completed_count = 0usize;
            let mut imported_count = 0usize;
            while let Ok(ev) = rx2.try_recv() {
                match ev {
                    MonarrEvent::FeedDownloadProgress { stage, .. } if stage == "completed" => {
                        completed_count += 1;
                    }
                    MonarrEvent::FileImported { .. } => {
                        imported_count += 1;
                    }
                    _ => {}
                }
            }
            assert_eq!(completed_count, 1);
            assert_eq!(imported_count, 1);
            let recent = bus2.recent(20);
            assert_eq!(
                recent
                    .iter()
                    .filter(|e| matches!(e, MonarrEvent::FileImported { .. }))
                    .count(),
                1
            );
        }

        // Lost notification ack via local 127.0.0.1 sinks + Reopen #2.
        #[cfg(feature = "notifiarr")]
        {
            let (sink_addr, sink_captured, _) =
                crate::ops::notifiarr::tests::spawn_mock_receiver().await;
            let mut ncfg = crate::ops::notifiarr::tests::import_channels(sink_addr);
            ncfg.channels[0].name = "ok-yt".into();
            ncfg.channels[0].target = format!("http://{sink_addr}/first");
            ncfg.channels[1].name = "lost-yt".into();
            ncfg.channels[1].target = format!("http://{sink_addr}/lost-import");

            {
                let db_n = Database::open(&db_path).unwrap();
                let notif = crate::ops::notifiarr::NotificationsEngine::new(
                    ncfg.clone(),
                    db_n.clone(),
                    EventBus::default(),
                );
                let cancel = CancellationToken::new();
                let worker = {
                    use monarr_core::Module as _;
                    let cancel = cancel.clone();
                    let notif = notif.clone();
                    tokio::spawn(async move { notif.run(cancel).await })
                };
                tokio::time::timeout(Duration::from_secs(3), async {
                    loop {
                        if !db_n.reconcilable_import_effects().await.unwrap().is_empty() {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .unwrap();
                cancel.cancel();
                worker.await.unwrap().unwrap();
            }

            // Reopen #2: idempotent no-op, 0 repeat deliveries to confirmed recipient,
            // and visible held state for uncertain recipient.
            let db3 = Database::open(&db_path).unwrap();
            let yt3 = YouTubeEngine::new(cfg.clone(), db3.clone(), EventBus::default());
            assert_eq!(yt3.reconcile_pending_publications().await.unwrap(), 0);
            assert!(!fallback_invoked.exists());

            let held = db3.reconcilable_import_effects().await.unwrap();
            assert_eq!(held.len(), 1);
            assert_eq!(held[0].0, file_id);
            assert_eq!(held[0].1, "check_delivery_history");
            let rstates = db3.import_recipient_states(&file_id).await.unwrap();
            assert_eq!(rstates.iter().filter(|(_, s)| s == "sent").count(), 1);
            assert_eq!(rstates.iter().filter(|(_, s)| s == "uncertain").count(), 1);

            let notif3 = crate::ops::notifiarr::NotificationsEngine::new(
                ncfg,
                db3.clone(),
                EventBus::default(),
            );
            assert_eq!(notif3.reconcile_held_import_effects().await.unwrap(), 0);
            let caps = sink_captured.lock().await;
            assert_eq!(caps.iter().filter(|(p, _, _)| p == "first").count(), 1);
            assert_eq!(
                caps.iter().filter(|(p, _, _)| p == "lost-import").count(),
                1
            );
        }

        // Control A: Changed destination bytes in an isolated pending receipt -> fails closed!
        {
            let tamper_tmp = tempfile::tempdir().unwrap();
            let tamper_db_path = tamper_tmp.path().join("tamper.db");
            let tamper_root = tamper_tmp.path().join("feeds");
            let tamper_vid = "vidTamperW09";
            let tamper_staging = tamper_root
                .join(".staging")
                .join(sanitize_path_segment(tamper_vid));
            std::fs::create_dir_all(&tamper_staging).unwrap();
            let tamper_src = tamper_staging.join(format!("{tamper_vid}.mp4"));
            std::fs::write(&tamper_src, payload).unwrap();
            let tamper_owner = "yt-pl-tamper";
            let tamper_dest = tamper_root
                .join("Tamper Show")
                .join("Season 2026")
                .join("S2026E01 - Tamper.mp4");
            let tamper_cfg = FeedsDomainConfig {
                root_path: tamper_root.clone(),
                ..cfg
            };
            {
                let db_t1 = Database::open(&tamper_db_path).unwrap();
                db_t1
                    .upsert_manual_youtube_channel(
                        "PL_W09_TAMPER",
                        "Tamper Show",
                        None,
                        "https://www.youtube.com/playlist?list=PL_W09_TAMPER",
                        None,
                        true,
                        None,
                    )
                    .await
                    .unwrap();
                let now = Utc::now();
                db_t1
                    .upsert_catalog_item(&CatalogItem {
                        id: tamper_owner.into(),
                        kind: MediaKind::ChannelFeed,
                        title: "Tamper Show".into(),
                        year: None,
                        external_id: Some("PL_W09_TAMPER".into()),
                        monitored: true,
                        quality_profile: "feeds-video".into(),
                        root_path: tamper_root.join("Tamper Show"),
                        status: "continuing".into(),
                        metadata_json: json!({ "source": "youtube" }),
                        created_at: now,
                        updated_at: now,
                    })
                    .await
                    .unwrap();
                db_t1
                    .upsert_youtube_video_queued(&NewYouTubeVideoInput {
                        video_id: tamper_vid.into(),
                        channel_id: Some("PL_W09_TAMPER".into()),
                        extractor: "youtube".into(),
                        title: "Tamper".into(),
                        webpage_url: format!("https://www.youtube.com/watch?v={tamper_vid}"),
                        published_at: Some(published_at),
                        status: "downloading".into(),
                        playlist_index: Some(1),
                        ..Default::default()
                    })
                    .await
                    .unwrap();
                let handle_t = publication::reserve_publication(
                    &db_t1,
                    tamper_vid,
                    tamper_owner,
                    None,
                    &tamper_src,
                    &tamper_dest,
                    Some(&tamper_staging),
                    &tamper_root,
                )
                .await
                .unwrap();
                handle_t.publish().await.unwrap();
            }
            std::fs::write(&tamper_dest, b"tampered-youtube-destination").unwrap();
            let db_t2 = Database::open(&tamper_db_path).unwrap();
            let bus_t2 = EventBus::default();
            let yt_tamper = YouTubeEngine::new(tamper_cfg, db_t2.clone(), bus_t2.clone());
            assert!(yt_tamper.reconcile_pending_publications().await.is_err());
            assert!(bus_t2.recent(10).is_empty());
            assert!(db_t2.list_media_files(None).await.unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn youtube_run_loop_retention_timer_is_strictly_preview_only_while_explicit_apply_prunes()
    {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("yt-timer");
        std::fs::create_dir_all(root.join("Chan")).unwrap();
        let db = Database::open(&tmp.path().join("yt-timer.db")).unwrap();

        let ch = db
            .upsert_manual_youtube_channel(
                "UC_YT_TIMER",
                "Timer Channel",
                None,
                "https://www.youtube.com/channel/UC_YT_TIMER",
                None,
                false,
                None,
            )
            .await
            .unwrap();
        db.update_youtube_channel(
            &ch.channel_id,
            YouTubeChannelPatch {
                retention_days: Some(Some(1)),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        let file_path = root.join("Chan/old.mp4");
        let payload = b"youtube-old-archive-bytes";
        std::fs::write(&file_path, payload).unwrap();
        let root_str = root.to_string_lossy().to_string();
        let path_str = file_path.to_string_lossy().to_string();
        let ident = monarr_storage::StorageEngine::inspect_file(&file_path).unwrap();
        let digest = Sha256::digest(payload).to_vec();
        let old_ts = (Utc::now() - ChronoDuration::days(10)).to_rfc3339();
        let cid_sql = ch.channel_id.clone();

        db.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO catalog_items(id, kind, title, root_path, created_at, updated_at)
                 VALUES ('cat-yt-timer', 'channel_feed', 'Timer Channel', ?1, ?2, ?2)",
                params![root_str, old_ts],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            conn.execute(
                "UPDATE youtube_channels SET catalog_item_id = 'cat-yt-timer' WHERE channel_id = ?1",
                params![cid_sql],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            conn.execute(
                "INSERT INTO media_files(id, catalog_item_id, path, size_bytes, dev, ino, imported_at)
                 VALUES ('mf-yt-timer', 'cat-yt-timer', ?1, ?2, ?3, ?4, ?5)",
                params![
                    path_str,
                    payload.len() as i64,
                    ident.dev as i64,
                    ident.ino as i64,
                    old_ts
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            conn.execute(
                "INSERT INTO media_file_revisions(media_file_id, sha256, stat_token)
                 VALUES ('mf-yt-timer', ?1, '')",
                params![digest],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            conn.execute(
                "INSERT INTO youtube_videos(
                    video_id, channel_id, title, webpage_url, status, media_file_id,
                    file_path, file_size_bytes, downloaded_at, created_at, updated_at
                 ) VALUES (
                    'vid-yt-timer', ?1, 'Old Video', 'https://www.youtube.com/watch?v=vid-yt-timer',
                    'downloaded', 'mf-yt-timer', ?2, ?3, ?4, ?4, ?4
                 )",
                params![cid_sql, path_str, payload.len() as i64, old_ts],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        let engine = YouTubeEngine::new(
            FeedsDomainConfig {
                root_path: root.clone(),
                ..Default::default()
            },
            db.clone(),
            EventBus::default(),
        );
        assert_eq!(engine.preview_retention().await.unwrap().len(), 1);

        let cancel = CancellationToken::new();
        let run_cancel = cancel.clone();
        let run_engine = engine.clone();
        let handle = tokio::spawn(async move {
            run_engine
                .run_loop_with_retention_interval(run_cancel, std::time::Duration::from_millis(20))
                .await
        });
        tokio::time::sleep(std::time::Duration::from_millis(90)).await;
        cancel.cancel();
        handle.await.unwrap().unwrap();

        // Scheduled timer stays preview-only: file, recycle dir, and DB row untouched.
        assert!(file_path.exists());
        assert!(!root.join(".monarr-recycle").exists());
        assert_eq!(
            db.get_youtube_video("vid-yt-timer")
                .await
                .unwrap()
                .unwrap()
                .status,
            "downloaded"
        );

        // Explicit apply_retention still sees the candidate and safely recycles it.
        assert_eq!(engine.apply_retention().await.unwrap(), 1);
        assert!(!file_path.exists());
        assert_eq!(
            db.get_youtube_video("vid-yt-timer")
                .await
                .unwrap()
                .unwrap()
                .status,
            "deleted"
        );
    }

    #[tokio::test]
    async fn youtube_subscription_sync_policies_and_oauth_disconnect_safety() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://127.0.0.1:{}", addr.port());

        #[derive(Clone)]
        enum ApiMode {
            CompleteTwo,
            BrokenTotalMismatch,
            HoldForDisconnect,
        }
        let api_mode = Arc::new(Mutex::new(ApiMode::CompleteTwo));
        let hold_started = Arc::new(tokio::sync::Notify::new());
        let hold_release = Arc::new(tokio::sync::Notify::new());

        let srv_mode = Arc::clone(&api_mode);
        let srv_started = Arc::clone(&hold_started);
        let srv_release = Arc::clone(&hold_release);
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let srv_mode = Arc::clone(&srv_mode);
                let srv_started = Arc::clone(&srv_started);
                let srv_release = Arc::clone(&srv_release);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first = req.lines().next().unwrap_or("");
                    async fn send_json(mut s: tokio::net::TcpStream, status: &str, body: Value) {
                        let txt = body.to_string();
                        let resp = format!(
                            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            txt.len(),
                            txt
                        );
                        let _ = s.write_all(resp.as_bytes()).await;
                    }

                    if first.starts_with("GET /youtube/v3/subscriptions") {
                        let mode = srv_mode.lock().unwrap().clone();
                        match mode {
                            ApiMode::CompleteTwo => {
                                if first.contains("pageToken=p2") {
                                    send_json(
                                        sock,
                                        "200 OK",
                                        json!({
                                            "pageInfo": { "totalResults": 2 },
                                            "items": [{
                                                "snippet": {
                                                    "title": "Api Two",
                                                    "resourceId": { "channelId": "UC_API_TWO" }
                                                }
                                            }]
                                        }),
                                    )
                                    .await;
                                } else {
                                    send_json(
                                        sock,
                                        "200 OK",
                                        json!({
                                            "nextPageToken": "p2",
                                            "pageInfo": { "totalResults": 2 },
                                            "items": [{
                                                "snippet": {
                                                    "title": "Api One",
                                                    "resourceId": { "channelId": "UC_API_ONE" }
                                                }
                                            }]
                                        }),
                                    )
                                    .await;
                                }
                            }
                            ApiMode::BrokenTotalMismatch => {
                                // Claims 3 totalResults, stops after 1 item -> incomplete snapshot!
                                send_json(
                                    sock,
                                    "200 OK",
                                    json!({
                                        "pageInfo": { "totalResults": 3 },
                                        "items": [{
                                            "snippet": {
                                                "title": "Api Only One",
                                                "resourceId": { "channelId": "UC_API_ONE" }
                                            }
                                        }]
                                    }),
                                )
                                .await;
                            }
                            ApiMode::HoldForDisconnect => {
                                srv_started.notify_one();
                                srv_release.notified().await;
                                send_json(
                                    sock,
                                    "200 OK",
                                    json!({
                                        "pageInfo": { "totalResults": 1 },
                                        "items": [{
                                            "snippet": {
                                                "title": "Late Ghost Sub",
                                                "resourceId": { "channelId": "UC_LATE_GHOST" }
                                            }
                                        }]
                                    }),
                                )
                                .await;
                            }
                        }
                    } else if first.starts_with("GET /tv") {
                        let html = r#"<html><script>var cfg={"CLIENT_NAME":55,"CLIENT_VERSION":"7.20260101","INNERTUBE_API_KEY":"tvkey","oauth":{"clientId":"123456-tvtest.apps.googleusercontent.com","clientSecret":"tvsec"}};</script></html>"#;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            html.len(),
                            html
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if first.starts_with("POST /youtubei/v1/browse") {
                        send_json(
                            sock,
                            "200 OK",
                            json!({
                                "contents": {
                                    "channelRenderer": {
                                        "channelId": "UC_TV_NEW",
                                        "title": { "simpleText": "TV Added Channel" }
                                    }
                                }
                            }),
                        )
                        .await;
                    } else if first.starts_with("POST /youtubei/v1/account/account_menu") {
                        send_json(sock, "200 OK", json!({})).await;
                    } else if first.starts_with("GET /feed/channels") {
                        let html = r#"<html><script>var ytInitialData = {"contents":{"channelRenderer":{"channelId":"UC_COOKIE_NEW","title":{"simpleText":"Cookie Added"}}}};</script></html>"#;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            html.len(),
                            html
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    }
                });
            }
        });

        let tmp = tempfile::tempdir().unwrap();
        let db = Database::open(&tmp.path().join("sync-policies.db")).unwrap();
        let cfg = FeedsDomainConfig {
            root_path: tmp.path().to_path_buf(),
            oauth: YouTubeOAuthConfig {
                client_id: "gcp-client".into(),
                client_secret: "gcp-secret".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        let vault = SecretVault::ephemeral();
        let engine = YouTubeEngine::with_vault(cfg, db.clone(), EventBus::default(), vault)
            .with_test_endpoints(&base, &base);

        // Seed manual channel + previously OAuth-synced channels under acct-api.
        db.upsert_manual_youtube_channel(
            "UC_MANUAL_KEEP",
            "Manual Keep",
            None,
            "https://www.youtube.com/channel/UC_MANUAL_KEEP",
            None,
            true,
            None,
        )
        .await
        .unwrap();
        let now = Utc::now();
        let acct_api = YouTubeOAuthAccountRow {
            id: "acct-api".into(),
            account_label: "API User".into(),
            youtube_channel_id: Some("UC_OWNER".into()),
            youtube_handle: Some("@apiuser".into()),
            thumbnail_url: None,
            access_token: "tok-api".into(),
            refresh_token: "ref-api".into(),
            token_expires_at: Some(now + ChronoDuration::hours(1)),
            scope: YOUTUBE_READONLY_SCOPE.into(),
            status: "connected".into(),
            last_error: None,
            last_synced_at: None,
            created_at: now,
            updated_at: now,
        };
        db.upsert_youtube_oauth_account(&acct_api).await.unwrap();
        db.sync_oauth_youtube_channels(
            "acct-api",
            &[
                OAuthSubscriptionInput {
                    channel_id: "UC_API_ONE".into(),
                    title: "Api One".into(),
                    handle: None,
                    channel_url: "https://www.youtube.com/channel/UC_API_ONE".into(),
                    thumbnail_url: None,
                    description: None,
                    subscribed_at: None,
                },
                OAuthSubscriptionInput {
                    channel_id: "UC_REMOVED_API".into(),
                    title: "Old Api Sub".into(),
                    handle: None,
                    channel_url: "https://www.youtube.com/channel/UC_REMOVED_API".into(),
                    thumbnail_url: None,
                    description: None,
                    subscribed_at: None,
                },
            ],
            false,
        )
        .await
        .unwrap();

        // 1. Complete official API snapshot marks omitted OAuth sub as unsubscribed (0), keeps manual.
        let sync1 = engine.sync_oauth_subscriptions().await.unwrap();
        assert_eq!(sync1["summary"]["marked_unsubscribed"], 1);
        assert!(
            !db.get_youtube_channel("UC_REMOVED_API")
                .await
                .unwrap()
                .unwrap()
                .still_subscribed
        );
        assert!(
            db.get_youtube_channel("UC_API_TWO")
                .await
                .unwrap()
                .unwrap()
                .still_subscribed
        );
        assert!(
            db.get_youtube_channel("UC_MANUAL_KEEP")
                .await
                .unwrap()
                .unwrap()
                .still_subscribed
        );

        // 2. Incomplete official API snapshot (totalResults mismatch) MUST fail closed without unsubscribing UC_API_TWO!
        *api_mode.lock().unwrap() = ApiMode::BrokenTotalMismatch;
        assert!(engine.sync_oauth_subscriptions().await.is_err());
        assert!(
            db.get_youtube_channel("UC_API_TWO")
                .await
                .unwrap()
                .unwrap()
                .still_subscribed
        );

        // 3. Disconnecting OAuth while sync_oauth_subscriptions is mid-flight rejects late commit cleanly.
        *api_mode.lock().unwrap() = ApiMode::HoldForDisconnect;
        let sync_engine = engine.clone();
        let sync_task = tokio::spawn(async move { sync_engine.sync_oauth_subscriptions().await });
        hold_started.notified().await;
        let disc = engine.disconnect_oauth(Some("acct-api")).await.unwrap();
        assert_eq!(disc["disconnected"], true);
        hold_release.notify_one();
        assert!(sync_task.await.unwrap().is_err());
        assert!(db
            .get_youtube_channel("UC_LATE_GHOST")
            .await
            .unwrap()
            .is_none());
        assert!(db
            .get_youtube_channel("UC_API_ONE")
            .await
            .unwrap()
            .is_some());

        // 4. TV client sync & cookies sync & Takeout CSV are strictly additive (never mark existing subs unsubscribed).
        let acct_tv = YouTubeOAuthAccountRow {
            id: "acct-tv".into(),
            account_label: "TV User".into(),
            youtube_channel_id: Some("UC_TV_ME".into()),
            youtube_handle: None,
            thumbnail_url: None,
            access_token: "tok-tv".into(),
            refresh_token: "ref-tv".into(),
            token_expires_at: Some(now + ChronoDuration::hours(1)),
            scope: YOUTUBE_TV_OAUTH_SCOPE.into(),
            status: "connected".into(),
            last_error: None,
            last_synced_at: None,
            created_at: now,
            updated_at: now,
        };
        db.upsert_youtube_oauth_account(&acct_tv).await.unwrap();
        let tv_sync = engine.sync_oauth_subscriptions().await.unwrap();
        assert_eq!(tv_sync["summary"]["marked_unsubscribed"], 0);
        assert!(
            db.get_youtube_channel("UC_API_ONE")
                .await
                .unwrap()
                .unwrap()
                .still_subscribed
        );
        assert!(
            db.get_youtube_channel("UC_TV_NEW")
                .await
                .unwrap()
                .unwrap()
                .still_subscribed
        );

        let cookies_txt = "# Netscape HTTP Cookie File\n.youtube.com\tTRUE\t/\tTRUE\t2000000000\tSAPISID\tabc/def\n";
        let cookie_sync = engine
            .sync_subscriptions_from_cookies(CookiesSyncReq {
                cookies_txt: Some(cookies_txt.into()),
                download_enabled: Some(false),
            })
            .await
            .unwrap();
        assert_eq!(cookie_sync["summary"]["marked_unsubscribed"], 0);
        assert!(
            db.get_youtube_channel("UC_COOKIE_NEW")
                .await
                .unwrap()
                .unwrap()
                .still_subscribed
        );
        assert!(
            db.get_youtube_channel("UC_TV_NEW")
                .await
                .unwrap()
                .unwrap()
                .still_subscribed
        );
        engine.clear_cookies_txt().await.unwrap();
        assert!(!engine.cookies_configured().await);

        let takeout = engine
            .import_takeout_subscriptions(TakeoutImportReq {
                content: "Channel Id,Channel Url,Channel Title\nUCTakeoutChannel00000001,https://www.youtube.com/channel/UCTakeoutChannel00000001,Takeout Channel\n".into(),
                download_enabled: Some(false),
            })
            .await
            .unwrap();
        assert_eq!(takeout["summary"]["marked_unsubscribed"], 0);
        assert!(
            db.get_youtube_channel("UC_COOKIE_NEW")
                .await
                .unwrap()
                .unwrap()
                .still_subscribed
        );
        assert!(
            db.get_youtube_channel("UCTakeoutChannel00000001")
                .await
                .unwrap()
                .unwrap()
                .still_subscribed
        );

        srv.abort();
    }

    #[tokio::test]
    async fn youtube_playlist_occurrence_provenance_and_restore_persist_across_reopen() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("yt-prov");
        std::fs::create_dir_all(&root).unwrap();
        let db_path = tmp.path().join("yt-prov.db");
        let db = Database::open(&db_path).unwrap();
        let cfg = FeedsDomainConfig {
            root_path: root.clone(),
            ..Default::default()
        };
        let engine = YouTubeEngine::new(cfg.clone(), db.clone(), EventBus::default());

        let ch = db
            .upsert_manual_youtube_channel(
                "PL_PROV_1",
                "Prov Playlist",
                None,
                "https://www.youtube.com/playlist?list=PL_PROV_1",
                None,
                true,
                None,
            )
            .await
            .unwrap();
        let cid_pl = ch.channel_id.clone();
        db.with_conn(move |conn| {
            conn.execute(
                "UPDATE youtube_channels SET source_kind = 'playlist', playlist_id = 'PL_PROV_1' WHERE channel_id = ?1",
                params![cid_pl],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        let staging = root.join(".staging/vid_prov_1");
        std::fs::create_dir_all(&staging).unwrap();
        let src = staging.join("vid_prov_1.mp4");
        let payload = b"provenance-mp4-fixture-payload";
        std::fs::write(&src, payload).unwrap();
        let expected_hex = hex::encode(Sha256::digest(payload));
        let dest_dir = root.join("Prov Playlist");
        std::fs::create_dir_all(&dest_dir).unwrap();
        let dest = dest_dir.join("vid_prov_1.mp4");
        let root_str = root.to_string_lossy().to_string();
        let now_s = Utc::now().to_rfc3339();

        // Seed duplicate playlist occurrences and catalog item + durable publication receipt.
        db.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO catalog_items(id, kind, title, root_path, created_at, updated_at)
                 VALUES ('cat-pl-prov', 'channel_feed', 'Prov Playlist', ?1, ?2, ?2)",
                params![root_str, now_s],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            conn.execute(
                "UPDATE youtube_channels SET catalog_item_id = 'cat-pl-prov' WHERE channel_id = 'PL_PROV_1'",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            conn.execute_batch(
                "INSERT INTO playlist_occurrences(account,provider,source,occurrence_id,video_id,position)
                 VALUES('','youtube','PL_PROV_1','occ-first','vid_prov_1',0),
                       ('','youtube','PL_PROV_1','occ-second','vid_prov_1',4);",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();
        let _pub = publication::reserve_publication(
            &db,
            "vid_prov_1",
            "cat-pl-prov",
            None,
            &src,
            &dest,
            Some(&staging),
            &root,
        )
        .await
        .unwrap();
        db.upsert_youtube_video_queued(&NewYouTubeVideoInput {
            video_id: "vid_prov_1".into(),
            channel_id: Some("PL_PROV_1".into()),
            extractor: "youtube".into(),
            title: "Provenance Ep".into(),
            webpage_url: "https://www.youtube.com/watch?v=vid_prov_1".into(),
            published_at: Some(Utc::now()),
            status: "queued".into(),
            playlist_index: Some(0),
            ..Default::default()
        })
        .await
        .unwrap();

        let batch = engine.process_queue_batch(1).await.unwrap();
        assert_eq!(batch["succeeded"], 1);
        drop(_pub);
        drop(engine);
        drop(db);

        // Reopen DB & engine and verify occurrence -> video -> media_file -> sha256 provenance holds.
        let db2 = Database::open(&db_path).unwrap();
        let engine2 = YouTubeEngine::new(cfg, db2.clone(), EventBus::default());
        let prov = engine2.video_provenance("vid_prov_1").await.unwrap();
        assert_eq!(prov["status"], "downloaded");
        assert_eq!(prov["sha256_hex"], expected_hex);
        assert_eq!(prov["occurrences"].as_array().unwrap().len(), 2);
        let archived_path = PathBuf::from(prov["file_path"].as_str().unwrap());
        assert!(archived_path.exists());

        // Delete via video_action("delete_file") then preview + restore reversibly via bound restore_recycled_video.
        let del = engine2
            .video_action("vid_prov_1", "delete_file")
            .await
            .unwrap();
        assert!(!archived_path.exists());
        let op_id = del["recycle_operation_id"].as_str().unwrap().to_string();
        let occ_id = del["occurrence_id"].as_str().unwrap().to_string();
        let receipt_id = del["receipt_id"].as_str().unwrap().to_string();
        assert_eq!(occ_id, "occ-first");
        let prov_deleted = engine2.video_provenance("vid_prov_1").await.unwrap();
        assert_eq!(prov_deleted["recycle_operation_id"], op_id);
        assert_eq!(prov_deleted["occurrence_id"], occ_id);
        assert_eq!(prov_deleted["receipt_id"], receipt_id);

        let preview = engine2
            .restore_recycled_video("vid_prov_1", &op_id, &occ_id, &receipt_id, true)
            .await
            .unwrap();
        assert_eq!(preview["restorable"], true);
        let restored = engine2
            .restore_recycled_video("vid_prov_1", &op_id, &occ_id, &receipt_id, false)
            .await
            .unwrap();
        assert_eq!(restored["restored"], true);
        assert_eq!(std::fs::read(&archived_path).unwrap(), payload);
        let prov_after = engine2.video_provenance("vid_prov_1").await.unwrap();
        assert_eq!(prov_after["status"], "downloaded");
        assert_eq!(prov_after["sha256_hex"], expected_hex);
        assert_eq!(prov_after["restored_operation_id"], op_id);
    }

    #[tokio::test]
    async fn youtube_active_download_revocation_protects_skip_delete_and_staging_cookies() {
        #[cfg(unix)]
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("yt-revoke");
        std::fs::create_dir_all(&root).unwrap();
        let marker = tmp.path().join("ytdlp-started");
        let stub = tmp.path().join("yt-dlp-stub.sh");
        let script = format!(
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo \"2026.01.01\"; exit 0; fi\ntouch \"{}\"\nsleep 30\n",
            marker.display()
        );
        std::fs::write(&stub, script).unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();

        let db = Database::open(&tmp.path().join("yt-revoke.db")).unwrap();
        let engine = YouTubeEngine::new(
            FeedsDomainConfig {
                root_path: root.clone(),
                yt_dlp_bin: stub.to_string_lossy().to_string(),
                ..Default::default()
            },
            db.clone(),
            EventBus::default(),
        )
        .with_test_allow_loopback(true);
        let cookies_txt =
            "# Netscape HTTP Cookie File\n.youtube.com\tTRUE\t/\tTRUE\t2000000000\tSAPISID\tval\n";
        engine.save_cookies_txt(cookies_txt).await.unwrap();

        db.upsert_manual_youtube_channel(
            "UC_YT_REV",
            "Revoke Channel",
            None,
            "https://www.youtube.com/channel/UC_YT_REV",
            None,
            true,
            None,
        )
        .await
        .unwrap();
        db.upsert_youtube_video_queued(&NewYouTubeVideoInput {
            video_id: "vid_rev_1".into(),
            channel_id: Some("UC_YT_REV".into()),
            extractor: "generic".into(),
            title: "Slow External Fallback Video".into(),
            webpage_url: "http://127.0.0.1:1/slow-fallback".into(),
            published_at: Some(Utc::now()),
            status: "queued".into(),
            ..Default::default()
        })
        .await
        .unwrap();

        let worker = engine.clone();
        let dl_task = tokio::spawn(async move { worker.process_queue_batch(1).await });
        for _ in 0..100 {
            if marker.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert!(
            marker.exists(),
            "stub yt-dlp fallback did not start in time"
        );

        // Clear vault cookies while active, ensure delete_file refuses while active, and skip cleanly cancels.
        engine.clear_cookies_txt().await.unwrap();
        assert!(!engine.cookies_configured().await);
        let active_del_err = engine
            .video_action("vid_rev_1", "delete_file")
            .await
            .expect_err("delete_file must fail while download is active");
        assert!(matches!(active_del_err, MonarrError::Policy(_)));

        engine.video_action("vid_rev_1", "skip").await.unwrap();
        let batch = dl_task.await.unwrap().unwrap();
        assert_eq!(batch["succeeded"], 0);
        assert_eq!(
            db.get_youtube_video("vid_rev_1")
                .await
                .unwrap()
                .unwrap()
                .status,
            "skipped"
        );
        // No leaked staging directory or cookies.txt, and active maps are drained.
        assert!(!root.join(".staging/vid_rev_1/cookies.txt").exists());
        assert!(!root.join(".staging/vid_rev_1").exists());
        assert!(engine.active_downloads.lock().unwrap().is_empty());
        assert!(engine.active_download_tokens.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn as20_as21_as22_as23_youtube_security_regressions() {
        // AS-20: exact YouTube host + 11-char video ID check.
        let (dot_id, dot_ext) = derive_video_id_from_url("https://www.youtube.com/watch?v=.");
        assert_eq!(dot_ext, "yt-dlp");
        assert!(dot_id.starts_with("ytdlp-"));
        let (evil_id, evil_ext) =
            derive_video_id_from_url("https://evil-youtube.com/watch?v=dQw4w9WgXcQ");
        assert_eq!(evil_ext, "yt-dlp");
        assert_ne!(evil_id, "dQw4w9WgXcQ");

        // AS-21: ytdl_sub_import fails closed & scan skips symlinks; add_channel rejects bad root.
        let dir = tempfile::tempdir().unwrap();
        let allowed_root = dir.path().join("yt");
        let outside_root = dir.path().join("outside");
        std::fs::create_dir_all(&allowed_root).unwrap();
        std::fs::create_dir_all(&outside_root).unwrap();
        #[cfg(unix)]
        {
            std::fs::write(outside_root.join("Video [dQw4w9WgXcQ].mp4"), b"x").unwrap();
            std::os::unix::fs::symlink(&outside_root, allowed_root.join("linked")).unwrap();
        }
        let scan = ytdl_sub_import::scan_existing_library_for_uids(&allowed_root, 100).unwrap();
        assert!(scan.matched_files.is_empty());

        let db = Database::open_in_memory().unwrap();
        let cfg = FeedsDomainConfig {
            root_path: allowed_root.clone(),
            ..Default::default()
        };
        let engine = YouTubeEngine::with_vault(
            cfg.clone(),
            db.clone(),
            EventBus::new(16),
            SecretVault::ephemeral(),
        );
        let bad_cfg_yaml = format!(
            "presets:\n  p1:\n    overrides:\n      tv_show_directory: \"{}\"\n",
            outside_root.display()
        );
        let bad_import = ytdl_sub_import::execute_import(
            &db,
            &cfg,
            ytdl_sub_import::YtdlSubImportRequest {
                config_yaml: bad_cfg_yaml,
                subscriptions_yaml: String::new(),
                scan_existing_root: None,
                archive_dir: None,
                dry_run: false,
            },
        )
        .await;
        assert!(bad_import.is_err());
        assert!(engine
            .add_channel(AddChannelReq {
                input: "UCxxxxxxxxxxxxxxxxxxxxxx".into(),
                preset_id: None,
                bucket_id: None,
                root_path_override: Some(outside_root.to_string_lossy().into_owned()),
                download_enabled: Some(false),
                backfill_limit: None,
            })
            .await
            .is_err());

        // AS-22/CDS-06: OAuth tokens sealed in vault, sentinel in SQLite, purged on disconnect.
        let tok_json = json!({
            "access_token": "ya29.SENTINEL_ACCESS",
            "refresh_token": "1//SENTINEL_REFRESH",
            "expires_in": 3600,
            "scope": YOUTUBE_READONLY_SCOPE
        });
        let row = engine
            .persist_token_response(&tok_json, Some("acct-vault"), YOUTUBE_READONLY_SCOPE)
            .await
            .unwrap();
        assert_eq!(
            row.access_token,
            monarr_db::youtube::OAUTH_TOKEN_VAULT_SENTINEL
        );
        let db_row = db
            .get_youtube_oauth_account("acct-vault")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            db_row.access_token,
            monarr_db::youtube::OAUTH_TOKEN_VAULT_SENTINEL
        );
        assert_eq!(
            engine.get_valid_access_token(&db_row).await.unwrap(),
            "ya29.SENTINEL_ACCESS"
        );
        engine.disconnect_oauth(Some("acct-vault")).await.unwrap();
        assert!(db
            .get_vault_secret_blob(&monarr_db::youtube::youtube_oauth_vault_key("acct-vault"))
            .await
            .unwrap()
            .is_none());

        // AS-23: Production YouTubeEngine rejects redirect/loopback SSRF with 0 hits.
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let h2 = hits.clone();
        let app = axum::Router::new().route(
            "/secret",
            axum::routing::get(move || {
                let h = h2.clone();
                async move {
                    h.fetch_add(1, Ordering::SeqCst);
                    "secret"
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        assert!(engine
            .ssrf_get(&format!("http://{addr}/secret"))
            .await
            .is_err());
        assert_eq!(hits.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn as77_as80_as81_corrupt_receipt_isolated_no_check_cert_banned_and_delete_auth() {
        assert!(presets::validate_extra_yt_dlp_args(&["--no-check-certificate".into()]).is_err());
        assert!(sanitize_innertube_api_key(Some("AIzaSyABC_123-xyz")).is_some());
        assert!(sanitize_innertube_api_key(Some("bad&host=evil.com")).is_none());

        let db = Database::open_in_memory().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let cfg = FeedsDomainConfig {
            root_path: tmp.path().to_path_buf(),
            ..Default::default()
        };
        let engine = YouTubeEngine::new(cfg, db.clone(), EventBus::default());

        // AS-77: corrupt receipt is isolated (remaining receipts still run) and does not block has_pending_staging.
        db.set_kv("publication.youtube.v1.badkey", &json!({ "broken": true }))
            .await
            .unwrap();
        assert!(engine.reconcile_pending_publications().await.is_err());
        assert!(!publication::has_pending_staging(&db, tmp.path())
            .await
            .unwrap());

        // AS-81: failing authorize_commit blocks delete_file without recycling.
        let vpath = tmp.path().join("v.mp4");
        std::fs::write(&vpath, b"video").unwrap();
        let now = Utc::now().to_rfc3339();
        let p_str = vpath.to_string_lossy().into_owned();
        db.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO youtube_videos(video_id, title, webpage_url, status, file_path, created_at, updated_at)
                 VALUES ('vidAuth0001', 'Test', 'https://www.youtube.com/watch?v=vidAuth0001', 'downloaded', ?1, ?2, ?2)",
                params![p_str, now],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();
        let res = engine
            .video_action_with_auth("vidAuth0001", "delete_file", || {
                std::future::ready(Err(MonarrError::Policy("denied".into())))
            })
            .await;
        assert!(matches!(res, Err(MonarrError::Policy(_))));
        assert!(vpath.exists());

        // AS-78: RAII guard drops entry cleanly.
        {
            let mut set = engine.active_downloads.lock().unwrap();
            set.insert("guard000001".into());
        }
        {
            let _g = YouTubeActiveDownloadGuard {
                active_tokens: Arc::clone(&engine.active_download_tokens),
                active_downloads: Arc::clone(&engine.active_downloads),
                active_progress: Arc::clone(&engine.active_progress),
                video_id: "guard000001".into(),
            };
        }
        assert!(!engine
            .active_downloads
            .lock()
            .unwrap()
            .contains("guard000001"));
    }

    #[tokio::test]
    async fn as25_read_bounded_line_caps_and_drains_oversized_line() {
        let mut data = vec![b'A'; 10_000];
        data.push(b'\n');
        data.extend_from_slice(b"next-line\n");
        let mut reader = BufReader::new(std::io::Cursor::new(data));
        let mut buf = Vec::new();
        let _ = read_bounded_line(&mut reader, 64, &mut buf).await.unwrap();
        assert_eq!(buf.len(), 64);
        let _ = read_bounded_line(&mut reader, 64, &mut buf).await.unwrap();
        assert_eq!(buf, b"next-line\n");
    }

    #[test]
    fn as117_invalid_channel_filter_regex_fails_closed() {
        let now = Utc::now();
        let ch = YouTubeChannelRow {
            channel_id: "UC1234567890123456789012".into(),
            account_id: None,
            source: "oauth_subscription".into(),
            title: "Test".into(),
            handle: None,
            channel_url: "https://www.youtube.com/channel/UC1234567890123456789012".into(),
            thumbnail_url: None,
            description: None,
            subscribed_at: None,
            download_enabled: true,
            still_subscribed: true,
            catalog_item_id: None,
            quality_override: None,
            container_override: None,
            root_path_override: None,
            skip_shorts: Some(true),
            min_duration_secs: None,
            max_duration_secs: None,
            title_include_regex: Some("[unclosed".into()),
            title_exclude_regex: None,
            retention_days: None,
            max_videos_keep: None,
            download_after: None,
            last_polled_at: None,
            last_video_published_at: None,
            last_error: None,
            downloaded_count: 0,
            queued_count: 0,
            created_at: now,
            updated_at: now,
            preset_id: None,
            source_kind: "channel".into(),
            playlist_id: None,
            playlist_url: None,
            video_codec_override: None,
            audio_format_override: None,
            folder_template_override: None,
            season_folder_template_override: None,
            filename_template_override: None,
            episode_numbering_mode: None,
            download_artwork: None,
            fanart_url: None,
            plex_section_key: None,
            custom_format_selector: None,
            bucket_id: None,
        };
        let entry = YouTubeAtomEntry {
            video_id: "abcdefghijk".into(),
            title: "Hello".into(),
            url: "https://www.youtube.com/watch?v=abcdefghijk".into(),
            published_at: None,
            thumbnail_url: None,
            description: None,
            is_short: false,
        };
        assert_eq!(
            evaluate_channel_filters(&FeedsDomainConfig::default(), &ch, &entry, false),
            Err("invalid_include_regex".to_string())
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn high_sys_4_yt_helper_scrubs_env_bounds_probe_timeout_and_kills_process_group() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let env_probe = dir.path().join("yt_env_probe.sh");
        // CARGO_PKG_NAME is always set in the cargo test runner environment and excluded from the safe allowlist.
        assert!(std::env::var_os("CARGO_PKG_NAME").is_some());
        std::fs::write(
            &env_probe,
            "#!/bin/sh\nprintf '{\"pkg\":\"%s\"}\\n' \"${CARGO_PKG_NAME:-}\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&env_probe, std::fs::Permissions::from_mode(0o755)).unwrap();

        let out = run_bounded_yt_dlp_json(env_probe.to_str().unwrap(), &[], 5)
            .await
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&out).trim(),
            "{\"pkg\":\"\"}",
            "yt-dlp helper must scrub parent environment via env_clear()"
        );

        // Timed-out probe_one_binary and run_bounded_yt_dlp_json must kill spawned grandchildren.
        let pid_file = dir.path().join("grandchild.pid");
        let hung_bin = dir.path().join("yt_hung.sh");
        std::fs::write(
            &hung_bin,
            format!(
                "#!/bin/sh\nsleep 300 &\necho $! > '{}'\nsleep 300\n",
                pid_file.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&hung_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let started = Instant::now();
        let status = probe_one_binary(hung_bin.to_str().unwrap(), "--version").await;
        assert!(!status.available);
        assert!(
            started.elapsed() < Duration::from_secs(9),
            "probe_one_binary must enforce 5s timeout"
        );
        let gpid = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .to_string();
        assert!(!gpid.is_empty());
        let alive = Command::new("/bin/kill")
            .args(["-0", &gpid])
            .status()
            .await
            .map(|s| s.success())
            .unwrap_or(false);
        assert!(
            !alive,
            "grandchild process {gpid} must be killed with process group on timeout"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn p1_16_timed_out_yt_dlp_kills_entire_process_group_and_preset_renamed() {
        use std::os::unix::fs::PermissionsExt;

        let preset =
            presets::builtin_preset_row("preset-kids-tv-720p-h264").expect("builtin preset");
        assert_eq!(preset.name, "Direct Play TV 720p (H.264/MP4)");

        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("grandchild.pid");
        let script = dir.path().join("mock-ytdlp.sh");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nsleep 30 &\necho $! > '{}'\nwait\n",
                pid_file.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();

        let err = run_bounded_yt_dlp_json(script.to_str().unwrap(), &["-J"], 1)
            .await
            .expect_err("expected timeout");
        assert!(err.to_string().contains("timed out"));

        let grandchild_pid: u32 = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        tokio::time::sleep(Duration::from_millis(60)).await;
        let kill_bin = if Path::new("/bin/kill").is_file() {
            "/bin/kill"
        } else {
            "/usr/bin/kill"
        };
        let alive = std::process::Command::new(kill_bin)
            .env_clear()
            .args(["-0", &grandchild_pid.to_string()])
            .status()
            .is_ok_and(|s| s.success());
        assert!(
            !alive,
            "grandchild pid {grandchild_pid} must be terminated with its process group"
        );
    }
}
