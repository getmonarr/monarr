use crate::domains::feeds::{FeedsDomain, YouTubeAtomEntry};
use crate::sanitize_path_segment;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use chrono::{DateTime, Datelike, Duration as ChronoDuration, Utc};
use monarr_core::config::{FeedsDomainConfig, YouTubeOAuthConfig};
use monarr_core::{
    mask_secret_hint, CatalogItem, EventBus, MediaKind, MonarrError, MonarrEvent, Result,
    SecretString, SecretVault,
};
use monarr_db::youtube::{
    NewYouTubeVideoInput, OAuthSubscriptionInput, YouTubeChannelPatch, YouTubeChannelRow,
    YouTubeOAuthAccountRow, YouTubeStatsRow, YouTubeVideoRow,
};
use monarr_db::{Database, MediaFileEntry};
use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
use rand::RngCore;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio::process::Command;
use tokio::sync::{Notify, RwLock, Semaphore};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};
use uuid::Uuid;

const YOUTUBE_READONLY_SCOPE: &str = "https://www.googleapis.com/auth/youtube.readonly";
const GOOGLE_DEVICE_CODE_URL: &str = "https://oauth2.googleapis.com/device/code";
const GOOGLE_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const GOOGLE_AUTH_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const YOUTUBE_CHANNELS_API: &str = "https://www.googleapis.com/youtube/v3/channels";
const YOUTUBE_SUBSCRIPTIONS_API: &str = "https://www.googleapis.com/youtube/v3/subscriptions";
const KV_OAUTH_CFG_KEY: &str = "youtube.oauth.config";
const VAULT_OAUTH_SECRET_KEY: &str = "youtube.oauth.client_secret";
const MAX_ATOM_BODY_BYTES: usize = 2 * 1024 * 1024;
const MAX_HTML_BODY_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone)]
struct PendingWebOAuth {
    code_verifier: String,
    redirect_uri: String,
    created_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
struct BinaryProbeCache {
    checked_at: DateTime<Utc>,
    yt_dlp: BinaryStatus,
    ffmpeg: BinaryStatus,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BinaryStatus {
    pub available: bool,
    pub version: Option<String>,
    pub bin: String,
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
    default_download_enabled: Option<bool>,
    #[serde(default)]
    auto_poll_enabled: Option<bool>,
}

#[derive(Debug, Clone)]
struct ResolvedOAuthCreds {
    client_id: String,
    client_secret: String,
    redirect_uri: Option<String>,
    default_download_enabled: bool,
    auto_poll_enabled: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct OAuthConfigSaveReq {
    pub client_id: String,
    pub client_secret: Option<String>,
    pub redirect_uri: Option<String>,
    pub default_download_enabled: Option<bool>,
    pub auto_poll_enabled: Option<bool>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct AddChannelReq {
    pub input: String,
    pub download_enabled: Option<bool>,
    pub backfill_limit: Option<usize>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GrabVideoReq {
    pub video_id: Option<String>,
    pub url: Option<String>,
    pub title: Option<String>,
    pub quality: Option<String>,
    pub channel_id: Option<String>,
}

#[derive(Clone)]
pub struct YouTubeEngine {
    cfg: Arc<RwLock<FeedsDomainConfig>>,
    db: Database,
    events: EventBus,
    vault: SecretVault,
    http: reqwest::Client,
    dl_sem: Arc<Semaphore>,
    queue_notify: Arc<Notify>,
    pending_web_oauth: Arc<Mutex<HashMap<String, PendingWebOAuth>>>,
    binary_cache: Arc<Mutex<Option<BinaryProbeCache>>>,
    active_downloads: Arc<Mutex<HashSet<String>>>,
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
        let permits = cfg.max_concurrent_downloads.clamp(1, 4);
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
            queue_notify: Arc::new(Notify::new()),
            pending_web_oauth: Arc::new(Mutex::new(HashMap::new())),
            binary_cache: Arc::new(Mutex::new(None)),
            active_downloads: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    /// Background coordinator loop run by `FeedsMediaModule`.
    pub async fn run_loop(&self, cancel: CancellationToken) -> Result<()> {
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
                        "default_download_enabled": k.default_download_enabled,
                        "auto_poll_enabled": k.auto_poll_enabled,
                    });
                    let _ = self.db.set_kv(KV_OAUTH_CFG_KEY, &scrubbed_kv).await;
                }
            }
        }

        let client_id = if !cfg.client_id.trim().is_empty() {
            cfg.client_id.trim().to_string()
        } else {
            kv_id.or(env_id).unwrap_or_default()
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
            default_download_enabled,
            auto_poll_enabled,
        }
    }

    pub async fn save_oauth_config(&self, req: OAuthConfigSaveReq) -> Result<Value> {
        let client_id = req.client_id.trim().to_string();
        if client_id.is_empty() {
            return Err(MonarrError::Config(
                "oauth client_id cannot be empty".into(),
            ));
        }
        let existing = self.resolve_oauth_creds().await;
        let client_secret = match req.client_secret.as_deref().map(str::trim) {
            Some(s) if !s.is_empty() && s != "[REDACTED]" => s.to_string(),
            _ => existing.client_secret,
        };
        let redirect_uri = req
            .redirect_uri
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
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

        Ok(json!({
            "saved": true,
            "client_id": client_id,
            "client_secret_configured": !client_secret.is_empty(),
            "redirect_uri": redirect_uri,
            "default_download_enabled": default_download_enabled,
            "auto_poll_enabled": auto_poll_enabled,
        }))
    }

    pub async fn status(&self) -> Result<Value> {
        let creds = self.resolve_oauth_creds().await;
        let accounts = self.db.list_youtube_oauth_accounts_redacted().await?;
        let stats: YouTubeStatsRow = self.db.youtube_stats().await?;
        let (yt_dlp, ffmpeg) = self.probe_binaries().await;
        let cfg = self.cfg.read().await.clone();
        let active_count = self.active_downloads.lock().map(|g| g.len()).unwrap_or(0);

        let cookies_configured = match cfg.cookies_file.as_ref() {
            Some(p) => tokio::fs::try_exists(p).await.unwrap_or(false),
            None => false,
        };

        Ok(json!({
            "binaries": {
                "yt_dlp": yt_dlp,
                "ffmpeg": ffmpeg,
            },
            "oauth": {
                "client_id": if creds.client_id.is_empty() { Value::Null } else { json!(creds.client_id) },
                "client_id_configured": !creds.client_id.is_empty(),
                "client_secret_configured": !creds.client_secret.is_empty(),
                "redirect_uri": creds.redirect_uri,
                "default_download_enabled": creds.default_download_enabled,
                "auto_poll_enabled": creds.auto_poll_enabled,
                "scope": YOUTUBE_READONLY_SCOPE,
                "accounts": accounts,
            },
            "config": {
                "root_path": cfg.root_path,
                "default_quality": cfg.default_quality,
                "container_format": cfg.container_format,
                "sponsorblock_mode": cfg.sponsorblock_mode,
                "skip_shorts_default": cfg.skip_shorts_default,
                "min_duration_secs_default": cfg.min_duration_secs_default,
                "max_concurrent_downloads": cfg.max_concurrent_downloads,
                "cookies_configured": cookies_configured,
            },
            "stats": stats,
            "active_downloads": active_count,
        }))
    }

    pub async fn probe_binaries(&self) -> (BinaryStatus, BinaryStatus) {
        if let Ok(guard) = self.binary_cache.lock() {
            if let Some(ref cached) = *guard {
                if Utc::now().signed_duration_since(cached.checked_at) < ChronoDuration::seconds(60)
                {
                    return (cached.yt_dlp.clone(), cached.ffmpeg.clone());
                }
            }
        }
        let (yt_bin, ff_bin) = {
            let c = self.cfg.read().await;
            (c.yt_dlp_bin.clone(), c.ffmpeg_bin.clone())
        };
        let yt_dlp = probe_one_binary(&yt_bin, "--version").await;
        let ffmpeg = probe_one_binary(&ff_bin, "-version").await;
        if let Ok(mut guard) = self.binary_cache.lock() {
            *guard = Some(BinaryProbeCache {
                checked_at: Utc::now(),
                yt_dlp: yt_dlp.clone(),
                ffmpeg: ffmpeg.clone(),
            });
        }
        (yt_dlp, ffmpeg)
    }

    // ---- OAuth 2.0 Device Flow & Web PKCE Flow ----

    pub async fn start_device_auth(&self) -> Result<Value> {
        let creds = self.resolve_oauth_creds().await;
        if creds.client_id.is_empty() {
            return Err(MonarrError::Config(
                "YouTube OAuth client_id is not configured yet".into(),
            ));
        }

        let resp = self
            .http
            .post(GOOGLE_DEVICE_CODE_URL)
            .form(&[
                ("client_id", creds.client_id.as_str()),
                ("scope", YOUTUBE_READONLY_SCOPE),
            ])
            .send()
            .await
            .map_err(|e| {
                MonarrError::Network(format!("google_oauth: device code request failed: {e}"))
            })?;

        let status = resp.status();
        let body: Value = resp.json().await.map_err(|e| {
            MonarrError::Network(format!("google_oauth: invalid device code JSON: {e}"))
        })?;
        if !status.is_success() {
            let msg = body
                .get("error_description")
                .or_else(|| body.get("error"))
                .and_then(Value::as_str)
                .unwrap_or("device code rejected by Google");
            return Err(MonarrError::Network(format!("google_oauth: {msg}")));
        }
        Ok(body)
    }

    pub async fn poll_device_auth(&self, device_code: &str) -> Result<Value> {
        let device_code = device_code.trim();
        if device_code.is_empty() {
            return Err(MonarrError::Config("device_code is required".into()));
        }
        let creds = self.resolve_oauth_creds().await;
        if creds.client_id.is_empty() {
            return Err(MonarrError::Config(
                "YouTube OAuth client_id is not configured".into(),
            ));
        }

        let mut form: Vec<(&str, &str)> = vec![
            ("client_id", creds.client_id.as_str()),
            ("device_code", device_code),
            ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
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
                MonarrError::Network(format!("google_oauth: device token poll failed: {e}"))
            })?;
        let status = resp.status();
        let body: Value = resp
            .json()
            .await
            .map_err(|e| MonarrError::Network(format!("google_oauth: invalid token JSON: {e}")))?;

        if !status.is_success() {
            let err_code = body
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("unknown_error");
            return match err_code {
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
                    "error": "Authorization was denied by the user.",
                })),
                _ => {
                    let desc = body
                        .get("error_description")
                        .and_then(Value::as_str)
                        .unwrap_or(err_code);
                    Err(MonarrError::Network(format!("google_oauth: {desc}")))
                }
            };
        }

        let acct = self.persist_token_response(&body, None).await?;
        Ok(json!({
            "status": "connected",
            "account": redact_account(&acct),
        }))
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
            let msg = body
                .get("error_description")
                .or_else(|| body.get("error"))
                .and_then(Value::as_str)
                .unwrap_or("OAuth code exchange rejected");
            return Err(MonarrError::Network(format!("google_oauth: {msg}")));
        }

        let acct = self.persist_token_response(&body, None).await?;
        Ok(json!({
            "status": "connected",
            "account": redact_account(&acct),
        }))
    }

    async fn persist_token_response(
        &self,
        token_json: &Value,
        existing_id: Option<&str>,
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
        let scope = token_json
            .get("scope")
            .and_then(Value::as_str)
            .unwrap_or(YOUTUBE_READONLY_SCOPE)
            .to_string();
        let expires_at = Some(Utc::now() + ChronoDuration::seconds(expires_in.max(60)));

        let profile = self
            .fetch_mine_channel_profile(&access_token)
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
    ) -> Result<Option<MineChannelProfile>> {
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
        if creds.client_id.is_empty() {
            return Err(MonarrError::Config(
                "YouTube OAuth client_id is not configured".into(),
            ));
        }

        let mut form: Vec<(&str, &str)> = vec![
            ("client_id", creds.client_id.as_str()),
            ("refresh_token", acct.refresh_token.as_str()),
            ("grant_type", "refresh_token"),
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
                MonarrError::Network(format!("google_oauth: token refresh failed: {e}"))
            })?;
        let status = resp.status();
        let body: Value = resp.json().await.map_err(|e| {
            MonarrError::Network(format!("google_oauth: invalid refresh JSON: {e}"))
        })?;

        if !status.is_success() {
            let err_code = body
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("refresh_failed");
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
        let acct = self
            .db
            .get_primary_youtube_oauth_account()
            .await?
            .ok_or_else(|| {
                MonarrError::Config("no connected YouTube OAuth account; sign in first".into())
            })?;
        let access_token = self.get_valid_access_token(&acct).await?;
        let creds = self.resolve_oauth_creds().await;

        let mut subs = Vec::new();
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
                MonarrError::Network(format!("youtube_api: invalid subscriptions.list JSON: {e}"))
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
                        subs.push(parsed);
                    }
                }
            }

            match body.get("nextPageToken").and_then(Value::as_str) {
                Some(tok) if !tok.is_empty() => page_token = Some(tok.to_string()),
                _ => break,
            }
        }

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
        let channel = self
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

        let feed_url = format!("https://www.youtube.com/feeds/videos.xml?channel_id={channel_id}");
        let mut entries = match self.fetch_atom_entries(&feed_url).await {
            Ok(list) => list,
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
            if let Ok(extra) = self
                .fetch_backfill_entries(&channel.channel_id, capped)
                .await
            {
                let mut seen: HashSet<String> =
                    entries.iter().map(|e| e.video_id.clone()).collect();
                for item in extra {
                    if seen.insert(item.video_id.clone()) {
                        entries.push(item);
                    }
                }
            }
        }

        let ignore_cutoff = backfill_limit.is_some();
        let mut discovered_new = 0usize;
        let mut queued = 0usize;
        let mut skipped = 0usize;
        let mut latest_pub: Option<DateTime<Utc>> = channel.last_video_published_at;

        for entry in &entries {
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
            "entries_seen": entries.len(),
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

    async fn fetch_backfill_entries(
        &self,
        channel_id: &str,
        limit: usize,
    ) -> Result<Vec<YouTubeAtomEntry>> {
        let cfg = self.cfg.read().await.clone();
        let url = format!("https://www.youtube.com/channel/{channel_id}/videos");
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
        args.push(url.as_str());

        let out = Command::new(&cfg.yt_dlp_bin)
            .args(&args)
            .output()
            .await
            .map_err(|e| {
                MonarrError::Network(format!("yt-dlp: failed launching yt-dlp for backfill: {e}"))
            })?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            return Err(MonarrError::Network(format!(
                "yt-dlp: backfill failed: {}",
                err.trim()
            )));
        }
        let json_val: Value = serde_json::from_slice(&out.stdout)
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
            })
            .await?;

        self.queue_notify.notify_one();
        let row = self.db.get_youtube_video(&video_id).await?;
        Ok(json!({ "queued": true, "video": row }))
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
                    let _ = remove_file_if_within_root(&cfg.root_path, Path::new(path_str)).await;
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

        let root_path = channel
            .as_ref()
            .and_then(|c| c.root_path_override.as_deref())
            .map(PathBuf::from)
            .unwrap_or_else(|| cfg.root_path.clone());
        let staging_dir = root_path
            .join(".staging")
            .join(sanitize_path_segment(&video.video_id));
        tokio::fs::create_dir_all(&staging_dir)
            .await
            .map_err(|e| MonarrError::Storage(format!("failed creating staging dir: {e}")))?;

        let quality = video
            .quality_label
            .as_deref()
            .or_else(|| channel.as_ref().and_then(|c| c.quality_override.as_deref()))
            .unwrap_or(cfg.default_quality.as_str())
            .to_string();
        let container = channel
            .as_ref()
            .and_then(|c| c.container_override.as_deref())
            .unwrap_or(cfg.container_format.as_str())
            .to_string();

        let min_dur = channel
            .as_ref()
            .and_then(|c| c.min_duration_secs)
            .or(cfg.min_duration_secs_default);
        let max_dur = channel.as_ref().and_then(|c| c.max_duration_secs);
        let output_tpl = staging_dir
            .join("%(id)s.%(ext)s")
            .to_string_lossy()
            .to_string();

        let args = build_yt_dlp_args(
            &cfg,
            &quality,
            &container,
            min_dur,
            max_dur,
            &output_tpl,
            &video.webpage_url,
        )?;

        let out = Command::new(&cfg.yt_dlp_bin)
            .args(&args)
            .output()
            .await
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::NotFound {
                    MonarrError::Config(format!(
                        "yt-dlp binary '{}' not found in PATH; install yt-dlp or configure [arr.feeds].yt_dlp_bin",
                        cfg.yt_dlp_bin
                    ))
                } else {
                    MonarrError::Network(format!("yt-dlp: failed spawning yt-dlp: {e}"))
                }
            })?;

        if !out.status.success() {
            let _ = tokio::fs::remove_dir_all(&staging_dir).await;
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let combined = if stderr.is_empty() { stdout } else { stderr };
            return Err(MonarrError::Network(format!(
                "yt-dlp: {}",
                truncate_str(&combined, 500)
            )));
        }

        let printed_meta = parse_yt_dlp_print_json(&out.stdout);
        let produced_file = find_staged_media_file(&staging_dir).await?;
        let Some(src_file) = produced_file else {
            let _ = tokio::fs::remove_dir_all(&staging_dir).await;
            self.db
                .mark_youtube_video_skipped(&video.video_id, "filtered_by_yt_dlp")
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
        let ext = src_file
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or(&container)
            .to_string();

        let dest_path = plan_plex_output_path(
            &root_path,
            channel.as_ref().map(|c| c.title.as_str()),
            &resolved_title,
            &video.video_id,
            video.published_at,
            &ext,
        );
        if let Some(parent) = dest_path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| MonarrError::Storage(format!("failed creating target dir: {e}")))?;
        }
        move_file_safe(&src_file, &dest_path).await?;

        // Clean staging dir best-effort
        let _ = tokio::fs::remove_dir_all(&staging_dir).await;

        let file_size = tokio::fs::metadata(&dest_path)
            .await
            .map(|m| m.len())
            .unwrap_or(0);

        if cfg.write_nfo {
            if let Some(ref ch) = channel {
                let ch_dir = root_path.join(sanitize_path_segment(&ch.title));
                let tvshow_nfo = ch_dir.join("tvshow.nfo");
                if !tvshow_nfo.exists() {
                    let xml =
                        render_tvshow_nfo(&ch.title, &ch.channel_id, ch.description.as_deref());
                    let _ = tokio::fs::write(&tvshow_nfo, xml).await;
                }
            }
            let ep_nfo = dest_path.with_extension("nfo");
            let xml = render_episode_nfo(
                &resolved_title,
                &video.video_id,
                video.published_at,
                resolved_desc.as_deref(),
            );
            let _ = tokio::fs::write(&ep_nfo, xml).await;
        }

        // Upsert CatalogItem + MediaFile so Monarr's built-in MediaServer indexes it automatically
        let catalog_item_id = self
            .ensure_catalog_item_for_download(&root_path, channel.as_ref(), video)
            .await?;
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
                quality_label: quality.clone(),
                score: 100,
                source_info_hash: None,
                imported_at: Utc::now(),
            })
            .await?;

        self.db
            .mark_youtube_video_downloaded(
                &video.video_id,
                Some(&resolved_title),
                resolved_duration,
                Some(&media_file_id),
                &dest_path.to_string_lossy(),
                file_size,
                &quality,
            )
            .await?;

        self.events.publish(MonarrEvent::FileImported {
            catalog_item_id,
            kind: MediaKind::ChannelFeed,
            source_path: src_file,
            dest_path,
            hardlinked: false,
            media_file_id: Some(media_file_id),
            is_upgrade: false,
            quality_label: Some(quality),
            release_group: None,
            custom_format_score: None,
            season: None,
            episode: None,
            at: Utc::now(),
        });

        Ok(DownloadOutcome::Downloaded)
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
                        "handle": ch.handle,
                        "channel_url": ch.channel_url,
                        "thumbnail_url": ch.thumbnail_url,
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
            let ret_days = ch.retention_days.unwrap_or(cfg.retention_days);
            let max_keep = ch.max_videos_keep;
            if ret_days == 0 && max_keep.is_none() {
                continue;
            }
            let videos = self
                .db
                .list_downloaded_youtube_videos_for_channel(&ch.channel_id)
                .await?;
            let root = ch
                .root_path_override
                .as_deref()
                .map(PathBuf::from)
                .unwrap_or_else(|| cfg.root_path.clone());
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
                        let _ = remove_file_if_within_root(&root, Path::new(fp)).await;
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
        if is_valid_channel_id(trimmed) {
            return Ok(ResolvedChannel {
                channel_id: trimmed.to_string(),
                title: trimmed.to_string(),
                handle: None,
                channel_url: format!("https://www.youtube.com/channel/{trimmed}"),
                thumbnail_url: None,
            });
        }

        if let Some(cid) = extract_channel_id_from_url(trimmed) {
            return Ok(ResolvedChannel {
                channel_id: cid.clone(),
                title: cid.clone(),
                handle: None,
                channel_url: format!("https://www.youtube.com/channel/{cid}"),
                thumbnail_url: None,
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

        // 3. Fallback: yt-dlp --flat-playlist --playlist-items 1 -J
        let cfg = self.cfg.read().await.clone();
        let out = Command::new(&cfg.yt_dlp_bin)
            .args([
                "--flat-playlist",
                "--playlist-items",
                "1",
                "--no-warnings",
                "-J",
                "--",
                &normalized_url,
            ])
            .output()
            .await
            .map_err(|e| {
                MonarrError::Network(format!("yt-dlp: unable to resolve channel '{raw}': {e}"))
            })?;
        if out.status.success() {
            if let Ok(v) = serde_json::from_slice::<Value>(&out.stdout) {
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
                    });
                }
            }
        }

        Err(MonarrError::NotFound(format!(
            "could not resolve YouTube channel ID from '{raw}'; paste the channel URL or UC... channel ID"
        )))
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
            .query(&[("part", "snippet"), ("forHandle", handle)])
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
        Ok(Some(ResolvedChannel {
            channel_id: cid.to_string(),
            title,
            handle: Some(handle.to_string()),
            channel_url: format!("https://www.youtube.com/channel/{cid}"),
            thumbnail_url: extract_best_thumbnail(snippet),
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
}

struct PrintedYtDlpMeta {
    title: Option<String>,
    duration_secs: Option<u32>,
    description: Option<String>,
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
            }
        }
        _ => BinaryStatus {
            available: false,
            version: None,
            bin: bin.to_string(),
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

fn parse_yt_dlp_print_json(stdout: &[u8]) -> Option<PrintedYtDlpMeta> {
    let text = String::from_utf8_lossy(stdout);
    for line in text.lines().rev() {
        let trimmed = line.trim();
        if !trimmed.starts_with('{') {
            continue;
        }
        if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
            return Some(PrintedYtDlpMeta {
                title: v.get("title").and_then(Value::as_str).map(str::to_string),
                duration_secs: v
                    .get("duration")
                    .and_then(Value::as_f64)
                    .map(|d| d.max(0.0).round() as u32),
                description: v
                    .get("description")
                    .and_then(Value::as_str)
                    .map(str::to_string),
            });
        }
    }
    None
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

async fn remove_file_if_within_root(root: &Path, target: &Path) -> Result<bool> {
    let Ok(canon_root) = tokio::fs::canonicalize(root).await else {
        return Ok(false);
    };
    let Ok(canon_target) = tokio::fs::canonicalize(target).await else {
        return Ok(false);
    };
    if !canon_target.starts_with(&canon_root) {
        return Err(MonarrError::Policy(
            "refusing to delete file outside configured feeds root_path".into(),
        ));
    }
    tokio::fs::remove_file(&canon_target)
        .await
        .map_err(|e| MonarrError::Storage(e.to_string()))?;
    let nfo = canon_target.with_extension("nfo");
    if nfo.starts_with(&canon_root) && nfo.exists() {
        let _ = tokio::fs::remove_file(nfo).await;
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
    Some(ResolvedChannel {
        channel_url: format!("https://www.youtube.com/channel/{cid}"),
        channel_id: cid,
        title,
        handle,
        thumbnail_url: None,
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
            })
            .await
            .unwrap();
        assert_eq!(saved["client_secret_configured"], true);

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
}
