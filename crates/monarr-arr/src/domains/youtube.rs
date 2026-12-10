use crate::compute_safety_verdict;
use crate::domains::feeds::{FeedsDomain, YouTubeAtomEntry};
use crate::domains::{youtube_native_extractor, youtube_native_muxer, youtube_qr};
use crate::sanitize_path_segment;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use chrono::{DateTime, Datelike, Duration as ChronoDuration, NaiveDate, Utc};
use monarr_core::config::{FeedsDomainConfig, YouTubeOAuthConfig};
use monarr_core::{
    mask_secret_hint, mediainfo_fingerprint, CatalogItem, CatalogNode, EventBus, MediaAudioTrack,
    MediaInfoSummary, MediaKind, MonarrError, MonarrEvent, NodeStatus, PostProcessJobKind, Result,
    SecretString, SecretVault,
};
use monarr_db::metadata::CatalogArtworkRow;
use monarr_db::youtube::{
    NewYouTubeVideoInput, OAuthSubscriptionInput, SeedDownloadedVideoInput, YouTubeChannelPatch,
    YouTubeChannelRow, YouTubeOAuthAccountRow, YouTubePresetInput, YouTubePresetRow,
    YouTubeStatsRow, YouTubeVideoRow,
};
use monarr_db::{Database, MediaFileEntry, PostprocessJobRow};
use monarr_kernel::{
    AdmissionKind, ContainerMemoryBudget, MemoryPressureLevel, MemoryPressureMonitor,
    SharedAdmissionController,
};
use monarr_storage::StorageEngine;
use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
use rand::RngCore;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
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
const MAX_HTML_BODY_BYTES: usize = 1024 * 1024;
const MAX_ARTWORK_BYTES: usize = 4 * 1024 * 1024;
const MAX_YTDLP_STDOUT_LINE_BYTES: usize = 64 * 1024;
const MAX_STDERR_RING_LINES: usize = 32;
const MAX_STDERR_RING_BYTES: usize = 16 * 1024;
const MAX_COOKIES_BYTES: usize = 512 * 1024;
const MAX_TAKEOUT_BYTES: usize = 4 * 1024 * 1024;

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

#[derive(Clone)]
pub struct YouTubeEngine {
    cfg: Arc<RwLock<FeedsDomainConfig>>,
    db: Database,
    events: EventBus,
    vault: SecretVault,
    http: reqwest::Client,
    dl_sem: Arc<Semaphore>,
    admission: SharedAdmissionController,
    memory_budget: ContainerMemoryBudget,
    queue_notify: Arc<Notify>,
    pending_web_oauth: Arc<Mutex<HashMap<String, PendingWebOAuth>>>,
    tv_oauth_cache: Arc<RwLock<Option<CachedTvIdentity>>>,
    binary_cache: Arc<Mutex<Option<BinaryProbeCache>>>,
    active_downloads: Arc<Mutex<HashSet<String>>>,
    active_progress: Arc<Mutex<HashMap<String, FeedProgressSnapshot>>>,
    run_cancel: Arc<RwLock<Option<CancellationToken>>>,
}

pub type YoutubeManager = YouTubeEngine;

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
            .connect_timeout(std::time::Duration::from_secs(5))
            .timeout(std::time::Duration::from_secs(25))
            .user_agent("Monarr/0.1 (+https://github.com/monarr/monarr)")
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            cfg: Arc::new(RwLock::new(cfg)),
            db,
            events,
            vault,
            http,
            dl_sem: Arc::new(Semaphore::new(permits)),
            admission,
            memory_budget,
            queue_notify: Arc::new(Notify::new()),
            pending_web_oauth: Arc::new(Mutex::new(HashMap::new())),
            tv_oauth_cache: Arc::new(RwLock::new(None)),
            binary_cache: Arc::new(Mutex::new(None)),
            active_downloads: Arc::new(Mutex::new(HashSet::new())),
            active_progress: Arc::new(Mutex::new(HashMap::new())),
            run_cancel: Arc::new(RwLock::new(None)),
        }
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
    pub async fn run_loop(&self, cancel: CancellationToken) -> Result<()> {
        *self.run_cancel.write().await = Some(cancel.clone());
        if let Ok(reset) = self.db.reset_stale_downloading_youtube_videos().await {
            if reset > 0 {
                info!(
                    reset,
                    "re-queued interrupted yt-dlp downloads from prior run"
                );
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
        let mut retention_tick = tokio::time::interval(std::time::Duration::from_secs(6 * 3600));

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
                    let _ = self.process_queue_batch(8).await;
                }
                _ = queue_tick.tick() => {
                    let _ = self.process_queue_batch(4).await;
                }
                _ = poll_tick.tick() => {
                    let auto_poll = self.resolve_oauth_creds().await.auto_poll_enabled;
                    if auto_poll {
                        if let Err(e) = self.poll_enabled_channels().await {
                            warn!(error = %e, "scheduled youtube channel RSS poll failed");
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
                    if let Err(e) = self.apply_retention().await {
                        warn!(error = %e, "youtube retention pass failed");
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
        let ctx = presets::TemplateContext {
            subscription_name: sample_channel.unwrap_or("Ms Rachel").to_string(),
            uploader: sample_channel.unwrap_or("Ms Rachel").to_string(),
            title: sample_title
                .unwrap_or("Learn to Talk with Ms Rachel")
                .to_string(),
            uid: sample_uid.unwrap_or("dQw4w9WgXcQ").to_string(),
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

        let resp = self
            .http
            .get(YOUTUBE_TV_URL)
            .header(reqwest::header::USER_AGENT, YOUTUBE_TV_USER_AGENT)
            .header(reqwest::header::ACCEPT_LANGUAGE, "en-US,en;q=0.9")
            .send()
            .await
            .map_err(|e| {
                MonarrError::Network(format!("youtube_tv: failed bootstrapping TV OAuth: {e}"))
            })?;
        if !resp.status().is_success() {
            return Err(MonarrError::Network(format!(
                "youtube_tv: TV bootstrap returned HTTP {}",
                resp.status()
            )));
        }
        let bytes = resp.bytes().await.map_err(|e| {
            MonarrError::Network(format!("youtube_tv: failed reading TV HTML: {e}"))
        })?;
        let html = String::from_utf8_lossy(&bytes[..bytes.len().min(MAX_HTML_BODY_BYTES * 8)]);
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
                    MonarrError::Network(format!("google_oauth: device code request failed: {e}"))
                })?;

            let status = resp.status();
            let mut body: Value = resp.json().await.map_err(|e| {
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
                    MonarrError::Network(format!("youtube_tv: device code request failed: {e}"))
                })?;
            let status = resp.status();
            let mut body: Value = resp.json().await.map_err(|e| {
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
                    MonarrError::Network(format!("google_oauth: device token poll failed: {e}"))
                })?;
            let status = resp.status();
            let body: Value = resp.json().await.map_err(|e| {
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
                    MonarrError::Network(format!("youtube_tv: device token poll failed: {e}"))
                })?;
            let status = resp.status();
            let body: Value = resp.json().await.map_err(|e| {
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
                MonarrError::Network(format!("google_oauth: code exchange failed: {e}"))
            })?;
        let status = resp.status();
        let body: Value = resp.json().await.map_err(|e| {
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

        let raw_cookies = match self.load_vault_cookies_txt().await {
            Some(v) => v,
            None => {
                let path = self.cfg.read().await.cookies_file.clone();
                match path {
                    Some(p) => tokio::fs::read_to_string(&p).await.map_err(|e| {
                        MonarrError::Config(format!("failed reading configured cookies_file: {e}"))
                    })?,
                    None => {
                        return Err(MonarrError::Config(
                            "No YouTube cookies.txt found. Upload your cookies.txt first.".into(),
                        ))
                    }
                }
            }
        };

        let session = extract_youtube_cookie_session(&raw_cookies)?;
        if !session.has_auth_cookie {
            return Err(MonarrError::Config(
                "cookies.txt does not contain logged-in YouTube session cookies (SID/HSID/SAPISID). Export cookies while signed into YouTube.".into(),
            ));
        }

        const CHROME_UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

        let resp = self
            .http
            .get("https://www.youtube.com/feed/channels")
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

        let bytes = resp.bytes().await.map_err(|e| {
            MonarrError::Network(format!("youtube_cookies: failed reading response: {e}"))
        })?;
        let html = String::from_utf8_lossy(&bytes[..bytes.len().min(MAX_HTML_BODY_BYTES * 8)]);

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
            extract_ytcfg_str(&html, "INNERTUBE_API_KEY"),
            extract_ytcfg_str(&html, "INNERTUBE_CLIENT_VERSION"),
        ) {
            for _ in 0..20 {
                let mut browse_req = self
                    .http
                    .post(format!(
                        "https://www.youtube.com/youtubei/v1/browse?key={api_key}"
                    ))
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
                let Ok(page_val) = page_resp.json::<Value>().await else {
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
        let expires_at = Some(Utc::now() + ChronoDuration::seconds(expires_in.max(60)));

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

        let row = YouTubeOAuthAccountRow {
            id: account_id,
            account_label: profile
                .as_ref()
                .map(|p| p.title.clone())
                .unwrap_or_else(|| "YouTube Account".to_string()),
            youtube_channel_id: profile.as_ref().map(|p| p.channel_id.clone()),
            youtube_handle: profile.as_ref().and_then(|p| p.handle.clone()),
            thumbnail_url: profile.as_ref().and_then(|p| p.thumbnail_url.clone()),
            access_token,
            refresh_token,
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
            .map_err(|e| MonarrError::Network(format!("youtube_api: channels.list failed: {e}")))?;
        if !resp.status().is_success() {
            return Ok(None);
        }
        let body: Value = resp.json().await.map_err(|e| {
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
        let url = match tv.api_key.as_deref() {
            Some(k) if !k.is_empty() => {
                format!("https://www.youtube.com/youtubei/v1/account/account_menu?key={k}")
            }
            _ => "https://www.youtube.com/youtubei/v1/account/account_menu".to_string(),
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
            if let Ok(body) = resp.json::<Value>().await {
                if let Some(profile) = parse_tv_account_menu_profile(&body) {
                    return Ok(Some(profile));
                }
            }
        }
        Ok(None)
    }

    async fn get_valid_access_token(&self, acct: &YouTubeOAuthAccountRow) -> Result<String> {
        let needs_refresh = acct
            .token_expires_at
            .is_none_or(|exp| Utc::now() + ChronoDuration::seconds(120) >= exp);
        if !needs_refresh && !acct.access_token.is_empty() {
            return Ok(acct.access_token.clone());
        }
        if acct.refresh_token.is_empty() {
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
                        "refresh_token": acct.refresh_token,
                        "grant_type": "refresh_token",
                    }))
                    .send()
                    .await
                    .map_err(|e| {
                        MonarrError::Network(format!("youtube_tv: token refresh failed: {e}"))
                    })?;
                let st = resp.status();
                let b: Value = resp.json().await.map_err(|e| {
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
                    ("refresh_token", acct.refresh_token.as_str()),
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
                        ("refresh_token", acct.refresh_token.as_str()),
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
                    MonarrError::Network(format!("google_oauth: token refresh failed: {e}"))
                })?;
            let st = resp.status();
            let b: Value = resp.json().await.map_err(|e| {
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
        let expires_in = body
            .get("expires_in")
            .and_then(Value::as_i64)
            .unwrap_or(3600);
        let exp = Some(Utc::now() + ChronoDuration::seconds(expires_in.max(60)));
        self.db
            .update_youtube_oauth_tokens(&acct.id, &access_token, new_refresh, exp)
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
                let _ = self.db.upsert_youtube_oauth_account(&acct).await;
            }
        }

        let subs = if use_tv {
            self.fetch_tv_subscriptions(&acct.id, &access_token).await?
        } else {
            let mut list = Vec::new();
            let mut page_token: Option<String> = None;
            for _ in 0..100 {
                let mut req = self
                    .http
                    .get(YOUTUBE_SUBSCRIPTIONS_API)
                    .bearer_auth(&access_token)
                    .query(&[("part", "snippet"), ("mine", "true"), ("maxResults", "50")]);
                if let Some(ref pt) = page_token {
                    req = req.query(&[("pageToken", pt.as_str())]);
                }
                let resp = req.send().await.map_err(|e| {
                    MonarrError::Network(format!("youtube_api: subscriptions.list failed: {e}"))
                })?;
                let status = resp.status();
                let body: Value = resp.json().await.map_err(|e| {
                    MonarrError::Network(format!(
                        "youtube_api: invalid subscriptions.list JSON: {e}"
                    ))
                })?;
                if !status.is_success() {
                    let msg = body
                        .get("error")
                        .and_then(|e| e.get("message"))
                        .and_then(Value::as_str)
                        .unwrap_or("YouTube API returned an error");
                    let _ = self
                        .db
                        .mark_youtube_oauth_status(&acct.id, "error", Some(msg), None)
                        .await;
                    return Err(MonarrError::Network(format!("youtube_api: {msg}")));
                }

                if let Some(items) = body.get("items").and_then(Value::as_array) {
                    for item in items {
                        if let Some(parsed) = parse_subscription_item(item) {
                            list.push(parsed);
                        }
                    }
                }

                match body.get("nextPageToken").and_then(Value::as_str) {
                    Some(tok) if !tok.is_empty() => page_token = Some(tok.to_string()),
                    _ => break,
                }
            }
            list
        };

        let summary = self
            .db
            .sync_oauth_youtube_channels(&acct.id, &subs, creds.default_download_enabled)
            .await?;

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

    /// Fetch subscribed channels via InnerTube (`FEchannels` / `FEsubscriptions` / `guide`) using
    /// the YouTube TV OAuth bearer token.
    /// Safety invariant: this token is used strictly for lightweight browse/guide/account_menu
    /// calls, NEVER for video downloads.
    async fn fetch_tv_subscriptions(
        &self,
        account_id: &str,
        access_token: &str,
    ) -> Result<Vec<OAuthSubscriptionInput>> {
        let tv = self.fetch_youtube_tv_oauth_identity(false).await?;
        let key_suffix = match tv.api_key.as_deref() {
            Some(k) if !k.is_empty() => format!("?key={k}"),
            _ => String::new(),
        };
        let browse_url = format!("https://www.youtube.com/youtubei/v1/browse{key_suffix}");
        let guide_url = format!("https://www.youtube.com/youtubei/v1/guide{key_suffix}");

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
        let mut any_http_ok = false;

        for (endpoint_url, browse_id, client_name, client_version, user_agent) in strategies {
            let mut subs = Vec::new();
            let mut seen = HashSet::new();
            let mut continuation: Option<String> = None;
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
                        last_error = Some(format!("youtube_tv: InnerTube request failed: {e}"));
                        break;
                    }
                };
                let status = resp.status();
                let Ok(body) = resp.json::<Value>().await else {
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
                any_http_ok = true;

                let mut next_token = None;
                collect_channel_renderers(&body, &mut subs, &mut seen, &mut next_token);
                match next_token {
                    Some(t) if !t.is_empty() && continuation.as_deref() != Some(t.as_str()) => {
                        continuation = Some(t);
                    }
                    _ => break,
                }
            }

            if !subs.is_empty() {
                return Ok(subs);
            }
        }

        if !any_http_ok {
            if let Some(msg) = last_error {
                let _ = self
                    .db
                    .mark_youtube_oauth_status(account_id, "error", Some(&msg), None)
                    .await;
                return Err(MonarrError::Network(msg));
            }
        }

        Ok(Vec::new())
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
        let raw = req.input.trim();
        if raw.is_empty() {
            return Err(MonarrError::Config("channel input cannot be empty".into()));
        }
        let resolved = self.resolve_channel_input(raw).await?;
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
                let _ = self
                    .db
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
                    .await;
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
                let _ = self
                    .db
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
                    .await;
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
        let deleted = self.db.delete_youtube_channel(channel_id).await?;
        if !deleted {
            return Err(MonarrError::NotFound(format!(
                "youtube channel '{channel_id}' not found"
            )));
        }
        Ok(json!({ "deleted": true, "channel_id": channel_id }))
    }

    // ---- RSS Polling & Backfill ----

    pub async fn poll_enabled_channels(&self) -> Result<Value> {
        let (channels, _) = self
            .db
            .list_youtube_channels(None, Some(true), None, 1000, 0)
            .await?;
        let mut polled = 0usize;
        let mut queued_total = 0usize;
        let mut errors = Vec::new();

        for ch in channels {
            match self.poll_channel(&ch.channel_id, None).await {
                Ok(res) => {
                    polled += 1;
                    queued_total += res.get("queued").and_then(Value::as_u64).unwrap_or(0) as usize;
                }
                Err(e) => {
                    errors.push(json!({ "channel_id": ch.channel_id, "error": e.to_string() }));
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        }
        if queued_total > 0 {
            self.queue_notify.notify_one();
        }
        Ok(json!({
            "channels_polled": polled,
            "videos_queued": queued_total,
            "errors": errors,
        }))
    }

    pub async fn poll_channel(
        &self,
        channel_id: &str,
        backfill_limit: Option<usize>,
    ) -> Result<Value> {
        let channel = self
            .db
            .get_youtube_channel(channel_id)
            .await?
            .ok_or_else(|| {
                MonarrError::NotFound(format!("youtube channel '{channel_id}' not found"))
            })?;
        let cfg = self.cfg.read().await.clone();

        let feed_url = if channel.source_kind == "playlist" {
            let pl = channel
                .playlist_id
                .as_deref()
                .unwrap_or(&channel.channel_id);
            format!("https://www.youtube.com/feeds/videos.xml?playlist_id={pl}")
        } else {
            format!("https://www.youtube.com/feeds/videos.xml?channel_id={channel_id}")
        };
        let mut entries_with_idx: Vec<(YouTubeAtomEntry, Option<i32>)> = match self
            .fetch_atom_entries(&feed_url)
            .await
        {
            Ok(list) => list
                .into_iter()
                .enumerate()
                .map(|(i, e)| {
                    let pl_idx = (channel.source_kind == "playlist").then_some((i + 1) as i32);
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

        if let Some(limit) = backfill_limit {
            let capped = limit.clamp(1, 200);
            let source_url = if channel.source_kind == "playlist" {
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
            if let Ok(extra) = self
                .fetch_backfill_entries_for_url(&source_url, capped)
                .await
            {
                let mut seen: HashSet<String> = entries_with_idx
                    .iter()
                    .map(|(e, _)| e.video_id.clone())
                    .collect();
                for (idx, item) in extra.into_iter().enumerate() {
                    if seen.insert(item.video_id.clone()) {
                        let pl_idx =
                            (channel.source_kind == "playlist").then_some((idx + 1) as i32);
                        entries_with_idx.push((item, pl_idx));
                    }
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

            let filter_outcome = evaluate_channel_filters(&cfg, &channel, entry, ignore_cutoff);
            let (status, skip_reason) = if !channel.download_enabled && backfill_limit.is_none() {
                ("discovered".to_string(), None)
            } else {
                match filter_outcome {
                    Ok(()) => ("queued".to_string(), None),
                    Err(reason) => ("skipped".to_string(), Some(reason)),
                }
            };

            let inserted = self
                .db
                .upsert_youtube_video_discovered(&NewYouTubeVideoInput {
                    video_id: entry.video_id.clone(),
                    channel_id: Some(channel.channel_id.clone()),
                    extractor: "youtube".to_string(),
                    title: entry.title.clone(),
                    webpage_url: entry.url.clone(),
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
            } else if backfill_limit.is_some() && status == "queued" {
                // Explicit backfill can promote previously 'discovered' videos to 'queued'.
                if let Some(existing) = self.db.get_youtube_video(&entry.video_id).await? {
                    if existing.status == "discovered" || existing.status == "skipped" {
                        let _ = self
                            .db
                            .set_youtube_video_status(&entry.video_id, "queued", None)
                            .await;
                        queued += 1;
                    }
                }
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
        let resp = self.http.get(feed_url).send().await.map_err(|e| {
            MonarrError::Network(format!("youtube_rss: failed fetching Atom feed: {e}"))
        })?;
        let status = resp.status();
        if !status.is_success() {
            return Err(MonarrError::Network(format!(
                "youtube_rss: Atom feed returned HTTP {status}"
            )));
        }
        let bytes = resp.bytes().await.map_err(|e| {
            MonarrError::Network(format!("youtube_rss: failed reading Atom feed body: {e}"))
        })?;
        let slice = &bytes[..bytes.len().min(MAX_ATOM_BODY_BYTES)];
        let xml = String::from_utf8_lossy(slice);
        Ok(FeedsDomain::parse_youtube_atom_xml(&xml))
    }

    async fn fetch_backfill_entries_for_url(
        &self,
        source_url: &str,
        limit: usize,
    ) -> Result<Vec<YouTubeAtomEntry>> {
        let cfg = self.cfg.read().await.clone();
        validate_http_url(source_url)?;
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
        if let Some(vid) = req
            .video_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let existing =
                self.db.get_youtube_video(vid).await?.ok_or_else(|| {
                    MonarrError::NotFound(format!("youtube video '{vid}' not found"))
                })?;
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
                    webpage_url: existing.webpage_url.clone(),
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
            self.queue_notify.notify_one();
            let row = self.db.get_youtube_video(vid).await?;
            return Ok(json!({ "queued": true, "video": row }));
        }

        let raw_url = req
            .url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| MonarrError::Config("either video_id or url is required".into()))?;
        validate_http_url(raw_url)?;

        let (video_id, extractor) = derive_video_id_from_url(raw_url);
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
                channel_id: req.channel_id.clone(),
                extractor,
                title,
                webpage_url: raw_url.to_string(),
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

        self.queue_notify.notify_one();
        let row = self.db.get_youtube_video(&video_id).await?;
        Ok(json!({ "queued": true, "video": row }))
    }

    /// Search YouTube candidates via pure-Rust InnerTube (`/youtubei/v1/search`), safe on
    /// `FROM scratch` containers without external `yt-dlp`.
    pub async fn search_youtube_candidates(&self, query: &str, limit: usize) -> Result<Vec<Value>> {
        youtube_native_extractor::search_videos_innertube(&self.http, query, limit).await
    }

    /// Resolve a direct YouTube URL / `@handle` / `UC...` / `PL...` or search YouTube channels
    /// via pure-Rust InnerTube for unified multi-source search.
    pub async fn search_channels_for_unified(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Vec<Value>> {
        let q = query.trim();
        let looks_direct = q.starts_with('@')
            || q.starts_with("http://")
            || q.starts_with("https://")
            || (q.starts_with("UC")
                && q.len() == 24
                && q.chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'))
            || (q.starts_with("PL")
                && q.len() >= 12
                && q.chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'));
        if looks_direct {
            if let Ok(resolved) = self.resolve_channel_input(q).await {
                let subtitle = if let Some(ref h) = resolved.handle {
                    h.clone()
                } else if resolved.playlist_id.is_some() {
                    "YouTube Playlist".to_string()
                } else {
                    "YouTube Channel".to_string()
                };
                return Ok(vec![json!({
                    "channel_id": resolved.channel_id,
                    "title": resolved.title,
                    "subtitle": subtitle,
                    "handle": resolved.handle,
                    "thumbnail_url": resolved.thumbnail_url,
                    "overview": Value::Null,
                    "channel_url": resolved.channel_url,
                })]);
            }
        }
        youtube_native_extractor::search_channels_innertube(&self.http, q, limit).await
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
        let (canonical_url, video_id) = validate_wanted_youtube_url(video_url)?;
        let item = self
            .db
            .get_catalog_item(catalog_item_id)
            .await?
            .ok_or_else(|| {
                MonarrError::NotFound(format!("catalog item '{catalog_item_id}' not found"))
            })?;
        validate_catalog_root_path(&item.root_path)?;

        let clean_node_id = node_id.map(str::trim).filter(|s| !s.is_empty());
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
        tokio::fs::create_dir_all(&staging_dir)
            .await
            .map_err(|e| MonarrError::Storage(format!("failed creating staging dir: {e}")))?;

        let now = Utc::now();
        let synth_title = target_node
            .as_ref()
            .map(|n| n.title.clone())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| item.title.clone());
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

        let permit = self
            .dl_sem
            .clone()
            .acquire_owned()
            .await
            .map_err(|e| MonarrError::Internal(format!("download semaphore closed: {e}")))?;
        let _admission_permit = self.admission.acquire(AdmissionKind::Ytdlp).await?;
        if let Ok(mut guard) = self.active_downloads.lock() {
            guard.insert(video_id.clone());
        }

        let cancel = self
            .run_cancel
            .read()
            .await
            .clone()
            .unwrap_or_else(CancellationToken::new);
        let timeout_secs = cfg.download_timeout_secs.max(60);
        let native_res = self
            .download_single_video_native(
                &synth_video,
                &spec,
                &staging_dir,
                timeout_secs,
                cancel.clone(),
            )
            .await;

        let stream_res = match native_res {
            Ok(meta) => Ok(meta),
            Err(native_err) if !cancel.is_cancelled() => {
                let (engine, _, _) = self.probe_engine_and_binaries().await;
                if engine.downloader.external_fallback.available {
                    warn!(
                        video_id = %video_id,
                        error = %native_err,
                        "built-in wanted grab failed; retrying via external fallback"
                    );
                    clean_staging_media_preserving_cookies(&staging_dir, None).await;
                    let output_tpl = staging_dir
                        .join("%(id)s.%(ext)s")
                        .to_string_lossy()
                        .to_string();
                    let args = presets::build_yt_dlp_args_from_spec(
                        &cfg,
                        &spec,
                        &output_tpl,
                        &canonical_url,
                        None,
                        false,
                        true,
                    )?;
                    self.run_yt_dlp_streaming(
                        &cfg.yt_dlp_bin,
                        &args,
                        &video_id,
                        None,
                        &synth_title,
                        timeout_secs,
                        cancel,
                    )
                    .await
                } else {
                    Err(native_err)
                }
            }
            Err(native_err) => Err(native_err),
        };

        if let Ok(mut guard) = self.active_downloads.lock() {
            guard.remove(&video_id);
        }
        if let Ok(mut guard) = self.active_progress.lock() {
            guard.remove(&video_id);
        }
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

        let res = self
            .finalize_wanted_download(
                item,
                target_node,
                &video_id,
                &produced_file,
                printed_meta.as_ref(),
                &spec.quality,
            )
            .await;
        let _ = tokio::fs::remove_dir_all(&staging_dir).await;
        res
    }

    async fn finalize_wanted_download(
        &self,
        mut item: CatalogItem,
        target_node: Option<CatalogNode>,
        video_id: &str,
        src_file: &Path,
        printed_meta: Option<&PrintedYtDlpMeta>,
        quality_label: &str,
    ) -> Result<Value> {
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

        let dest_path = if let Some(ref node) = target_node {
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

        if let Some(parent) = dest_path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| MonarrError::Storage(format!("failed creating target dir: {e}")))?;
        }
        move_file_safe(src_file, &dest_path).await?;

        let file_size = tokio::fs::metadata(&dest_path)
            .await
            .map(|m| m.len())
            .unwrap_or(0);
        let (dev, ino) = stat_dev_ino(&dest_path);
        let now = Utc::now();
        let media_file_id = Uuid::new_v4().to_string();
        self.db
            .insert_media_file(&MediaFileEntry {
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
            })
            .await?;

        let mut node_id_out: Option<String> = None;
        let mut node_status_out: Option<String> = None;
        let mut season_opt = None;
        let mut episode_opt = None;

        if let Some(mut node) = target_node {
            season_opt = node.index_number;
            episode_opt = node.secondary_index;
            node.status = NodeStatus::Available;
            node.cutoff_met = true;
            node.updated_at = now;
            self.db.upsert_catalog_node(&node).await?;
            node_id_out = Some(node.id);
            node_status_out = Some(NodeStatus::Available.as_str().to_string());
        }

        let nodes = self
            .db
            .list_catalog_nodes(&item.id)
            .await
            .unwrap_or_default();
        item.status = compute_wanted_item_status(&item, &nodes, now);
        if !item.metadata_json.is_object() {
            item.metadata_json = json!({});
        }
        if let Some(obj) = item.metadata_json.as_object_mut() {
            obj.insert("is_youtube".to_string(), json!(true));
        }
        item.updated_at = now;
        self.db.upsert_catalog_item(&item).await?;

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
        self.events.publish(MonarrEvent::FileImported {
            catalog_item_id: item.id.clone(),
            kind: item.kind,
            source_path: dest_path.clone(),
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
        });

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

    pub async fn video_action(&self, video_id: &str, action: &str) -> Result<Value> {
        let video = self.db.get_youtube_video(video_id).await?.ok_or_else(|| {
            MonarrError::NotFound(format!("youtube video '{video_id}' not found"))
        })?;

        match action.trim().to_ascii_lowercase().as_str() {
            "download" | "retry" | "queue" => {
                self.db
                    .set_youtube_video_status(video_id, "queued", None)
                    .await?;
                self.queue_notify.notify_one();
            }
            "skip" => {
                self.db
                    .set_youtube_video_status(video_id, "skipped", Some("manual_skip"))
                    .await?;
            }
            "delete_file" => {
                if let Some(ref path_str) = video.file_path {
                    let cfg = self.cfg.read().await.clone();
                    let channel = match video.channel_id.as_deref() {
                        Some(cid) => self.db.get_youtube_channel(cid).await?,
                        None => None,
                    };
                    let spec = self.resolve_effective_spec(&cfg, channel.as_ref()).await;
                    remove_file_if_within_root(&spec.output_root, Path::new(path_str)).await?;
                }
                if let Some(ref mf_id) = video.media_file_id {
                    let _ = self.db.delete_media_file_by_id(mf_id).await;
                }
                self.db
                    .set_youtube_video_status(video_id, "deleted", Some("manual_delete"))
                    .await?;
            }
            other => {
                return Err(MonarrError::Config(format!(
                    "unsupported video action '{other}' (expected download|retry|skip|delete_file)"
                )));
            }
        }
        let updated = self.db.get_youtube_video(video_id).await?;
        Ok(json!({ "ok": true, "video": updated }))
    }

    pub async fn process_queue_batch(&self, max_items: usize) -> Result<Value> {
        let mut processed = 0usize;
        let mut succeeded = 0usize;
        let mut failed = 0usize;
        let mut skipped = 0usize;

        for _ in 0..max_items.max(1) {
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
            processed += 1;
            let vid = video.video_id.clone();
            if let Ok(mut guard) = self.active_downloads.lock() {
                guard.insert(vid.clone());
            }

            let res = self.download_single_video(&video).await;

            if let Ok(mut guard) = self.active_downloads.lock() {
                guard.remove(&vid);
            }
            if let Ok(mut guard) = self.active_progress.lock() {
                guard.remove(&vid);
            }
            drop(permit);

            match res {
                Ok(DownloadOutcome::Downloaded) => succeeded += 1,
                Ok(DownloadOutcome::Skipped) => skipped += 1,
                Err(e) => {
                    failed += 1;
                    warn!(video_id = %vid, error = %e, "yt-dlp download failed");
                    let _ = self
                        .db
                        .mark_youtube_video_failed(&vid, &e.to_string())
                        .await;
                }
            }

            let sleep_secs = self.cfg.read().await.sleep_between_downloads_secs;
            if sleep_secs > 0 {
                tokio::time::sleep(std::time::Duration::from_secs(sleep_secs.min(30))).await;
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
        validate_http_url(&video.webpage_url)?;
        let cfg = self.cfg.read().await.clone();
        let channel = match video.channel_id.as_deref() {
            Some(cid) => self.db.get_youtube_channel(cid).await?,
            None => None,
        };
        let mut spec = self.resolve_effective_spec(&cfg, channel.as_ref()).await;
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
        tokio::fs::create_dir_all(&staging_dir)
            .await
            .map_err(|e| MonarrError::Storage(format!("failed creating staging dir: {e}")))?;

        let staged_cookies = self.materialize_cookies_in_staging(&staging_dir).await;
        let effective_cookies = staged_cookies
            .as_deref()
            .or_else(|| cfg.cookies_file.as_deref().filter(|p| p.exists()));

        let output_tpl = staging_dir
            .join("%(id)s.%(ext)s")
            .to_string_lossy()
            .to_string();

        let cancel = self
            .run_cancel
            .read()
            .await
            .clone()
            .unwrap_or_else(CancellationToken::new);

        let (engine, _, _) = self.probe_engine_and_binaries().await;
        let external_fallback_available = engine.downloader.external_fallback.available;
        let prefer_native = should_prefer_native_youtube_download(
            &video.webpage_url,
            &spec,
            external_fallback_available,
        );

        let _admission_permit = self.admission.acquire(AdmissionKind::Ytdlp).await?;
        let stream_res = if prefer_native {
            match self
                .download_single_video_native(
                    video,
                    &spec,
                    &staging_dir,
                    cfg.download_timeout_secs.max(60),
                    cancel.clone(),
                )
                .await
            {
                Ok(meta) => Ok(meta),
                Err(native_err) if external_fallback_available && !cancel.is_cancelled() => {
                    tracing::warn!(
                        video_id = %video.video_id,
                        error = %native_err,
                        "built-in stream downloader failed; retrying via external fallback"
                    );
                    clean_staging_media_preserving_cookies(&staging_dir, effective_cookies).await;
                    let args = presets::build_yt_dlp_args_from_spec(
                        &cfg,
                        &spec,
                        &output_tpl,
                        &video.webpage_url,
                        effective_cookies,
                        false,
                        true,
                    )?;
                    let timeout_secs = cfg.download_timeout_secs.max(30);
                    self.run_yt_dlp_streaming(
                        &cfg.yt_dlp_bin,
                        &args,
                        &video.video_id,
                        video.channel_id.as_deref(),
                        &video.title,
                        timeout_secs,
                        cancel,
                    )
                    .await
                }
                Err(native_err) => Err(native_err),
            }
        } else {
            let args = presets::build_yt_dlp_args_from_spec(
                &cfg,
                &spec,
                &output_tpl,
                &video.webpage_url,
                effective_cookies,
                false,
                true,
            )?;

            let timeout_secs = cfg.download_timeout_secs.max(30);
            self.run_yt_dlp_streaming(
                &cfg.yt_dlp_bin,
                &args,
                &video.video_id,
                video.channel_id.as_deref(),
                &video.title,
                timeout_secs,
                cancel,
            )
            .await
        };

        if let Some(ref cp) = staged_cookies {
            let _ = tokio::fs::remove_file(cp).await;
        }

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

        let dest_path = if channel.is_some() {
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

        if let Some(parent) = dest_path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| MonarrError::Storage(format!("failed creating target dir: {e}")))?;
        }
        move_file_safe(&src_file, &dest_path).await?;

        if spec.write_sidecar_subtitles && !spec.embed_subtitles {
            let _ = move_sidecar_subtitles(&staging_dir, &dest_path).await;
        }

        // Clean staging dir best-effort
        let _ = tokio::fs::remove_dir_all(&staging_dir).await;

        let file_size = tokio::fs::metadata(&dest_path)
            .await
            .map(|m| m.len())
            .unwrap_or(0);

        let catalog_item_id = self
            .ensure_catalog_item_for_download(&root_path, channel.as_ref(), video)
            .await?;

        let channel_dir = root_path.join(sanitize_path_segment(
            channel
                .as_ref()
                .map(|c| c.title.as_str())
                .unwrap_or("_AdHoc"),
        ));

        if spec.write_nfo {
            if let Some(ref ch) = channel {
                let tvshow_nfo = channel_dir.join("tvshow.nfo");
                if !tvshow_nfo.exists() {
                    let xml = presets::render_tvshow_nfo_detailed(
                        &ch.title,
                        &ch.channel_id,
                        ch.description.as_deref(),
                        spec.download_artwork,
                    );
                    let _ = tokio::fs::write(&tvshow_nfo, xml).await;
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
            let _ = tokio::fs::write(&ep_nfo, xml).await;
        }

        let media_file_id = Uuid::new_v4().to_string();
        let (dev, ino) = stat_dev_ino(&dest_path);
        self.db
            .insert_media_file(&MediaFileEntry {
                id: media_file_id.clone(),
                catalog_item_id: catalog_item_id.clone(),
                path: dest_path.clone(),
                size_bytes: file_size,
                dev,
                ino,
                quality_label: spec.quality.clone(),
                score: 100,
                source_info_hash: None,
                imported_at: Utc::now(),
            })
            .await?;

        let mut post_jobs = Vec::new();
        let mut vcodec = None;
        let mut acodec = None;
        if let Some(ref meta) = printed_meta {
            vcodec = meta.vcodec.clone();
            acodec = meta.acodec.clone();
            if let Some(summary) = meta.to_mediainfo_summary(&ext) {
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
            } else {
                post_jobs.push(build_postprocess_job_row(
                    &catalog_item_id,
                    Some(&media_file_id),
                    PostProcessJobKind::FeedMediainfoProbe,
                    json!({ "path": dest_path.to_string_lossy() }),
                ));
            }
        } else {
            post_jobs.push(build_postprocess_job_row(
                &catalog_item_id,
                Some(&media_file_id),
                PostProcessJobKind::FeedMediainfoProbe,
                json!({ "path": dest_path.to_string_lossy() }),
            ));
        }

        if spec.download_artwork {
            if let Some(ref ch) = channel {
                let sidecars = presets::plan_artwork_paths(&channel_dir, &dest_path);
                let fetched_any = self
                    .fetch_channel_sidecar_artwork(&catalog_item_id, ch, &sidecars)
                    .await;
                if !fetched_any && (ch.thumbnail_url.is_some() || ch.fanart_url.is_some()) {
                    post_jobs.push(build_postprocess_job_row(
                        &catalog_item_id,
                        Some(&media_file_id),
                        PostProcessJobKind::FeedArtworkFetch,
                        json!({
                            "channel_id": ch.channel_id,
                            "poster_path": sidecars.poster.to_string_lossy(),
                            "fanart_path": sidecars.fanart.to_string_lossy(),
                            "thumbnail_url": ch.thumbnail_url,
                            "fanart_url": ch.fanart_url,
                        }),
                    ));
                }
            }
        }

        if !post_jobs.is_empty() {
            let _ = self.db.insert_postprocess_jobs_batch(&post_jobs).await;
        }

        self.db
            .mark_youtube_video_downloaded_detailed(
                &video.video_id,
                Some(&resolved_title),
                resolved_duration,
                Some(&media_file_id),
                &dest_path.to_string_lossy(),
                file_size,
                &spec.quality,
                Some(season_num),
                Some(episode_num),
                vcodec.as_deref(),
                acodec.as_deref(),
            )
            .await?;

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

        self.events.publish(MonarrEvent::FileImported {
            catalog_item_id,
            kind: MediaKind::ChannelFeed,
            source_path: src_file,
            dest_path,
            hardlinked: false,
            media_file_id: Some(media_file_id),
            is_upgrade: false,
            quality_label: Some(spec.quality),
            release_group: None,
            custom_format_score: None,
            season: Some(season_num),
            episode: Some(episode_num),
            at: Utc::now(),
        });

        Ok(DownloadOutcome::Downloaded)
    }

    async fn materialize_cookies_in_staging(&self, staging_dir: &Path) -> Option<PathBuf> {
        let raw = self.load_vault_cookies_txt().await?;
        let path = staging_dir.join("cookies.txt");
        if tokio::fs::write(&path, raw.as_bytes()).await.is_err() {
            return None;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = tokio::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).await;
        }
        Some(path)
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

        let selected = youtube_native_extractor::select_best_streams(
            &meta,
            &spec.quality,
            &spec.video_codec,
            &spec.audio_format,
        )?;

        let safe_id = sanitize_path_segment(&video.video_id);
        match selected {
            youtube_native_extractor::SelectedStreams::SeparateAv {
                video: vfmt,
                audio: afmt,
                user_agent,
            } => {
                let v_tmp = staging_dir.join(format!("{safe_id}.v.fmp4"));
                let a_tmp = staging_dir.join(format!("{safe_id}.a.fmp4"));
                let out_ext = if spec.container.eq_ignore_ascii_case("webm") {
                    "mp4"
                } else {
                    spec.container.as_str()
                };
                let final_out = staging_dir.join(format!("{safe_id}.{out_ext}"));

                let v_total = vfmt.content_length;
                let a_total = afmt.content_length;
                let combined_total = v_total.zip(a_total).map(|(v, a)| v + a);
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
                    tbr_kbps: None,
                    asr_hz: None,
                    audio_channels: None,
                    language: None,
                    upload_date: meta.upload_date,
                }))
            }
            youtube_native_extractor::SelectedStreams::Progressive { stream, user_agent } => {
                let final_out = staging_dir.join(format!("{safe_id}.mp4"));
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
                    tbr_kbps: None,
                    asr_hz: None,
                    audio_channels: None,
                    language: None,
                    upload_date: meta.upload_date,
                }))
            }
            youtube_native_extractor::SelectedStreams::AudioOnly { audio, user_agent } => {
                let raw_tmp = staging_dir.join(format!("{safe_id}.a.fmp4"));
                let final_out = staging_dir.join(format!("{safe_id}.m4a"));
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
                    asr_hz: None,
                    audio_channels: None,
                    language: None,
                    upload_date: meta.upload_date,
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

        let mut child = Command::new(yt_dlp_bin)
            .args(args)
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
            while let Ok(n) = reader.read_until(b'\n', &mut buf).await {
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

            while let Ok(n) = reader.read_until(b'\n', &mut buf).await {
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
                let _ = child.kill().await;
                let _ = child.wait().await;
                stdout_task.abort();
                stderr_task.abort();
                return Err(MonarrError::Network(format!(
                    "yt-dlp timed out after {timeout_secs}s"
                )));
            }
            _ = cancel.cancelled() => {
                let _ = child.kill().await;
                let _ = child.wait().await;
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
        FeedsDomain::validate_safe_feed_url(url)
            .map_err(|e| MonarrError::Policy(format!("unsafe artwork url: {e}")))?;
        let resp = self
            .http
            .get(url)
            .send()
            .await
            .map_err(|e| MonarrError::Network(format!("artwork fetch failed: {e}")))?;
        if !resp.status().is_success() {
            return Err(MonarrError::Network(format!(
                "artwork HTTP {}",
                resp.status()
            )));
        }
        let bytes = resp
            .bytes()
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
                return Ok(existing_id.clone());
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

    pub async fn apply_retention(&self) -> Result<usize> {
        let cfg = self.cfg.read().await.clone();
        let (channels, _) = self
            .db
            .list_youtube_channels(None, None, None, 1000, 0)
            .await?;
        let mut pruned = 0usize;

        for ch in channels {
            let spec = self.resolve_effective_spec(&cfg, Some(&ch)).await;
            let ret_days = spec.retention_days.unwrap_or(cfg.retention_days);
            let max_keep = spec.max_videos_keep;
            if ret_days == 0 && max_keep.is_none() {
                continue;
            }
            let videos = self
                .db
                .list_downloaded_youtube_videos_for_channel(&ch.channel_id)
                .await?;
            let root = spec.output_root;
            let cutoff = if ret_days > 0 {
                Some(Utc::now() - ChronoDuration::days(i64::from(ret_days)))
            } else {
                None
            };

            for (idx, v) in videos.iter().enumerate() {
                let over_count = max_keep.is_some_and(|max_k| idx >= max_k as usize);
                let over_age = cutoff.is_some_and(|cut| {
                    v.published_at
                        .or(v.downloaded_at)
                        .is_some_and(|dt| dt < cut)
                });
                if over_count || over_age {
                    if let Some(ref fp) = v.file_path {
                        match remove_file_if_within_root(&root, Path::new(fp)).await {
                            Ok(_) => {}
                            Err(e) => {
                                warn!(video_id = %v.video_id, error = %e, "retention skipped protected/out-of-root file");
                                continue;
                            }
                        }
                    }
                    if let Some(ref mf) = v.media_file_id {
                        let _ = self.db.delete_media_file_by_id(mf).await;
                    }
                    let _ = self
                        .db
                        .set_youtube_video_status(&v.video_id, "deleted", Some("retention_pruned"))
                        .await;
                    pruned += 1;
                }
            }
        }
        Ok(pruned)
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
            validate_http_url(trimmed)?;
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
        let resp = self.http.get(url).send().await.ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let bytes = resp.bytes().await.ok()?;
        let slice = &bytes[..bytes.len().min(MAX_HTML_BODY_BYTES)];
        let html = String::from_utf8_lossy(slice);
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
            .http
            .get(url)
            .send()
            .await
            .map_err(|e| MonarrError::Network(format!("youtube_html: {e}")))?;
        if !resp.status().is_success() {
            return Ok(None);
        }
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| MonarrError::Network(format!("youtube_html: {e}")))?;
        let slice = &bytes[..bytes.len().min(MAX_HTML_BODY_BYTES)];
        let html = String::from_utf8_lossy(slice);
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
    asr_hz: Option<u32>,
    audio_channels: Option<u32>,
    language: Option<String>,
    upload_date: Option<DateTime<Utc>>,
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
            video_dynamic_range: Some("SDR".to_string()),
            video_dynamic_range_type: Some("SDR".to_string()),
            audio_codec: self.acodec.clone().filter(|s| s != "none"),
            audio_channels: ch_fmt,
            audio_channels_raw: self.audio_channels,
            audio_atmos: false,
            audio_dts_x: false,
            audio_bitrate_bps: None,
            audio_sample_rate_hz: self.asr_hz,
            audio_languages: self.language.iter().cloned().collect(),
            audio_tracks,
            subtitle_languages: Vec::new(),
            subtitle_tracks: Vec::new(),
            probe_source: "yt_dlp".to_string(),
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

fn should_prefer_native_youtube_download(
    webpage_url: &str,
    spec: &presets::ResolvedDownloadSpec,
    external_fallback_available: bool,
) -> bool {
    if !youtube_native_extractor::is_youtube_url(webpage_url) {
        return false;
    }
    if !external_fallback_available {
        return true;
    }
    spec.extra_yt_dlp_args.is_empty()
        && spec
            .custom_format_selector
            .as_deref()
            .is_none_or(|s| s.trim().is_empty())
        && !spec.sponsorblock_mode.eq_ignore_ascii_case("remove")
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

async fn probe_one_binary(bin: &str, flag: &str) -> BinaryStatus {
    match Command::new(bin).arg(flag).output().await {
        Ok(out) if out.status.success() => {
            let line = String::from_utf8_lossy(&out.stdout)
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
        _ => BinaryStatus {
            available: false,
            version: None,
            bin: bin.to_string(),
            builtin: false,
        },
    }
}

fn random_b64url(len: usize) -> String {
    let mut buf = vec![0u8; len];
    rand::thread_rng().fill_bytes(&mut buf);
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
    let parsed = url::Url::parse(raw.trim())
        .map_err(|e| MonarrError::Config(format!("invalid URL '{raw}': {e}")))?;
    match parsed.scheme() {
        "http" | "https" => Ok(parsed),
        other => Err(MonarrError::Policy(format!(
            "unsupported URL scheme '{other}'; only http/https allowed"
        ))),
    }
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
            if let Ok(re) = Regex::new(pat) {
                if !re.is_match(&entry.title) {
                    return Err("include_regex_mismatch".to_string());
                }
            }
        }
    }
    if let Some(ref exc) = channel.title_exclude_regex {
        let pat = exc.trim();
        if !pat.is_empty() {
            if let Ok(re) = Regex::new(pat) {
                if re.is_match(&entry.title) {
                    return Err("exclude_regex_matched".to_string());
                }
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
    let t = xml_escape(title);
    let cid = xml_escape(channel_id);
    let p = xml_escape(plot.unwrap_or("YouTube Channel"));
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
    let t = xml_escape(title);
    let vid = xml_escape(video_id);
    let dt = published_at.unwrap_or_else(Utc::now);
    let aired = dt.format("%Y-%m-%d");
    let year = dt.year();
    let mmdd = format!("{:02}{:02}", dt.month(), dt.day());
    let p = xml_escape(plot.unwrap_or(""));
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<episodedetails>\n  <title>{t}</title>\n  <season>{year}</season>\n  <episode>{mmdd}</episode>\n  <aired>{aired}</aired>\n  <plot>{p}</plot>\n  <uniqueid type=\"youtube\" default=\"true\">{vid}</uniqueid>\n</episodedetails>\n"
    )
}

fn xml_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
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
    })
}

async fn run_bounded_yt_dlp_json(bin: &str, args: &[&str], timeout_secs: u64) -> Result<Vec<u8>> {
    const MAX_JSON_BYTES: usize = 2 * 1024 * 1024;
    let mut child = Command::new(bin)
        .args(args)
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
        let mut chunk = [0u8; 8192];
        while let Ok(n) = stdout.read(&mut chunk).await {
            if n == 0 {
                break;
            }
            let remaining = MAX_JSON_BYTES.saturating_sub(buf.len());
            if remaining == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n.min(remaining)]);
        }
        buf
    });
    let err_task = tokio::spawn(async move {
        use tokio::io::AsyncReadExt;
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        while let Ok(n) = stderr.read(&mut chunk).await {
            if n == 0 || buf.len() >= 16 * 1024 {
                break;
            }
            buf.extend_from_slice(&chunk[..n.min(16 * 1024 - buf.len())]);
        }
        String::from_utf8_lossy(&buf).trim().to_string()
    });

    let status = tokio::select! {
        res = child.wait() => {
            res.map_err(|e| MonarrError::Network(format!("yt-dlp wait failed: {e}")))?
        }
        _ = tokio::time::sleep(Duration::from_secs(timeout_secs.max(5))) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            out_task.abort();
            err_task.abort();
            return Err(MonarrError::Network(format!(
                "yt-dlp metadata command timed out after {timeout_secs}s"
            )));
        }
    };
    let out_bytes = out_task.await.unwrap_or_default();
    let err_str = err_task.await.unwrap_or_default();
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

fn build_postprocess_job_row(
    catalog_item_id: &str,
    media_file_id: Option<&str>,
    kind: PostProcessJobKind,
    detail_json: Value,
) -> PostprocessJobRow {
    let now = Utc::now();
    PostprocessJobRow {
        id: Uuid::new_v4().to_string(),
        module_id: "media_feeds".to_string(),
        catalog_item_id: catalog_item_id.to_string(),
        media_file_id: media_file_id.map(str::to_string),
        job_kind: kind.as_str().to_string(),
        status: "queued".to_string(),
        inode_lock_checked: true,
        dry_run: false,
        detail_json,
        created_at: now,
        updated_at: now,
    }
}

async fn move_sidecar_subtitles(staging_dir: &Path, dest_video_path: &Path) -> Result<usize> {
    let Some(dest_dir) = dest_video_path.parent() else {
        return Ok(0);
    };
    let Some(dest_stem) = dest_video_path.file_stem().and_then(|s| s.to_str()) else {
        return Ok(0);
    };
    let mut rd = tokio::fs::read_dir(staging_dir)
        .await
        .map_err(|e| MonarrError::Storage(e.to_string()))?;
    let mut moved = 0usize;
    while let Some(entry) = rd
        .next_entry()
        .await
        .map_err(|e| MonarrError::Storage(e.to_string()))?
    {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
            continue;
        };
        let ext_low = ext.to_ascii_lowercase();
        if ext_low != "vtt" && ext_low != "srt" {
            continue;
        }
        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
        let lang = stem
            .rsplit('.')
            .next()
            .filter(|l| {
                (2..=5).contains(&l.len())
                    && l.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
            })
            .unwrap_or("en")
            .to_ascii_lowercase();
        let iso2 = lang.split('-').next().unwrap_or(&lang);
        let dst = dest_dir.join(format!("{dest_stem}.{iso2}.{ext_low}"));
        if move_file_safe(&path, &dst).await.is_ok() {
            moved += 1;
        }
    }
    Ok(moved)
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

async fn move_file_safe(src: &Path, dst: &Path) -> Result<()> {
    match tokio::fs::rename(src, dst).await {
        Ok(()) => Ok(()),
        Err(_) => {
            tokio::fs::copy(src, dst)
                .await
                .map_err(|e| MonarrError::Storage(format!("failed copying file: {e}")))?;
            let _ = tokio::fs::remove_file(src).await;
            Ok(())
        }
    }
}

pub async fn remove_file_if_within_root(root: &Path, target: &Path) -> Result<bool> {
    let Ok(canon_root) = tokio::fs::canonicalize(root).await else {
        return Ok(false);
    };
    let Ok(canon_target) = tokio::fs::canonicalize(target).await else {
        return Ok(false);
    };
    if !canon_target.starts_with(&canon_root) {
        return Err(MonarrError::Policy(
            "refusing to delete file outside configured feeds output_root".into(),
        ));
    }
    let ident = StorageEngine::inspect_file(&canon_target)?;
    let verdict = compute_safety_verdict(ident.nlink, false);
    if !verdict.safe_to_delete_file {
        return Err(MonarrError::Policy(format!(
            "refusing to unlink hardlinked media file (nlink={}): {}",
            ident.nlink,
            verdict.reasons.join("; ")
        )));
    }
    tokio::fs::remove_file(&canon_target)
        .await
        .map_err(|e| MonarrError::Storage(e.to_string()))?;

    let nfo = canon_target.with_extension("nfo");
    if nfo.starts_with(&canon_root) && nfo.exists() {
        let _ = tokio::fs::remove_file(nfo).await;
    }
    if let (Some(parent), Some(stem)) = (
        canon_target.parent(),
        canon_target.file_stem().and_then(|s| s.to_str()),
    ) {
        let thumb = parent.join(format!("{stem}-thumb.jpg"));
        if thumb.starts_with(&canon_root) && thumb.exists() {
            let _ = tokio::fs::remove_file(thumb).await;
        }
        if let Ok(mut rd) = tokio::fs::read_dir(parent).await {
            while let Ok(Some(entry)) = rd.next_entry().await {
                let p = entry.path();
                if !p.starts_with(&canon_root) || !p.is_file() {
                    continue;
                }
                let fname = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
                if fname.starts_with(stem) && (fname.ends_with(".vtt") || fname.ends_with(".srt")) {
                    let _ = tokio::fs::remove_file(&p).await;
                }
            }
        }
    }
    Ok(true)
}

#[cfg(unix)]
fn stat_dev_ino(path: &Path) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path)
        .map(|m| (m.dev(), m.ino()))
        .unwrap_or((0, 0))
}

#[cfg(not(unix))]
fn stat_dev_ino(_path: &Path) -> (u64, u64) {
    (0, 0)
}

fn is_valid_channel_id(s: &str) -> bool {
    s.starts_with("UC")
        && s.len() == 24
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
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

pub fn derive_video_id_from_url(raw: &str) -> (String, String) {
    if let Ok(parsed) = url::Url::parse(raw) {
        let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
        if host.contains("youtube.com") || host == "youtu.be" {
            if host == "youtu.be" {
                if let Some(seg) = parsed.path_segments().and_then(|mut s| s.next()) {
                    if !seg.is_empty() {
                        return (seg.to_string(), "youtube".to_string());
                    }
                }
            }
            for (k, v) in parsed.query_pairs() {
                if k == "v" && !v.is_empty() {
                    return (v.into_owned(), "youtube".to_string());
                }
            }
            if let Some(mut segs) = parsed.path_segments() {
                if let Some(first) = segs.next() {
                    if matches!(first, "shorts" | "live" | "embed") {
                        if let Some(vid) = segs.next() {
                            if !vid.is_empty() {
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
                    spec.container = v.clone();
                }
                if let Some(ref v) = p.custom_format_selector {
                    if !v.trim().is_empty() {
                        spec.custom_format_selector = Some(v.clone());
                    }
                }
                if let Some(v) = p.embed_subtitles {
                    spec.embed_subtitles = v;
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
                    spec.container = v.clone();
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
                name: "Kids TV 720p H.264 MP4 (Direct Play)".into(),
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

    fn normalize_lexical(path: &Path) -> PathBuf {
        let mut out = PathBuf::new();
        for comp in path.components() {
            match comp {
                Component::CurDir => {}
                Component::ParentDir => {
                    out.pop();
                }
                other => out.push(other.as_os_str()),
            }
        }
        out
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
        let norm_target = std::fs::canonicalize(root).unwrap_or_else(|_| normalize_lexical(root));
        for base in &allowed {
            let norm_base = std::fs::canonicalize(base).unwrap_or_else(|_| normalize_lexical(base));
            if norm_target == norm_base || norm_target.starts_with(&norm_base) {
                return Ok(root.to_path_buf());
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
        let t = xml_escape(title);
        let cid = xml_escape(channel_id);
        let p = xml_escape(plot.unwrap_or("YouTube Channel"));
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
        let t = xml_escape(title);
        let vid = xml_escape(video_id);
        let dt = published_at.unwrap_or_else(Utc::now);
        let aired = dt.format("%Y-%m-%d");
        let p = xml_escape(plot.unwrap_or(""));
        let thumb_tag = thumb_filename
            .map(|f| format!("  <thumb>{}</thumb>\n", xml_escape(f)))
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
        let re = Regex::new(r"^[A-Za-z0-9\[\]<>=+\-_/.,*^$!() \t]+$").expect("valid format regex");
        if !re.is_match(trimmed) {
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
        const ALLOWED_FLAGS: &[&str] = &[
            "--no-check-certificate",
            "--geo-bypass",
            "--force-ipv4",
            "--force-ipv6",
            "--ignore-errors",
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
            "--embed-metadata",
            "--add-metadata",
            "--sponsorblock-api",
        ];
        for arg in args {
            let trimmed = arg.trim();
            if trimmed.is_empty()
                || trimmed.contains('\0')
                || trimmed.chars().any(|c| c.is_control())
            {
                return Err(MonarrError::Policy("invalid extra yt-dlp argument".into()));
            }
            if trimmed.starts_with('-') {
                let flag_name = trimmed.split('=').next().unwrap_or(trimmed);
                if FORBIDDEN_PREFIXES.contains(&flag_name) {
                    return Err(MonarrError::Policy(format!(
                        "forbidden yt-dlp flag '{flag_name}'"
                    )));
                }
                if !ALLOWED_FLAGS.contains(&flag_name) {
                    return Err(MonarrError::Policy(format!(
                        "extra yt-dlp flag '{flag_name}' is not in allowlist"
                    )));
                }
            }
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
        validate_http_url(url)?;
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
            args.push("after_move:MONARR_META|%(title,id,duration,vcodec,acodec,width,height,fps,tbr,asr,audio_channels,language,upload_date,description)j".to_string());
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
            args.push(extra.clone());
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

    /// `(quality, vcodec, audio, container, custom_format)` parsed from a yt-dlp format string.
    type YtdlFormatParts = (
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    );

    fn parse_ytdl_format_string(fmt: &str) -> YtdlFormatParts {
        let lower = fmt.to_ascii_lowercase();
        let quality = if lower.contains("bestaudio") && !lower.contains("bestvideo") {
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
        let vcodec = if lower.contains("avc1") || lower.contains("h264") {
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
        let audio = if lower.contains("ext=m4a") || lower.contains("m4a") {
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
        let container = if lower.contains("ext=mp4") || lower.contains("mp4") {
            Some("mp4".into())
        } else if lower.contains("webm") {
            Some("webm".into())
        } else {
            None
        };
        let custom = if quality.is_some() && (vcodec.is_some() || container.is_some()) {
            None
        } else {
            Some(fmt.to_string())
        };
        (quality, vcodec, audio, container, custom)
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
            for (k, v) in presets_map {
                let Some(pname) = k.as_str() else {
                    continue;
                };
                let pid = slugify_preset_id(pname);
                preset_name_to_id.insert(pname.to_ascii_lowercase(), pid.clone());

                let mut input = YouTubePresetInput {
                    id: pid,
                    name: pname.to_string(),
                    ..Default::default()
                };

                // Parent preset inheritance (`preset: "Parent"` or `preset: ["A", "B"]`)
                if let Some(pfield) = v.get("preset") {
                    let parent_name = pfield.as_str().map(str::to_string).or_else(|| {
                        pfield
                            .as_sequence()
                            .and_then(|s| s.last())
                            .and_then(|x| x.as_str())
                            .map(str::to_string)
                    });
                    if let Some(pn) = parent_name {
                        let low = pn.trim().to_ascii_lowercase();
                        if low.contains("kids") || low.contains("720") {
                            input.parent_preset_id = Some("preset-kids-tv-720p-h264".into());
                        } else if low.contains("plex") && low.contains("date") {
                            input.parent_preset_id = Some("preset-plex-tv-date".into());
                        } else if low.contains("audio") || low.contains("podcast") {
                            input.parent_preset_id = Some("preset-audio-podcast".into());
                        } else if let Some(existing_pid) = preset_name_to_id.get(&low) {
                            input.parent_preset_id = Some(existing_pid.clone());
                        } else {
                            input.parent_preset_id = Some(slugify_preset_id(&pn));
                        }
                    }
                }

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
                        let (q, vc, af, ct, cust) = parse_ytdl_format_string(fmt_s);
                        input.quality = q;
                        input.video_codec = vc;
                        input.audio_format = af;
                        input.container = ct;
                        input.custom_format_selector = cust;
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

                bundle.presets.push(input);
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
                    let (q, vc, af, ct, cust) = parse_ytdl_format_string(fmt_s);
                    input.quality = q;
                    input.video_codec = vc;
                    input.audio_format = af;
                    input.container = ct;
                    input.custom_format_selector = cust;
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
                        })
                        .and_then(|x| x.as_str())
                        .map(str::to_string)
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

    pub fn scan_existing_library_for_uids(root: &Path, max_entries: usize) -> Result<DiskSeedScan> {
        let mut scan = DiskSeedScan::default();
        if !root.exists() {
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
                if path.is_dir() {
                    stack.push(path);
                    continue;
                }
                if !path.is_file() {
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
                    let file_size_bytes = entry.metadata().map(|m| m.len()).unwrap_or(0);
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
        let Ok(rd) = std::fs::read_dir(archive_dir) else {
            return uids;
        };
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with(".ytdl-sub-") && name.ends_with("-download-archive.json") {
                if let Ok(raw) = std::fs::read_to_string(entry.path()) {
                    if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                        if let Some(obj) = val.as_object() {
                            for (k, _) in obj {
                                let uid = k.rsplit_once(' ').map(|(_, u)| u).unwrap_or(k.as_str());
                                if uid.len() == 11 {
                                    uids.push(uid.to_string());
                                }
                            }
                        } else if let Some(arr) = val.as_array() {
                            for item in arr {
                                if let Some(s) = item.as_str() {
                                    let uid = s.rsplit_once(' ').map(|(_, u)| u).unwrap_or(s);
                                    if uid.len() == 11 {
                                        uids.push(uid.to_string());
                                    }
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
        let mut warnings = bundle.warnings.clone();

        for p in &bundle.presets {
            if let Some(ref root) = p.output_root {
                if let Err(e) = validate_output_root(cfg, Path::new(root), &[]) {
                    warnings.push(format!("preset '{}': {e}", p.name));
                }
            }
        }

        let disk_scan = if let Some(ref root) = req.scan_existing_root {
            validate_output_root(cfg, root, &[])?;
            scan_existing_library_for_uids(root, 50_000)?
        } else {
            DiskSeedScan::default()
        };

        let archive_uids = req
            .archive_dir
            .as_deref()
            .map(parse_ytdl_sub_archive_dir)
            .unwrap_or_default();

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
        let err = remove_file_if_within_root(root, &file_b).await.unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)));
        assert!(file_b.exists());

        // Unlinked file (nlink=1) is safely removed along with NFO
        let nfo_a = file_a.with_extension("nfo");
        std::fs::write(&nfo_a, "<episodedetails/>").unwrap();
        assert!(remove_file_if_within_root(root, &file_a).await.unwrap());
        assert!(!file_a.exists());
        assert!(!nfo_a.exists());

        // Retention max_videos_keep = 1 prunes older unlinked episode while keeping newest
        let db = Database::open_in_memory().unwrap();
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
        assert!(bundle.channels.iter().all(|c| c.output_root.as_deref()
            == Some("/data/Library/kids/tv")
            && c.channel_id.starts_with("UC")));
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

        let mut with_sponsorblock = base_spec;
        with_sponsorblock.sponsorblock_mode = "remove".into();
        assert!(!should_prefer_native_youtube_download(
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            &with_sponsorblock,
            true,
        ));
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
}
