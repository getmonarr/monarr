use crate::ArrEcosystemRegistry;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use monarr_core::config::NotificationsModuleConfig;
use monarr_core::secret::redact_json_secrets;
use monarr_core::{
    mask_secret_hint, redact_embedded_urls, redact_url_secrets, ArrArchetype, ArrModuleMeta,
    EventBus, LifecycleCoordinator, Module, ModuleId, MonarrError, MonarrEvent,
    NotificationChannelRecord, NotificationDeliveryRecord, NotificationPayload,
    NotificationSeverity, Result, SecretString, SecretVault, UiSurfaceSpec,
};
use monarr_db::rusqlite::{params, OptionalExtension};
use monarr_db::Database;
use monarr_kernel::{
    read_bounded_bytes, send_with_ssrf_redirects_with_policy, validate_http_url_with_policy,
    CircuitBreaker, HttpClientPool, IpScopePolicy, LruCache, TokenBucket,
};
use ring::hmac;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
use tokio::sync::{mpsc, Mutex, Semaphore};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};
use url::Url;
use uuid::Uuid;

const MAX_DEDUP_KEYS: usize = 512;
const MAX_CHANNEL_GUARDS: usize = 64;
const OUTBOUND_QUEUE_CAP: usize = 256;
const MAX_CONCURRENT_DELIVERIES: usize = 4;
const MAX_PAYLOAD_OVERRIDE_BYTES: usize = 64 * 1024;
const MAX_DELIVERY_HISTORY_ROWS: usize = 500;
const MAX_RETRY_AFTER_SECS: u64 = 60;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NotificationField {
    pub name: String,
    pub value: String,
    #[serde(default)]
    pub inline: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutboundNotification {
    pub event_kind: String,
    #[serde(default)]
    pub severity: NotificationSeverity,
    pub title: String,
    pub message: String,
    #[serde(default)]
    pub fields: Vec<NotificationField>,
    #[serde(default)]
    pub channel_ids: Option<Vec<String>>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub dedup_key: Option<String>,
    #[serde(default)]
    pub poster_url: Option<String>,
    #[serde(default)]
    pub target_url: Option<String>,
    #[serde(default)]
    pub mentions: Vec<String>,
    #[serde(default)]
    pub payload_override: Option<Value>,
    #[serde(skip)]
    pub source_event: Option<MonarrEvent>,
}

impl OutboundNotification {
    pub fn simple(
        event_kind: impl Into<String>,
        title: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            event_kind: event_kind.into(),
            severity: NotificationSeverity::Info,
            title: title.into(),
            message: message.into(),
            fields: Vec::new(),
            channel_ids: None,
            tags: Vec::new(),
            dedup_key: None,
            poster_url: None,
            target_url: None,
            mentions: Vec::new(),
            payload_override: None,
            source_event: None,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct UpsertNotificationChannelInput {
    pub id: Option<String>,
    pub name: String,
    pub kind: String,
    pub target: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub events: Vec<String>,
    #[serde(default)]
    pub secret: Option<SecretString>,
    #[serde(default = "default_json_obj")]
    pub config_json: Value,
    #[serde(default = "default_rate_limit_rpm")]
    pub rate_limit_rpm: u32,
    #[serde(default)]
    pub min_severity: NotificationSeverity,
    #[serde(default)]
    pub include_tags: Vec<String>,
}

fn default_true() -> bool {
    true
}
fn default_json_obj() -> Value {
    json!({})
}
fn default_rate_limit_rpm() -> u32 {
    30
}

#[derive(Debug, Clone)]
pub struct EmailNotificationRequest {
    pub event_kind: String,
    pub severity: NotificationSeverity,
    pub title: String,
    pub message: String,
    pub fields: Vec<NotificationField>,
    pub poster_url: Option<String>,
    pub target_url: Option<String>,
    pub recipient_override: Option<String>,
    pub event: Option<MonarrEvent>,
}

#[async_trait]
pub trait EmailDeliveryAdapter: Send + Sync {
    async fn send_notification(
        &self,
        req: &EmailNotificationRequest,
    ) -> std::result::Result<(), String>;

    /// When true, `NotificationsEngine` auto-dispatches EventBus alerts to the configured
    /// email transport whenever no explicit DB or config email channel overrides it.
    async fn auto_email_enabled(&self) -> bool {
        false
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DispatcherStats {
    pub enqueued: u64,
    pub dropped_queue_full: u64,
    pub sent: u64,
    pub failed: u64,
    pub retried: u64,
    pub deduped: u64,
    pub rate_limited: u64,
    pub circuit_open: u64,
}

#[derive(Default)]
struct AtomicDispatcherStats {
    enqueued: AtomicU64,
    dropped_queue_full: AtomicU64,
    sent: AtomicU64,
    failed: AtomicU64,
    retried: AtomicU64,
    deduped: AtomicU64,
    rate_limited: AtomicU64,
    circuit_open: AtomicU64,
}

impl AtomicDispatcherStats {
    fn snapshot(&self) -> DispatcherStats {
        DispatcherStats {
            enqueued: self.enqueued.load(Ordering::Relaxed),
            dropped_queue_full: self.dropped_queue_full.load(Ordering::Relaxed),
            sent: self.sent.load(Ordering::Relaxed),
            failed: self.failed.load(Ordering::Relaxed),
            retried: self.retried.load(Ordering::Relaxed),
            deduped: self.deduped.load(Ordering::Relaxed),
            rate_limited: self.rate_limited.load(Ordering::Relaxed),
            circuit_open: self.circuit_open.load(Ordering::Relaxed),
        }
    }
}

#[derive(Clone)]
struct ResolvedChannel {
    id: String,
    name: String,
    kind: String,
    target: String,
    secret: Option<SecretString>,
    config_json: Value,
    rate_limit_rpm: u32,
    allow_local: bool,
    from_db: bool,
}

enum SendOutcome {
    Success {
        status_code: Option<u16>,
    },
    RetryableError {
        status_code: Option<u16>,
        retry_after: Option<Duration>,
        detail: String,
    },
    PermanentError {
        status_code: Option<u16>,
        detail: String,
    },
}

/// Unified multi-provider outbound notification & webhook dispatcher (Notifiarr / *arr Connect).
/// Provides bounded non-blocking queueing, LRU dedup (`512` keys), per-channel rate limiting and
/// circuit breakers (`64` max), Vault secret storage, SSRF-safe `.no_proxy()` HTTP clients,
/// persistent `notification_deliveries` retry/audit log, and 10 provider dispatchers.
#[derive(Clone)]
pub struct NotificationsEngine {
    cfg: NotificationsModuleConfig,
    db: Database,
    events: EventBus,
    vault: SecretVault,
    email_adapter: Option<Arc<dyn EmailDeliveryAdapter>>,
    dedup: Arc<StdMutex<LruCache<String, DateTime<Utc>>>>,
    channel_guards: Arc<StdMutex<HashMap<String, (TokenBucket, CircuitBreaker)>>>,
    queue_tx: mpsc::Sender<OutboundNotification>,
    queue_rx: Arc<Mutex<Option<mpsc::Receiver<OutboundNotification>>>>,
    stats: Arc<AtomicDispatcherStats>,
    retry_base_delay: Duration,
}

impl NotificationsEngine {
    pub fn new(cfg: NotificationsModuleConfig, db: Database, events: EventBus) -> Self {
        let (queue_tx, queue_rx) = mpsc::channel(OUTBOUND_QUEUE_CAP);
        Self {
            cfg,
            db,
            events,
            vault: SecretVault::ephemeral(),
            email_adapter: None,
            dedup: Arc::new(StdMutex::new(LruCache::new(MAX_DEDUP_KEYS))),
            channel_guards: Arc::new(StdMutex::new(HashMap::new())),
            queue_tx,
            queue_rx: Arc::new(Mutex::new(Some(queue_rx))),
            stats: Arc::new(AtomicDispatcherStats::default()),
            retry_base_delay: Duration::from_secs(2),
        }
    }

    pub fn with_vault(mut self, vault: SecretVault) -> Self {
        self.vault = vault;
        self
    }

    pub fn with_email_adapter(mut self, adapter: Arc<dyn EmailDeliveryAdapter>) -> Self {
        self.email_adapter = Some(adapter);
        self
    }

    pub fn with_retry_base_delay(mut self, delay: Duration) -> Self {
        self.retry_base_delay = delay;
        self
    }

    pub fn stats(&self) -> DispatcherStats {
        self.stats.snapshot()
    }

    /// Non-blocking enqueue onto the bounded `mpsc(256)` worker queue.
    pub fn enqueue_structured(&self, notif: OutboundNotification) -> bool {
        match self.queue_tx.try_send(notif) {
            Ok(()) => {
                self.stats.enqueued.fetch_add(1, Ordering::Relaxed);
                true
            }
            Err(_) => {
                self.stats
                    .dropped_queue_full
                    .fetch_add(1, Ordering::Relaxed);
                warn!(
                    "outbound notification queue full (cap={OUTBOUND_QUEUE_CAP}); dropping event"
                );
                false
            }
        }
    }

    pub async fn history(&self) -> Result<Vec<NotificationPayload>> {
        let stored = self.db.get_kv("notifiarr_history").await?;
        Ok(stored
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default())
    }

    /// Legacy simple dispatch entry point (preserved for existing API & tests).
    pub async fn dispatch(
        &self,
        channel: &str,
        event_kind: &str,
        title: &str,
        message: &str,
        dry_run: Option<bool>,
    ) -> Result<Option<NotificationPayload>> {
        let effective_dry = dry_run.unwrap_or(self.cfg.dry_run);
        let now = Utc::now();
        let dedup_key = format!("{channel}:{event_kind}:{title}");
        if self.is_deduped(&dedup_key, now) {
            self.stats.deduped.fetch_add(1, Ordering::Relaxed);
            return Ok(None);
        }

        let mut notif = OutboundNotification::simple(event_kind, title, message);
        notif.dedup_key = Some(dedup_key);
        if !channel.trim().is_empty() && !channel.eq_ignore_ascii_case("default") {
            notif.channel_ids = Some(vec![channel.to_string()]);
        }

        let (delivered, delivery_error) = if effective_dry {
            let _ = self
                .record_delivery(
                    None,
                    if channel.is_empty() {
                        "default"
                    } else {
                        channel
                    },
                    "dry_run",
                    event_kind,
                    NotificationSeverity::Info,
                    title,
                    message,
                    "dry_run",
                    0,
                    None,
                    None,
                    now,
                    None,
                )
                .await;
            (None, None)
        } else {
            let records = self.deliver_to_matching_channels(&notif, false).await?;
            if records.is_empty() {
                (
                    Some(false),
                    Some(format!(
                        "no enabled notification channels matched '{channel}'"
                    )),
                )
            } else {
                let successes = records.iter().filter(|r| r.status == "sent").count();
                let errs: Vec<String> = records
                    .iter()
                    .filter(|r| r.status != "sent")
                    .map(|r| {
                        format!(
                            "{}: {}",
                            r.channel_name,
                            r.error_detail.as_deref().unwrap_or(&r.status)
                        )
                    })
                    .collect();
                let ok = successes > 0 && errs.is_empty();
                let err_opt = if errs.is_empty() {
                    None
                } else {
                    Some(errs.join("; "))
                };
                (Some(ok), err_opt)
            }
        };

        let payload = NotificationPayload {
            channel: channel.to_string(),
            event_kind: event_kind.to_string(),
            title: title.to_string(),
            message: message.to_string(),
            dry_run: effective_dry,
            created_at: now,
            delivered,
            delivery_error,
        };

        let mut hist = self.history().await.unwrap_or_default();
        hist.insert(0, payload.clone());
        hist.truncate(100);
        if let Ok(v) = serde_json::to_value(&hist) {
            let _ = self.db.set_kv("notifiarr_history", &v).await;
        }

        self.events.publish(MonarrEvent::NotificationDispatched {
            channel: channel.to_string(),
            event_kind: event_kind.to_string(),
            dry_run: effective_dry,
            at: now,
        });

        Ok(Some(payload))
    }

    /// Structured outbound dispatch across all matching DB and config channels.
    pub async fn dispatch_structured(
        &self,
        notif: OutboundNotification,
        dry_run: Option<bool>,
    ) -> Result<Vec<NotificationDeliveryRecord>> {
        let effective_dry = dry_run.unwrap_or(self.cfg.dry_run);
        let now = Utc::now();
        let dedup_key = notif
            .dedup_key
            .clone()
            .unwrap_or_else(|| format!("{}:{}:{}", notif.event_kind, notif.title, notif.message));
        if self.is_deduped(&dedup_key, now) {
            self.stats.deduped.fetch_add(1, Ordering::Relaxed);
            return Ok(Vec::new());
        }

        let records = self
            .deliver_to_matching_channels(&notif, effective_dry)
            .await?;
        for rec in &records {
            self.events.publish(MonarrEvent::NotificationDispatched {
                channel: rec.channel_name.clone(),
                event_kind: rec.event_kind.clone(),
                dry_run: effective_dry,
                at: now,
            });
        }
        Ok(records)
    }

    // ---- DB Notification Channel CRUD & SecretVault Sealing ----

    pub async fn upsert_db_channel(
        &self,
        input: UpsertNotificationChannelInput,
    ) -> Result<NotificationChannelRecord> {
        let name = input.name.trim();
        if name.is_empty() {
            return Err(MonarrError::Parse("channel name cannot be empty".into()));
        }
        let kind = input.kind.trim().to_ascii_lowercase();
        if kind.is_empty() {
            return Err(MonarrError::Parse("channel kind cannot be empty".into()));
        }
        let id = input
            .id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| Uuid::new_v4().to_string());

        let existing = self.get_db_channel(&id).await?;
        let now = Utc::now();
        let created_at = existing.as_ref().map(|c| c.created_at).unwrap_or(now);

        let secret_key = format!("notif.{id}.secret");
        let mut vault_secret_key = existing.as_ref().and_then(|c| c.vault_secret_key.clone());

        // If target URL contains an embedded secret/passkey/token, or caller passed explicit secret,
        // seal secret material into SecretVault and store masked URL/hint in `notification_channels.target`.
        let mut stored_target = input.target.trim().to_string();
        if let Some(ref raw_sec) = input.secret {
            let trimmed_sec = raw_sec.expose_secret().trim();
            if !trimmed_sec.is_empty() && trimmed_sec != "[REDACTED]" {
                let (ct, nonce) = self.vault.seal(&secret_key, trimmed_sec)?;
                let hint = mask_secret_hint(trimmed_sec);
                self.db
                    .upsert_vault_secret(
                        &secret_key,
                        &ct,
                        &nonce,
                        &format!("Notification secret ({name})"),
                        &hint,
                    )
                    .await?;
                vault_secret_key = Some(secret_key.clone());
            }
        } else if (kind == "discord" || kind == "slack" || kind == "webhook")
            && (stored_target.starts_with("http://") || stored_target.starts_with("https://"))
            && stored_target.contains("/webhooks/")
        {
            // Seal full webhook URL in Vault so webhook token never sits in plaintext SQLite!
            let (ct, nonce) = self.vault.seal(&secret_key, &stored_target)?;
            let hint = mask_secret_hint(&stored_target);
            self.db
                .upsert_vault_secret(
                    &secret_key,
                    &ct,
                    &nonce,
                    &format!("Notification webhook ({name})"),
                    &hint,
                )
                .await?;
            vault_secret_key = Some(secret_key.clone());
            stored_target = redact_url_secrets(&stored_target);
        }

        if stored_target.starts_with("http://") || stored_target.starts_with("https://") {
            let redacted = redact_url_secrets(&stored_target);
            if redacted != stored_target && vault_secret_key.is_some() {
                stored_target = redacted;
            }
        }

        let rec = NotificationChannelRecord {
            id: id.clone(),
            name: name.to_string(),
            kind,
            target: stored_target,
            enabled: input.enabled,
            events: input.events,
            vault_secret_key,
            config_json: input.config_json,
            rate_limit_rpm: input.rate_limit_rpm.max(1),
            min_severity: input.min_severity,
            include_tags: input.include_tags,
            last_success_at: existing.as_ref().and_then(|c| c.last_success_at),
            last_error: existing.as_ref().and_then(|c| c.last_error.clone()),
            consecutive_failures: existing
                .as_ref()
                .map(|c| c.consecutive_failures)
                .unwrap_or(0),
            created_at,
            updated_at: now,
        };

        let r = rec.clone();
        self.db
            .with_conn(move |conn| {
                let events_s =
                    serde_json::to_string(&r.events).unwrap_or_else(|_| "[]".to_string());
                let cfg_s =
                    serde_json::to_string(&r.config_json).unwrap_or_else(|_| "{}".to_string());
                let tags_s =
                    serde_json::to_string(&r.include_tags).unwrap_or_else(|_| "[]".to_string());
                conn.execute(
                    "INSERT INTO notification_channels (
                        id, name, kind, target, enabled, events_json, updated_at,
                        vault_secret_key, config_json, rate_limit_rpm, min_severity,
                        include_tags_json, last_success_at, last_error, consecutive_failures, created_at
                     ) VALUES (
                        ?1, ?2, ?3, ?4, ?5, ?6, ?7,
                        ?8, ?9, ?10, ?11,
                        ?12, ?13, ?14, ?15, ?16
                     )
                     ON CONFLICT(id) DO UPDATE SET
                        name = excluded.name,
                        kind = excluded.kind,
                        target = excluded.target,
                        enabled = excluded.enabled,
                        events_json = excluded.events_json,
                        updated_at = excluded.updated_at,
                        vault_secret_key = excluded.vault_secret_key,
                        config_json = excluded.config_json,
                        rate_limit_rpm = excluded.rate_limit_rpm,
                        min_severity = excluded.min_severity,
                        include_tags_json = excluded.include_tags_json",
                    params![
                        r.id,
                        r.name,
                        r.kind,
                        r.target,
                        i64::from(r.enabled),
                        events_s,
                        r.updated_at.to_rfc3339(),
                        r.vault_secret_key,
                        cfg_s,
                        i64::from(r.rate_limit_rpm),
                        r.min_severity.as_str(),
                        tags_s,
                        r.last_success_at.map(|d| d.to_rfc3339()),
                        r.last_error,
                        i64::from(r.consecutive_failures),
                        r.created_at.to_rfc3339(),
                    ],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await?;

        Ok(rec)
    }

    pub async fn get_db_channel(&self, id: &str) -> Result<Option<NotificationChannelRecord>> {
        let cid = id.to_string();
        self.db
            .with_conn(move |conn| {
                conn.query_row(
                    &format!("{CHANNEL_SELECT_SQL} WHERE id = ?1"),
                    params![cid],
                    map_channel_row,
                )
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
    }

    pub async fn list_db_channels(&self) -> Result<Vec<NotificationChannelRecord>> {
        self.db
            .with_conn(|conn| {
                let mut stmt = conn
                    .prepare(&format!("{CHANNEL_SELECT_SQL} ORDER BY name ASC"))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map([], map_channel_row)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut out = Vec::new();
                for r in rows {
                    out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                }
                Ok(out)
            })
            .await
    }

    pub async fn delete_db_channel(&self, id: &str) -> Result<bool> {
        if let Some(ch) = self.get_db_channel(id).await? {
            if let Some(ref vk) = ch.vault_secret_key {
                let _ = self.db.delete_vault_secret(vk).await;
            }
        }
        let cid = id.to_string();
        self.db
            .with_conn(move |conn| {
                let n = conn
                    .execute(
                        "DELETE FROM notification_channels WHERE id = ?1",
                        params![cid],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(n > 0)
            })
            .await
    }

    pub async fn test_db_channel(&self, id: &str) -> Result<NotificationDeliveryRecord> {
        let ch = self.get_db_channel(id).await?.ok_or_else(|| {
            MonarrError::NotFound(format!("notification channel '{id}' not found"))
        })?;
        let resolved = self.resolve_db_channel(&ch).await;
        let notif = OutboundNotification {
            event_kind: "test_notification".into(),
            severity: NotificationSeverity::Info,
            title: "Monarr Test Notification".into(),
            message: format!("Live test delivery to channel '{}'", ch.name),
            fields: vec![
                NotificationField {
                    name: "Channel".into(),
                    value: ch.name.clone(),
                    inline: true,
                },
                NotificationField {
                    name: "Provider".into(),
                    value: ch.kind.clone(),
                    inline: true,
                },
            ],
            channel_ids: Some(vec![ch.id.clone()]),
            tags: Vec::new(),
            dedup_key: Some(format!("test:{}:{}", ch.id, Uuid::new_v4())),
            poster_url: None,
            target_url: None,
            mentions: Vec::new(),
            payload_override: None,
            source_event: None,
        };
        Ok(self.deliver_one_channel(&resolved, &notif, false).await)
    }

    pub async fn list_deliveries(
        &self,
        channel_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<NotificationDeliveryRecord>> {
        let cid = channel_id.map(ToOwned::to_owned);
        let lim = i64::try_from(limit.clamp(1, 500)).unwrap_or(100);
        self.db
            .with_conn(move |conn| {
                let mut out = Vec::new();
                if let Some(ref c) = cid {
                    let mut stmt = conn
                        .prepare(&format!(
                            "{DELIVERY_SELECT_SQL} WHERE channel_id = ?1 ORDER BY created_at DESC LIMIT ?2"
                        ))
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    let rows = stmt
                        .query_map(params![c, lim], map_delivery_row)
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    for r in rows {
                        out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                    }
                } else {
                    let mut stmt = conn
                        .prepare(&format!(
                            "{DELIVERY_SELECT_SQL} ORDER BY created_at DESC LIMIT ?1"
                        ))
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    let rows = stmt
                        .query_map(params![lim], map_delivery_row)
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    for r in rows {
                        out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                    }
                }
                Ok(out)
            })
            .await
    }

    pub async fn prune_deliveries(&self, keep_max: usize) -> Result<usize> {
        let keep = i64::try_from(keep_max.max(1)).unwrap_or(500);
        self.db
            .with_conn(move |conn| {
                let n = conn
                    .execute(
                        "DELETE FROM notification_deliveries
                         WHERE id NOT IN (
                             SELECT id FROM notification_deliveries
                             ORDER BY created_at DESC LIMIT ?1
                         )",
                        params![keep],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(n)
            })
            .await
    }

    // ---- Internal Delivery Pipeline ----

    fn is_deduped(&self, key: &str, now: DateTime<Utc>) -> bool {
        let window = self.cfg.dedup_window_secs;
        if window == 0 {
            return false;
        }
        let mut guard = self.dedup.lock().expect("dedup lock");
        if let Some(prev) = guard.get(&key.to_string()).copied() {
            let elapsed = (now - prev).num_seconds().max(0) as u64;
            if elapsed < window {
                return true;
            }
        }
        guard.insert(key.to_string(), now);
        false
    }

    async fn resolve_matching_channels(
        &self,
        notif: &OutboundNotification,
    ) -> Result<Vec<ResolvedChannel>> {
        let mut resolved = Vec::new();
        let db_channels = self.list_db_channels().await.unwrap_or_default();
        for ch in db_channels {
            if !ch.enabled {
                continue;
            }
            if !channel_matches_filter(
                &ch.id,
                &ch.name,
                &ch.kind,
                &ch.events,
                ch.min_severity,
                &ch.include_tags,
                notif,
            ) {
                continue;
            }
            resolved.push(self.resolve_db_channel(&ch).await);
        }

        // Also include static config channels (`monarr.toml`) if not shadowed by a DB channel name.
        for cfg_ch in &self.cfg.channels {
            if !cfg_ch.enabled {
                continue;
            }
            if resolved
                .iter()
                .any(|r| r.name.eq_ignore_ascii_case(&cfg_ch.name))
            {
                continue;
            }
            if !channel_matches_filter(
                &cfg_ch.name,
                &cfg_ch.name,
                &cfg_ch.kind,
                &[],
                NotificationSeverity::Debug,
                &[],
                notif,
            ) {
                continue;
            }
            resolved.push(ResolvedChannel {
                id: format!("cfg:{}", cfg_ch.name),
                name: cfg_ch.name.clone(),
                kind: cfg_ch.kind.trim().to_ascii_lowercase(),
                target: cfg_ch.target.clone(),
                secret: cfg_ch.webhook_secret.clone(),
                config_json: json!({}),
                rate_limit_rpm: 30,
                allow_local: cfg_ch.allow_local || self.cfg.allow_private_targets,
                from_db: false,
            });
        }
        if notif.channel_ids.is_none() && !resolved.iter().any(|r| r.kind == "email") {
            if let Some(ref adapter) = self.email_adapter {
                if adapter.auto_email_enabled().await {
                    resolved.push(ResolvedChannel {
                        id: "cfg:email-default".to_string(),
                        name: "email-default".to_string(),
                        kind: "email".to_string(),
                        target: String::new(),
                        secret: None,
                        config_json: json!({}),
                        rate_limit_rpm: 30,
                        allow_local: false,
                        from_db: false,
                    });
                }
            }
        }
        Ok(resolved)
    }

    async fn resolve_db_channel(&self, ch: &NotificationChannelRecord) -> ResolvedChannel {
        let mut secret: Option<SecretString> = None;
        let mut target = ch.target.clone();
        if let Some(ref vk) = ch.vault_secret_key {
            if let Ok(Some(blob)) = self.db.get_vault_secret_blob(vk).await {
                if let Ok(plain) = self.vault.open(vk, &blob.ciphertext, &blob.nonce) {
                    let s = plain.expose_secret().trim().to_string();
                    if (ch.kind == "discord" || ch.kind == "slack" || ch.kind == "webhook")
                        && (s.starts_with("http://") || s.starts_with("https://"))
                        && target.contains("REDACTED")
                    {
                        target = s;
                    } else {
                        secret = Some(plain);
                    }
                }
            }
        }
        let allow_local = self.cfg.allow_private_targets
            || ch
                .config_json
                .get("allow_local")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
        ResolvedChannel {
            id: ch.id.clone(),
            name: ch.name.clone(),
            kind: ch.kind.trim().to_ascii_lowercase(),
            target,
            secret,
            config_json: ch.config_json.clone(),
            rate_limit_rpm: ch.rate_limit_rpm.max(1),
            allow_local,
            from_db: true,
        }
    }

    async fn deliver_to_matching_channels(
        &self,
        notif: &OutboundNotification,
        dry_run: bool,
    ) -> Result<Vec<NotificationDeliveryRecord>> {
        let channels = self.resolve_matching_channels(notif).await?;
        let mut out = Vec::with_capacity(channels.len());
        for ch in channels {
            out.push(self.deliver_one_channel(&ch, notif, dry_run).await);
        }
        Ok(out)
    }

    async fn deliver_one_channel(
        &self,
        ch: &ResolvedChannel,
        notif: &OutboundNotification,
        dry_run: bool,
    ) -> NotificationDeliveryRecord {
        let now = Utc::now();
        let db_channel_id = ch.from_db.then_some(ch.id.as_str());

        if dry_run {
            return self
                .record_delivery(
                    db_channel_id,
                    &ch.name,
                    &ch.kind,
                    &notif.event_kind,
                    notif.severity,
                    &notif.title,
                    &notif.message,
                    "dry_run",
                    0,
                    None,
                    None,
                    now,
                    None,
                )
                .await;
        }

        // Rate limit & Circuit Breaker check.
        let (bucket, breaker) = self.guard_for_channel(&ch.id, ch.rate_limit_rpm);
        if let Err(until) = breaker.check_ready() {
            self.stats.circuit_open.fetch_add(1, Ordering::Relaxed);
            return self
                .record_delivery(
                    db_channel_id,
                    &ch.name,
                    &ch.kind,
                    &notif.event_kind,
                    notif.severity,
                    &notif.title,
                    &notif.message,
                    "failed",
                    0,
                    None,
                    Some(&format!(
                        "circuit breaker open until {}",
                        until.to_rfc3339()
                    )),
                    now,
                    None,
                )
                .await;
        }
        if bucket.try_acquire().is_err() {
            self.stats.rate_limited.fetch_add(1, Ordering::Relaxed);
            return self
                .record_delivery(
                    db_channel_id,
                    &ch.name,
                    &ch.kind,
                    &notif.event_kind,
                    notif.severity,
                    &notif.title,
                    &notif.message,
                    "rate_limited",
                    0,
                    None,
                    Some("per-channel rate limit exceeded"),
                    now,
                    None,
                )
                .await;
        }

        let max_attempts = u32::from(self.cfg.max_retries.max(1));
        let mut delivery = self
            .record_delivery(
                db_channel_id,
                &ch.name,
                &ch.kind,
                &notif.event_kind,
                notif.severity,
                &notif.title,
                &notif.message,
                "retrying",
                0,
                None,
                None,
                now,
                None,
            )
            .await;

        let mut last_http_status: Option<u16> = None;
        let mut last_err: Option<String> = None;

        for attempt in 1..=max_attempts {
            delivery.attempts = attempt;
            match self.send_single_attempt(ch, notif, &delivery.id).await {
                SendOutcome::Success { status_code } => {
                    breaker.record_success();
                    self.stats.sent.fetch_add(1, Ordering::Relaxed);
                    let done_at = Utc::now();
                    delivery.status = "sent".to_string();
                    delivery.http_status = status_code;
                    delivery.error_detail = None;
                    delivery.delivered_at = Some(done_at);
                    self.update_delivery_row(&delivery).await;
                    if ch.from_db {
                        self.update_channel_health(&ch.id, true, None, done_at)
                            .await;
                    }
                    return delivery;
                }
                SendOutcome::PermanentError {
                    status_code,
                    detail,
                } => {
                    let clean = redact_embedded_urls(&detail);
                    breaker.record_failure(&clean);
                    self.stats.failed.fetch_add(1, Ordering::Relaxed);
                    delivery.status = "failed".to_string();
                    delivery.http_status = status_code;
                    delivery.error_detail = Some(clean.clone());
                    self.update_delivery_row(&delivery).await;
                    if ch.from_db {
                        self.update_channel_health(&ch.id, false, Some(&clean), Utc::now())
                            .await;
                    }
                    return delivery;
                }
                SendOutcome::RetryableError {
                    status_code,
                    retry_after,
                    detail,
                } => {
                    last_http_status = status_code;
                    let clean = redact_embedded_urls(&detail);
                    last_err = Some(clean.clone());
                    delivery.http_status = status_code;
                    delivery.error_detail = Some(clean);
                    if attempt < max_attempts {
                        self.stats.retried.fetch_add(1, Ordering::Relaxed);
                        delivery.status = "retrying".to_string();
                        self.update_delivery_row(&delivery).await;
                        let shift = (attempt - 1).min(4);
                        let exp_backoff = self.retry_base_delay.saturating_mul(1u32 << (shift * 2));
                        let capped_exp = exp_backoff.min(Duration::from_secs(30));
                        let sleep_dur = retry_after
                            .map(|d| d.min(Duration::from_secs(MAX_RETRY_AFTER_SECS)))
                            .unwrap_or(capped_exp);
                        tokio::time::sleep(sleep_dur).await;
                    }
                }
            }
        }

        let clean_err = last_err.unwrap_or_else(|| "delivery failed after retries".to_string());
        breaker.record_failure(&clean_err);
        self.stats.failed.fetch_add(1, Ordering::Relaxed);
        delivery.status = "failed".to_string();
        delivery.http_status = last_http_status;
        delivery.error_detail = Some(clean_err.clone());
        self.update_delivery_row(&delivery).await;
        if ch.from_db {
            self.update_channel_health(&ch.id, false, Some(&clean_err), Utc::now())
                .await;
        }
        delivery
    }

    async fn send_single_attempt(
        &self,
        ch: &ResolvedChannel,
        notif: &OutboundNotification,
        delivery_id: &str,
    ) -> SendOutcome {
        if ch.kind == "email" {
            let Some(ref adapter) = self.email_adapter else {
                return SendOutcome::PermanentError {
                    status_code: None,
                    detail: "email delivery adapter not configured".to_string(),
                };
            };
            let recipient_override = ch
                .config_json
                .get("to")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .or_else(|| {
                    let t = ch.target.trim();
                    if t.contains('@') {
                        Some(t.to_string())
                    } else {
                        None
                    }
                });
            let req = EmailNotificationRequest {
                event_kind: notif.event_kind.clone(),
                severity: notif.severity,
                title: notif.title.clone(),
                message: notif.message.clone(),
                fields: notif.fields.clone(),
                poster_url: notif.poster_url.clone(),
                target_url: notif.target_url.clone(),
                recipient_override,
                event: notif.source_event.clone(),
            };
            return match adapter.send_notification(&req).await {
                Ok(()) => SendOutcome::Success {
                    status_code: Some(250),
                },
                Err(e) => SendOutcome::RetryableError {
                    status_code: None,
                    retry_after: None,
                    detail: e,
                },
            };
        }

        let built = match build_provider_request(ch, notif, delivery_id).await {
            Ok(b) => b,
            Err(e) => {
                return SendOutcome::PermanentError {
                    status_code: None,
                    detail: e,
                };
            }
        };

        let timeout_secs = self.cfg.request_timeout_secs.clamp(2, 60);
        let policy = if ch.allow_local {
            IpScopePolicy::AllowPrivateButBlockMetadata
        } else {
            IpScopePolicy::PublicOnly
        };
        let resp = match send_with_ssrf_redirects_with_policy(
            HttpClientPool::shared(),
            reqwest::Method::POST,
            built.url.as_str(),
            policy,
            false,
            0,
            |req, _same_origin| {
                let mut rb = req
                    .timeout(Duration::from_secs(timeout_secs))
                    .header(reqwest::header::CONTENT_TYPE, built.content_type);
                for (hk, hv) in &built.headers {
                    rb = rb.header(hk, hv);
                }
                rb.body(built.body.clone())
            },
        )
        .await
        {
            Ok(r) => r,
            Err(MonarrError::Policy(detail)) => {
                return SendOutcome::PermanentError {
                    status_code: None,
                    detail,
                };
            }
            Err(e) => {
                let detail = format!("request error: {e}");
                if detail.contains("SSRF blocked") {
                    return SendOutcome::PermanentError {
                        status_code: None,
                        detail,
                    };
                }
                return SendOutcome::RetryableError {
                    status_code: None,
                    retry_after: None,
                    detail,
                };
            }
        };

        let status = resp.status();
        let code = status.as_u16();
        if status.is_success() {
            return SendOutcome::Success {
                status_code: Some(code),
            };
        }

        let retry_after = resp
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<u64>().ok())
            .map(Duration::from_secs);

        let body_bytes = read_bounded_bytes(resp, 64 * 1024)
            .await
            .unwrap_or_default();
        let body_snippet = String::from_utf8_lossy(&body_bytes);
        let trimmed: String = body_snippet.trim().chars().take(180).collect();
        let detail = if trimmed.is_empty() {
            format!("HTTP {code}")
        } else {
            format!("HTTP {code}: {trimmed}")
        };

        if code == 429 || status.is_server_error() {
            SendOutcome::RetryableError {
                status_code: Some(code),
                retry_after,
                detail,
            }
        } else {
            SendOutcome::PermanentError {
                status_code: Some(code),
                detail,
            }
        }
    }

    fn guard_for_channel(
        &self,
        channel_id: &str,
        rate_limit_rpm: u32,
    ) -> (TokenBucket, CircuitBreaker) {
        let mut map = self.channel_guards.lock().expect("channel guards lock");
        if let Some(pair) = map.get(channel_id) {
            return pair.clone();
        }
        if map.len() >= MAX_CHANNEL_GUARDS {
            if let Some(first_key) = map.keys().next().cloned() {
                map.remove(&first_key);
            }
        }
        let bucket = TokenBucket::new(rate_limit_rpm.max(1), (rate_limit_rpm / 4).max(4));
        let breaker = CircuitBreaker::new(5, 300, 3600);
        map.insert(channel_id.to_string(), (bucket.clone(), breaker.clone()));
        (bucket, breaker)
    }

    #[allow(clippy::too_many_arguments)]
    async fn record_delivery(
        &self,
        channel_id: Option<&str>,
        channel_name: &str,
        channel_kind: &str,
        event_kind: &str,
        severity: NotificationSeverity,
        title: &str,
        message: &str,
        status: &str,
        attempts: u32,
        http_status: Option<u16>,
        error_detail: Option<&str>,
        created_at: DateTime<Utc>,
        delivered_at: Option<DateTime<Utc>>,
    ) -> NotificationDeliveryRecord {
        let rec = NotificationDeliveryRecord {
            id: Uuid::new_v4().to_string(),
            channel_id: channel_id.map(ToOwned::to_owned),
            channel_name: channel_name.to_string(),
            channel_kind: channel_kind.to_string(),
            event_kind: event_kind.to_string(),
            severity,
            title: title.to_string(),
            message: message.to_string(),
            status: status.to_string(),
            attempts,
            http_status,
            error_detail: error_detail.map(redact_embedded_urls),
            created_at,
            delivered_at,
        };
        let r = rec.clone();
        let _ = self
            .db
            .with_conn(move |conn| {
                conn.execute(
                    "INSERT INTO notification_deliveries (
                        id, channel_id, channel_name, channel_kind, event_kind, severity,
                        title, message, status, attempts, http_status, error_detail,
                        created_at, delivered_at
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
                    params![
                        r.id,
                        r.channel_id,
                        r.channel_name,
                        r.channel_kind,
                        r.event_kind,
                        r.severity.as_str(),
                        r.title,
                        r.message,
                        r.status,
                        i64::from(r.attempts),
                        r.http_status.map(i64::from),
                        r.error_detail,
                        r.created_at.to_rfc3339(),
                        r.delivered_at.map(|d| d.to_rfc3339()),
                    ],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                // Keep audit ledger bounded to newest 500 rows.
                conn.execute(
                    "DELETE FROM notification_deliveries
                     WHERE id NOT IN (
                         SELECT id FROM notification_deliveries
                         ORDER BY created_at DESC LIMIT ?1
                     )",
                    params![i64::try_from(MAX_DELIVERY_HISTORY_ROWS).unwrap_or(500)],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await;
        rec
    }

    async fn update_delivery_row(&self, rec: &NotificationDeliveryRecord) {
        let r = rec.clone();
        let _ = self
            .db
            .with_conn(move |conn| {
                conn.execute(
                    "UPDATE notification_deliveries
                     SET status = ?2, attempts = ?3, http_status = ?4, error_detail = ?5, delivered_at = ?6
                     WHERE id = ?1",
                    params![
                        r.id,
                        r.status,
                        i64::from(r.attempts),
                        r.http_status.map(i64::from),
                        r.error_detail,
                        r.delivered_at.map(|d| d.to_rfc3339()),
                    ],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await;
    }

    async fn update_channel_health(
        &self,
        channel_id: &str,
        success: bool,
        error_detail: Option<&str>,
        at: DateTime<Utc>,
    ) {
        let cid = channel_id.to_string();
        let err = error_detail.map(redact_embedded_urls);
        let at_s = at.to_rfc3339();
        let _ = self
            .db
            .with_conn(move |conn| {
                if success {
                    conn.execute(
                        "UPDATE notification_channels
                         SET last_success_at = ?2, last_error = NULL, consecutive_failures = 0
                         WHERE id = ?1",
                        params![cid, at_s],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                } else {
                    conn.execute(
                        "UPDATE notification_channels
                         SET last_error = ?2, consecutive_failures = consecutive_failures + 1
                         WHERE id = ?1",
                        params![cid, err],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                }
                Ok(())
            })
            .await;
    }

    /// Map any operational `MonarrEvent` into a rich structured notification.
    pub fn format_structured_event(ev: &MonarrEvent) -> Option<OutboundNotification> {
        let mut notif = match ev {
            MonarrEvent::TransferBound {
                info_hash,
                catalog_item_id,
                indexer_id,
                state,
                ..
            } => OutboundNotification {
                event_kind: "media_grabbed".into(),
                severity: NotificationSeverity::Info,
                title: format!("Release Grabbed ({catalog_item_id})"),
                message: format!("Bound transfer {info_hash} ({state})"),
                fields: vec![
                    NotificationField {
                        name: "Indexer".into(),
                        value: indexer_id.clone().unwrap_or_else(|| "unknown".into()),
                        inline: true,
                    },
                    NotificationField {
                        name: "State".into(),
                        value: state.clone(),
                        inline: true,
                    },
                ],
                ..OutboundNotification::simple("", "", "")
            },
            MonarrEvent::FileImported {
                catalog_item_id,
                kind,
                dest_path,
                hardlinked,
                is_upgrade,
                quality_label,
                release_group,
                season,
                episode,
                ..
            } => {
                let event_kind = if *is_upgrade {
                    "media_upgraded"
                } else {
                    "file_imported"
                };
                let mut fields = vec![
                    NotificationField {
                        name: "Kind".into(),
                        value: kind.as_str().to_string(),
                        inline: true,
                    },
                    NotificationField {
                        name: "Hardlinked".into(),
                        value: hardlinked.to_string(),
                        inline: true,
                    },
                ];
                if let Some(ql) = quality_label {
                    fields.push(NotificationField {
                        name: "Quality".into(),
                        value: ql.clone(),
                        inline: true,
                    });
                }
                if let Some(rg) = release_group {
                    fields.push(NotificationField {
                        name: "Group".into(),
                        value: rg.clone(),
                        inline: true,
                    });
                }
                if let (Some(s), Some(e)) = (season, episode) {
                    fields.push(NotificationField {
                        name: "Episode".into(),
                        value: format!("S{s:02}E{e:02}"),
                        inline: true,
                    });
                }
                OutboundNotification {
                    event_kind: event_kind.into(),
                    severity: NotificationSeverity::Info,
                    title: if *is_upgrade {
                        format!("Upgraded {catalog_item_id}")
                    } else {
                        format!("Imported {catalog_item_id}")
                    },
                    message: format!("{} (hardlinked={hardlinked})", dest_path.display()),
                    fields,
                    ..OutboundNotification::simple("", "", "")
                }
            }
            MonarrEvent::TransferFailed {
                release_title,
                verdict,
                reason,
                should_blocklist,
                ..
            } => OutboundNotification {
                event_kind: "transfer_failed".into(),
                severity: NotificationSeverity::Warning,
                title: format!("Transfer Failed: {release_title}"),
                message: format!("{verdict}: {reason}"),
                fields: vec![NotificationField {
                    name: "Blocklisted".into(),
                    value: should_blocklist.to_string(),
                    inline: true,
                }],
                ..OutboundNotification::simple("", "", "")
            },
            MonarrEvent::ReleaseBlocklisted {
                release_title,
                reason,
                ..
            } => OutboundNotification::simple(
                "release_blocklisted",
                format!("Blocklisted {release_title}"),
                reason.clone(),
            ),
            MonarrEvent::MediaRequested {
                title,
                kind,
                requested_by,
                ..
            } => OutboundNotification {
                event_kind: "media_requested".into(),
                severity: NotificationSeverity::Info,
                title: format!("Requested: {title}"),
                message: format!("{} requested by {requested_by}", kind.as_str()),
                fields: vec![NotificationField {
                    name: "Requested By".into(),
                    value: requested_by.clone(),
                    inline: true,
                }],
                ..OutboundNotification::simple("", "", "")
            },
            MonarrEvent::MediaRequestUpdated {
                title,
                status,
                requested_by,
                actor,
                reason,
                ..
            } => {
                let topic = match status.as_str() {
                    "approved" => "request_approved",
                    "declined" => "request_declined",
                    "available" => "request_available",
                    "partially_available" => "request_partially_available",
                    "failed" => "request_failed",
                    _ => "request_updated",
                };
                let sev = if status == "failed" {
                    NotificationSeverity::Warning
                } else {
                    NotificationSeverity::Info
                };
                let mut msg = format!("Request for {title} ({requested_by}) is now {status}");
                if let Some(r) = reason {
                    msg.push_str(&format!(": {r}"));
                }
                let mut fields = vec![NotificationField {
                    name: "Status".into(),
                    value: status.clone(),
                    inline: true,
                }];
                if let Some(a) = actor {
                    fields.push(NotificationField {
                        name: "Actor".into(),
                        value: a.clone(),
                        inline: true,
                    });
                }
                OutboundNotification {
                    event_kind: topic.into(),
                    severity: sev,
                    title: format!("Request {status}: {title}"),
                    message: msg,
                    fields,
                    ..OutboundNotification::simple("", "", "")
                }
            }
            MonarrEvent::MediaIssueReported {
                title,
                issue_type,
                reported_by,
                message,
                ..
            } => OutboundNotification {
                event_kind: "issue_reported".into(),
                severity: NotificationSeverity::Warning,
                title: format!("Issue Reported ({issue_type}): {title}"),
                message: format!("{reported_by}: {message}"),
                ..OutboundNotification::simple("", "", "")
            },
            MonarrEvent::MediaIssueResolved {
                title,
                resolved_by,
                resolution_note,
                ..
            } => OutboundNotification {
                event_kind: "issue_resolved".into(),
                severity: NotificationSeverity::Info,
                title: format!("Issue Resolved: {title}"),
                message: format!(
                    "Resolved by {resolved_by}{}",
                    resolution_note
                        .as_deref()
                        .map(|n| format!(": {n}"))
                        .unwrap_or_default()
                ),
                ..OutboundNotification::simple("", "", "")
            },
            MonarrEvent::IndexerHealthChanged {
                indexer_id,
                healthy,
                reason,
                ..
            } => OutboundNotification {
                event_kind: "health_warning".into(),
                severity: if *healthy {
                    NotificationSeverity::Info
                } else {
                    NotificationSeverity::Warning
                },
                title: if *healthy {
                    format!("Indexer Recovered: {indexer_id}")
                } else {
                    format!("Indexer Health Warning: {indexer_id}")
                },
                message: reason
                    .clone()
                    .unwrap_or_else(|| format!("healthy={healthy}")),
                ..OutboundNotification::simple("", "", "")
            },
            MonarrEvent::RacerActionExecuted {
                filter_name,
                action_type,
                tracker,
                title,
                status,
                detail,
                ..
            } => OutboundNotification {
                event_kind: if status == "rejected" {
                    "racer_rejected".into()
                } else {
                    "racer_pushed".into()
                },
                severity: NotificationSeverity::Info,
                title: format!("Racer [{tracker}] {action_type}: {title}"),
                message: format!(
                    "Filter '{filter_name}' -> {status}{}",
                    detail
                        .as_deref()
                        .map(|d| format!(" ({d})"))
                        .unwrap_or_default()
                ),
                ..OutboundNotification::simple("", "", "")
            },
            MonarrEvent::IrcConnectionChanged {
                network_name,
                connected,
                reason,
                ..
            } => OutboundNotification {
                event_kind: if *connected {
                    "irc_connected".into()
                } else {
                    "irc_disconnected".into()
                },
                severity: if *connected {
                    NotificationSeverity::Info
                } else {
                    NotificationSeverity::Warning
                },
                title: format!(
                    "IRC {} {}",
                    network_name,
                    if *connected {
                        "Connected"
                    } else {
                        "Disconnected"
                    }
                ),
                message: reason.clone().unwrap_or_default(),
                ..OutboundNotification::simple("", "", "")
            },
            MonarrEvent::IrcMentioned {
                network,
                channel,
                sender,
                message,
                ..
            } => OutboundNotification {
                event_kind: "irc_mentioned".into(),
                severity: NotificationSeverity::Warning,
                title: format!("IRC Mention in {network}/{channel}"),
                message: format!("<{sender}> {message}"),
                ..OutboundNotification::simple("", "", "")
            },
            MonarrEvent::GuardianAction {
                info_hash,
                action,
                dry_run: false,
                reason,
                ..
            } => OutboundNotification {
                event_kind: "guardian_action".into(),
                severity: NotificationSeverity::Info,
                title: format!("Guardian Action: {action}"),
                message: format!("{info_hash}: {reason}"),
                ..OutboundNotification::simple("", "", "")
            },
            MonarrEvent::CatalogItemAdded { kind, title, .. } => OutboundNotification::simple(
                "media_added",
                format!("Added {}: {title}", kind.as_str()),
                format!("Catalog item added: {title}"),
            ),
            MonarrEvent::CatalogItemDeleted {
                kind,
                title,
                deleted_files,
                ..
            } => OutboundNotification::simple(
                "media_deleted",
                format!("Deleted {}: {title}", kind.as_str()),
                format!("Removed from catalog (deleted_files={deleted_files})"),
            ),
            MonarrEvent::PostProcessCompleted {
                module,
                catalog_item_id,
                dry_run: false,
                summary,
                ..
            } => {
                let topic = match module {
                    ModuleId::MediaSubtitles => "subtitle_downloaded",
                    ModuleId::Collections => "collection_synced",
                    ModuleId::Integrity => "integrity_checked",
                    _ => "postprocess_completed",
                };
                OutboundNotification::simple(
                    topic,
                    format!("{module} completed ({catalog_item_id})"),
                    summary.clone(),
                )
            }
            MonarrEvent::SiteErrorCaptured {
                severity,
                source,
                message,
                route_or_tab,
                ..
            } if severity.eq_ignore_ascii_case("error") => OutboundNotification {
                event_kind: "system_error".into(),
                severity: NotificationSeverity::Error,
                title: format!("System Error ({source})"),
                message: format!("[{route_or_tab}] {message}"),
                ..OutboundNotification::simple("", "", "")
            },
            _ => return None,
        };
        notif.source_event = Some(ev.clone());
        Some(notif)
    }
}

struct BuiltHttpRequest {
    url: Url,
    content_type: &'static str,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

async fn build_provider_request(
    ch: &ResolvedChannel,
    notif: &OutboundNotification,
    delivery_id: &str,
) -> std::result::Result<BuiltHttpRequest, String> {
    let secret_opt = ch
        .secret
        .as_ref()
        .map(|s| s.expose_secret().trim().to_string())
        .filter(|s| !s.is_empty());

    let mut headers: Vec<(String, String)> = Vec::new();
    let now = Utc::now();

    let (target_url, content_type, body): (Url, &'static str, Vec<u8>) = match ch.kind.as_str() {
        "discord" => {
            let url = validate_webhook_target(&ch.target, ch.allow_local).await?;
            let color = discord_color_for_notification(notif);
            let mut mentions_all: Vec<String> = ch
                .config_json
                .get("mentions")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::trim))
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            mentions_all.extend(notif.mentions.iter().cloned());
            let content_line = if mentions_all.is_empty() {
                format!("**{}**\n{}", notif.title, notif.message)
            } else {
                format!(
                    "{} **{}**\n{}",
                    mentions_all.join(" "),
                    notif.title,
                    notif.message
                )
            };
            let fields: Vec<Value> = notif
                .fields
                .iter()
                .map(|f| json!({ "name": f.name, "value": f.value, "inline": f.inline }))
                .collect();
            let mut embed = json!({
                "title": notif.title,
                "description": notif.message,
                "color": color,
                "fields": fields,
                "timestamp": now.to_rfc3339(),
                "footer": { "text": format!("Monarr • {}", notif.event_kind) },
            });
            if let Some(ref poster) = notif.poster_url {
                if let Value::Object(ref mut m) = embed {
                    m.insert("thumbnail".into(), json!({ "url": poster }));
                }
            }
            if let Some(ref link) = notif.target_url {
                if let Value::Object(ref mut m) = embed {
                    m.insert("url".into(), json!(link));
                }
            }
            let mut payload = json!({
                "content": content_line,
                "embeds": [embed],
            });
            if let Some(uname) = ch.config_json.get("username").and_then(|v| v.as_str()) {
                payload["username"] = json!(uname);
            }
            if let Some(av) = ch.config_json.get("avatar_url").and_then(|v| v.as_str()) {
                payload["avatar_url"] = json!(av);
            }
            let bytes =
                serde_json::to_vec(&payload).map_err(|e| format!("serialize error: {e}"))?;
            (url, "application/json", bytes)
        }
        "slack" => {
            let url = validate_webhook_target(&ch.target, ch.allow_local).await?;
            let color = slack_color_for_notification(notif);
            let mut section = json!({
                "type": "section",
                "text": {
                    "type": "mrkdwn",
                    "text": format!("*{}*\n{}", notif.title, notif.message)
                }
            });
            if let Some(ref poster) = notif.poster_url {
                section["accessory"] = json!({
                    "type": "image",
                    "image_url": poster,
                    "alt_text": notif.title,
                });
            }
            let mut blocks = vec![
                json!({
                    "type": "header",
                    "text": { "type": "plain_text", "text": notif.title }
                }),
                section,
            ];
            if !notif.fields.is_empty() {
                let slack_fields: Vec<Value> = notif
                    .fields
                    .iter()
                    .take(10)
                    .map(|f| {
                        json!({
                            "type": "mrkdwn",
                            "text": format!("*{}*\n{}", f.name, f.value)
                        })
                    })
                    .collect();
                blocks.push(json!({
                    "type": "section",
                    "fields": slack_fields,
                }));
            }
            blocks.push(json!({
                "type": "context",
                "elements": [{
                    "type": "mrkdwn",
                    "text": format!("Monarr · `{}` · {}", notif.event_kind, now.to_rfc3339())
                }]
            }));
            let payload = json!({
                "text": format!("{}: {}", notif.title, notif.message),
                "blocks": blocks,
                "attachments": [{
                    "color": color,
                    "fallback": format!("{}: {}", notif.title, notif.message),
                }]
            });
            let bytes =
                serde_json::to_vec(&payload).map_err(|e| format!("serialize error: {e}"))?;
            (url, "application/json", bytes)
        }
        "pushover" => {
            let raw_target = if ch.target.trim().is_empty() {
                "https://api.pushover.net/1/messages.json"
            } else {
                ch.target.trim()
            };
            let url = validate_webhook_target(raw_target, ch.allow_local).await?;
            let mut form_pairs: Vec<(String, String)> = Vec::new();
            let mut has_token = false;
            let mut has_user = false;
            for (k, v) in url.query_pairs() {
                if k == "token" && !v.is_empty() {
                    has_token = true;
                }
                if k == "user" && !v.is_empty() {
                    has_user = true;
                }
                form_pairs.push((k.into_owned(), v.into_owned()));
            }
            if !has_user {
                if let Some(u) = ch.config_json.get("user").and_then(|v| v.as_str()) {
                    form_pairs.push(("user".to_string(), u.to_string()));
                }
            }
            if !has_token {
                if let Some(ref sec) = secret_opt {
                    form_pairs.push(("token".to_string(), sec.clone()));
                }
            }
            if let Some(prio) = ch.config_json.get("priority").and_then(|v| v.as_i64()) {
                form_pairs.push(("priority".to_string(), prio.to_string()));
            }
            if let Some(sound) = ch.config_json.get("sound").and_then(|v| v.as_str()) {
                form_pairs.push(("sound".to_string(), sound.to_string()));
            }
            if let Some(ref link) = notif.target_url {
                form_pairs.push(("url".to_string(), link.clone()));
            }
            form_pairs.push(("title".to_string(), notif.title.clone()));
            form_pairs.push(("message".to_string(), notif.message.clone()));
            let encoded = url::form_urlencoded::Serializer::new(String::new())
                .extend_pairs(form_pairs)
                .finish();
            (
                url,
                "application/x-www-form-urlencoded",
                encoded.into_bytes(),
            )
        }
        "gotify" => {
            let trimmed = ch.target.trim().trim_end_matches('/');
            let msg_url = if trimmed.ends_with("/message") {
                trimmed.to_string()
            } else {
                format!("{trimmed}/message")
            };
            let url = validate_webhook_target(&msg_url, ch.allow_local).await?;
            if let Some(ref sec) = secret_opt {
                headers.push(("X-Gotify-Key".to_string(), sec.clone()));
            }
            let priority = ch
                .config_json
                .get("priority")
                .and_then(|v| v.as_i64())
                .unwrap_or(match notif.severity {
                    NotificationSeverity::Error => 8,
                    NotificationSeverity::Warning => 6,
                    _ => 4,
                });
            let payload = json!({
                "title": notif.title,
                "message": notif.message,
                "priority": priority,
                "extras": {
                    "monarr::event_kind": notif.event_kind,
                    "monarr::severity": notif.severity.as_str(),
                }
            });
            let bytes =
                serde_json::to_vec(&payload).map_err(|e| format!("serialize error: {e}"))?;
            (url, "application/json", bytes)
        }
        "ntfy" => {
            let url = validate_webhook_target(&ch.target, ch.allow_local).await?;
            headers.push(("Title".to_string(), notif.title.clone()));
            let prio = match notif.severity {
                NotificationSeverity::Error => "high",
                NotificationSeverity::Warning => "default",
                NotificationSeverity::Info => "default",
                NotificationSeverity::Debug => "low",
            };
            headers.push(("Priority".to_string(), prio.to_string()));
            headers.push(("Tags".to_string(), notif.event_kind.clone()));
            if let Some(ref sec) = secret_opt {
                headers.push(("Authorization".to_string(), format!("Bearer {sec}")));
            }
            let mut text = notif.message.clone();
            if !notif.fields.is_empty() {
                let extra: Vec<String> = notif
                    .fields
                    .iter()
                    .map(|f| format!("{}: {}", f.name, f.value))
                    .collect();
                text.push('\n');
                text.push_str(&extra.join(" | "));
            }
            (url, "text/plain; charset=utf-8", text.into_bytes())
        }
        "telegram" => {
            let chat_id = ch
                .config_json
                .get("chat_id")
                .and_then(|v| v.as_str())
                .map(ToOwned::to_owned)
                .or_else(|| {
                    ch.config_json
                        .get("chat_id")
                        .and_then(|v| v.as_i64())
                        .map(|n| n.to_string())
                })
                .ok_or_else(|| "telegram channel requires config_json.chat_id".to_string())?;
            let raw_url = if ch.target.trim().is_empty() {
                let token = secret_opt
                    .as_deref()
                    .ok_or_else(|| "telegram channel requires bot token secret".to_string())?;
                format!("https://api.telegram.org/bot{token}/sendMessage")
            } else if ch.target.contains("{token}") || ch.target.contains("%7Btoken%7D") {
                let token = secret_opt
                    .as_deref()
                    .ok_or_else(|| "telegram channel requires bot token secret".to_string())?;
                ch.target
                    .replace("{token}", token)
                    .replace("%7Btoken%7D", token)
            } else {
                ch.target.clone()
            };
            let url = validate_webhook_target(&raw_url, ch.allow_local).await?;
            let mut text = format!(
                "<b>{}</b>\n{}",
                escape_html(&notif.title),
                escape_html(&notif.message)
            );
            for f in &notif.fields {
                text.push_str(&format!(
                    "\n<b>{}:</b> {}",
                    escape_html(&f.name),
                    escape_html(&f.value)
                ));
            }
            let payload = json!({
                "chat_id": chat_id,
                "text": text,
                "parse_mode": "HTML",
                "disable_web_page_preview": true,
            });
            let bytes =
                serde_json::to_vec(&payload).map_err(|e| format!("serialize error: {e}"))?;
            (url, "application/json", bytes)
        }
        "notifiarr" => {
            let raw_target = if ch.target.trim().is_empty() {
                "https://notifiarr.com/api/v1/notification/passthrough"
            } else {
                ch.target.trim()
            };
            let url = validate_webhook_target(raw_target, ch.allow_local).await?;
            if let Some(ref sec) = secret_opt {
                headers.push(("x-api-key".to_string(), sec.clone()));
            }
            let fields: Vec<Value> = notif
                .fields
                .iter()
                .map(|f| json!({ "name": f.name, "value": f.value, "inline": f.inline }))
                .collect();
            let discord_channel_id = ch
                .config_json
                .get("channel_id")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let payload = json!({
                "notification": {
                    "update": false,
                    "name": "Monarr",
                    "event": notif.event_kind,
                },
                "discord": {
                    "color": format!("{:06X}", discord_color_for_notification(notif)),
                    "text": {
                        "title": notif.title,
                        "description": notif.message,
                        "fields": fields,
                        "footer": format!("Monarr • {}", notif.event_kind),
                    },
                    "ids": {
                        "channel": discord_channel_id,
                    }
                }
            });
            let bytes =
                serde_json::to_vec(&payload).map_err(|e| format!("serialize error: {e}"))?;
            (url, "application/json", bytes)
        }
        "apprise" => {
            let url = validate_webhook_target(&ch.target, ch.allow_local).await?;
            let apprise_type = match notif.severity {
                NotificationSeverity::Error => "failure",
                NotificationSeverity::Warning => "warning",
                _ => "info",
            };
            let mut payload = json!({
                "title": notif.title,
                "body": notif.message,
                "type": apprise_type,
                "format": "text",
            });
            if let Some(urls) = ch.config_json.get("urls") {
                payload["urls"] = urls.clone();
            }
            if let Some(ref sec) = secret_opt {
                headers.push(("Authorization".to_string(), format!("Bearer {sec}")));
            }
            let bytes =
                serde_json::to_vec(&payload).map_err(|e| format!("serialize error: {e}"))?;
            (url, "application/json", bytes)
        }
        _ => {
            // Generic JSON Webhook (`kind = "webhook"` or custom fallback)
            let url = validate_webhook_target(&ch.target, ch.allow_local).await?;
            let mut payload = if let Some(ref ov) = notif.payload_override {
                let mut cloned = ov.clone();
                redact_json_secrets(&mut cloned);
                cloned
            } else {
                json!({
                    "delivery_id": delivery_id,
                    "channel": ch.name,
                    "channel_name": ch.name,
                    "event_kind": notif.event_kind,
                    "severity": notif.severity.as_str(),
                    "title": notif.title,
                    "message": notif.message,
                    "fields": notif.fields,
                    "tags": notif.tags,
                    "poster_url": notif.poster_url,
                    "target_url": notif.target_url,
                    "created_at": now.to_rfc3339(),
                })
            };
            redact_json_secrets(&mut payload);
            let bytes =
                serde_json::to_vec(&payload).map_err(|e| format!("serialize error: {e}"))?;
            if bytes.len() > MAX_PAYLOAD_OVERRIDE_BYTES {
                return Err(format!(
                    "webhook payload exceeds maximum {MAX_PAYLOAD_OVERRIDE_BYTES} bytes"
                ));
            }
            headers.push(("X-Monarr-Event".to_string(), notif.event_kind.clone()));
            headers.push(("X-Monarr-Delivery-Id".to_string(), delivery_id.to_string()));
            (url, "application/json", bytes)
        }
    };

    if let Some(ref sec) = secret_opt {
        if !matches!(
            ch.kind.as_str(),
            "pushover" | "gotify" | "telegram" | "notifiarr"
        ) {
            let key = hmac::Key::new(hmac::HMAC_SHA256, sec.as_bytes());
            let tag = hmac::sign(&key, &body);
            let sig = format!("sha256={}", hex::encode(tag.as_ref()));
            headers.push(("X-Monarr-Signature-256".to_string(), sig.clone()));
            headers.push(("X-Monarr-Signature".to_string(), sig));
        }
    }

    Ok(BuiltHttpRequest {
        url: target_url,
        content_type,
        headers,
        body,
    })
}

fn discord_color_for_notification(notif: &OutboundNotification) -> u32 {
    if notif.event_kind.contains("available") || notif.event_kind.contains("resolved") {
        return 0x10B981; // emerald green
    }
    if notif.event_kind.contains("approved") || notif.event_kind.contains("imported") {
        return 0x38BDF8; // sky blue
    }
    if notif.event_kind.contains("declined") || notif.event_kind.contains("failed") {
        return 0xEF4444; // red
    }
    match notif.severity {
        NotificationSeverity::Error => 0xEF4444,
        NotificationSeverity::Warning => 0xF59E0B,
        NotificationSeverity::Info => 0x3498DB,
        NotificationSeverity::Debug => 0x64748B,
    }
}

fn slack_color_for_notification(notif: &OutboundNotification) -> &'static str {
    if notif.event_kind.contains("available") || notif.event_kind.contains("resolved") {
        return "#10b981";
    }
    match notif.severity {
        NotificationSeverity::Error => "#ef4444",
        NotificationSeverity::Warning => "#f59e0b",
        NotificationSeverity::Info => "#38bdf8",
        NotificationSeverity::Debug => "#64748b",
    }
}

fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
    out
}

fn canonical_event_aliases(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "mediarequested" | "media_requested" | "request_pending" | "request_auto_approved" => {
            "media_requested"
        }
        "requestapproved" | "request_approved" => "request_approved",
        "requestavailable" | "request_available" => "request_available",
        "requestdeclined" | "request_declined" => "request_declined",
        "fileimported" | "file_imported" | "media_imported" => "file_imported",
        "mediaupgraded" | "media_upgraded" => "media_upgraded",
        "transferfailed" | "transfer_failed" => "transfer_failed",
        "issuereported" | "issue_reported" => "issue_reported",
        "issueresolved" | "issue_resolved" => "issue_resolved",
        "healthwarning" | "health_warning" | "indexer_health" => "health_warning",
        _ => "",
    }
}

fn event_matches_list(subscribed: &[String], event_kind: &str) -> bool {
    if subscribed.is_empty() {
        return true;
    }
    let norm_ev = event_kind.trim().to_ascii_lowercase();
    let alias_ev = canonical_event_aliases(&norm_ev);
    subscribed.iter().any(|sub| {
        let s = sub.trim().to_ascii_lowercase();
        if s == "*" || s == "all" || s == norm_ev {
            return true;
        }
        let alias_sub = canonical_event_aliases(&s);
        !alias_ev.is_empty() && alias_ev == alias_sub
    })
}

fn channel_matches_filter(
    id: &str,
    name: &str,
    kind: &str,
    events: &[String],
    min_severity: NotificationSeverity,
    include_tags: &[String],
    notif: &OutboundNotification,
) -> bool {
    if notif.severity < min_severity {
        return false;
    }
    if !event_matches_list(events, &notif.event_kind) {
        return false;
    }
    if !include_tags.is_empty()
        && !notif
            .tags
            .iter()
            .any(|t| include_tags.iter().any(|it| it.eq_ignore_ascii_case(t)))
    {
        return false;
    }
    if let Some(ref targets) = notif.channel_ids {
        if !targets.is_empty()
            && !targets.iter().any(|t| {
                t.eq_ignore_ascii_case("default")
                    || t == id
                    || name.eq_ignore_ascii_case(t)
                    || kind.eq_ignore_ascii_case(t)
            })
        {
            return false;
        }
    }
    true
}

#[async_trait]
impl LifecycleCoordinator for NotificationsEngine {
    fn meta(&self) -> ArrModuleMeta {
        ArrEcosystemRegistry::all_metadata()
            .into_iter()
            .find(|m| m.id == ModuleId::Notifications)
            .unwrap_or_else(|| ArrModuleMeta {
                id: ModuleId::Notifications,
                archetype: ArrArchetype::RequestsAndOps,
                upstream_projects: vec!["Notifiarr"],
                display_name: "Event Notifications (Notifiarr)",
                shared_foundation: "EventBus subscriber + notification_channels + Vault",
                dissimilar_axes: Vec::new(),
                supported_kinds: Vec::new(),
                default_categories: Vec::new(),
                ui_surface: UiSurfaceSpec {
                    primary_tab: "ops",
                    supports_provenance: false,
                    supports_dry_run: true,
                    safety_badges: vec!["secret_redacted"],
                },
            })
    }

    async fn evaluate_dry_run(&self) -> Result<Value> {
        let db_channels = self.list_db_channels().await.unwrap_or_default();
        let deliveries = self.list_deliveries(None, 25).await.unwrap_or_default();
        Ok(json!({
            "dry_run": self.cfg.dry_run,
            "configured_channels": self.cfg.channels.len() + db_channels.len(),
            "recent_deliveries": deliveries.len(),
            "stats": self.stats(),
        }))
    }
}

#[async_trait]
impl Module for NotificationsEngine {
    fn id(&self) -> ModuleId {
        ModuleId::Notifications
    }

    fn display_name(&self) -> &'static str {
        "Event Notifications (Notifiarr)"
    }

    fn description(&self) -> &'static str {
        "Unified multi-provider outbound notification and webhook dispatcher"
    }

    async fn run(&self, cancel: CancellationToken) -> Result<()> {
        let mut rx = self.events.subscribe();
        let mut qrx_guard = self.queue_rx.lock().await;
        let sem = Arc::new(Semaphore::new(MAX_CONCURRENT_DELIVERIES));

        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                maybe_notif = async {
                    match qrx_guard.as_mut() {
                        Some(qrx) => qrx.recv().await,
                        None => std::future::pending().await,
                    }
                } => {
                    let Some(notif) = maybe_notif else { break; };
                    let permit_res = tokio::select! {
                        _ = cancel.cancelled() => break,
                        res = Arc::clone(&sem).acquire_owned() => res,
                    };
                    if let Ok(permit) = permit_res {
                        let eng = self.clone();
                        tokio::spawn(async move {
                            let _permit = permit;
                            let _ = eng.dispatch_structured(notif, None).await;
                        });
                    }
                }
                recv = rx.recv() => {
                    match recv {
                        Ok(ev) => {
                            if let Some(notif) = Self::format_structured_event(&ev) {
                                self.enqueue_structured(notif);
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        }
        drop(qrx_guard);
        debug!("notifiarr module stopped");
        Ok(())
    }
}

// ---- DB Row Mapping ----

const CHANNEL_SELECT_SQL: &str = "SELECT
    id, name, kind, target, enabled, events_json, updated_at,
    vault_secret_key, config_json, rate_limit_rpm, min_severity,
    include_tags_json, last_success_at, last_error, consecutive_failures, created_at
 FROM notification_channels";

const DELIVERY_SELECT_SQL: &str = "SELECT
    id, channel_id, channel_name, channel_kind, event_kind, severity,
    title, message, status, attempts, http_status, error_detail,
    created_at, delivered_at
 FROM notification_deliveries";

fn parse_dt(raw: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(raw)
        .map(|d| d.with_timezone(&Utc))
        .unwrap_or_else(|_| Utc::now())
}

fn map_channel_row(
    row: &monarr_db::rusqlite::Row<'_>,
) -> monarr_db::rusqlite::Result<NotificationChannelRecord> {
    let events_s: String = row.get(5)?;
    let cfg_s: String = row
        .get::<_, Option<String>>(8)?
        .unwrap_or_else(|| "{}".to_string());
    let sev_s: String = row
        .get::<_, Option<String>>(10)?
        .unwrap_or_else(|| "info".to_string());
    let tags_s: String = row
        .get::<_, Option<String>>(11)?
        .unwrap_or_else(|| "[]".to_string());
    let created_s: String = row
        .get::<_, Option<String>>(15)?
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| row.get::<_, String>(6).unwrap_or_default());

    Ok(NotificationChannelRecord {
        id: row.get(0)?,
        name: row.get(1)?,
        kind: row.get(2)?,
        target: row.get(3)?,
        enabled: row.get::<_, i64>(4)? != 0,
        events: serde_json::from_str(&events_s).unwrap_or_default(),
        updated_at: parse_dt(&row.get::<_, String>(6)?),
        vault_secret_key: row.get(7)?,
        config_json: serde_json::from_str(&cfg_s).unwrap_or_else(|_| json!({})),
        rate_limit_rpm: u32::try_from(row.get::<_, i64>(9).unwrap_or(30)).unwrap_or(30),
        min_severity: NotificationSeverity::parse(&sev_s),
        include_tags: serde_json::from_str(&tags_s).unwrap_or_default(),
        last_success_at: row.get::<_, Option<String>>(12)?.map(|s| parse_dt(&s)),
        last_error: row.get(13)?,
        consecutive_failures: u32::try_from(row.get::<_, i64>(14).unwrap_or(0)).unwrap_or(0),
        created_at: parse_dt(&created_s),
    })
}

fn map_delivery_row(
    row: &monarr_db::rusqlite::Row<'_>,
) -> monarr_db::rusqlite::Result<NotificationDeliveryRecord> {
    let sev_s: String = row.get(5)?;
    Ok(NotificationDeliveryRecord {
        id: row.get(0)?,
        channel_id: row.get(1)?,
        channel_name: row.get(2)?,
        channel_kind: row.get(3)?,
        event_kind: row.get(4)?,
        severity: NotificationSeverity::parse(&sev_s),
        title: row.get(6)?,
        message: row.get(7)?,
        status: row.get(8)?,
        attempts: u32::try_from(row.get::<_, i64>(9)?).unwrap_or(0),
        http_status: row
            .get::<_, Option<i64>>(10)?
            .and_then(|v| u16::try_from(v).ok()),
        error_detail: row.get(11)?,
        created_at: parse_dt(&row.get::<_, String>(12)?),
        delivered_at: row.get::<_, Option<String>>(13)?.map(|s| parse_dt(&s)),
    })
}

// ---- SSRF Validation ----

async fn validate_webhook_target(raw: &str, allow_local: bool) -> std::result::Result<Url, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("webhook target URL is empty".to_string());
    }
    let policy = if allow_local {
        IpScopePolicy::AllowPrivateButBlockMetadata
    } else {
        IpScopePolicy::PublicOnly
    };
    validate_http_url_with_policy(trimmed, policy).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use monarr_core::config::NotificationChannelConfig;
    use monarr_core::SecretString;
    use std::sync::atomic::AtomicUsize;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;
    use tokio::sync::Mutex as AsyncMutex;

    /// `(request_path, headers, body)` captured by the mock receiver.
    type CapturedRequests = Arc<AsyncMutex<Vec<(String, HashMap<String, String>, Vec<u8>)>>>;

    async fn spawn_mock_receiver() -> (std::net::SocketAddr, CapturedRequests, Arc<AtomicUsize>) {
        let captured: CapturedRequests = Arc::new(AsyncMutex::new(Vec::new()));
        let cap_clone = Arc::clone(&captured);
        let flaky_attempts = Arc::new(AtomicUsize::new(0));
        let flaky_clone = Arc::clone(&flaky_attempts);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let cap = Arc::clone(&cap_clone);
                let flaky = Arc::clone(&flaky_clone);
                tokio::spawn(async move {
                    let mut reader = BufReader::new(stream);
                    let mut request_line = String::new();
                    if reader.read_line(&mut request_line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let path = request_line
                        .split_whitespace()
                        .nth(1)
                        .unwrap_or("/")
                        .split('?')
                        .next()
                        .unwrap_or("/")
                        .trim_start_matches('/')
                        .to_string();
                    let mut headers = HashMap::new();
                    let mut content_len: usize = 0;
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                            break;
                        }
                        let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
                        if trimmed.is_empty() {
                            break;
                        }
                        if let Some((k, v)) = trimmed.split_once(':') {
                            let kl = k.trim().to_ascii_lowercase();
                            let val = v.trim().to_string();
                            if kl == "content-length" {
                                content_len = val.parse().unwrap_or(0);
                            }
                            headers.insert(kl, val);
                        }
                    }
                    let mut body = vec![0u8; content_len];
                    if content_len > 0 {
                        let _ = reader.read_exact(&mut body).await;
                    }
                    let mut stream = reader.into_inner();
                    if path == "fail" {
                        let _ = stream
                            .write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 4\r\nConnection: close\r\n\r\nboom")
                            .await;
                    } else if path == "flaky" {
                        let n = flaky.fetch_add(1, Ordering::SeqCst);
                        if n == 0 {
                            let _ = stream
                                .write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 5\r\nConnection: close\r\n\r\nretry")
                                .await;
                        } else {
                            cap.lock().await.push((path, headers, body));
                            let _ = stream
                                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                                .await;
                        }
                    } else {
                        cap.lock().await.push((path, headers, body));
                        let _ = stream
                            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                            .await;
                    }
                });
            }
        });
        (addr, captured, flaky_attempts)
    }

    #[tokio::test]
    async fn webhook_dispatch_delivers_signed_generic_discord_and_pushover_and_blocks_ssrf() {
        let (addr, captured, _) = spawn_mock_receiver().await;
        let secret = "super-hmac-secret";
        let cfg = NotificationsModuleConfig {
            dry_run: false,
            dedup_window_secs: 60,
            max_retries: 1,
            channels: vec![
                NotificationChannelConfig {
                    name: "generic-hook".into(),
                    kind: "webhook".into(),
                    target: format!("http://{addr}/generic"),
                    webhook_secret: Some(SecretString::new(secret)),
                    enabled: true,
                    allow_local: true,
                },
                NotificationChannelConfig {
                    name: "discord-hook".into(),
                    kind: "discord".into(),
                    target: format!("http://{addr}/discord"),
                    webhook_secret: None,
                    enabled: true,
                    allow_local: true,
                },
                NotificationChannelConfig {
                    name: "pushover-hook".into(),
                    kind: "pushover".into(),
                    target: format!("http://{addr}/pushover?user=u123"),
                    webhook_secret: Some(SecretString::new("po-tok")),
                    enabled: true,
                    allow_local: true,
                },
            ],
            ..Default::default()
        };
        let db = Database::open_in_memory().unwrap();
        let engine = NotificationsEngine::new(cfg, db.clone(), EventBus::default())
            .with_retry_base_delay(Duration::from_millis(5));

        let res = engine
            .dispatch(
                "default",
                "file_imported",
                "Imported Dune",
                "Dune.mkv",
                Some(false),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(res.delivered, Some(true));
        assert!(res.delivery_error.is_none());

        let got = captured.lock().await;
        assert_eq!(got.len(), 3);

        let (k0, h0, body0) = &got[0];
        assert_eq!(k0, "generic");
        assert_eq!(
            h0.get("content-type").map(String::as_str),
            Some("application/json")
        );
        let sig_hex = h0
            .get("x-monarr-signature-256")
            .unwrap()
            .strip_prefix("sha256=")
            .unwrap();
        let key = hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes());
        assert!(hmac::verify(&key, body0, &hex::decode(sig_hex).unwrap()).is_ok());

        let (k1, _, body1) = &got[1];
        assert_eq!(k1, "discord");
        let v1: Value = serde_json::from_slice(body1).unwrap();
        assert!(v1["content"].as_str().unwrap().contains("Imported Dune"));
        assert_eq!(v1["embeds"][0]["title"], "Imported Dune");

        let (k2, h2, body2) = &got[2];
        assert_eq!(k2, "pushover");
        assert_eq!(
            h2.get("content-type").map(String::as_str),
            Some("application/x-www-form-urlencoded")
        );
        let s2 = String::from_utf8_lossy(body2);
        assert!(s2.contains("user=u123"));
        assert!(s2.contains("token=po-tok"));
        assert!(s2.contains("title=Imported+Dune"));

        assert!(
            validate_webhook_target(&format!("http://{addr}/generic"), false)
                .await
                .is_err()
        );
        assert!(
            validate_webhook_target("http://169.254.169.254/latest/meta-data", true)
                .await
                .is_err()
        );

        let err_cfg = NotificationsModuleConfig {
            dry_run: false,
            dedup_window_secs: 60,
            max_retries: 1,
            channels: vec![NotificationChannelConfig {
                name: "failing".into(),
                kind: "webhook".into(),
                target: format!("http://{addr}/fail"),
                webhook_secret: None,
                enabled: true,
                allow_local: true,
            }],
            ..Default::default()
        };
        let err_engine = NotificationsEngine::new(err_cfg, db.clone(), EventBus::default())
            .with_retry_base_delay(Duration::from_millis(5));
        let err_res = err_engine
            .dispatch("failing", "test", "Fail Title", "Body", Some(false))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(err_res.delivered, Some(false));
        assert!(err_res
            .delivery_error
            .as_deref()
            .unwrap_or("")
            .contains("HTTP 500"));
    }

    #[tokio::test]
    async fn all_10_dispatchers_retry_filtering_email_hook_and_db_crud() {
        struct MockEmail {
            sent: Arc<AsyncMutex<Vec<String>>>,
        }
        #[async_trait]
        impl EmailDeliveryAdapter for MockEmail {
            async fn send_notification(
                &self,
                req: &EmailNotificationRequest,
            ) -> std::result::Result<(), String> {
                self.sent.lock().await.push(req.title.clone());
                Ok(())
            }
        }

        let (addr, captured, flaky_attempts) = spawn_mock_receiver().await;
        let email_sent = Arc::new(AsyncMutex::new(Vec::new()));
        let db = Database::open_in_memory().unwrap();
        let vault = SecretVault::ephemeral();
        let engine = NotificationsEngine::new(
            NotificationsModuleConfig {
                dry_run: false,
                dedup_window_secs: 0,
                max_retries: 3,
                allow_private_targets: true,
                ..Default::default()
            },
            db.clone(),
            EventBus::default(),
        )
        .with_vault(vault)
        .with_email_adapter(Arc::new(MockEmail {
            sent: Arc::clone(&email_sent),
        }))
        .with_retry_base_delay(Duration::from_millis(5));

        // Create DB channels across Slack, Gotify, Ntfy, Telegram, Notifiarr, Apprise, Email, and flaky Webhook.
        let slack_ch = engine
            .upsert_db_channel(UpsertNotificationChannelInput {
                id: None,
                name: "slack".into(),
                kind: "slack".into(),
                target: format!("http://{addr}/slack"),
                enabled: true,
                events: vec!["MediaRequested".into(), "RequestAvailable".into()],
                secret: None,
                config_json: json!({}),
                rate_limit_rpm: 60,
                min_severity: NotificationSeverity::Info,
                include_tags: vec![],
            })
            .await
            .unwrap();
        engine
            .upsert_db_channel(UpsertNotificationChannelInput {
                id: None,
                name: "gotify".into(),
                kind: "gotify".into(),
                target: format!("http://{addr}/gotify"),
                enabled: true,
                events: vec![],
                secret: Some(SecretString::new("gotify-app-token")),
                config_json: json!({ "priority": 7 }),
                rate_limit_rpm: 60,
                min_severity: NotificationSeverity::Info,
                include_tags: vec![],
            })
            .await
            .unwrap();
        engine
            .upsert_db_channel(UpsertNotificationChannelInput {
                id: None,
                name: "ntfy".into(),
                kind: "ntfy".into(),
                target: format!("http://{addr}/ntfy/monarr"),
                enabled: true,
                events: vec![],
                secret: Some(SecretString::new("ntfy-bearer")),
                config_json: json!({}),
                rate_limit_rpm: 60,
                min_severity: NotificationSeverity::Info,
                include_tags: vec![],
            })
            .await
            .unwrap();
        engine
            .upsert_db_channel(UpsertNotificationChannelInput {
                id: None,
                name: "telegram".into(),
                kind: "telegram".into(),
                target: format!("http://{addr}/tg/{{token}}/sendMessage"),
                enabled: true,
                events: vec![],
                secret: Some(SecretString::new("bot123")),
                config_json: json!({ "chat_id": "-100999" }),
                rate_limit_rpm: 60,
                min_severity: NotificationSeverity::Info,
                include_tags: vec![],
            })
            .await
            .unwrap();
        engine
            .upsert_db_channel(UpsertNotificationChannelInput {
                id: None,
                name: "notifiarr".into(),
                kind: "notifiarr".into(),
                target: format!("http://{addr}/notifiarr"),
                enabled: true,
                events: vec![],
                secret: Some(SecretString::new("nf-key-123")),
                config_json: json!({ "channel_id": 42 }),
                rate_limit_rpm: 60,
                min_severity: NotificationSeverity::Info,
                include_tags: vec![],
            })
            .await
            .unwrap();
        engine
            .upsert_db_channel(UpsertNotificationChannelInput {
                id: None,
                name: "apprise".into(),
                kind: "apprise".into(),
                target: format!("http://{addr}/apprise"),
                enabled: true,
                events: vec![],
                secret: None,
                config_json: json!({ "urls": ["mailto://user@example.com"] }),
                rate_limit_rpm: 60,
                min_severity: NotificationSeverity::Info,
                include_tags: vec![],
            })
            .await
            .unwrap();
        engine
            .upsert_db_channel(UpsertNotificationChannelInput {
                id: None,
                name: "email".into(),
                kind: "email".into(),
                target: "alerts@example.com".into(),
                enabled: true,
                events: vec![],
                secret: None,
                config_json: json!({}),
                rate_limit_rpm: 60,
                min_severity: NotificationSeverity::Info,
                include_tags: vec![],
            })
            .await
            .unwrap();
        let flaky_ch = engine
            .upsert_db_channel(UpsertNotificationChannelInput {
                id: None,
                name: "flaky-webhook".into(),
                kind: "webhook".into(),
                target: format!("http://{addr}/flaky"),
                enabled: true,
                events: vec!["RequestAvailable".into()],
                secret: Some(SecretString::new("wh-sec")),
                config_json: json!({}),
                rate_limit_rpm: 60,
                min_severity: NotificationSeverity::Info,
                include_tags: vec![],
            })
            .await
            .unwrap();

        // Dispatch MediaRequested -> matches Slack (alias MediaRequested -> media_requested) + wildcard channels,
        // does NOT match flaky-webhook (only subscribed to RequestAvailable).
        let deliveries = engine
            .dispatch_structured(
                OutboundNotification {
                    event_kind: "media_requested".into(),
                    severity: NotificationSeverity::Info,
                    title: "Requested: Dune".into(),
                    message: "Requested by alice".into(),
                    poster_url: Some("https://image.tmdb.org/t/p/w500/dune.jpg".into()),
                    ..OutboundNotification::simple("", "", "")
                },
                Some(false),
            )
            .await
            .unwrap();
        assert_eq!(deliveries.len(), 7);
        assert!(deliveries.iter().all(|d| d.status == "sent"));
        assert_eq!(email_sent.lock().await.len(), 1);

        // Now trigger flaky-webhook directly via test_db_channel -> fails 503 on attempt 1, retries -> 200 on attempt 2!
        let test_res = engine.test_db_channel(&flaky_ch.id).await.unwrap();
        assert_eq!(test_res.status, "sent");
        assert_eq!(test_res.attempts, 2);
        assert_eq!(flaky_attempts.load(Ordering::SeqCst), 2);

        // Verify payloads received for Gotify, Ntfy, Telegram, Notifiarr, Apprise, Slack.
        let got = captured.lock().await;
        assert!(got.iter().any(|(p, h, _)| p == "gotify/message"
            && h.get("x-gotify-key").map(String::as_str) == Some("gotify-app-token")));
        assert!(got
            .iter()
            .any(|(p, h, _)| p == "ntfy/monarr" && h.get("title").is_some()));
        assert!(got.iter().any(|(p, _, b)| p == "tg/bot123/sendMessage"
            && String::from_utf8_lossy(b).contains("-100999")));
        assert!(got.iter().any(|(p, h, _)| p == "notifiarr"
            && h.get("x-api-key").map(String::as_str) == Some("nf-key-123")));
        assert!(got
            .iter()
            .any(|(p, _, b)| p == "apprise" && String::from_utf8_lossy(b).contains("mailto://")));
        assert!(got
            .iter()
            .any(|(p, _, b)| p == "slack" && String::from_utf8_lossy(b).contains("blocks")));

        // Delete Slack channel and confirm DB persistence.
        assert!(engine.delete_db_channel(&slack_ch.id).await.unwrap());
        assert!(engine.get_db_channel(&slack_ch.id).await.unwrap().is_none());
        let stored_deliveries = engine.list_deliveries(None, 50).await.unwrap();
        assert!(stored_deliveries.len() >= 8);
    }

    #[tokio::test]
    async fn last_sent_map_prunes_and_stays_bounded_at_1024() {
        let cfg = NotificationsModuleConfig {
            dry_run: true,
            dedup_window_secs: 60,
            channels: Vec::new(),
            ..Default::default()
        };
        let db = Database::open_in_memory().unwrap();
        let engine = NotificationsEngine::new(cfg, db, EventBus::default());
        for i in 0..700 {
            let _ = engine
                .dispatch("default", "ev", &format!("Title-{i}"), "msg", Some(true))
                .await
                .unwrap();
        }
        let guard = engine.dedup.lock().unwrap();
        assert!(guard.len() <= MAX_DEDUP_KEYS);
    }

    #[tokio::test]
    async fn notifications_engine_toggle_off_then_on_delivers_queued_notifications() {
        let db = Database::open_in_memory().unwrap();
        let events = EventBus::default();
        let sent = Arc::new(tokio::sync::Mutex::new(Vec::<String>::new()));

        struct RecordingEmail {
            sent: Arc<tokio::sync::Mutex<Vec<String>>>,
        }
        #[async_trait]
        impl EmailDeliveryAdapter for RecordingEmail {
            async fn send_notification(
                &self,
                req: &EmailNotificationRequest,
            ) -> std::result::Result<(), String> {
                self.sent.lock().await.push(req.title.clone());
                Ok(())
            }

            async fn auto_email_enabled(&self) -> bool {
                true
            }
        }

        let cfg = NotificationsModuleConfig {
            dry_run: false,
            dedup_window_secs: 0,
            channels: Vec::new(),
            ..Default::default()
        };
        let engine = NotificationsEngine::new(cfg, db, events).with_email_adapter(Arc::new(
            RecordingEmail {
                sent: Arc::clone(&sent),
            },
        ));

        // Run #1: start, enqueue a notification, verify delivery, then stop.
        let c1 = CancellationToken::new();
        let e1 = engine.clone();
        let c1_run = c1.clone();
        let h1 = tokio::spawn(async move { e1.run(c1_run).await });
        let mut n1 = OutboundNotification::simple("file_imported", "Run1-Alert", "first run");
        n1.dedup_key = Some("run1-key".into());
        engine.enqueue_structured(n1);
        for _ in 0..50 {
            if !sent.lock().await.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(sent.lock().await.as_slice(), &["Run1-Alert".to_string()]);
        c1.cancel();
        h1.await.unwrap().unwrap();

        // While stopped, enqueue a second notification; then restart (Run #2).
        let mut n2 =
            OutboundNotification::simple("file_imported", "Run2-Alert", "second run after restart");
        n2.dedup_key = Some("run2-key".into());
        engine.enqueue_structured(n2);
        let c2 = CancellationToken::new();
        let e2 = engine.clone();
        let c2_run = c2.clone();
        let h2 = tokio::spawn(async move { e2.run(c2_run).await });
        for _ in 0..50 {
            if sent.lock().await.len() >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        c2.cancel();
        h2.await.unwrap().unwrap();

        assert_eq!(
            sent.lock().await.as_slice(),
            &["Run1-Alert".to_string(), "Run2-Alert".to_string()],
            "toggling NotificationsEngine off->on must keep draining queue_rx"
        );
    }

    #[tokio::test]
    async fn notifiarr_ssrf_matrix_public_only_vs_allow_local_and_blocks_redirects() {
        for blocked_public in [
            "http://127.0.0.1:8080/hook",
            "http://10.0.0.5:8080/hook",
            "http://192.168.1.50:8080/hook",
            "http://100.64.0.1/hook",
            "http://100.100.100.200/latest/meta-data/",
            "http://169.254.169.254/latest/meta-data/",
            "http://192.0.0.1/hook",
            "http://192.0.2.1/hook",
            "http://198.18.0.1/hook",
            "http://240.0.0.1/hook",
            "http://0.0.0.0/hook",
            "http://[::1]:8080/hook",
            "http://[fc00::1]:8080/hook",
            "http://[fe80::1]/hook",
            "http://[fd00:ec2::254]/latest/meta-data/",
            "http://[::ffff:169.254.169.254]/latest/meta-data/",
            "http://[::ffff:0:169.254.169.254]/latest/meta-data/",
            "http://[64:ff9b::169.254.169.254]/latest/meta-data/",
            "http://[2002:a9fe:a9fe::1]/latest/meta-data/",
            "http://[2001::1]/hook",
            "http://[100::1]/hook",
            "http://localhost:8080/hook",
            "http://ip6-localhost:8080/hook",
            "http://hook.local/api",
            "http://svc.internal/api",
            "http://metadata.google.internal/computeMetadata/v1/",
            "http://metadata/hook",
            "https://1.1.1.1:0/hook",
        ] {
            assert!(
                validate_webhook_target(blocked_public, false)
                    .await
                    .is_err(),
                "expected PublicOnly webhook guard to block {blocked_public}"
            );
        }

        for allowed_public in [
            "https://1.1.1.1/hook",
            "https://[2606:4700:4700::1111]/hook",
        ] {
            assert!(
                validate_webhook_target(allowed_public, false).await.is_ok(),
                "expected PublicOnly webhook guard to allow {allowed_public}"
            );
        }

        for allowed_local in [
            "http://127.0.0.1:8080/hook",
            "http://10.0.0.5:8080/hook",
            "http://192.168.1.50:8080/hook",
            "http://[fc00::1]:8080/hook",
        ] {
            assert!(
                validate_webhook_target(allowed_local, true).await.is_ok(),
                "expected AllowPrivateButBlockMetadata webhook guard to allow {allowed_local}"
            );
        }

        for blocked_even_local in [
            "http://169.254.169.254/latest/meta-data/",
            "http://100.100.100.200/latest/meta-data/",
            "http://0.0.0.0:8080/hook",
            "http://255.255.255.255/hook",
            "http://[::]/hook",
            "http://[fe80::1]/hook",
            "http://[fd00:ec2::254]/latest/meta-data/",
            "http://[::ffff:169.254.169.254]/latest/meta-data/",
            "http://[::ffff:0:169.254.169.254]/latest/meta-data/",
            "http://[64:ff9b::169.254.169.254]/latest/meta-data/",
            "http://[2002:a9fe:a9fe::1]/latest/meta-data/",
            "http://metadata.google.internal/computeMetadata/v1/",
            "http://metadata/hook",
            "http://127.0.0.1:0/hook",
        ] {
            assert!(
                validate_webhook_target(blocked_even_local, true)
                    .await
                    .is_err(),
                "expected AllowPrivateButBlockMetadata webhook guard to block {blocked_even_local}"
            );
        }

        // Verify 302 redirect is never followed and fails permanently on attempt 1 (max_redirects = 0).
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let redir_addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = Arc::clone(&hits);
        let srv = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let h = Arc::clone(&hits_srv);
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    if req.starts_with("POST /redirect-trap") {
                        let resp = format!(
                            "HTTP/1.1 302 Found\r\nLocation: http://{redir_addr}/should-not-hit\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                    } else {
                        h.fetch_add(1, Ordering::SeqCst);
                        let _ = stream
                            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                            .await;
                    }
                });
            }
        });

        let db = Database::open_in_memory().unwrap();
        let cfg = NotificationsModuleConfig {
            dry_run: false,
            dedup_window_secs: 0,
            max_retries: 2,
            channels: vec![NotificationChannelConfig {
                name: "redir".into(),
                kind: "webhook".into(),
                target: format!("http://{redir_addr}/redirect-trap"),
                webhook_secret: None,
                enabled: true,
                allow_local: true,
            }],
            ..Default::default()
        };
        let engine = NotificationsEngine::new(cfg, db, EventBus::default())
            .with_retry_base_delay(Duration::from_millis(5));
        let res = engine
            .dispatch("redir", "test", "Redir", "Body", Some(false))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(res.delivered, Some(false));
        assert_eq!(hits.load(Ordering::SeqCst), 0);
        srv.abort();
    }
}
