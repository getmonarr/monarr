use crate::ArrEcosystemRegistry;
mod availability;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use monarr_core::config::NotificationsModuleConfig;
use monarr_core::events::SwarmAlertTier;
use monarr_core::secret::redact_json_secrets;
use monarr_core::{
    mask_secret_hint, redact_embedded_urls, redact_url_secrets, ArrArchetype, ArrModuleMeta,
    EventBus, LifecycleCoordinator, Module, ModuleId, MonarrError, MonarrEvent,
    NotificationChannelRecord, NotificationDeliveryRecord, NotificationPayload,
    NotificationSeverity, Result, SecretString, SecretVault, UiSurfaceSpec,
};
use monarr_db::rusqlite::{params, OptionalExtension, TransactionBehavior};
use monarr_db::Database;
use monarr_kernel::{
    read_bounded_bytes, send_with_ssrf_redirects_with_policy, validate_http_url_with_policy,
    CircuitBreaker, HttpClientPool, IpScopePolicy, LruCache, TokenBucket,
};
use ring::hmac;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, RwLock as StdRwLock};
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
// In-flight, ambiguous and recently confirmed deliveries still guard against replay.
const PRUNE_DELIVERIES_SQL: &str = "DELETE FROM notification_deliveries
    WHERE status NOT IN ('uncertain','retrying')
      AND id NOT IN (SELECT delivery_id FROM import_notification_claims)
      AND id NOT IN (SELECT delivery_id FROM request_availability_notification_claims)
      AND (status <> 'sent' OR unixepoch(COALESCE(delivered_at, created_at)) < unixepoch('now') - ?2)
      AND id NOT IN (SELECT id FROM notification_deliveries ORDER BY created_at DESC LIMIT ?1)";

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
    #[serde(default)]
    pub tier: Option<SwarmAlertTier>,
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
            tier: None,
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
    /// Swarm alerts default to redacted unless the actual HTTP endpoint is loopback.
    /// An email recipient cannot establish whether the SMTP relay is local.
    #[serde(default)]
    pub redacted_payload_mode: Option<bool>,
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

    /// Pin auto-selected recipients across partial fanout and restart.
    async fn default_recipients(&self) -> Vec<String> {
        Vec::new()
    }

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
    redacted_payload_mode: bool,
    from_db: bool,
}

impl ResolvedChannel {
    // Authorization and SMTP must agree on the final recipient list, including overrides.
    fn email_recipients(&self) -> Option<&str> {
        self.config_json
            .get("to")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| self.target.contains('@').then(|| self.target.trim()))
    }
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
    Uncertain(Option<u16>),
}

#[derive(Clone, Copy)]
pub(super) enum DurableEffectClaim<'a> {
    Import(&'a str, &'a str),
    Availability(&'a str, &'a str),
}

enum OwnedEffectClaim {
    Import(String, String),
    Availability(String, String),
}

/// Unified multi-provider outbound notification & webhook dispatcher (Notifiarr / *arr Connect).
/// Provides bounded non-blocking queueing, LRU dedup (`512` keys), per-channel rate limiting and
/// circuit breakers (`64` max), Vault secret storage, SSRF-safe `.no_proxy()` HTTP clients,
/// persistent `notification_deliveries` retry/audit log, and 10 provider dispatchers.
#[derive(Clone)]
pub struct NotificationsEngine {
    /// Shared by every clone. Take one `cfg()` snapshot per operation.
    cfg: Arc<StdRwLock<Arc<NotificationsModuleConfig>>>,
    db: Database,
    events: EventBus,
    vault: SecretVault,
    email_adapter: Option<Arc<dyn EmailDeliveryAdapter>>,
    dedup: Arc<StdMutex<LruCache<String, DateTime<Utc>>>>,
    routed_swarm_alerts: Arc<StdMutex<LruCache<String, DateTime<Utc>>>>,
    swarm_tactical_queue: Arc<StdMutex<Vec<SwarmQueuedItem>>>,
    swarm_digest_queue: Arc<StdMutex<Vec<SwarmQueuedItem>>>,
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
            cfg: Arc::new(StdRwLock::new(Arc::new(cfg))),
            db,
            events,
            vault: SecretVault::ephemeral(),
            email_adapter: None,
            dedup: Arc::new(StdMutex::new(LruCache::new(MAX_DEDUP_KEYS))),
            routed_swarm_alerts: Arc::new(StdMutex::new(LruCache::new(MAX_DEDUP_KEYS))),
            swarm_tactical_queue: Arc::new(StdMutex::new(Vec::new())),
            swarm_digest_queue: Arc::new(StdMutex::new(Vec::new())),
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

    pub fn swarm_alert_router(&self) -> SwarmAlertRouter {
        SwarmAlertRouter::new(self.clone(), self.events.clone())
    }

    fn record_routed_swarm_alert(&self, fingerprint: String, at: DateTime<Utc>) {
        self.routed_swarm_alerts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(fingerprint, at);
    }

    fn take_routed_swarm_alert(&self, fingerprint: &str) -> bool {
        let mut g = self
            .routed_swarm_alerts
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(ts) = g.remove(&fingerprint.to_string()) {
            (Utc::now() - ts).num_seconds().abs() <= 300
        } else {
            false
        }
    }

    /// Apply a live `[arr.notifications]` change to later deliveries.
    pub fn update_config(&self, cfg: NotificationsModuleConfig) {
        *self.cfg.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(cfg);
    }

    fn cfg(&self) -> Arc<NotificationsModuleConfig> {
        Arc::clone(&self.cfg.read().unwrap_or_else(|e| e.into_inner()))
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
        let effective_dry = dry_run.unwrap_or_else(|| self.cfg().dry_run);
        let now = Utc::now();
        let dedup_key = format!("{channel}:{event_kind}:{title}");
        if effective_dry && self.is_deduped(&dedup_key, now) {
            self.stats.deduped.fetch_add(1, Ordering::Relaxed);
            return Ok(None);
        }

        let mut notif = OutboundNotification::simple(event_kind, title, message);
        if !channel.trim().is_empty() && !channel.eq_ignore_ascii_case("default") {
            notif.channel_ids = Some(vec![channel.to_string()]);
        }

        let (delivered, delivery_error) = if effective_dry {
            self.record_delivery(
                None,
                None,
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
            .await?;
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
            tier: None,
            severity: Some(NotificationSeverity::Info),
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
        let effective_dry = dry_run.unwrap_or_else(|| self.cfg().dry_run);
        let now = Utc::now();
        let dedup_key = notif
            .dedup_key
            .clone()
            .unwrap_or_else(|| format!("{}:{}:{}", notif.event_kind, notif.title, notif.message));
        if effective_dry && self.is_deduped(&dedup_key, now) {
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
                tier: notif.tier,
                severity: Some(notif.severity),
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

        let now = Utc::now();
        let secret_key = format!("notif.{id}.secret");
        let target_key = format!("notif.{id}.target");
        let config_key = format!("notif.{id}.config");

        let raw_target = input.target.trim().to_string();
        // URL query values and path segments are masked as plain `REDACTED`, without brackets.
        let raw_target_is_redacted = raw_target.contains("REDACTED");
        let mut stored_target = redact_notif_target(&kind, &raw_target);
        let mut sealed_secret = None;
        let mut sealed_target = None;
        let mut sealed_config = None;

        // Seal explicit signing/API secret independently of target URL.
        if let Some(ref raw_sec) = input.secret {
            let trimmed_sec = raw_sec.expose_secret().trim();
            if !trimmed_sec.is_empty() && trimmed_sec != "[REDACTED]" {
                let (ct, nonce) = self.vault.seal(&secret_key, trimmed_sec)?;
                let hint = mask_secret_hint(trimmed_sec);
                sealed_secret = Some((ct, nonce, format!("Notification secret ({name})"), hint));
            }
        }

        // Seal target URL/credential for all non-email providers independently of `input.secret`.
        if is_secret_bearing_channel_kind(&kind)
            && !raw_target.is_empty()
            && !raw_target_is_redacted
        {
            let (ct, nonce) = self.vault.seal(&target_key, &raw_target)?;
            let hint = mask_secret_hint(&raw_target);
            sealed_target = Some((ct, nonce, format!("Notification target ({name})"), hint));
        }

        let (config_secret_payload, mut stored_config_json) =
            split_notif_config_secrets(&input.config_json);
        let config_has_redacted_placeholder = notif_config_has_redacted(&input.config_json);
        if let Some(secret_obj) = config_secret_payload {
            let payload_str = serde_json::to_string(&secret_obj)
                .map_err(|e| MonarrError::Parse(format!("failed encoding channel secrets: {e}")))?;
            let (ct, nonce) = self.vault.seal(&config_key, &payload_str)?;
            sealed_config = Some((
                ct,
                nonce,
                format!("Notification config secrets ({name})"),
                "sealed-config".to_string(),
            ));
        }

        let name_owned = name.to_string();
        let events = input.events;
        let rate_limit_rpm = input.rate_limit_rpm.max(1);
        let min_severity = input.min_severity;
        let include_tags = input.include_tags;
        let enabled = input.enabled;
        let vault_for_merge = self.vault.clone();

        self.db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;

                let existing = tx
                    .query_row(
                        &format!("{CHANNEL_SELECT_SQL} WHERE id = ?1"),
                        params![&id],
                        map_channel_row,
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;

                let created_at = existing.as_ref().map(|c| c.created_at).unwrap_or(now);
                let vault_secret_key = if sealed_secret.is_some() {
                    Some(secret_key.clone())
                } else if let Some(prev) = existing.as_ref().and_then(|c| c.vault_secret_key.clone())
                {
                    Some(prev)
                } else if sealed_target.is_some() {
                    Some(target_key.clone())
                } else {
                    None
                };

                // Preserve existing redacted target/config placeholders when updating metadata.
                if raw_target_is_redacted {
                    if let Some(ref prev) = existing {
                        stored_target = prev.target.clone();
                    }
                }
                if sealed_config.is_some() && config_has_redacted_placeholder {
                    let prev_blob: Option<(Vec<u8>, Vec<u8>)> = tx
                        .query_row(
                            "SELECT ciphertext, nonce FROM secrets_vault WHERE key = ?1",
                            params![&config_key],
                            |row| Ok((row.get(0)?, row.get(1)?)),
                        )
                        .optional()
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    if let Some((prev_ct, prev_nonce)) = prev_blob {
                        if let Ok(prev_plain) =
                            vault_for_merge.open(&config_key, &prev_ct, &prev_nonce)
                        {
                            if let Ok(prev_val) =
                                serde_json::from_str::<Value>(prev_plain.expose_secret())
                            {
                                let merged = merge_notif_config_secret_updates(
                                    &prev_val,
                                    &input.config_json,
                                );
                                let merged_str = serde_json::to_string(&merged).map_err(|e| {
                                    MonarrError::Parse(format!("failed encoding merged secrets: {e}"))
                                })?;
                                let (ct, nonce) = vault_for_merge.seal(&config_key, &merged_str)?;
                                sealed_config = Some((
                                    ct,
                                    nonce,
                                    format!("Notification config secrets ({name_owned})"),
                                    "sealed-config".to_string(),
                                ));
                                stored_config_json = redact_notif_config_json(&input.config_json);
                            }
                        }
                    }
                }

                if let Some(redacted_mode) = input.redacted_payload_mode {
                    if let Value::Object(ref mut map) = stored_config_json {
                        map.insert("redacted_payload_mode".into(), json!(redacted_mode));
                    }
                }
                let rec = NotificationChannelRecord {
                    id,
                    name: name_owned,
                    kind,
                    target: stored_target,
                    enabled,
                    events,
                    vault_secret_key,
                    config_json: stored_config_json,
                    rate_limit_rpm,
                    min_severity,
                    include_tags,
                    last_success_at: existing.as_ref().and_then(|c| c.last_success_at),
                    last_error: existing.as_ref().and_then(|c| c.last_error.clone()),
                    consecutive_failures: existing
                        .as_ref()
                        .map(|c| c.consecutive_failures)
                        .unwrap_or(0),
                    created_at,
                    updated_at: now,
                };

                let events_s =
                    serde_json::to_string(&rec.events).unwrap_or_else(|_| "[]".to_string());
                let cfg_s =
                    serde_json::to_string(&rec.config_json).unwrap_or_else(|_| "{}".to_string());
                let tags_s =
                    serde_json::to_string(&rec.include_tags).unwrap_or_else(|_| "[]".to_string());
                tx.execute(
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
                        rec.id,
                        rec.name,
                        rec.kind,
                        rec.target,
                        i64::from(rec.enabled),
                        events_s,
                        rec.updated_at.to_rfc3339(),
                        rec.vault_secret_key,
                        cfg_s,
                        i64::from(rec.rate_limit_rpm),
                        rec.min_severity.as_str(),
                        tags_s,
                        rec.last_success_at.map(|d| d.to_rfc3339()),
                        rec.last_error,
                        i64::from(rec.consecutive_failures),
                        rec.created_at.to_rfc3339(),
                    ],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;

                if let Some((ct, nonce, label, hint)) = sealed_secret {
                    Database::upsert_vault_secret_on_conn(
                        &tx,
                        &secret_key,
                        &ct,
                        &nonce,
                        &label,
                        &hint,
                    )?;
                }
                if let Some((ct, nonce, label, hint)) = sealed_target {
                    Database::upsert_vault_secret_on_conn(
                        &tx,
                        &target_key,
                        &ct,
                        &nonce,
                        &label,
                        &hint,
                    )?;
                }
                if let Some((ct, nonce, label, hint)) = sealed_config {
                    Database::upsert_vault_secret_on_conn(
                        &tx,
                        &config_key,
                        &ct,
                        &nonce,
                        &label,
                        &hint,
                    )?;
                }

                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(rec)
            })
            .await
    }

    pub async fn get_db_channel(&self, id: &str) -> Result<Option<NotificationChannelRecord>> {
        let cid = id.to_string();
        let row = self
            .db
            .with_conn(move |conn| {
                conn.query_row(
                    &format!("{CHANNEL_SELECT_SQL} WHERE id = ?1"),
                    params![cid],
                    map_channel_row,
                )
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await?;
        match row {
            Some(ch) => Ok(Some(self.lazy_migrate_and_redact_channel(ch).await)),
            None => Ok(None),
        }
    }

    pub async fn list_db_channels(&self) -> Result<Vec<NotificationChannelRecord>> {
        let rows = self
            .db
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
            .await?;
        let mut out = Vec::with_capacity(rows.len());
        for ch in rows {
            out.push(self.lazy_migrate_and_redact_channel(ch).await);
        }
        Ok(out)
    }

    async fn lazy_migrate_and_redact_channel(
        &self,
        mut ch: NotificationChannelRecord,
    ) -> NotificationChannelRecord {
        let target_key = format!("notif.{}.target", ch.id);
        let config_key = format!("notif.{}.config", ch.id);
        let mut db_target_update: Option<String> = None;
        let mut db_config_update: Option<Value> = None;

        if is_secret_bearing_channel_kind(&ch.kind)
            && !ch.target.trim().is_empty()
            && !ch.target.contains("[REDACTED]")
        {
            let raw_t = ch.target.trim().to_string();
            let redacted_t = redact_notif_target(&ch.kind, &raw_t);
            if redacted_t != raw_t {
                if self
                    .db
                    .get_vault_secret_blob(&target_key)
                    .await
                    .ok()
                    .flatten()
                    .is_none()
                {
                    if let Ok((ct, nonce)) = self.vault.seal(&target_key, &raw_t) {
                        let _ = self
                            .db
                            .upsert_vault_secret(
                                &target_key,
                                &ct,
                                &nonce,
                                &format!("Notification target ({})", ch.name),
                                &mask_secret_hint(&raw_t),
                            )
                            .await;
                    }
                }
                ch.target = redacted_t.clone();
                db_target_update = Some(redacted_t);
            }
        }

        let (cfg_secrets, redacted_cfg) = split_notif_config_secrets(&ch.config_json);
        if let Some(secret_obj) = cfg_secrets {
            if let Ok(payload_str) = serde_json::to_string(&secret_obj) {
                if self
                    .db
                    .get_vault_secret_blob(&config_key)
                    .await
                    .ok()
                    .flatten()
                    .is_none()
                {
                    if let Ok((ct, nonce)) = self.vault.seal(&config_key, &payload_str) {
                        let _ = self
                            .db
                            .upsert_vault_secret(
                                &config_key,
                                &ct,
                                &nonce,
                                &format!("Notification config secrets ({})", ch.name),
                                "sealed-config",
                            )
                            .await;
                    }
                }
            }
            ch.config_json = redacted_cfg.clone();
            db_config_update = Some(redacted_cfg);
        }

        if db_target_update.is_some() || db_config_update.is_some() {
            let cid = ch.id.clone();
            let _ = self
                .db
                .with_conn(move |conn| {
                    if let Some(ref t) = db_target_update {
                        conn.execute(
                            "UPDATE notification_channels SET target = ?2 WHERE id = ?1",
                            params![cid, t],
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    }
                    if let Some(ref cfg) = db_config_update {
                        let s = serde_json::to_string(cfg).unwrap_or_else(|_| "{}".to_string());
                        conn.execute(
                            "UPDATE notification_channels SET config_json = ?2 WHERE id = ?1",
                            params![cid, s],
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    }
                    Ok(())
                })
                .await;
        }
        ch
    }

    pub async fn delete_db_channel(&self, id: &str) -> Result<bool> {
        let cid = id.to_string();
        self.db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;

                let vault_key: Option<String> = tx
                    .query_row(
                        "SELECT vault_secret_key FROM notification_channels WHERE id = ?1",
                        params![&cid],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))?
                    .flatten();

                let n = tx
                    .execute(
                        "DELETE FROM notification_channels WHERE id = ?1",
                        params![&cid],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;

                if n > 0 {
                    if let Some(ref vk) = vault_key {
                        let owned_secret = format!("notif.{cid}.secret");
                        let owned_target = format!("notif.{cid}.target");
                        if vk == &owned_secret || vk == &owned_target {
                            let still_referenced: bool = tx
                                .query_row(
                                    "SELECT EXISTS(SELECT 1 FROM notification_channels WHERE vault_secret_key = ?1)
                                     OR EXISTS(SELECT 1 FROM racer_networks WHERE vault_secret_key = ?1)",
                                    params![vk],
                                    |row| row.get(0),
                                )
                                .map_err(|e| MonarrError::Database(e.to_string()))?;
                            if !still_referenced {
                                tx.execute("DELETE FROM secrets_vault WHERE key = ?1", params![vk])
                                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                            }
                        }
                    }
                    for owned_key in [format!("notif.{cid}.target"), format!("notif.{cid}.config")] {
                        let still_referenced: bool = tx
                            .query_row(
                                "SELECT EXISTS(SELECT 1 FROM notification_channels WHERE vault_secret_key = ?1)
                                 OR EXISTS(SELECT 1 FROM racer_networks WHERE vault_secret_key = ?1)",
                                params![&owned_key],
                                |row| row.get(0),
                            )
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        if !still_referenced {
                            tx.execute(
                                "DELETE FROM secrets_vault WHERE key = ?1",
                                params![&owned_key],
                            )
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        }
                    }
                }

                tx.commit()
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
            tier: None,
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
        let dry_run = self.cfg().dry_run;
        self.deliver_one_channel(&resolved, &notif, dry_run, None)
            .await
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
        let window = self.cfg().dedup_window_secs as f64;
        self.db
            .with_conn(move |conn| {
                let n = conn
                    .execute(PRUNE_DELIVERIES_SQL, params![keep, window])
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(n)
            })
            .await
    }

    // ---- Internal Delivery Pipeline ----

    fn is_deduped(&self, key: &str, now: DateTime<Utc>) -> bool {
        let window = self.cfg().dedup_window_secs;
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
        let db_channels = self.list_db_channels().await?;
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
        let cfg = self.cfg();
        for cfg_ch in &cfg.channels {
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
                allow_local: cfg_ch.allow_local || cfg.allow_private_targets,
                redacted_payload_mode: effective_redacted_payload_mode(
                    &cfg_ch.kind,
                    &cfg_ch.target,
                    None,
                ),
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
                        redacted_payload_mode: effective_redacted_payload_mode("email", "", None),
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
        let mut config_json = ch.config_json.clone();
        let target_key = format!("notif.{}.target", ch.id);
        let config_key = format!("notif.{}.config", ch.id);
        let mut target_restored_from_slot = false;

        if let Ok(Some(blob)) = self.db.get_vault_secret_blob(&target_key).await {
            if let Ok(plain) = self.vault.open(&target_key, &blob.ciphertext, &blob.nonce) {
                let s = plain.expose_secret().trim().to_string();
                if !s.is_empty() {
                    target = s;
                    target_restored_from_slot = true;
                }
            }
        }
        if let Ok(Some(blob)) = self.db.get_vault_secret_blob(&config_key).await {
            if let Ok(plain) = self.vault.open(&config_key, &blob.ciphertext, &blob.nonce) {
                if let Ok(sec_val) = serde_json::from_str::<Value>(plain.expose_secret()) {
                    merge_notif_config_secrets_into(&mut config_json, &sec_val);
                }
            }
        }
        if let Some(ref vk) = ch.vault_secret_key {
            if vk != &target_key {
                if let Ok(Some(blob)) = self.db.get_vault_secret_blob(vk).await {
                    if let Ok(plain) = self.vault.open(vk, &blob.ciphertext, &blob.nonce) {
                        let s = plain.expose_secret().trim().to_string();
                        if !target_restored_from_slot
                            && (ch.kind == "discord" || ch.kind == "slack" || ch.kind == "webhook")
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
        }
        // Fail-closed: DB channel config_json.allow_local may never override server policy.
        let allow_local = self.cfg().allow_private_targets;
        let explicit_redacted = config_json
            .get("redacted_payload_mode")
            .and_then(Value::as_bool);
        let redacted_payload_mode =
            effective_redacted_payload_mode(&ch.kind, &target, explicit_redacted);
        ResolvedChannel {
            id: ch.id.clone(),
            name: ch.name.clone(),
            kind: ch.kind.trim().to_ascii_lowercase(),
            target,
            secret,
            config_json,
            rate_limit_rpm: ch.rate_limit_rpm.max(1),
            allow_local,
            redacted_payload_mode,
            from_db: true,
        }
    }

    // The broadcast is a wakeup. A full outbound queue or a dead consumer
    // cannot lose committed imports. Cancellation drops this future with run().
    async fn import_worker(&self, wake: &tokio::sync::Notify, permits: &Semaphore) {
        let mut poll = tokio::time::interval(Duration::from_secs(5));
        poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            let _ = self.reconcile_held_import_effects().await;
            let ids = match self.db.due_import_effects().await {
                Ok(ids) => ids,
                Err(_) => {
                    warn!("could not load pending import notifications");
                    tokio::select! {
                        _ = wake.notified() => {},
                        _ = poll.tick() => {},
                    }
                    continue;
                }
            };
            if ids.len() == 16 {
                wake.notify_one();
            }
            for id in &ids {
                let Ok(_permit) = permits.acquire().await else {
                    return;
                };
                if self.dispatch_import(id).await.is_err() {
                    warn!("import notification deferred");
                    if self.db.defer_import_effect(id).await.is_err() {
                        break;
                    }
                }
            }
            if ids.is_empty() {
                tokio::select! {
                    _ = wake.notified() => {},
                    _ = poll.tick() => {},
                }
            }
        }
    }

    /// Reconciles held/uncertain import effects via per-recipient delivery state:
    /// advances confirmed recipients to `sent`/`done`, re-arms explicit retries
    /// only for unconfirmed targets, and leaves uncertain recipients visibly `held`.
    pub async fn reconcile_held_import_effects(&self) -> Result<usize> {
        let mut updated = 0;
        for (file, route, id, state) in self.db.confirmed_import_deliveries().await? {
            self.db
                .reconcile_import_recipient(&file, &route, &state, Some(&id), None)
                .await?;
            updated += 1;
        }
        Ok(updated)
    }

    async fn dispatch_import(&self, id: &str) -> Result<()> {
        let Some(event) = self.db.load_import_event(id).await? else {
            self.db
                .finish_import_effect(id, "held", Some("owner_changed"))
                .await?;
            return Ok(());
        };
        let Some(mut notif) = Self::format_structured_event(&event) else {
            self.db
                .finish_import_effect(id, "held", Some("unsupported"))
                .await?;
            return Ok(());
        };
        // Delivery history need not contain a source URL or a local mount path.
        notif.message = "Media file available".into();
        notif.dedup_key = Some(format!("import:{id}"));
        let dry_run = self.cfg().dry_run;
        let (channels, routes, policy_digest) =
            self.resolve_routes_and_policy(&notif, dry_run).await?;
        if !self
            .db
            .register_import_recipients(id, policy_digest, &routes)
            .await?
        {
            self.db
                .finish_import_effect(id, "held", Some("policy_changed"))
                .await?;
            return Ok(());
        }
        let prior_states: HashMap<String, String> = self
            .db
            .import_recipient_states(id)
            .await?
            .into_iter()
            .collect();

        let mut deliveries = Vec::with_capacity(channels.len());
        let mut newly_sent = Vec::with_capacity(channels.len());
        for (ch, route) in channels.iter().zip(&routes) {
            if matches!(
                prior_states.get(route).map(String::as_str),
                Some("sent" | "uncertain" | "failed" | "suppressed")
            ) {
                continue;
            }
            let delivery = self
                .deliver_one_channel(
                    ch,
                    &notif,
                    dry_run,
                    Some(DurableEffectClaim::Import(id, route)),
                )
                .await?;
            newly_sent.push((route.clone(), delivery.clone()));
            deliveries.push(delivery);
        }
        if channels.is_empty() {
            let _ = self
                .db
                .finish_import_effect(id, "suppressed", Some("no_matching_channel"))
                .await?;
            return Ok(());
        }
        if dry_run {
            if self.db.finish_import_effect(id, "preview", None).await? {
                self.publish_dispatched_deliveries(deliveries, dry_run);
            }
            return Ok(());
        }
        if deliveries
            .iter()
            .any(|r| r.attempts == 0 && matches!(r.status.as_str(), "rate_limited" | "failed"))
        {
            return self.db.defer_import_effect(id).await;
        }
        let mut to_publish = Vec::new();
        for (route, delivery) in newly_sent {
            let recipient_state = match delivery.status.as_str() {
                "sent" => "sent",
                "uncertain" => "uncertain",
                "retrying" => "retrying",
                _ => "failed",
            };
            let was_sent = prior_states.get(&route).map(String::as_str) == Some("sent");
            self.db
                .record_import_recipient_outcome(
                    id,
                    &route,
                    recipient_state,
                    Some(&delivery.id),
                    delivery.error_detail.as_deref(),
                )
                .await?;
            if !was_sent && recipient_state == "sent" {
                to_publish.push(delivery);
            }
        }
        self.publish_dispatched_deliveries(to_publish, dry_run);
        Ok(())
    }

    async fn resolve_routes_and_policy(
        &self,
        notif: &OutboundNotification,
        dry_run: bool,
    ) -> Result<(Vec<ResolvedChannel>, Vec<String>, [u8; 32])> {
        let mut channels = self.resolve_matching_channels(notif).await?;
        let mut routes = Vec::with_capacity(channels.len());
        for ch in &mut channels {
            if ch.kind == "email" && !ch.target.contains('@') {
                if let Some(adapter) = &self.email_adapter {
                    ch.target = adapter.default_recipients().await.join(",");
                }
            }
            let key =
                serde_json::to_vec(&(&ch.id, &ch.kind, &ch.target, &ch.config_json, ch.from_db))
                    .map_err(|e| MonarrError::Internal(e.to_string()))?;
            routes.push(hex::encode(Sha256::digest(key)));
        }
        let mut sorted = routes.clone();
        sorted.sort_unstable();
        let mut hash = Sha256::new();
        hash.update([u8::from(dry_run)]);
        for route in sorted {
            hash.update(route.as_bytes());
        }
        Ok((channels, routes, hash.finalize().into()))
    }

    #[allow(dead_code)]
    fn classify_durable_deliveries(
        &self,
        deliveries: &[NotificationDeliveryRecord],
        dry_run: bool,
    ) -> Option<(&'static str, Option<&'static str>)> {
        if deliveries
            .iter()
            .any(|r| r.attempts == 0 && matches!(r.status.as_str(), "rate_limited" | "failed"))
        {
            return None;
        }
        let res = if deliveries.is_empty() {
            ("suppressed", Some("no_matching_channel"))
        } else if dry_run {
            ("preview", None)
        } else if deliveries.iter().any(|r| r.status != "sent") {
            ("held", Some("check_delivery_history"))
        } else {
            ("done", None)
        };
        Some(res)
    }

    fn publish_dispatched_deliveries(
        &self,
        deliveries: Vec<NotificationDeliveryRecord>,
        dry_run: bool,
    ) {
        for delivery in deliveries {
            if dry_run || delivery.status == "sent" {
                self.events.publish(MonarrEvent::NotificationDispatched {
                    channel: delivery.channel_name,
                    event_kind: delivery.event_kind,
                    dry_run,
                    tier: None,
                    severity: Some(delivery.severity),
                    at: Utc::now(),
                });
            }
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
            out.push(self.deliver_one_channel(&ch, notif, dry_run, None).await?);
        }
        Ok(out)
    }

    async fn deliver_one_channel(
        &self,
        ch: &ResolvedChannel,
        notif: &OutboundNotification,
        dry_run: bool,
        effect_claim: Option<DurableEffectClaim<'_>>,
    ) -> Result<NotificationDeliveryRecord> {
        // Apply channel policy before either the delivery log or the SMTP/HTTP split.
        // Keep the original sanitized content only for the private dedup hash so that
        // unrelated redacted alerts do not suppress one another.
        let sanitized = sanitize_outbound_notification(notif);
        let prepared = prepare_outbound_notification_for_channel(ch, &sanitized);
        let notif = &prepared;
        let now = Utc::now();
        let db_channel_id = ch.from_db.then_some(ch.id.as_str());

        if dry_run {
            return self
                .record_delivery(
                    None,
                    effect_claim,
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

        let max_attempts = u32::from(self.cfg().max_retries.max(1));
        // Hash the effective destination and rendered notification, never
        // store endpoint secrets in the delivery key. A separate UUID makes
        // each intentionally repeated delivery unique after the dedup window.
        let key = serde_json::to_vec(&(
            "notification-v1",
            &ch.id,
            &ch.kind,
            &ch.target,
            &ch.config_json,
            &sanitized.event_kind,
            &sanitized.dedup_key,
            &sanitized.title,
            &sanitized.message,
            sanitized.severity,
            &sanitized.fields,
            &sanitized.mentions,
            &sanitized.poster_url,
            &sanitized.target_url,
            &sanitized.payload_override,
        ))
        .map_err(|e| MonarrError::Internal(e.to_string()))?;
        let scope = hex::encode(Sha256::digest(key));
        let claim_id = format!("{scope}-{}", Uuid::new_v4());
        let mut delivery = self
            .record_delivery(
                Some((&scope, &claim_id, notif.dedup_key.is_some())),
                effect_claim,
                db_channel_id,
                &ch.name,
                &ch.kind,
                &notif.event_kind,
                notif.severity,
                &notif.title,
                &notif.message,
                "uncertain",
                0,
                None,
                Some("delivery reserved, confirmation pending"),
                now,
                None,
            )
            .await?;
        if delivery.id != claim_id {
            // Only a durable event can reconstruct a recipient after restart.
            // A lost reply, missing deadline or altered payload is never a
            // basis to send another message.
            if effect_claim.is_none() || delivery.status != "retrying" {
                self.stats.deduped.fetch_add(1, Ordering::Relaxed);
                return Ok(delivery);
            }
            if delivery.attempts == 0
                || !matches!(delivery.http_status, Some(429 | 503))
                || delivery.retry_at.is_none()
                || !delivery.id.starts_with(&format!("{scope}-"))
            {
                delivery.status = "uncertain".into();
                delivery.error_detail = Some("Check the destination before sending again.".into());
                delivery.retry_at = None;
                self.update_delivery_row(&delivery).await?;
                return Ok(delivery);
            }
            if delivery.attempts >= max_attempts {
                delivery.status = "failed".into();
                delivery.retry_at = None;
                self.update_delivery_row(&delivery).await?;
                return Ok(delivery);
            }
            if delivery.retry_at.is_some_and(|at| at > Utc::now()) {
                return Ok(delivery);
            }
        }

        // A replay must not spend rate budget or consume a circuit probe.
        let (bucket, breaker) = self.guard_for_channel(&ch.id, ch.rate_limit_rpm);
        if let Err(until) = breaker.check_ready() {
            self.stats.circuit_open.fetch_add(1, Ordering::Relaxed);
            delivery.status = "failed".into();
            delivery.error_detail =
                Some(format!("circuit breaker open until {}", until.to_rfc3339()));
            self.update_delivery_row(&delivery).await?;
            return Ok(delivery);
        }
        if bucket.try_acquire().is_err() {
            self.stats.rate_limited.fetch_add(1, Ordering::Relaxed);
            delivery.status = "rate_limited".into();
            delivery.error_detail = Some("per-channel rate limit exceeded".into());
            self.update_delivery_row(&delivery).await?;
            return Ok(delivery);
        }

        let mut last_http_status: Option<u16> = None;
        let mut last_err: Option<String> = None;

        for attempt in delivery.attempts.saturating_add(1)..=max_attempts {
            if let Some(DurableEffectClaim::Availability(id, route)) = effect_claim {
                if let Some((status, reason)) = self
                    .availability_send_hold(id, route, ch, &sanitized)
                    .await?
                {
                    // Count only actual sends. In particular a 429/503 followed by revocation
                    // leaves the prior attempt and its response available for reconciliation.
                    delivery.status = status.into();
                    delivery.error_detail = Some(reason.into());
                    self.update_delivery_row(&delivery).await?;
                    return Ok(delivery);
                }
            }
            if !self.begin_delivery_attempt(&mut delivery).await? {
                // A concurrent wake won the claim. Never publish a stale outcome.
                return Err(MonarrError::Database(
                    "Notification attempt already claimed".into(),
                ));
            }
            match self.send_single_attempt(ch, notif, &delivery.id).await {
                SendOutcome::Success { status_code } => {
                    breaker.record_success();
                    self.stats.sent.fetch_add(1, Ordering::Relaxed);
                    let done_at = Utc::now();
                    delivery.status = "sent".to_string();
                    delivery.http_status = status_code;
                    delivery.error_detail = None;
                    delivery.delivered_at = Some(done_at);
                    self.update_delivery_row(&delivery).await?;
                    if ch.from_db {
                        self.update_channel_health(&ch.id, true, None, done_at)
                            .await;
                    }
                    return Ok(delivery);
                }
                SendOutcome::Uncertain(status) => {
                    let prefix = status
                        .map(|code| format!("HTTP {code}, "))
                        .unwrap_or_default();
                    let reason = format!("{prefix}delivery unconfirmed, reconcile with the receiver before resending");
                    breaker.record_failure(&reason);
                    self.stats.failed.fetch_add(1, Ordering::Relaxed);
                    delivery.http_status = status;
                    delivery.error_detail = Some(reason.clone());
                    self.update_delivery_row(&delivery).await?;
                    if ch.from_db {
                        self.update_channel_health(&ch.id, false, Some(&reason), Utc::now())
                            .await;
                    }
                    return Ok(delivery);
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
                    self.update_delivery_row(&delivery).await?;
                    if ch.from_db {
                        self.update_channel_health(&ch.id, false, Some(&clean), Utc::now())
                            .await;
                    }
                    return Ok(delivery);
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
                        let shift = (attempt - 1).min(4);
                        let exp_backoff = self.retry_base_delay.saturating_mul(1u32 << (shift * 2));
                        let capped_exp = exp_backoff.min(Duration::from_secs(30));
                        let sleep_dur = retry_after.unwrap_or(capped_exp);
                        // Never shorten the receiver's refusal period. Durable
                        // work can release its worker for a longer wait.
                        if sleep_dur > Duration::from_secs(MAX_RETRY_AFTER_SECS)
                            && (effect_claim.is_none() || sleep_dur > Duration::from_secs(86_400))
                        {
                            break;
                        }
                        let delay = sleep_dur.max(Duration::from_millis(1));
                        let due = Utc::now()
                            .timestamp_millis()
                            .saturating_add(delay.as_millis() as i64);
                        delivery.retry_at = DateTime::from_timestamp_millis(due);
                        self.update_delivery_row(&delivery).await?;
                        // Imports already have a persistent scheduler. Release
                        // the worker so later files and recipients can proceed.
                        if matches!(effect_claim, Some(DurableEffectClaim::Import(..)))
                            || (effect_claim.is_some()
                                && delay > Duration::from_secs(MAX_RETRY_AFTER_SECS))
                        {
                            return Ok(delivery);
                        }
                        tokio::time::sleep(delay).await;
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
        self.update_delivery_row(&delivery).await?;
        if ch.from_db {
            self.update_channel_health(&ch.id, false, Some(&clean_err), Utc::now())
                .await;
        }
        Ok(delivery)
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
            let recipient_override = ch.email_recipients().map(ToOwned::to_owned);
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
                // An adapter error can occur after SMTP has accepted the message.
                Err(_) => SendOutcome::Uncertain(None),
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

        let timeout_secs = self.cfg().request_timeout_secs.clamp(2, 60);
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
                // A timeout or lost response does not prove the receiver
                // rejected the POST. Preserve the original claim for review.
                return SendOutcome::Uncertain(None);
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
            .and_then(|s| {
                let value = s.trim();
                value
                    .parse::<u64>()
                    .ok()
                    .map(Duration::from_secs)
                    .or_else(|| {
                        let until = DateTime::parse_from_rfc2822(value).ok()?;
                        (until.with_timezone(&Utc) - Utc::now()).to_std().ok()
                    })
            });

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

        if code == 408 || (status.is_server_error() && code != 503) {
            SendOutcome::Uncertain(Some(code))
        } else if matches!(code, 429 | 503) {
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
        // Scope, row ID, and whether the caller named the event with a dedup key.
        claim: Option<(&str, &str, bool)>,
        effect_claim: Option<DurableEffectClaim<'_>>,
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
    ) -> Result<NotificationDeliveryRecord> {
        let rec = NotificationDeliveryRecord {
            id: claim
                .map(|(_, id, _)| id.to_owned())
                .unwrap_or_else(|| Uuid::new_v4().to_string()),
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
            retry_at: None,
            last_attempt_at: None,
            created_at,
            delivered_at,
        };
        let scope = claim.map(|(scope, _, keyed)| (format!("{scope}-*"), keyed));
        let effect_claim = effect_claim.map(|c| match c {
            DurableEffectClaim::Import(id, channel) => {
                OwnedEffectClaim::Import(id.to_owned(), channel.to_owned())
            }
            DurableEffectClaim::Availability(id, channel) => {
                OwnedEffectClaim::Availability(id.to_owned(), channel.to_owned())
            }
        });
        let window = self.cfg().dedup_window_secs;
        self.db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(monarr_db::rusqlite::TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                if let Some(OwnedEffectClaim::Import(file, channel)) = effect_claim {
                    // Claim the durable destination in the same transaction as its
                    // delivery. A crash after remote acceptance leaves it uncertain.
                    let authorized: bool = tx.query_row(
                        "SELECT EXISTS(SELECT 1 FROM import_effects e
                         JOIN media_files f ON f.id=e.media_file_id AND f.superseded=0
                            AND e.catalog_item_id=f.catalog_item_id AND e.imported_at=f.imported_at
                         JOIN media_file_revisions r ON r.media_file_id=f.id AND r.sha256=e.revision
                         JOIN catalog_items c ON c.id=e.catalog_item_id AND c.kind=e.kind
                         WHERE e.media_file_id=?1 AND e.state='pending' AND e.policy_digest IS NOT NULL
                           AND NOT monarr_restricted_kind(c.kind))",
                        [&file], |r| r.get(0),
                    ).map_err(|e| MonarrError::Database(e.to_string()))?;
                    if !authorized {
                        return Err(MonarrError::Policy("import no longer eligible".into()));
                    }
                    let sql = format!(
                        "{DELIVERY_SELECT_SQL} WHERE id=(SELECT delivery_id FROM import_notification_claims
                         WHERE media_file_id=?1 AND channel_digest=?2)"
                    );
                    let previous = tx.query_row(&sql, params![file,channel], map_delivery_row)
                        .optional().map_err(|e| MonarrError::Database(e.to_string()))?;
                    if let Some(previous) = previous {
                        // Only local gates with no network attempt can be retried.
                        if previous.attempts != 0 || !matches!(previous.status.as_str(), "failed" | "rate_limited") {
                            return Ok(previous);
                        }
                        tx.execute("DELETE FROM import_notification_claims WHERE delivery_id=?1", [previous.id])
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                    }
                    tx.execute(
                        "INSERT INTO import_notification_claims(media_file_id,channel_digest,delivery_id)
                         VALUES (?1,?2,?3)", params![file,channel,rec.id],
                    ).map_err(|e| MonarrError::Database(e.to_string()))?;
                } else if let Some(OwnedEffectClaim::Availability(effect_id, channel)) = effect_claim {
                    let authorized =
                        availability::query_eligible_availability_event(&tx, &effect_id, true)?
                            .is_some();
                    if !authorized {
                        return Err(MonarrError::Policy("availability notification no longer eligible".into()));
                    }
                    let sql = format!(
                        "{DELIVERY_SELECT_SQL} WHERE id=(SELECT delivery_id FROM request_availability_notification_claims
                         WHERE effect_id=?1 AND channel_digest=?2)"
                    );
                    let previous = tx.query_row(&sql, params![effect_id, channel], map_delivery_row)
                        .optional().map_err(|e| MonarrError::Database(e.to_string()))?;
                    if let Some(previous) = previous {
                        // Only local gates with no network attempt can be retried.
                        if previous.attempts != 0 || !matches!(previous.status.as_str(), "failed" | "rate_limited") {
                            return Ok(previous);
                        }
                        tx.execute(
                            "DELETE FROM request_availability_notification_claims WHERE delivery_id=?1",
                            [previous.id],
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    }
                    tx.execute(
                        "INSERT INTO request_availability_notification_claims(effect_id,channel_digest,delivery_id)
                         VALUES (?1,?2,?3)",
                        params![effect_id, channel, rec.id],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                } else if let Some((scope, keyed)) = scope {
                    // A dedup key names one event, so an unconfirmed delivery of it is never
                    // repeated. Without a key the same text can be a new event, and only the
                    // latest delivery inside the window suppresses it.
                    let order = if keyed {
                        "(status='sent') ASC, created_at DESC"
                    } else {
                        "COALESCE(delivered_at, created_at) DESC"
                    };
                    let sql = format!(
                        "{DELIVERY_SELECT_SQL} WHERE id GLOB ?1
                        AND status IN ('uncertain','retrying','sent')
                        ORDER BY {order} LIMIT 1"
                    );
                    let previous = tx
                        .query_row(&sql, [scope], map_delivery_row)
                        .optional()
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    if let Some(previous) = previous {
                        let elapsed = (created_at
                            - previous.delivered_at.unwrap_or(previous.created_at))
                        .num_seconds()
                        .max(0) as u64;
                        if (keyed && previous.status != "sent") || elapsed < window {
                            return Ok(previous);
                        }
                    }
                }
                let r = rec;
                tx.execute(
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
                // Never evict an unresolved send while pruning normal history.
                tx.execute(
                    PRUNE_DELIVERIES_SQL,
                    params![MAX_DELIVERY_HISTORY_ROWS as i64, window as f64],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(r)
            })
            .await
    }

    /// The immutable ID and monotonic attempt number form the send claim.
    /// A crash from this commit through receipt persistence is ambiguous.
    async fn begin_delivery_attempt(
        &self,
        delivery: &mut NotificationDeliveryRecord,
    ) -> Result<bool> {
        let id = delivery.id.clone();
        let generation = delivery.attempts;
        let previous_due = delivery.retry_at.map(|d| d.timestamp_millis());
        let started = Utc::now();
        let claimed = self
            .db
            .with_conn(move |conn| {
                conn.execute(
                    "UPDATE notification_deliveries
                 SET status='uncertain', attempts=attempts+1, last_attempt_at=?3,
                     http_status=NULL, retry_at_ms=NULL, error_detail='Awaiting confirmation'
                 WHERE id=?1 AND attempts=?2 AND (
                    (attempts=0 AND status='uncertain' AND retry_at_ms IS NULL) OR
                    (attempts>0 AND status='retrying' AND http_status IN (429,503)
                     AND retry_at_ms=?4 AND retry_at_ms<=?5))",
                    params![
                        id,
                        generation,
                        started.to_rfc3339(),
                        previous_due,
                        started.timestamp_millis()
                    ],
                )
                .map(|n| n == 1)
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await?;
        if claimed {
            delivery.attempts += 1;
            delivery.status = "uncertain".into();
            delivery.last_attempt_at = Some(started);
            delivery.retry_at = None;
            delivery.http_status = None;
            delivery.error_detail = None;
        }
        Ok(claimed)
    }

    async fn update_delivery_row(&self, rec: &NotificationDeliveryRecord) -> Result<()> {
        let r = rec.clone();
        self.db
            .with_conn(move |conn| {
                let due = if r.status == "retrying" {
                    r.retry_at.map(|d| d.timestamp_millis())
                } else {
                    None
                };
                let changed = conn
                    .execute(
                        "UPDATE notification_deliveries
                 SET status=?2, http_status=?4, error_detail=?5, delivered_at=?6, retry_at_ms=?7
                 WHERE id=?1 AND attempts=?3 AND status IN ('uncertain','retrying')",
                        params![
                            r.id,
                            r.status,
                            r.attempts,
                            r.http_status.map(i64::from),
                            r.error_detail,
                            r.delivered_at.map(|d| d.to_rfc3339()),
                            due
                        ],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                if changed != 1 {
                    return Err(MonarrError::Database("Notification attempt changed".into()));
                }
                Ok(())
            })
            .await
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
        if matches!(
            ev,
            MonarrEvent::FileImported { kind, .. }
                | MonarrEvent::MediaRequested { kind, .. }
                | MonarrEvent::MediaRequestUpdated { kind, .. }
                | MonarrEvent::MediaIssueReported { kind, .. }
                | MonarrEvent::MediaIssueResolved { kind, .. }
                | MonarrEvent::CatalogItemAdded { kind, .. }
                | MonarrEvent::CatalogItemDeleted { kind, .. }
                | MonarrEvent::TransferFailed {
                    kind: Some(kind),
                    ..
                }
                if kind.is_restricted()
        ) {
            return None;
        }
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
                if kind.is_restricted() {
                    return None;
                }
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
                let file_label = dest_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or("media");
                OutboundNotification {
                    event_kind: event_kind.into(),
                    severity: NotificationSeverity::Info,
                    title: if *is_upgrade {
                        format!("Upgraded {catalog_item_id}")
                    } else {
                        format!("Imported {catalog_item_id}")
                    },
                    message: format!("{file_label} (hardlinked={hardlinked})"),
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
            } => {
                if kind.is_restricted() {
                    return None;
                }
                OutboundNotification {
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
                }
            }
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
            MonarrEvent::CatalogItemAdded { kind, title, .. } => {
                if kind.is_restricted() {
                    return None;
                }
                OutboundNotification::simple(
                    "media_added",
                    format!("Added {}: {title}", kind.as_str()),
                    format!("Catalog item added: {title}"),
                )
            }
            MonarrEvent::CatalogItemDeleted {
                kind,
                title,
                deleted_files,
                ..
            } => {
                if kind.is_restricted() {
                    return None;
                }
                OutboundNotification::simple(
                    "media_deleted",
                    format!("Deleted {}: {title}", kind.as_str()),
                    format!("Removed from catalog (deleted_files={deleted_files})"),
                )
            }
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
            MonarrEvent::SwarmAlert {
                tier,
                severity,
                category,
                title,
                message,
                info_hash,
                dedup_key,
                ..
            } => {
                let mut fields = vec![
                    NotificationField {
                        name: "Tier".into(),
                        value: tier.as_str().to_string(),
                        inline: true,
                    },
                    NotificationField {
                        name: "Category".into(),
                        value: sanitize_untrusted_notification_text(category),
                        inline: true,
                    },
                ];
                if let Some(hash) = info_hash {
                    fields.push(NotificationField {
                        name: "Ref".into(),
                        value: sanitize_untrusted_notification_text(hash),
                        inline: true,
                    });
                }
                OutboundNotification {
                    event_kind: format!("swarm_{}", tier.as_str()),
                    severity: *severity,
                    tier: Some(*tier),
                    title: sanitize_untrusted_notification_text(title),
                    message: sanitize_untrusted_notification_text(message),
                    fields,
                    tags: vec!["swarm".into(), tier.as_str().into()],
                    dedup_key: dedup_key.clone(),
                    ..OutboundNotification::simple("", "", "")
                }
            }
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
                "allowed_mentions": { "parse": [] },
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
            let esc_title = escape_html(&notif.title);
            let esc_msg = escape_html(&notif.message);
            let esc_event = escape_html(&notif.event_kind);
            let mut section = json!({
                "type": "section",
                "text": {
                    "type": "mrkdwn",
                    "verbatim": true,
                    "text": format!("*{esc_title}*\n{esc_msg}")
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
                            "verbatim": true,
                            "text": format!("*{}*\n{}", escape_html(&f.name), escape_html(&f.value))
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
                    "verbatim": true,
                    "text": format!("Monarr · `{esc_event}` · {}", now.to_rfc3339())
                }]
            }));
            let payload = json!({
                "text": format!("{esc_title}: {esc_msg}"),
                "blocks": blocks,
                "attachments": [{
                    "color": color,
                    "fallback": format!("{esc_title}: {esc_msg}"),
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
            let clean_title: String = notif
                .title
                .chars()
                .filter(|c| !matches!(c, '\r' | '\n'))
                .collect();
            let header_title = if clean_title.is_ascii() {
                clean_title
            } else {
                use base64::Engine as _;
                let b64 = base64::engine::general_purpose::STANDARD.encode(clean_title.as_bytes());
                format!("=?UTF-8?B?{b64}?=")
            };
            let clean_tags: String = notif
                .event_kind
                .chars()
                .filter(|c| !matches!(c, '\r' | '\n'))
                .collect();
            headers.push(("Title".to_string(), header_title));
            let prio = match notif.severity {
                NotificationSeverity::Error => "high",
                NotificationSeverity::Warning => "default",
                NotificationSeverity::Info => "default",
                NotificationSeverity::Debug => "low",
            };
            headers.push(("Priority".to_string(), prio.to_string()));
            headers.push(("Tags".to_string(), clean_tags));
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
                    },
                    "allowed_mentions": { "parse": [] },
                },
                "allowed_mentions": { "parse": [] },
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
        // The short names are what the Sonarr and Radarr endpoints used to store.
        "mediagrabbed" | "media_grabbed" | "grab" | "ongrab" | "release_grabbed" => "media_grabbed",
        "fileimported" | "file_imported" | "media_imported" | "import" | "imported"
        | "download" | "ondownload" => "file_imported",
        "mediaupgraded" | "media_upgraded" | "upgrade" | "onupgrade" => "media_upgraded",
        "mediadeleted" | "media_deleted" | "delete" | "moviedelete" | "onmoviedelete" => {
            "media_deleted"
        }
        "transferfailed" | "transfer_failed" => "transfer_failed",
        "issuereported" | "issue_reported" => "issue_reported",
        "issueresolved" | "issue_resolved" => "issue_resolved",
        "healthwarning" | "health_warning" | "indexer_health" | "health" | "onhealthissue"
        | "health_issue" => "health_warning",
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
        let db_channels = self.list_db_channels().await?;
        let deliveries = self.list_deliveries(None, 25).await.unwrap_or_default();
        let cfg = self.cfg();
        Ok(json!({
            "dry_run": cfg.dry_run,
            "configured_channels": cfg.channels.len() + db_channels.len(),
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
        let wake = tokio::sync::Notify::new();
        let avail_wake = tokio::sync::Notify::new();
        let imports = self.import_worker(&wake, &sem);
        let avail = self.availability_worker(&avail_wake, &sem);
        tokio::pin!(imports);
        tokio::pin!(avail);

        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = &mut imports => break,
                _ = &mut avail => break,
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
                            if let Err(err) = eng.dispatch_structured(notif, None).await {
                                warn!(error = %err, "notification dispatch held");
                            }
                        });
                    }
                }
                recv = rx.recv() => {
                    match recv {
                        Ok(MonarrEvent::SwarmAlert {
                            tier,
                            severity,
                            category,
                            title,
                            message,
                            info_hash,
                            dedup_key,
                            at,
                        }) => {
                            let fp = swarm_alert_fingerprint(
                                tier,
                                severity,
                                &category,
                                &title,
                                &message,
                                info_hash.as_deref(),
                                dedup_key.as_deref(),
                                at,
                            );
                            if !self.take_routed_swarm_alert(&fp) {
                                let permit_res = tokio::select! {
                                    _ = cancel.cancelled() => break,
                                    res = Arc::clone(&sem).acquire_owned() => res,
                                };
                                if let Ok(permit) = permit_res {
                                    let router = self.swarm_alert_router();
                                    tokio::spawn(async move {
                                        let _permit = permit;
                                        if let Err(err) = router
                                            .dispatch_alert_inner(
                                                tier,
                                                severity,
                                                &category,
                                                &title,
                                                &message,
                                                info_hash,
                                                dedup_key,
                                                None,
                                                false,
                                            )
                                            .await
                                        {
                                            warn!(error = %err, "swarm alert routing failed");
                                        }
                                    });
                                }
                            }
                        }
                        Ok(MonarrEvent::FileImported { media_file_id: Some(_), .. }) => wake.notify_one(),
                        Ok(MonarrEvent::MediaRequestUpdated { actor: Some(ref actor), .. })
                            if actor == "availability_sync" => avail_wake.notify_one(),
                        Ok(ev) => {
                            if let Some(notif) = Self::format_structured_event(&ev) {
                                self.enqueue_structured(notif);
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            wake.notify_one();
                            avail_wake.notify_one();
                        }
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
    created_at, delivered_at, retry_at_ms, last_attempt_at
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
        retry_at: row
            .get::<_, Option<i64>>(14)?
            .and_then(DateTime::from_timestamp_millis),
        last_attempt_at: row.get::<_, Option<String>>(15)?.map(|s| parse_dt(&s)),
    })
}

// ---- SSRF Validation & Redaction ----

const NOTIF_SECRET_CONFIG_KEYS: &[&str] = &[
    "urls",
    "token",
    "bot_token",
    "user_key",
    "app_token",
    "api_key",
    "apikey",
    "secret",
    "password",
    "webhook_url",
    "access_token",
    "user",
];

fn is_secret_bearing_channel_kind(kind: &str) -> bool {
    matches!(
        kind,
        "discord"
            | "slack"
            | "telegram"
            | "pushover"
            | "gotify"
            | "apprise"
            | "webhook"
            | "ntfy"
            | "notifiarr"
    )
}

fn redact_telegram_bot_token(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(pos) = rest.find("bot") {
        let after_bot = &rest[pos + 3..];
        let digits_len = after_bot.bytes().take_while(|b| b.is_ascii_digit()).count();
        if digits_len > 0 && after_bot.as_bytes().get(digits_len) == Some(&b':') {
            let tok_start = digits_len + 1;
            let tok_len = after_bot[tok_start..]
                .bytes()
                .take_while(|b| !matches!(b, b'/' | b'?' | b'#' | b'&' | b' ' | b'\t'))
                .count();
            if tok_len > 0 {
                out.push_str(&rest[..pos + 3 + tok_start]);
                out.push_str("[REDACTED]");
                rest = &after_bot[tok_start + tok_len..];
                continue;
            }
        }
        out.push_str(&rest[..pos + 3]);
        rest = after_bot;
    }
    out.push_str(rest);
    out
}

fn redact_slack_services_path(raw: &str) -> String {
    if let Some(idx) = raw.find("/services/") {
        let after = &raw[idx + "/services/".len()..];
        let mut parts = after.split('/');
        if let (Some(t), Some(b), Some(x)) = (parts.next(), parts.next(), parts.next()) {
            if !t.is_empty() && !b.is_empty() && !x.is_empty() {
                let tail_start = idx + "/services/".len() + t.len() + 1 + b.len() + 1;
                let x_end = x.find(['?', '#', '&']).unwrap_or(x.len());
                let mut out = String::with_capacity(raw.len());
                out.push_str(&raw[..tail_start]);
                out.push_str("[REDACTED]");
                out.push_str(&raw[tail_start + x_end..]);
                return out;
            }
        }
    }
    raw.to_string()
}

fn redact_notif_target(kind: &str, raw: &str) -> String {
    if !is_secret_bearing_channel_kind(kind) {
        return raw.to_string();
    }
    let step1 = redact_url_secrets(raw);
    let step2 = redact_telegram_bot_token(&step1);
    let step3 = redact_slack_services_path(&step2);
    if step3.contains("/webhooks/") && !step3.contains("[REDACTED]") {
        if let Some(idx) = step3.find("/webhooks/") {
            let after = &step3[idx + "/webhooks/".len()..];
            if let Some((wid, tok)) = after.split_once('/') {
                let tok_end = tok.find(['/', '?', '#', '&']).unwrap_or(tok.len());
                if !wid.is_empty() && tok_end > 0 {
                    let start = idx + "/webhooks/".len() + wid.len() + 1;
                    return format!("{}[REDACTED]{}", &step3[..start], &step3[start + tok_end..]);
                }
            }
        }
    }
    step3
}

fn is_redacted_value(val: &Value) -> bool {
    match val {
        Value::String(s) => s.contains("[REDACTED]"),
        Value::Array(arr) => arr
            .iter()
            .any(|v| v.as_str().is_some_and(|s| s.contains("[REDACTED]"))),
        _ => false,
    }
}

fn notif_config_has_redacted(cfg: &Value) -> bool {
    cfg.as_object().is_some_and(|obj| {
        NOTIF_SECRET_CONFIG_KEYS
            .iter()
            .any(|k| obj.get(*k).is_some_and(is_redacted_value))
    })
}

fn split_notif_config_secrets(cfg: &Value) -> (Option<Value>, Value) {
    let mut stored = cfg.clone();
    let mut secrets = serde_json::Map::new();
    if let Some(obj) = stored.as_object_mut() {
        for &k in NOTIF_SECRET_CONFIG_KEYS {
            if let Some(val) = obj.get_mut(k) {
                match val {
                    Value::String(s) if !s.trim().is_empty() && !s.contains("[REDACTED]") => {
                        secrets.insert(k.to_string(), Value::String(s.clone()));
                        *s = "[REDACTED]".to_string();
                    }
                    Value::Array(arr)
                        if arr.iter().any(|item| {
                            item.as_str()
                                .is_some_and(|s| !s.trim().is_empty() && !s.contains("[REDACTED]"))
                        }) =>
                    {
                        secrets.insert(k.to_string(), Value::Array(arr.clone()));
                        for item in arr.iter_mut() {
                            if let Some(s) = item.as_str() {
                                if !s.trim().is_empty() {
                                    *item = Value::String("[REDACTED]".to_string());
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    if secrets.is_empty() {
        (None, stored)
    } else {
        (Some(Value::Object(secrets)), stored)
    }
}

fn redact_notif_config_json(cfg: &Value) -> Value {
    split_notif_config_secrets(cfg).1
}

fn merge_notif_config_secret_updates(prev: &Value, incoming: &Value) -> Value {
    let mut merged = prev.as_object().cloned().unwrap_or_default();
    if let Some(obj) = incoming.as_object() {
        for &k in NOTIF_SECRET_CONFIG_KEYS {
            if let Some(val) = obj.get(k) {
                match val {
                    Value::String(s) if !s.trim().is_empty() && !s.contains("[REDACTED]") => {
                        merged.insert(k.to_string(), Value::String(s.clone()));
                    }
                    Value::Array(arr)
                        if !arr
                            .iter()
                            .any(|v| v.as_str().is_some_and(|s| s.contains("[REDACTED]"))) =>
                    {
                        merged.insert(k.to_string(), Value::Array(arr.clone()));
                    }
                    _ => {}
                }
            }
        }
    }
    Value::Object(merged)
}

fn merge_notif_config_secrets_into(target: &mut Value, secrets: &Value) {
    if let (Some(dst), Some(src)) = (target.as_object_mut(), secrets.as_object()) {
        for (k, v) in src {
            let needs_restore = dst.get(k).is_none_or(is_redacted_value);
            if needs_restore {
                dst.insert(k.clone(), v.clone());
            }
        }
    }
}

fn redact_kv_secrets_in_text(raw: &str) -> String {
    const SENSITIVE_KEYS: &[&str] = &[
        "passkey",
        "apikey",
        "api_key",
        "token",
        "access_token",
        "refresh_token",
        "secret",
        "webhook_secret",
        "password",
        "passwd",
        "authkey",
    ];
    let mut out = String::with_capacity(raw.len());
    let mut i = 0;
    let bytes = raw.as_bytes();
    while i < bytes.len() {
        let rest = &raw[i..];
        // Redact `Bearer <secret>` / `Basic <secret>`
        let lower_prefix: String = rest
            .chars()
            .take(7)
            .collect::<String>()
            .to_ascii_lowercase();
        let auth_prefix_len = if lower_prefix.starts_with("bearer ") {
            Some(7)
        } else if lower_prefix.starts_with("basic ") {
            Some(6)
        } else {
            None
        };
        if let Some(plen) = auth_prefix_len {
            let boundary = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
            if boundary {
                out.push_str(&rest[..plen]);
                let val_start = i + plen;
                let mut val_end = val_start;
                while val_end < bytes.len()
                    && !bytes[val_end].is_ascii_whitespace()
                    && !matches!(bytes[val_end], b',' | b';' | b')' | b'"' | b'\'')
                {
                    val_end += 1;
                }
                if val_end > val_start {
                    out.push_str("[REDACTED]");
                    i = val_end;
                    continue;
                }
            }
        }
        // Redact `key=value` / `key: value` for sensitive keys
        let mut matched = false;
        if i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_') {
            for key in SENSITIVE_KEYS {
                let klen = key.len();
                if rest.len() > klen
                    && rest.is_char_boundary(klen)
                    && rest[..klen].eq_ignore_ascii_case(key)
                {
                    let sep = bytes[i + klen];
                    if sep == b'=' || sep == b':' {
                        let mut val_start = i + klen + 1;
                        while val_start < bytes.len() && bytes[val_start] == b' ' {
                            val_start += 1;
                        }
                        let mut val_end = val_start;
                        while val_end < bytes.len()
                            && !bytes[val_end].is_ascii_whitespace()
                            && !matches!(
                                bytes[val_end],
                                b'&' | b',' | b';' | b')' | b']' | b'}' | b'"' | b'\''
                            )
                        {
                            val_end += 1;
                        }
                        if val_end > val_start {
                            out.push_str(&raw[i..val_start]);
                            out.push_str("[REDACTED]");
                            i = val_end;
                            matched = true;
                            break;
                        }
                    }
                }
            }
        }
        if !matched {
            let ch = rest.chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn sanitize_notification_text(raw: &str) -> String {
    let urls_redacted = redact_embedded_urls(raw);
    let json_redacted = monarr_core::redact_audit_detail(&urls_redacted);
    redact_kv_secrets_in_text(&json_redacted)
}

fn sanitize_outbound_notification(notif: &OutboundNotification) -> OutboundNotification {
    let mut clean = notif.clone();
    clean.title = sanitize_notification_text(&clean.title);
    clean.message = sanitize_notification_text(&clean.message);
    for field in &mut clean.fields {
        field.value = sanitize_notification_text(&field.value);
    }
    if let Some(ref mut u) = clean.poster_url {
        *u = redact_url_secrets(u);
    }
    if let Some(ref mut u) = clean.target_url {
        *u = redact_url_secrets(u);
    }
    clean
}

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
pub(crate) use tests::{import_channels, spawn_mock_receiver, CapturedRequests};

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use monarr_core::config::NotificationChannelConfig;
    use monarr_core::SecretString;
    use std::sync::atomic::AtomicUsize;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;
    use tokio::sync::Mutex as AsyncMutex;

    /// `(request_path, headers, body)` captured by the mock receiver.
    pub(crate) type CapturedRequests =
        Arc<AsyncMutex<Vec<(String, HashMap<String, String>, Vec<u8>)>>>;

    pub(crate) async fn spawn_mock_receiver(
    ) -> (std::net::SocketAddr, CapturedRequests, Arc<AtomicUsize>) {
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
                    if path == "lost-import" {
                        // Accept the complete POST, then lose its HTTP response.
                        cap.lock().await.push((path, headers, body));
                        drop(stream);
                    } else if path == "timeout" {
                        cap.lock().await.push((path, headers, body));
                        tokio::time::sleep(Duration::from_secs(5)).await;
                    } else if path == "fail" {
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

    async fn import_fixture(db: &Database, dir: &std::path::Path, id: &str) -> MonarrEvent {
        let now = Utc::now();
        db.upsert_catalog_item(&monarr_core::CatalogItem {
            id: "series".into(),
            kind: monarr_core::MediaKind::Tv,
            title: "Series".into(),
            year: None,
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: dir.into(),
            status: "available".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
        let path = dir.join(format!("{id}.mkv"));
        std::fs::write(&path, b"video").unwrap();
        #[cfg(unix)]
        let (dev, ino) = {
            use std::os::unix::fs::MetadataExt;
            let meta = std::fs::metadata(&path).unwrap();
            (meta.dev(), meta.ino())
        };
        #[cfg(not(unix))]
        let (dev, ino) = (0, 0);
        let id = db
            .insert_media_file(&monarr_db::MediaFileEntry {
                id: id.to_string(),
                catalog_item_id: "series".into(),
                path: path.clone(),
                size_bytes: 5,
                dev,
                ino,
                quality_label: "web".into(),
                score: 1,
                source_info_hash: None,
                imported_at: now,
            })
            .await
            .unwrap();
        MonarrEvent::FileImported {
            catalog_item_id: "series".into(),
            kind: monarr_core::MediaKind::Tv,
            source_path: "https://private.invalid/?token=never-save-this".into(),
            dest_path: path,
            media_file_id: Some(id),
            hardlinked: false,
            is_upgrade: false,
            quality_label: None,
            release_group: None,
            custom_format_score: None,
            season: Some(1),
            episode: Some(2),
            at: now,
        }
    }

    pub(crate) fn import_channels(addr: std::net::SocketAddr) -> NotificationsModuleConfig {
        NotificationsModuleConfig {
            dry_run: false,
            dedup_window_secs: 0,
            max_retries: 1,
            channels: ["first", "second"]
                .into_iter()
                .map(|name| NotificationChannelConfig {
                    name: name.into(),
                    kind: "webhook".into(),
                    enabled: true,
                    allow_local: true,
                    target: format!("http://{addr}/{name}"),
                    webhook_secret: None,
                })
                .collect(),
            ..Default::default()
        }
    }

    async fn import_state(db: &Database, id: &'static str) -> String {
        db.with_conn(move |c| {
            c.query_row(
                "SELECT state FROM import_effects WHERE media_file_id=?1",
                [id],
                |r| r.get(0),
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn import_effect_recovers_lost_broadcast_lag_and_independent_sibling_files() {
        let (addr, received, _) = spawn_mock_receiver().await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("imports.db");
        let db = Database::open(&path).unwrap();
        let event = import_fixture(&db, dir.path(), "one").await;
        db.with_conn(|conn| Database::reserve_import_effect(conn, "one"))
            .await
            .unwrap();
        assert!(db
            .reserved_import_events("series")
            .await
            .unwrap()
            .contains("one"));
        assert!(db.due_import_effects().await.unwrap().is_empty());
        db.record_import_event(&event).await.unwrap();
        assert!(db
            .reserved_import_events("series")
            .await
            .unwrap()
            .is_empty());
        drop(db);

        let db = Database::open(&path).unwrap();
        let bus = EventBus::new(64);
        let engine = NotificationsEngine::new(import_channels(addr), db.clone(), bus.clone());
        let cancel = CancellationToken::new();
        let worker = {
            let cancel = cancel.clone();
            tokio::spawn(async move { engine.run(cancel).await })
        };
        let wait = |id: &'static str| {
            let db = db.clone();
            async move {
                tokio::time::timeout(Duration::from_secs(3), async {
                    while import_state(&db, id).await != "done" {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .unwrap();
            }
        };
        wait("one").await;
        assert_eq!(received.lock().await.len(), 2);
        db.record_import_event(&event).await.unwrap();
        bus.publish(event.clone());
        bus.publish(event);
        let sibling = import_fixture(&db, dir.path(), "two").await;
        db.record_import_event(&sibling).await.unwrap();
        // Flood a current-thread broadcast before the consumer next polls.
        bus.publish(sibling);
        for _ in 0..130 {
            bus.publish(MonarrEvent::NotificationDispatched {
                channel: "ignored".into(),
                event_kind: "fixture".into(),
                dry_run: true,
                tier: None,
                severity: None,
                at: Utc::now(),
            });
        }
        wait("two").await;
        cancel.cancel();
        worker.await.unwrap().unwrap();
        let captures = received.lock().await;
        assert_eq!(captures.len(), 4);
        assert!(captures
            .iter()
            .all(|(_, _, body)| !String::from_utf8_lossy(body).contains("never-save-this")));
    }

    #[tokio::test]
    async fn import_effect_restarts_at_the_retry_deadline_with_one_generation() -> Result<()> {
        let (addr, received, calls) = spawn_mock_receiver().await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("retry.db");
        let db = Database::open(&path)?;
        db.record_import_event(&import_fixture(&db, dir.path(), "retry").await)
            .await?;
        let mut cfg = import_channels(addr);
        cfg.channels.truncate(1);
        cfg.channels[0].target = format!("http://{addr}/flaky");
        cfg.max_retries = 3;
        let engine = NotificationsEngine::new(cfg.clone(), db.clone(), EventBus::default())
            .with_retry_base_delay(Duration::from_secs(30));
        engine.dispatch_import("retry").await?;
        let before = engine.list_deliveries(None, 1).await?.pop().unwrap();
        assert_eq!(before.status, "retrying");
        assert_eq!(before.http_status, Some(503));
        assert_eq!(before.attempts, 1);
        assert!(before.retry_at > before.last_attempt_at);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        drop((engine, db));
        let db = Database::open(&path)?;
        let engine = NotificationsEngine::new(cfg, db.clone(), EventBus::default());
        assert!(db.due_import_effects().await?.is_empty());
        // Even a duplicate wake before the deadline spends no rate budget.
        engine.dispatch_import("retry").await?;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(db.due_import_effects().await?.is_empty());
        db.with_conn(|c| {
            c.execute_batch(
                "UPDATE notification_deliveries SET retry_at_ms=0 WHERE status='retrying';",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await?;
        assert_eq!(db.due_import_effects().await?, vec!["retry"]);
        engine.dispatch_import("retry").await?;
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(received.lock().await.len(), 1);
        let mut after = engine.list_deliveries(None, 1).await?.pop().unwrap();
        assert_eq!(after.id, before.id);
        assert_eq!(after.attempts, 2);
        assert_eq!(after.status, "sent");
        assert!(after.retry_at.is_none());
        assert!(!engine.begin_delivery_attempt(&mut after).await?);
        assert!(engine.update_delivery_row(&before).await.is_err());
        assert_eq!(import_state(&db, "retry").await, "done");
        Ok(())
    }

    #[tokio::test]
    async fn import_effect_confirmed_receipt_advances_behind_manual_holds() -> Result<()> {
        let db = Database::open_in_memory()?;
        db.with_conn(|c| c.execute_batch(
            "WITH RECURSIVE n(v) AS(VALUES(1) UNION ALL SELECT v+1 FROM n WHERE v<33)
             INSERT INTO import_effects(media_file_id,catalog_item_id,kind,revision,imported_at,state,reason,updated_at)
             SELECT printf('%02d',v),'series','tv',zeroblob(32),'now','held','smtp_unconfirmed',v FROM n;
             UPDATE import_effects SET reason='check_delivery_history' WHERE media_file_id='33';
             INSERT INTO notification_deliveries(id,channel_name,channel_kind,event_kind,title,message,status,attempts,created_at)
             VALUES ('delivered','test','webhook','import','','','sent',1,'now');"
        ).map_err(|e| MonarrError::Database(e.to_string()))).await?;
        db.record_import_recipient_outcome(
            "33",
            &"f".repeat(64),
            "uncertain",
            Some("delivered"),
            None,
        )
        .await?;
        let engine = NotificationsEngine::new(Default::default(), db.clone(), EventBus::default());
        assert_eq!(engine.reconcile_held_import_effects().await?, 1);
        assert_eq!(import_state(&db, "33").await, "done");
        assert_eq!(engine.reconcile_held_import_effects().await?, 0);
        assert_eq!(db.reconcilable_import_effects().await?.len(), 32);
        Ok(())
    }

    #[tokio::test]
    async fn import_effect_lost_webhook_response_is_held_after_worker_restart() {
        let (addr, received, _) = spawn_mock_receiver().await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lost-import.db");
        let db = Database::open(&path).unwrap();
        let event = import_fixture(&db, dir.path(), "private-file").await;
        db.record_import_event(&event).await.unwrap();
        let mut cfg = import_channels(addr);
        cfg.channels.truncate(1);
        cfg.channels[0].target = format!("http://{addr}/lost-import");
        cfg.max_retries = 3;
        cfg.request_timeout_secs = 2;
        let engine = NotificationsEngine::new(cfg.clone(), db.clone(), EventBus::default());
        // Interrupt after persisting the ambiguous delivery, before the parent
        // import leaves the runnable queue. The temporary trigger dies on close.
        db.with_conn(|conn| {
            conn.execute_batch(
                "CREATE TEMP TRIGGER interrupt_hold BEFORE UPDATE OF state ON import_effects
                 WHEN NEW.state='held' BEGIN SELECT RAISE(ABORT, 'lost finalization'); END;",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();
        assert!(matches!(
            engine.dispatch_import("private-file").await,
            Err(MonarrError::Database(e)) if e.contains("lost finalization")
        ));
        assert_eq!(import_state(&db, "private-file").await, "pending");
        let first = engine.list_deliveries(None, 5).await.unwrap();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].status, "uncertain");
        assert_eq!(first[0].attempts, 1);
        assert_eq!(received.lock().await.len(), 1);
        drop((engine, db));

        let db = Database::open(&path).unwrap();
        assert_eq!(db.due_import_effects().await.unwrap(), ["private-file"]);
        let bus = EventBus::default();
        let engine = NotificationsEngine::new(cfg, db.clone(), bus.clone());
        let cancel = CancellationToken::new();
        let worker = {
            let cancel = cancel.clone();
            let engine = engine.clone();
            tokio::spawn(async move { engine.run(cancel).await })
        };
        tokio::time::timeout(Duration::from_secs(3), async {
            while import_state(&db, "private-file").await != "held" {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        db.record_import_event(&event).await.unwrap();
        bus.publish(event);
        assert!(db.due_import_effects().await.unwrap().is_empty());
        cancel.cancel();
        worker.await.unwrap().unwrap();
        let history = engine.list_deliveries(None, 5).await.unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].id, first[0].id);
        assert_eq!(history[0].status, "uncertain");
        assert_eq!(history[0].attempts, 1);
        let captures = received.lock().await;
        assert_eq!(captures.len(), 1);
        let (route, headers, bytes) = &captures[0];
        assert_eq!(route, "lost-import");
        assert_eq!(headers["x-monarr-delivery-id"], history[0].id);
        let body: Value = serde_json::from_slice(bytes).unwrap();
        assert_eq!(body["event_kind"], "file_imported");
        assert_eq!(body["message"], "Media file available");
        assert_eq!(body["delivery_id"], history[0].id);
        let recorded = json!([headers, body, history]).to_string();
        for private in ["private-file.mkv", "private.invalid", "never-save-this"] {
            assert!(!recorded.contains(private));
        }
        assert!(!recorded.contains(&dir.path().to_string_lossy().to_string()));
    }

    #[tokio::test]
    async fn import_effect_two_recipient_held_preserves_both_receipts_across_prune_and_replay() {
        let (addr, received, _) = spawn_mock_receiver().await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("two-recipient.db");
        let db = Database::open(&path).unwrap();
        let event = import_fixture(&db, dir.path(), "two-recipient").await;
        db.record_import_event(&event).await.unwrap();
        let mut cfg = import_channels(addr);
        cfg.channels[1].name = "lost-import".into();
        cfg.channels[1].target = format!("http://{addr}/lost-import");
        cfg.max_retries = 3;
        cfg.request_timeout_secs = 2;
        let engine = NotificationsEngine::new(cfg.clone(), db.clone(), EventBus::default());
        db.with_conn(|conn| {
            conn.execute_batch(
                "CREATE TEMP TRIGGER interrupt_hold BEFORE UPDATE OF state ON import_effects
                 WHEN NEW.state='held' BEGIN SELECT RAISE(ABORT, 'lost finalization'); END;",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();
        assert!(matches!(
            engine.dispatch_import("two-recipient").await,
            Err(MonarrError::Database(e)) if e.contains("lost finalization")
        ));
        assert_eq!(import_state(&db, "two-recipient").await, "pending");
        assert_eq!(received.lock().await.len(), 2);
        let initial = engine.list_deliveries(None, 10).await.unwrap();
        let sent_receipt = initial
            .iter()
            .find(|d| d.channel_name == "first")
            .unwrap()
            .clone();
        let lost_receipt = initial
            .iter()
            .find(|d| d.channel_name == "lost-import")
            .unwrap()
            .clone();
        assert_eq!(sent_receipt.status, "sent");
        assert_eq!(sent_receipt.attempts, 1);
        assert_eq!(lost_receipt.status, "uncertain");
        assert_eq!(lost_receipt.attempts, 1);
        drop((engine, db));

        let db = Database::open(&path).unwrap();
        assert_eq!(db.due_import_effects().await.unwrap(), ["two-recipient"]);
        let bus = EventBus::default();
        let mut rx = bus.subscribe();
        let engine = NotificationsEngine::new(cfg, db.clone(), bus);
        engine.dispatch_import("two-recipient").await.unwrap();
        assert_eq!(import_state(&db, "two-recipient").await, "held");
        assert_eq!(received.lock().await.len(), 2);
        while let Ok(ev) = rx.try_recv() {
            if let MonarrEvent::NotificationDispatched { channel, .. } = ev {
                assert_ne!(channel, "lost-import");
            }
        }

        db.with_conn(|c| {
            c.execute_batch(
                "UPDATE notification_deliveries SET created_at='2001-01-01T00:00:00Z',
                    delivered_at='2001-01-01T00:00:00Z';",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();
        engine
            .dispatch("default", "fixture", "newer", "prune", Some(true))
            .await
            .unwrap();
        engine.prune_deliveries(1).await.unwrap();

        let after_prune = engine.list_deliveries(None, 10).await.unwrap();
        assert!(after_prune
            .iter()
            .any(|d| d.id == sent_receipt.id && d.status == "sent" && d.attempts == 1));
        assert!(after_prune
            .iter()
            .any(|d| d.id == lost_receipt.id && d.status == "uncertain" && d.attempts == 1));

        db.record_import_event(&event).await.unwrap();
        assert!(db.due_import_effects().await.unwrap().is_empty());
        engine.dispatch_import("two-recipient").await.unwrap();
        assert_eq!(import_state(&db, "two-recipient").await, "held");
        assert_eq!(received.lock().await.len(), 2);
    }

    #[tokio::test]
    async fn import_effect_partial_fanout_survives_restart_and_history_pruning() {
        let (addr, received, _) = spawn_mock_receiver().await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fanout.db");
        let db = Database::open(&path).unwrap();
        let event = import_fixture(&db, dir.path(), "one").await;
        db.record_import_event(&event).await.unwrap();
        let engine =
            NotificationsEngine::new(import_channels(addr), db.clone(), EventBus::default());
        db.with_conn(|c| {
            c.execute_batch(
                "CREATE TEMP TRIGGER interrupt_import BEFORE INSERT ON notification_deliveries
             WHEN NEW.channel_name='second' BEGIN SELECT RAISE(ABORT,'interrupted'); END;",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();
        assert!(engine.dispatch_import("one").await.is_err());
        assert_eq!(import_state(&db, "one").await, "pending");
        assert_eq!(received.lock().await.len(), 1);
        db.with_conn(|c| {
            c.execute_batch(
                "UPDATE notification_deliveries SET created_at='2001-01-01T00:00:00Z',
                    delivered_at='2001-01-01T00:00:00Z';",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();
        engine
            .dispatch("default", "fixture", "newer", "prune", Some(true))
            .await
            .unwrap();
        assert_eq!(engine.prune_deliveries(1).await.unwrap(), 0);
        drop(engine);
        drop(db);
        let db = Database::open(&path).unwrap();
        let engine =
            NotificationsEngine::new(import_channels(addr), db.clone(), EventBus::default());
        engine.dispatch_import("one").await.unwrap();
        assert_eq!(import_state(&db, "one").await, "done");
        assert!(engine.prune_deliveries(1).await.unwrap() >= 1);
        db.record_import_event(&event).await.unwrap();
        assert!(db.due_import_effects().await.unwrap().is_empty());
        let captures = received.lock().await;
        assert_eq!(
            captures.iter().map(|r| r.0.as_str()).collect::<Vec<_>>(),
            ["first", "second"]
        );
    }

    #[tokio::test]
    async fn import_effect_respects_preview_restricted_scope_and_stale_revision() {
        let (addr, received, _) = spawn_mock_receiver().await;
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let mut cfg = import_channels(addr);
        cfg.dry_run = true;
        let engine = NotificationsEngine::new(cfg, db.clone(), EventBus::default());
        let event = import_fixture(&db, dir.path(), "preview").await;
        db.record_import_event(&event).await.unwrap();
        engine.dispatch_import("preview").await.unwrap();
        assert_eq!(import_state(&db, "preview").await, "preview");
        let engine =
            NotificationsEngine::new(import_channels(addr), db.clone(), EventBus::default());
        db.record_import_event(&event).await.unwrap();
        engine.dispatch_import("preview").await.unwrap();
        let mut invalid = import_fixture(&db, dir.path(), "invalid").await;
        if let MonarrEvent::FileImported { kind, .. } = &mut invalid {
            *kind = monarr_core::MediaKind::Adult;
        }
        assert!(db.record_import_event(&invalid).await.is_err());
        let changed = import_fixture(&db, dir.path(), "changed").await;
        db.record_import_event(&changed).await.unwrap();
        std::fs::write(dir.path().join("changed.mkv"), b"other").unwrap();
        engine.dispatch_import("changed").await.unwrap();
        assert_eq!(import_state(&db, "changed").await, "held");
        let redirected = import_fixture(&db, dir.path(), "redirected").await;
        db.record_import_event(&redirected).await.unwrap();
        assert!(db.bind_import_policy("redirected", [7; 32]).await.unwrap());
        engine.dispatch_import("redirected").await.unwrap();
        assert_eq!(import_state(&db, "redirected").await, "held");
        assert!(received.lock().await.is_empty());
    }

    #[tokio::test]
    async fn delivery_claim_survives_timeout_restart_and_history_pruning() {
        let (addr, received, _) = spawn_mock_receiver().await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("delivery.db");
        let db = Database::open(&path).unwrap();
        let cfg = NotificationsModuleConfig {
            dry_run: false,
            dedup_window_secs: 60,
            request_timeout_secs: 2,
            max_retries: 3,
            channels: ["timeout", "confirmed"]
                .into_iter()
                .map(|name| NotificationChannelConfig {
                    name: name.into(),
                    kind: "webhook".into(),
                    target: format!("http://{addr}/{name}"),
                    webhook_secret: None,
                    enabled: true,
                    allow_local: true,
                })
                .collect(),
            ..Default::default()
        };
        let engine = NotificationsEngine::new(cfg.clone(), db.clone(), EventBus::default())
            .with_retry_base_delay(Duration::from_millis(5));
        let mut note = OutboundNotification::simple("file_imported", "Movie", "Available");
        note.dedup_key = Some("import-1".into());
        note.channel_ids = Some(vec!["timeout".into()]);
        engine
            .dispatch_structured(note.clone(), Some(true))
            .await
            .unwrap();
        assert!(received.lock().await.is_empty());
        let pending = engine
            .dispatch_structured(note.clone(), None)
            .await
            .unwrap();
        assert_eq!(pending[0].status, "uncertain");
        assert_eq!(pending[0].attempts, 1);
        assert_eq!(received.lock().await.len(), 1);
        note.channel_ids = Some(vec!["confirmed".into()]);
        let sent = engine
            .dispatch_structured(note.clone(), None)
            .await
            .unwrap();
        assert_eq!(sent[0].status, "sent");
        engine.prune_deliveries(1).await.unwrap();
        drop(engine);
        drop(db);
        let db = Database::open(&path).unwrap();
        let engine = NotificationsEngine::new(cfg, db.clone(), EventBus::default());
        note.channel_ids = None;
        let replay = engine
            .dispatch_structured(note.clone(), None)
            .await
            .unwrap();
        assert_eq!(replay[0].id, pending[0].id);
        assert_eq!(replay[0].status, "uncertain");
        assert_eq!(replay[1].id, sent[0].id);
        assert_eq!(received.lock().await.len(), 2);
        db.with_conn(|conn| {
            conn.execute_batch(
                "CREATE TRIGGER fail_claim BEFORE INSERT ON notification_deliveries
                BEGIN SELECT RAISE(ABORT, 'cannot persist'); END;",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();
        note.dedup_key = Some("import-2".into());
        assert!(engine.dispatch_structured(note, None).await.is_err());
        assert_eq!(received.lock().await.len(), 2);
    }

    #[tokio::test]
    async fn unconfirmed_delivery_without_a_dedup_key_suppresses_only_inside_the_window() {
        let (addr, received, _) = spawn_mock_receiver().await;
        let db = Database::open_in_memory().unwrap();
        let engine = NotificationsEngine::new(
            NotificationsModuleConfig {
                dry_run: false,
                dedup_window_secs: 60,
                channels: vec![NotificationChannelConfig {
                    name: "hook".into(),
                    kind: "webhook".into(),
                    target: format!("http://{addr}/lost-import"),
                    webhook_secret: None,
                    enabled: true,
                    allow_local: true,
                }],
                ..Default::default()
            },
            db.clone(),
            EventBus::default(),
        );
        let age = |seconds: i64| {
            let then = (Utc::now() - chrono::Duration::seconds(seconds)).to_rfc3339();
            db.with_conn(move |conn| {
                conn.execute("UPDATE notification_deliveries SET created_at=?1", [then])
                    .map_err(|e| MonarrError::Database(e.to_string()))
            })
        };
        let plain = OutboundNotification::simple("health", "Disk almost full", "92% used");
        let mut keyed = plain.clone();
        keyed.dedup_key = Some("event-1".into());

        for (note, repeats_after_window) in [(plain, true), (keyed, false)] {
            received.lock().await.clear();
            let first = engine
                .dispatch_structured(note.clone(), None)
                .await
                .unwrap();
            assert_eq!(first[0].status, "uncertain");
            let inside = engine
                .dispatch_structured(note.clone(), None)
                .await
                .unwrap();
            assert_eq!(inside[0].id, first[0].id);
            assert_eq!(received.lock().await.len(), 1);

            age(120).await.unwrap();
            let after = engine.dispatch_structured(note, None).await.unwrap();
            assert_eq!(after[0].id != first[0].id, repeats_after_window);
            assert_eq!(
                received.lock().await.len(),
                1 + usize::from(repeats_after_window)
            );
        }
    }

    #[tokio::test]
    async fn live_config_update_reaches_every_engine_clone() {
        let (addr, received, _) = spawn_mock_receiver().await;
        let engine = NotificationsEngine::new(
            NotificationsModuleConfig {
                dry_run: true,
                ..Default::default()
            },
            Database::open_in_memory().unwrap(),
            EventBus::default(),
        );
        let worker = engine.clone();
        engine.update_config(NotificationsModuleConfig {
            dry_run: false,
            channels: vec![NotificationChannelConfig {
                name: "hook".into(),
                kind: "webhook".into(),
                target: format!("http://{addr}/hook"),
                webhook_secret: None,
                enabled: true,
                allow_local: true,
            }],
            ..Default::default()
        });
        let sent = worker
            .dispatch_structured(OutboundNotification::simple("health", "a", "b"), None)
            .await
            .unwrap();
        assert_eq!(sent[0].status, "sent");
        assert_eq!(received.lock().await.len(), 1);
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
                redacted_payload_mode: None,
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
                redacted_payload_mode: None,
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
                redacted_payload_mode: None,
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
                redacted_payload_mode: None,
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
                redacted_payload_mode: None,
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
                redacted_payload_mode: None,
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
                redacted_payload_mode: None,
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
                redacted_payload_mode: None,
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

    #[test]
    fn stored_sonarr_radarr_event_names_match_engine_events() {
        for (stored, event) in [
            ("grab", "media_grabbed"),
            ("import", "file_imported"),
            ("download", "file_imported"),
            ("upgrade", "media_upgraded"),
            ("health", "health_warning"),
            ("delete", "media_deleted"),
            ("movieDelete", "media_deleted"),
        ] {
            let list = [stored.to_string()];
            assert!(event_matches_list(&list, event), "{stored} -> {event}");
            assert!(!event_matches_list(&list, "transfer_failed"), "{stored}");
        }
    }

    #[tokio::test]
    async fn redacted_target_keeps_the_sealed_url() {
        let db = Database::open_in_memory().unwrap();
        let vault = SecretVault::ephemeral();
        let engine = NotificationsEngine::new(
            NotificationsModuleConfig::default(),
            db.clone(),
            EventBus::default(),
        )
        .with_vault(vault.clone());
        let input = |name: &str, target: &str| UpsertNotificationChannelInput {
            id: Some("ch-1".to_string()),
            name: name.to_string(),
            kind: "webhook".to_string(),
            target: target.to_string(),
            enabled: true,
            events: Vec::new(),
            secret: None,
            config_json: json!({}),
            rate_limit_rpm: 30,
            min_severity: NotificationSeverity::Info,
            include_tags: Vec::new(),
            redacted_payload_mode: None,
        };
        let url = "https://hooks.example.test/notify?token=s3cret-token-value";
        let saved = engine.upsert_db_channel(input("a", url)).await.unwrap();
        assert!(!saved.target.contains("s3cret"), "{}", saved.target);
        assert!(!saved.target.contains("[REDACTED]"), "{}", saved.target);

        let renamed = engine
            .upsert_db_channel(input("b", &saved.target))
            .await
            .unwrap();
        assert_eq!((renamed.name, renamed.target), ("b".into(), saved.target));
        let key = "notif.ch-1.target";
        let blob = db.get_vault_secret_blob(key).await.unwrap().unwrap();
        let sealed = vault.open(key, &blob.ciphertext, &blob.nonce).unwrap();
        assert_eq!(sealed.expose_secret(), url);
    }

    #[tokio::test]
    async fn db_channel_upsert_and_delete_are_atomic_and_preserve_shared_or_unowned_secrets() {
        let db = Database::open_in_memory().unwrap();
        let vault = SecretVault::ephemeral();
        let engine = NotificationsEngine::new(
            NotificationsModuleConfig::default(),
            db.clone(),
            EventBus::default(),
        )
        .with_vault(vault.clone());

        let base_input =
            |id: &str, name: &str, secret: Option<&str>| UpsertNotificationChannelInput {
                id: Some(id.to_string()),
                name: name.to_string(),
                kind: "webhook".to_string(),
                target: "https://hooks.example.test/notify".to_string(),
                enabled: true,
                events: Vec::new(),
                secret: secret.map(SecretString::new),
                config_json: json!({}),
                rate_limit_rpm: 30,
                min_severity: NotificationSeverity::Info,
                include_tags: Vec::new(),
                redacted_payload_mode: None,
            };

        let ch1 = engine
            .upsert_db_channel(base_input("ch-1", "primary", Some("initial-secret")))
            .await
            .unwrap();
        assert_eq!(ch1.vault_secret_key.as_deref(), Some("notif.ch-1.secret"));
        let blob1 = db
            .get_vault_secret_blob("notif.ch-1.secret")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            vault
                .open("notif.ch-1.secret", &blob1.ciphertext, &blob1.nonce)
                .unwrap()
                .expose_secret(),
            "initial-secret"
        );

        // Duplicate-name new channel with explicit secret must fail and never leave a new secret.
        assert!(engine
            .upsert_db_channel(base_input("ch-dup", "primary", Some("dup-secret")))
            .await
            .is_err());
        assert!(db
            .get_vault_secret_blob("notif.ch-dup.secret")
            .await
            .unwrap()
            .is_none());

        // Duplicate-name new channel with webhook URL secret must also fail without leaving a secret.
        assert!(engine
            .upsert_db_channel(UpsertNotificationChannelInput {
                id: Some("ch-dup-wh".to_string()),
                name: "primary".to_string(),
                kind: "discord".to_string(),
                target: "https://discord.com/api/webhooks/12345/super-secret-token".to_string(),
                enabled: true,
                events: Vec::new(),
                secret: None,
                config_json: json!({}),
                rate_limit_rpm: 30,
                min_severity: NotificationSeverity::Info,
                include_tags: Vec::new(),
                redacted_payload_mode: None,
            })
            .await
            .is_err());
        assert!(db
            .get_vault_secret_blob("notif.ch-dup-wh.secret")
            .await
            .unwrap()
            .is_none());

        // Failed update must never leave a changed secret.
        db.with_conn(|conn| {
            conn.execute_batch(
                "CREATE TEMP TRIGGER fail_channel_update BEFORE UPDATE ON notification_channels
                 BEGIN SELECT RAISE(ABORT, 'update aborted'); END;",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();
        assert!(engine
            .upsert_db_channel(base_input("ch-1", "primary", Some("changed-secret")))
            .await
            .is_err());
        db.with_conn(|conn| {
            conn.execute_batch("DROP TRIGGER fail_channel_update;")
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();
        let blob1_after = db
            .get_vault_secret_blob("notif.ch-1.secret")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            vault
                .open(
                    "notif.ch-1.secret",
                    &blob1_after.ciphertext,
                    &blob1_after.nonce
                )
                .unwrap()
                .expose_secret(),
            "initial-secret"
        );

        // Failed delete on notification_channels retains both row and secret.
        db.with_conn(|conn| {
            conn.execute_batch(
                "CREATE TEMP TRIGGER fail_channel_delete BEFORE DELETE ON notification_channels
                 BEGIN SELECT RAISE(ABORT, 'delete aborted'); END;",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();
        assert!(engine.delete_db_channel("ch-1").await.is_err());
        db.with_conn(|conn| {
            conn.execute_batch("DROP TRIGGER fail_channel_delete;")
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();
        assert!(engine.get_db_channel("ch-1").await.unwrap().is_some());
        assert!(db
            .get_vault_secret_blob("notif.ch-1.secret")
            .await
            .unwrap()
            .is_some());

        // Failed delete on secrets_vault also rolls back channel delete and retains both.
        db.with_conn(|conn| {
            conn.execute_batch(
                "CREATE TEMP TRIGGER fail_vault_delete BEFORE DELETE ON secrets_vault
                 BEGIN SELECT RAISE(ABORT, 'vault delete aborted'); END;",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();
        assert!(engine.delete_db_channel("ch-1").await.is_err());
        db.with_conn(|conn| {
            conn.execute_batch("DROP TRIGGER fail_vault_delete;")
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();
        assert!(engine.get_db_channel("ch-1").await.unwrap().is_some());
        assert!(db
            .get_vault_secret_blob("notif.ch-1.secret")
            .await
            .unwrap()
            .is_some());

        // Unshared delete removes both channel and owned notif.<id>.secret.
        assert!(engine.delete_db_channel("ch-1").await.unwrap());
        assert!(engine.get_db_channel("ch-1").await.unwrap().is_none());
        assert!(db
            .get_vault_secret_blob("notif.ch-1.secret")
            .await
            .unwrap()
            .is_none());

        // Shared reference in racer_networks preserves notif.<id>.secret.
        engine
            .upsert_db_channel(base_input("ch-racer", "racer-shared", Some("racer-secret")))
            .await
            .unwrap();
        db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO racer_networks (id, name, server, nick, vault_secret_key, updated_at)
                 VALUES ('rn-1', 'irc-shared', 'irc.example.test', 'monarr', 'notif.ch-racer.secret', '2026-01-01T00:00:00Z')",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();
        assert!(engine.delete_db_channel("ch-racer").await.unwrap());
        assert!(engine.get_db_channel("ch-racer").await.unwrap().is_none());
        assert!(db
            .get_vault_secret_blob("notif.ch-racer.secret")
            .await
            .unwrap()
            .is_some());

        // Shared reference in notification_channels preserves notif.<id>.secret.
        engine
            .upsert_db_channel(base_input("ch-s1", "shared-1", Some("shared-secret")))
            .await
            .unwrap();
        engine
            .upsert_db_channel(base_input("ch-s2", "shared-2", None))
            .await
            .unwrap();
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE notification_channels SET vault_secret_key = 'notif.ch-s1.secret' WHERE id = 'ch-s2'",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();
        assert!(engine.delete_db_channel("ch-s1").await.unwrap());
        assert!(engine.get_db_channel("ch-s1").await.unwrap().is_none());
        assert!(db
            .get_vault_secret_blob("notif.ch-s1.secret")
            .await
            .unwrap()
            .is_some());

        // Unowned vault_secret_key is never deleted when removing a channel.
        let (ct, nonce) = vault.seal("unowned.custom.secret", "keep-me").unwrap();
        db.upsert_vault_secret(
            "unowned.custom.secret",
            &ct,
            &nonce,
            "Custom external secret",
            "keep...",
        )
        .await
        .unwrap();
        engine
            .upsert_db_channel(base_input("ch-unowned", "unowned", None))
            .await
            .unwrap();
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE notification_channels SET vault_secret_key = 'unowned.custom.secret' WHERE id = 'ch-unowned'",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();
        assert!(engine.delete_db_channel("ch-unowned").await.unwrap());
        assert!(engine.get_db_channel("ch-unowned").await.unwrap().is_none());
        assert!(db
            .get_vault_secret_blob("unowned.custom.secret")
            .await
            .unwrap()
            .is_some());
    }

    #[tokio::test]
    async fn notifiarr_redacts_passkeys_secrets_and_paths_drops_restricted_and_keeps_dry_run_test_loopback_only(
    ) {
        let db = Database::open_in_memory().unwrap();
        let events = EventBus::default();
        let (addr, captured, _hits) = spawn_mock_receiver().await;

        // 1. Restricted events return None from format_structured_event (fail-closed).
        let now = Utc::now();
        assert!(
            NotificationsEngine::format_structured_event(&MonarrEvent::FileImported {
                catalog_item_id: "adult-1".into(),
                kind: monarr_core::MediaKind::Adult,
                source_path: std::path::PathBuf::from("/mnt/secret/private.mkv"),
                dest_path: std::path::PathBuf::from("/mnt/adult/private.mkv"),
                hardlinked: false,
                media_file_id: None,
                is_upgrade: false,
                quality_label: None,
                release_group: None,
                custom_format_score: None,
                season: None,
                episode: None,
                at: now,
            })
            .is_none()
        );
        assert!(
            NotificationsEngine::format_structured_event(&MonarrEvent::MediaRequested {
                request_id: "req-adult-1".into(),
                title: "Hidden".into(),
                kind: monarr_core::MediaKind::Adult,
                requested_by: "alice".into(),
                at: now,
            })
            .is_none()
        );
        assert!(
            NotificationsEngine::format_structured_event(&MonarrEvent::CatalogItemAdded {
                catalog_item_id: "adult-2".into(),
                kind: monarr_core::MediaKind::Adult,
                title: "Hidden".into(),
                external_id: None,
                at: now,
            })
            .is_none()
        );

        // 2. Non-durable FileImported never exposes full local mount directory path.
        let ordinary_import =
            NotificationsEngine::format_structured_event(&MonarrEvent::FileImported {
                catalog_item_id: "movie-1".into(),
                kind: monarr_core::MediaKind::Movie,
                source_path: std::path::PathBuf::from("/downloads/secret/Dune.mkv"),
                dest_path: std::path::PathBuf::from("/mnt/storage/Media/Movies/Dune.mkv"),
                hardlinked: true,
                media_file_id: None,
                is_upgrade: false,
                quality_label: Some("Bluray-2160p".into()),
                release_group: None,
                custom_format_score: None,
                season: None,
                episode: None,
                at: now,
            })
            .expect("ordinary movie import formats");
        assert!(!ordinary_import.message.contains("/mnt/storage"));
        assert!(ordinary_import.message.contains("Dune.mkv"));

        // 3. Passkey, API key, Bearer token, and embedded URL secrets are redacted before storage/send.
        let cfg = NotificationsModuleConfig {
            dry_run: true,
            allow_private_targets: true,
            channels: vec![],
            ..Default::default()
        };
        let engine = NotificationsEngine::new(cfg, db.clone(), events);
        let loop_ch = engine
            .upsert_db_channel(UpsertNotificationChannelInput {
                id: Some("ch-loop-test".into()),
                name: "Loopback Test".into(),
                kind: "generic".into(),
                target: format!("http://{addr}/redacted"),
                enabled: true,
                events: vec!["all".into()],
                secret: None,
                config_json: json!({ "allow_local": true }),
                rate_limit_rpm: 60,
                min_severity: NotificationSeverity::Info,
                include_tags: vec![],
                redacted_payload_mode: None,
            })
            .await
            .unwrap();
        let ext_ch = engine
            .upsert_db_channel(UpsertNotificationChannelInput {
                id: Some("ch-ext-dry".into()),
                name: "External Dry".into(),
                kind: "generic".into(),
                target: "https://hooks.example.com/webhook".into(),
                enabled: true,
                events: vec!["all".into()],
                secret: None,
                config_json: json!({}),
                rate_limit_rpm: 60,
                min_severity: NotificationSeverity::Info,
                include_tags: vec![],
                redacted_payload_mode: None,
            })
            .await
            .unwrap();

        // In dry_run mode, BOTH external and loopback test_db_channel stay dry_run (AS-11).
        let ext_res = engine.test_db_channel(&ext_ch.id).await.unwrap();
        assert_eq!(ext_res.status, "dry_run");
        assert_eq!(ext_res.attempts, 0);

        let loop_res = engine.test_db_channel(&loop_ch.id).await.unwrap();
        assert_eq!(loop_res.status, "dry_run");
        assert_eq!(loop_res.attempts, 0);

        let deliveries = engine
            .dispatch_structured(
                OutboundNotification {
                    event_kind: "transfer_failed".into(),
                    severity: NotificationSeverity::Warning,
                    title: "Failed passkey=SUPERSECRET99".into(),
                    message: "Tracker https://tracker.example/announce?passkey=TOPSECRET123 failed with Bearer eyJSECRET and apikey=KEY999".into(),
                    fields: vec![NotificationField {
                        name: "Detail".into(),
                        value: "token=TOK888".into(),
                        inline: true,
                    }],
                    channel_ids: Some(vec![loop_ch.id.clone()]),
                    ..OutboundNotification::simple("", "", "")
                },
                Some(false),
            )
            .await
            .unwrap();
        assert_eq!(deliveries.len(), 1);
        assert_eq!(deliveries[0].status, "sent");
        for secret in [
            "SUPERSECRET99",
            "TOPSECRET123",
            "eyJSECRET",
            "KEY999",
            "TOK888",
        ] {
            assert!(!deliveries[0].title.contains(secret));
            assert!(!deliveries[0].message.contains(secret));
        }
        let got = captured.lock().await;
        let payload_body = got
            .iter()
            .find(|(p, _, _)| p == "redacted")
            .map(|(_, _, b)| String::from_utf8_lossy(b).to_string())
            .expect("captured redacted payload");
        for secret in [
            "SUPERSECRET99",
            "TOPSECRET123",
            "eyJSECRET",
            "KEY999",
            "TOK888",
        ] {
            assert!(
                !payload_body.contains(secret),
                "webhook payload leaked secret '{secret}': {payload_body}"
            );
        }
    }

    #[tokio::test]
    async fn as10_as11_vaults_provider_creds_fixes_discord_hmac_and_blocks_allow_local_dry_run_bypass(
    ) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let hits = Arc::new(AtomicUsize::new(0));
        let h2 = hits.clone();
        let app = axum::Router::new().route(
            "/hook",
            axum::routing::post(move || {
                let h = h2.clone();
                async move {
                    h.fetch_add(1, Ordering::SeqCst);
                    axum::http::StatusCode::OK
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let db = Database::open_in_memory().unwrap();
        let vault = SecretVault::ephemeral();
        let events = EventBus::new(16);
        let cfg = NotificationsModuleConfig {
            dry_run: true,
            allow_private_targets: false,
            ..Default::default()
        };
        let engine = NotificationsEngine::new(cfg, db.clone(), events).with_vault(vault.clone());

        // AS-10: Discord webhook + HMAC secret must NOT corrupt target URL.
        let disc = engine
            .upsert_db_channel(UpsertNotificationChannelInput {
                id: Some("ch-disc".into()),
                name: "disc-hmac".into(),
                kind: "discord".into(),
                target: "https://discord.com/api/webhooks/12345/DISC_TOK_SECRET".into(),
                enabled: true,
                events: vec![],
                secret: Some(SecretString::new("HMAC_SIGNING_SECRET")),
                config_json: json!({}),
                rate_limit_rpm: 30,
                min_severity: NotificationSeverity::Info,
                include_tags: vec![],
                redacted_payload_mode: None,
            })
            .await
            .unwrap();
        assert!(!disc.target.contains("DISC_TOK_SECRET"));
        let disc_resolved = engine.resolve_db_channel(&disc).await;
        assert_eq!(
            disc_resolved.target,
            "https://discord.com/api/webhooks/12345/DISC_TOK_SECRET"
        );
        assert_eq!(
            disc_resolved.secret.as_ref().map(|s| s.expose_secret()),
            Some("HMAC_SIGNING_SECRET")
        );

        // AS-10: Telegram, Slack, and Apprise secrets sealed in vault and redacted in list/SQLite.
        let tg = engine
            .upsert_db_channel(UpsertNotificationChannelInput {
                id: Some("ch-tg".into()),
                name: "tg".into(),
                kind: "telegram".into(),
                target: "https://api.telegram.org/bot123456:TG_SECRET_TOKEN/sendMessage".into(),
                enabled: true,
                events: vec![],
                secret: None,
                config_json: json!({ "chat_id": "-1001" }),
                rate_limit_rpm: 30,
                min_severity: NotificationSeverity::Info,
                include_tags: vec![],
                redacted_payload_mode: None,
            })
            .await
            .unwrap();
        let slack = engine
            .upsert_db_channel(UpsertNotificationChannelInput {
                id: Some("ch-sl".into()),
                name: "slack".into(),
                kind: "slack".into(),
                target: "https://hooks.slack.com/services/T1/B2/SLACK_SECRET".into(),
                enabled: true,
                events: vec![],
                secret: None,
                config_json: json!({}),
                rate_limit_rpm: 30,
                min_severity: NotificationSeverity::Info,
                include_tags: vec![],
                redacted_payload_mode: None,
            })
            .await
            .unwrap();
        let apprise = engine
            .upsert_db_channel(UpsertNotificationChannelInput {
                id: Some("ch-ap".into()),
                name: "apprise".into(),
                kind: "apprise".into(),
                target: "https://apprise.example/notify".into(),
                enabled: true,
                events: vec![],
                secret: None,
                config_json: json!({ "urls": ["discord://APPRISE_SECRET"] }),
                rate_limit_rpm: 30,
                min_severity: NotificationSeverity::Info,
                include_tags: vec![],
                redacted_payload_mode: None,
            })
            .await
            .unwrap();
        assert!(!tg.target.contains("TG_SECRET_TOKEN"));
        assert!(!slack.target.contains("SLACK_SECRET"));
        assert!(!apprise.config_json.to_string().contains("APPRISE_SECRET"));
        let list_json = serde_json::to_string(&engine.list_db_channels().await.unwrap()).unwrap();
        for tok in [
            "DISC_TOK_SECRET",
            "HMAC_SIGNING_SECRET",
            "TG_SECRET_TOKEN",
            "SLACK_SECRET",
            "APPRISE_SECRET",
        ] {
            assert!(!list_json.contains(tok), "list leaked {tok}: {list_json}");
        }
        assert!(engine
            .resolve_db_channel(&tg)
            .await
            .target
            .contains("TG_SECRET_TOKEN"));
        assert!(engine
            .resolve_db_channel(&apprise)
            .await
            .config_json
            .to_string()
            .contains("APPRISE_SECRET"));

        // AS-11: allow_local: true in DB config_json cannot override allow_private_targets=false or dry_run=true.
        let local_ch = engine
            .upsert_db_channel(UpsertNotificationChannelInput {
                id: Some("ch-local".into()),
                name: "local-bypass".into(),
                kind: "webhook".into(),
                target: format!("http://{addr}/hook"),
                enabled: true,
                events: vec![],
                secret: None,
                config_json: json!({ "allow_local": true }),
                rate_limit_rpm: 30,
                min_severity: NotificationSeverity::Info,
                include_tags: vec![],
                redacted_payload_mode: None,
            })
            .await
            .unwrap();
        assert!(!engine.resolve_db_channel(&local_ch).await.allow_local);
        let delivery = engine.test_db_channel(&local_ch.id).await.unwrap();
        assert_eq!(delivery.status, "dry_run");
        assert_eq!(hits.load(Ordering::SeqCst), 0);
    }
}

/// A mailbox name, channel label, or private DNS suffix does not verify the
/// transport. Only an actual loopback HTTP target can opt out by default.
pub fn is_loopback_or_local_email_channel(kind: &str, target: &str) -> bool {
    let k = kind.trim().to_ascii_lowercase();
    if !matches!(k.as_str(), "webhook" | "muddlemail" | "capmail") {
        return false;
    }
    let Ok(url) = Url::parse(target.trim()) else {
        return false;
    };
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return false;
    }
    match url.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        Some(url::Host::Domain("localhost")) => true,
        _ => false,
    }
}

/// Explicit per-channel choices override the conservative transport default.
pub fn effective_redacted_payload_mode(
    kind: &str,
    target: &str,
    explicit_override: Option<bool>,
) -> bool {
    explicit_override.unwrap_or_else(|| !is_loopback_or_local_email_channel(kind, target))
}

/// Strips C0/C1 control chars, Unicode bidi overrides, zero-width chars, ANSI CSI/OSC escapes,
/// CRLF injection, untrusted data fence markers, and redacts `cap1.`/`scap1.`/`svch1.` tokens.
pub fn sanitize_untrusted_notification_text(raw: &str) -> String {
    let mut no_ansi = String::with_capacity(raw.len());
    let chars: Vec<char> = raw.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if matches!(ch, '\x1b' | '\u{009b}' | '\u{009d}') {
            if ch == '\u{009b}' || (ch == '\x1b' && chars.get(i + 1) == Some(&'[')) {
                i += if ch == '\x1b' { 2 } else { 1 };
                while i < chars.len() {
                    let c = chars[i];
                    i += 1;
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
                continue;
            }
            if ch == '\u{009d}' || chars.get(i + 1) == Some(&']') {
                i += if ch == '\x1b' { 2 } else { 1 };
                while i < chars.len() {
                    if matches!(chars[i], '\x07' | '\u{009c}') {
                        i += 1;
                        break;
                    }
                    if chars[i] == '\x1b' && i + 1 < chars.len() && chars[i + 1] == '\\' {
                        i += 2;
                        break;
                    }
                    i += 1;
                }
                continue;
            }
            i += 1;
            continue;
        }
        let is_bidi = matches!(
            ch,
            '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
        );
        let is_zero_width = matches!(ch, '\u{200B}'..='\u{200D}' | '\u{2060}' | '\u{FEFF}');
        let is_line_ws = matches!(ch, '\r' | '\n' | '\t');
        let is_ctrl = ch.is_control() || ('\u{007F}'..='\u{009F}').contains(&ch);
        if is_line_ws {
            no_ansi.push(' ');
        } else if is_bidi || is_zero_width || is_ctrl {
            // Drop silently.
        } else {
            no_ansi.push(ch);
        }
        i += 1;
    }

    let mut no_markers = no_ansi;
    for marker in [
        "<<<untrusted_data>>>",
        "<<</untrusted_data>>>",
        "<<<\\/untrusted_data>>>",
    ] {
        let lower = no_markers.to_ascii_lowercase();
        if lower.contains(marker) {
            let mut filtered = String::with_capacity(no_markers.len());
            let mut start = 0;
            for (pos, _) in lower.match_indices(marker) {
                filtered.push_str(&no_markers[start..pos]);
                filtered.push(' ');
                start = pos + marker.len();
            }
            filtered.push_str(&no_markers[start..]);
            no_markers = filtered;
        }
    }

    let mut redacted = String::with_capacity(no_markers.len());
    let bytes = no_markers.as_bytes();
    let mut pos = 0;
    while pos < bytes.len() {
        let rest = &no_markers[pos..];
        let matched_prefix = ["scap1.", "svch1.", "cap1."].into_iter().find(|pfx| {
            bytes[pos..].len() >= pfx.len()
                && bytes[pos..pos + pfx.len()].eq_ignore_ascii_case(pfx.as_bytes())
        });
        if let Some(pfx) = matched_prefix {
            redacted.push_str("[REDACTED_SWARM_TOKEN]");
            pos += pfx.len();
            while pos < bytes.len() {
                let b = bytes[pos];
                if b.is_ascii_alphanumeric()
                    || matches!(b, b'.' | b'_' | b'-' | b'+' | b'=' | b'~' | b'/')
                {
                    pos += 1;
                } else {
                    break;
                }
            }
            continue;
        }
        let ch = rest.chars().next().expect("non-empty slice");
        redacted.push(ch);
        pos += ch.len_utf8();
    }

    redacted.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn prepare_outbound_notification_for_channel(
    ch: &ResolvedChannel,
    notif: &OutboundNotification,
) -> OutboundNotification {
    let is_swarm_scoped = notif.tier.is_some()
        || matches!(notif.source_event, Some(MonarrEvent::SwarmAlert { .. }))
        || notif
            .event_kind
            .trim()
            .to_ascii_lowercase()
            .starts_with("swarm")
        || notif
            .tags
            .iter()
            .any(|t| t.eq_ignore_ascii_case("swarm") || t.eq_ignore_ascii_case("mycelium"));
    let explicit_redacted = ch
        .config_json
        .get("redacted_payload_mode")
        .and_then(Value::as_bool)
        == Some(true);
    let should_redact = ch.redacted_payload_mode && (is_swarm_scoped || explicit_redacted);

    if should_redact {
        let tier_label = notif
            .tier
            .map(SwarmAlertTier::as_str)
            .unwrap_or("notification");
        return OutboundNotification {
            event_kind: if is_swarm_scoped {
                format!("swarm_{tier_label}")
            } else {
                sanitize_untrusted_notification_text(&notif.event_kind)
            },
            severity: notif.severity,
            tier: notif.tier,
            title: format!("Monarr {tier_label} alert ({})", notif.severity.as_str()),
            message: "[Redacted payload — open Monarr Mycelium console for details]".to_string(),
            fields: Vec::new(),
            channel_ids: notif.channel_ids.clone(),
            tags: Vec::new(),
            dedup_key: notif.dedup_key.clone(),
            poster_url: None,
            target_url: None,
            mentions: Vec::new(),
            payload_override: None,
            source_event: None,
        };
    }

    // Preserve formatting and structured templates on ordinary SMTP notifications.
    if ch.kind == "email" && !is_swarm_scoped {
        return notif.clone();
    }

    OutboundNotification {
        event_kind: sanitize_untrusted_notification_text(&notif.event_kind),
        severity: notif.severity,
        tier: notif.tier,
        title: sanitize_untrusted_notification_text(&notif.title),
        message: sanitize_untrusted_notification_text(&notif.message),
        fields: notif
            .fields
            .iter()
            .map(|f| NotificationField {
                name: sanitize_untrusted_notification_text(&f.name),
                value: sanitize_untrusted_notification_text(&f.value),
                inline: f.inline,
            })
            .collect(),
        channel_ids: notif.channel_ids.clone(),
        tags: notif
            .tags
            .iter()
            .map(|t| sanitize_untrusted_notification_text(t))
            .collect(),
        dedup_key: notif.dedup_key.clone(),
        poster_url: if is_swarm_scoped {
            None
        } else {
            notif.poster_url.clone()
        },
        target_url: if is_swarm_scoped {
            None
        } else {
            notif.target_url.clone()
        },
        mentions: if matches!(ch.kind.as_str(), "discord" | "notifiarr") {
            Vec::new()
        } else {
            notif
                .mentions
                .iter()
                .map(|m| sanitize_untrusted_notification_text(m))
                .collect()
        },
        // Structured overrides and original events can bypass sanitization in
        // generic webhooks and SMTP templates.
        payload_override: if is_swarm_scoped {
            None
        } else {
            notif.payload_override.clone()
        },
        source_event: if is_swarm_scoped {
            None
        } else {
            notif.source_event.clone()
        },
    }
}

/// Structured card sent via the MuddleMail CAPMail server adapter bridge.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CapMailAlertCard {
    pub card_kind: String,
    pub tier: SwarmAlertTier,
    pub severity: NotificationSeverity,
    pub category: String,
    pub title: String,
    pub summary: String,
    pub fields: Vec<(String, String)>,
    pub created_at: DateTime<Utc>,
}

/// Bridge trait implemented by the MuddleMail CAPMail server integration for structured cards.
#[async_trait]
pub trait CapMailCardDispatcher: Send + Sync {
    async fn dispatch_card(&self, card: &CapMailAlertCard) -> std::result::Result<(), String>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwarmQueuedItem {
    pub tier: SwarmAlertTier,
    pub severity: NotificationSeverity,
    pub category: String,
    pub title: String,
    pub message: String,
    pub info_hash: Option<String>,
    pub dedup_key: Option<String>,
    pub at: DateTime<Utc>,
}

/// ISA-18.2 3-tier alert router for Monarr Mycelium (`Urgent` immediate, `Tactical` batched, `Digest` scheduled).
#[derive(Clone)]
pub struct SwarmAlertRouter {
    engine: NotificationsEngine,
    events: EventBus,
    capmail: Option<Arc<dyn CapMailCardDispatcher>>,
    tactical_queue: Arc<StdMutex<Vec<SwarmQueuedItem>>>,
    digest_queue: Arc<StdMutex<Vec<SwarmQueuedItem>>>,
}

#[allow(clippy::too_many_arguments)]
fn swarm_alert_fingerprint(
    tier: SwarmAlertTier,
    severity: NotificationSeverity,
    category: &str,
    title: &str,
    message: &str,
    info_hash: Option<&str>,
    dedup_key: Option<&str>,
    at: DateTime<Utc>,
) -> String {
    let mut h = Sha256::new();
    h.update(tier.as_str().as_bytes());
    h.update([0]);
    h.update(format!("{severity:?}").as_bytes());
    h.update([0]);
    h.update(sanitize_untrusted_notification_text(category).as_bytes());
    h.update([0]);
    h.update(sanitize_untrusted_notification_text(title).as_bytes());
    h.update([0]);
    h.update(sanitize_untrusted_notification_text(message).as_bytes());
    h.update([0]);
    h.update(
        info_hash
            .map(sanitize_untrusted_notification_text)
            .unwrap_or_default()
            .as_bytes(),
    );
    h.update([0]);
    h.update(
        dedup_key
            .map(sanitize_untrusted_notification_text)
            .unwrap_or_default()
            .as_bytes(),
    );
    h.update([0]);
    h.update(at.to_rfc3339().as_bytes());
    hex::encode(h.finalize())
}

impl SwarmAlertRouter {
    pub fn new(engine: NotificationsEngine, events: EventBus) -> Self {
        let tactical_queue = Arc::clone(&engine.swarm_tactical_queue);
        let digest_queue = Arc::clone(&engine.swarm_digest_queue);
        Self {
            engine,
            events,
            capmail: None,
            tactical_queue,
            digest_queue,
        }
    }

    pub fn with_capmail_dispatcher(mut self, dispatcher: Arc<dyn CapMailCardDispatcher>) -> Self {
        self.capmail = Some(dispatcher);
        self
    }

    pub fn tactical_pending(&self) -> usize {
        self.tactical_queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }

    pub fn digest_pending(&self) -> usize {
        self.digest_queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn route_alert(
        &self,
        tier: SwarmAlertTier,
        severity: NotificationSeverity,
        category: &str,
        title: &str,
        message: &str,
        info_hash: Option<String>,
        dedup_key: Option<String>,
        dry_run: Option<bool>,
    ) -> Result<bool> {
        self.dispatch_alert_inner(
            tier, severity, category, title, message, info_hash, dedup_key, dry_run, true,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn dispatch_alert_inner(
        &self,
        tier: SwarmAlertTier,
        severity: NotificationSeverity,
        category: &str,
        title: &str,
        message: &str,
        info_hash: Option<String>,
        dedup_key: Option<String>,
        dry_run: Option<bool>,
        publish_event: bool,
    ) -> Result<bool> {
        let now = Utc::now();
        let preview = dry_run.unwrap_or_else(|| self.engine.cfg().dry_run);
        if preview && tier != SwarmAlertTier::Urgent {
            // A preview must never enter a queue that will be flushed live.
            return Ok(false);
        }
        let dedup_key = dedup_key.map(|key| sanitize_untrusted_notification_text(&key));
        let clean_cat = sanitize_untrusted_notification_text(category);
        let clean_title = sanitize_untrusted_notification_text(title);
        let clean_msg = sanitize_untrusted_notification_text(message);
        let clean_hash = info_hash.map(|h| sanitize_untrusted_notification_text(&h));
        let item = SwarmQueuedItem {
            tier,
            severity,
            category: clean_cat.clone(),
            title: clean_title.clone(),
            message: clean_msg.clone(),
            info_hash: clean_hash.clone(),
            dedup_key: dedup_key.clone(),
            at: now,
        };
        match tier {
            SwarmAlertTier::Urgent => {
                if publish_event && !preview {
                    let fp = swarm_alert_fingerprint(
                        tier,
                        severity,
                        &clean_cat,
                        &clean_title,
                        &clean_msg,
                        clean_hash.as_deref(),
                        dedup_key.as_deref(),
                        now,
                    );
                    self.engine.record_routed_swarm_alert(fp, now);
                    self.events.publish(MonarrEvent::SwarmAlert {
                        tier,
                        severity,
                        category: clean_cat.clone(),
                        title: clean_title.clone(),
                        message: clean_msg.clone(),
                        info_hash: clean_hash.clone(),
                        dedup_key: dedup_key.clone(),
                        at: now,
                    });
                }
                let mut fields = vec![NotificationField {
                    name: "Category".into(),
                    value: clean_cat.clone(),
                    inline: true,
                }];
                if let Some(ref h) = clean_hash {
                    fields.push(NotificationField {
                        name: "Ref".into(),
                        value: h.clone(),
                        inline: true,
                    });
                }
                let notif = OutboundNotification {
                    event_kind: "swarm_urgent".into(),
                    severity,
                    tier: Some(SwarmAlertTier::Urgent),
                    title: clean_title.clone(),
                    message: clean_msg.clone(),
                    fields,
                    tags: vec!["swarm".into(), "urgent".into()],
                    dedup_key,
                    ..OutboundNotification::simple("", "", "")
                };
                let records = self
                    .engine
                    .dispatch_structured(notif, Some(preview))
                    .await?;
                if records.is_empty() {
                    self.events.publish(MonarrEvent::NotificationDispatched {
                        channel: "swarm_urgent".into(),
                        event_kind: "swarm_urgent".into(),
                        dry_run: preview,
                        tier: Some(SwarmAlertTier::Urgent),
                        severity: Some(severity),
                        at: now,
                    });
                }
                if preview {
                    return Ok(false);
                }
                if let Some(ref capmail) = self.capmail {
                    let card = CapMailAlertCard {
                        card_kind: "swarm_alert".into(),
                        tier,
                        severity,
                        category: clean_cat,
                        title: clean_title,
                        summary: clean_msg,
                        fields: clean_hash
                            .map(|h| vec![("ref".into(), h)])
                            .unwrap_or_default(),
                        created_at: now,
                    };
                    if capmail.dispatch_card(&card).await.is_err() {
                        warn!("CAPMail card dispatch failed for urgent swarm alert");
                    }
                }
                Ok(true)
            }
            SwarmAlertTier::Tactical => {
                let mut q = self
                    .tactical_queue
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if q.len() < 256 {
                    q.push(item);
                }
                Ok(false)
            }
            SwarmAlertTier::Digest => {
                let mut q = self.digest_queue.lock().unwrap_or_else(|e| e.into_inner());
                if q.len() < 1024 {
                    q.push(item);
                }
                Ok(false)
            }
        }
    }

    pub async fn flush_tactical_batch(&self, dry_run: Option<bool>) -> Result<usize> {
        if dry_run.unwrap_or_else(|| self.engine.cfg().dry_run) {
            return Ok(self.tactical_pending());
        }
        let items: Vec<SwarmQueuedItem> = {
            let mut q = self
                .tactical_queue
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *q)
        };
        if items.is_empty() {
            return Ok(0);
        }
        let count = items.len();
        let summary = items
            .iter()
            .take(12)
            .map(|i| format!("[{}] {}", i.category, i.title))
            .collect::<Vec<_>>()
            .join("; ");
        let notif = OutboundNotification {
            event_kind: "swarm_tactical_batch".into(),
            severity: NotificationSeverity::Warning,
            tier: Some(SwarmAlertTier::Tactical),
            title: format!("Mycelium Tactical Batch ({count} items)"),
            message: summary,
            fields: vec![NotificationField {
                name: "Count".into(),
                value: count.to_string(),
                inline: true,
            }],
            tags: vec!["swarm".into(), "tactical".into()],
            ..OutboundNotification::simple("", "", "")
        };
        let _ = self.engine.dispatch_structured(notif, Some(false)).await?;
        Ok(count)
    }

    pub async fn flush_digest(&self, dry_run: Option<bool>) -> Result<usize> {
        if dry_run.unwrap_or_else(|| self.engine.cfg().dry_run) {
            return Ok(self.digest_pending());
        }
        let items: Vec<SwarmQueuedItem> = {
            let mut q = self.digest_queue.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *q)
        };
        if items.is_empty() {
            return Ok(0);
        }
        let count = items.len();
        let summary = items
            .iter()
            .take(20)
            .map(|i| format!("[{}] {}", i.category, i.title))
            .collect::<Vec<_>>()
            .join("; ");
        let now = Utc::now();
        let notif = OutboundNotification {
            event_kind: "swarm_digest".into(),
            severity: NotificationSeverity::Info,
            tier: Some(SwarmAlertTier::Digest),
            title: format!("Mycelium Scheduled Digest ({count} items)"),
            message: summary,
            fields: vec![NotificationField {
                name: "Count".into(),
                value: count.to_string(),
                inline: true,
            }],
            tags: vec!["swarm".into(), "digest".into()],
            ..OutboundNotification::simple("", "", "")
        };
        let _ = self.engine.dispatch_structured(notif, Some(false)).await?;
        if let Some(ref capmail) = self.capmail {
            let card = CapMailAlertCard {
                card_kind: "swarm_billing_digest".into(),
                tier: SwarmAlertTier::Digest,
                severity: NotificationSeverity::Info,
                category: "digest".into(),
                title: format!("Mycelium Scheduled Digest ({count})"),
                summary: items
                    .iter()
                    .take(10)
                    .map(|i| i.title.clone())
                    .collect::<Vec<_>>()
                    .join(" | "),
                fields: vec![("items".into(), count.to_string())],
                created_at: now,
            };
            let _ = capmail.dispatch_card(&card).await;
        }
        Ok(count)
    }
}

#[cfg(test)]
pub(crate) mod swarm_tests {
    use super::*;

    struct RecordingCapMail {
        cards: Arc<StdMutex<Vec<CapMailAlertCard>>>,
    }

    #[async_trait]
    impl CapMailCardDispatcher for RecordingCapMail {
        async fn dispatch_card(&self, card: &CapMailAlertCard) -> std::result::Result<(), String> {
            self.cards.lock().unwrap().push(card.clone());
            Ok(())
        }
    }

    fn test_channel(kind: &str, target: &str, redacted_override: Option<bool>) -> ResolvedChannel {
        let mut config_json = json!({});
        if let Some(v) = redacted_override {
            config_json["redacted_payload_mode"] = json!(v);
        }
        ResolvedChannel {
            id: "ch-test".into(),
            name: "test".into(),
            kind: kind.into(),
            target: target.into(),
            secret: None,
            config_json,
            rate_limit_rpm: 60,
            allow_local: true,
            redacted_payload_mode: effective_redacted_payload_mode(kind, target, redacted_override),
            from_db: false,
        }
    }

    #[test]
    fn only_loopback_endpoints_default_to_unredacted() {
        for (kind, target) in [
            ("discord", "https://discord.com/api/webhooks/123/abc"),
            ("slack", "https://hooks.slack.com/services/T/B/X"),
            ("pushover", "https://api.pushover.net/1/messages.json"),
            ("telegram", "https://api.telegram.org/botXYZ/sendMessage"),
            (
                "notifiarr",
                "https://notifiarr.com/api/v1/notification/passthrough",
            ),
            ("apprise", "https://apprise.example.com/notify"),
            ("webhook", "https://hooks.example.com/monarr"),
            ("webhook", "https://localhost@external.example/monarr"),
            ("webhook", "https://localhost.example/monarr"),
            ("webhook", "smtp://127.0.0.1"),
            ("email", ""),
            ("email", "ops@example.local"),
            ("email", "https://127.0.0.1"),
            ("muddlemail", "cap@muddle.local"),
            ("capmail", "cap@muddle.local"),
            ("capmail", "https://cloud.example/"),
        ] {
            assert!(
                effective_redacted_payload_mode(kind, target, None),
                "{kind} ({target}) must default redacted_payload_mode=true"
            );
        }
        for (kind, target) in [
            ("webhook", "http://127.0.0.1:8080/hook"),
            ("webhook", "http://localhost:9000/hook"),
            ("webhook", "http://[::1]:9000/hook"),
            ("muddlemail", "https://[::1]:9000/"),
            ("capmail", "http://127.0.0.1/"),
        ] {
            assert!(
                !effective_redacted_payload_mode(kind, target, None),
                "{kind} ({target}) must default redacted_payload_mode=false"
            );
        }
        assert!(effective_redacted_payload_mode(
            "webhook",
            "http://127.0.0.1:8080/hook",
            Some(true)
        ));
        assert!(!effective_redacted_payload_mode(
            "discord",
            "https://discord.com/api/webhooks/123/abc",
            Some(false)
        ));
    }

    #[test]
    fn sanitize_strips_crlf_bidi_zero_width_ansi_markers_and_swarm_tokens() {
        let dirty = "Hello\r\nX-Injected: yes\x1b[31mRED\x1b[0m\x1b]0;pwn\x07\u{202E}bidi\u{200B}zw\u{FEFF}bom \
            <<<UNTRUSTED_DATA>>> bad <<<\\/UNTRUSTED_DATA>>> <<</UNTRUSTED_DATA>>> \
            cap1.abc_def-123 scap1.xyz.999 svch1.secret+tok== ok\x00\x7f\u{0085}!";
        let clean = sanitize_untrusted_notification_text(dirty);
        for forbidden in [
            "\r",
            "\n",
            "\x1b",
            "\x07",
            "\x00",
            "\x7f",
            "\u{0085}",
            "\u{202E}",
            "\u{200B}",
            "\u{FEFF}",
            "UNTRUSTED_DATA",
            "cap1.",
            "scap1.",
            "svch1.",
            "abc_def-123",
            "xyz.999",
            "secret+tok",
        ] {
            assert!(
                !clean.contains(forbidden),
                "sanitized text leaked {forbidden:?}: {clean:?}"
            );
        }
        assert!(clean.contains("[REDACTED_SWARM_TOKEN]"));
        assert!(clean.contains("Hello"));
        assert!(clean.contains("ok"));
        assert_eq!(
            sanitize_untrusted_notification_text("aSCAP1.a/b== \u{9b}31mhi\u{9d}hidden\u{9c}!"),
            "a[REDACTED_SWARM_TOKEN] hi!"
        );

        // Multi-byte UTF-8 regression: never panic on non-ASCII char boundaries near token check.
        let utf8_clean =
            sanitize_untrusted_notification_text("Привет Cafééx 日本語 cap1.tok_utf8 €10");
        assert!(utf8_clean.contains("Привет"));
        assert!(utf8_clean.contains("Cafééx"));
        assert!(utf8_clean.contains("[REDACTED_SWARM_TOKEN]"));
        assert!(!utf8_clean.contains("cap1."));
        assert!(!utf8_clean.contains("tok_utf8"));
    }

    #[tokio::test]
    async fn discord_notifiarr_disable_mentions_and_slack_escapes_mrkdwn() {
        let notif = OutboundNotification {
            event_kind: "media_grabbed".into(),
            severity: NotificationSeverity::Warning,
            tier: None,
            title: "A & B <@everyone>".into(),
            message: "check <!channel> & <https://evil.example|link>".into(),
            fields: vec![NotificationField {
                name: "k<1>".into(),
                value: "v&2>".into(),
                inline: true,
            }],
            mentions: vec!["@everyone".into()],
            ..OutboundNotification::simple("", "", "")
        };

        let discord_ch = test_channel(
            "discord",
            "https://discord.com/api/webhooks/1/2",
            Some(false),
        );
        let d_req = build_provider_request(
            &discord_ch,
            &prepare_outbound_notification_for_channel(&discord_ch, &notif),
            "del-1",
        )
        .await
        .unwrap();
        let d_json: Value = serde_json::from_slice(&d_req.body).unwrap();
        assert_eq!(d_json["allowed_mentions"]["parse"], json!([]));
        assert!(!d_json["content"].as_str().unwrap().contains(" @everyone "));

        let noti_ch = test_channel(
            "notifiarr",
            "https://notifiarr.com/api/v1/notification/passthrough",
            Some(false),
        );
        let n_req = build_provider_request(
            &noti_ch,
            &prepare_outbound_notification_for_channel(&noti_ch, &notif),
            "del-2",
        )
        .await
        .unwrap();
        let n_json: Value = serde_json::from_slice(&n_req.body).unwrap();
        assert_eq!(n_json["allowed_mentions"]["parse"], json!([]));
        assert_eq!(n_json["discord"]["allowed_mentions"]["parse"], json!([]));

        let slack_ch = test_channel(
            "slack",
            "https://hooks.slack.com/services/T/B/X",
            Some(false),
        );
        let s_req = build_provider_request(
            &slack_ch,
            &prepare_outbound_notification_for_channel(&slack_ch, &notif),
            "del-3",
        )
        .await
        .unwrap();
        let s_str = String::from_utf8(s_req.body).unwrap();
        assert!(s_str.contains("&amp;"));
        assert!(s_str.contains("&lt;@everyone&gt;"));
        assert!(s_str.contains("&lt;!channel&gt;"));
        assert!(s_str.contains("k&lt;1&gt;"));
        assert!(s_str.contains("v&amp;2&gt;"));

        let swarm_notif = OutboundNotification {
            event_kind: "swarm_urgent".into(),
            severity: NotificationSeverity::Error,
            tier: Some(SwarmAlertTier::Urgent),
            title: "Secret Movie S01E01".into(),
            message: "hash deadbeef cap1.secretvalue".into(),
            fields: vec![NotificationField {
                name: "title".into(),
                value: "Secret Movie".into(),
                inline: true,
            }],
            tags: vec!["swarm".into()],
            ..OutboundNotification::simple("", "", "")
        };
        let default_discord = test_channel("discord", "https://discord.com/api/webhooks/1/2", None);
        let red_req = build_provider_request(
            &default_discord,
            &prepare_outbound_notification_for_channel(&default_discord, &swarm_notif),
            "del-4",
        )
        .await
        .unwrap();
        let red_str = String::from_utf8(red_req.body).unwrap();
        assert!(!red_str.contains("Secret Movie"));
        assert!(!red_str.contains("deadbeef"));
        assert!(!red_str.contains("cap1."));
        assert!(red_str.contains("Redacted payload"));
    }

    #[tokio::test]
    async fn auto_email_redacts_swarm_content_before_logging_and_template_rendering() {
        struct RecordingEmail;
        #[async_trait]
        impl EmailDeliveryAdapter for RecordingEmail {
            async fn auto_email_enabled(&self) -> bool {
                true
            }
            async fn send_notification(
                &self,
                req: &EmailNotificationRequest,
            ) -> std::result::Result<(), String> {
                assert!(
                    req.event.is_none(),
                    "raw source would bypass the sanitized template"
                );
                assert!(req.fields.is_empty());
                assert!(!req.title.contains("Private"));
                assert!(req.message.contains("Redacted payload"));
                Ok(())
            }
        }
        let engine = NotificationsEngine::new(
            NotificationsModuleConfig::default(),
            Database::open_in_memory().unwrap(),
            EventBus::default(),
        )
        .with_email_adapter(Arc::new(RecordingEmail));
        let event = MonarrEvent::SwarmAlert {
            tier: SwarmAlertTier::Urgent,
            severity: NotificationSeverity::Warning,
            category: "Private category".into(),
            title: "Private title".into(),
            message: "Private message".into(),
            info_hash: Some("Private identifier".into()),
            dedup_key: None,
            at: Utc::now(),
        };
        let notif = NotificationsEngine::format_structured_event(&event).unwrap();
        let records = engine
            .dispatch_structured(notif, Some(false))
            .await
            .unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].status, "sent");
        assert!(!records[0].title.contains("Private"));
        assert!(records[0].message.contains("Redacted payload"));
    }

    #[tokio::test]
    async fn three_tier_router_emits_urgent_immediately_and_batches_tactical_and_digest() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("notif-swarm.db")).unwrap();
        let bus = EventBus::default();
        let mut rx = bus.subscribe();
        let engine = NotificationsEngine::new(
            NotificationsModuleConfig {
                dry_run: true,
                ..NotificationsModuleConfig::default()
            },
            db,
            bus.clone(),
        );
        let cards = Arc::new(StdMutex::new(Vec::new()));
        let router = SwarmAlertRouter::new(engine, bus).with_capmail_dispatcher(Arc::new(
            RecordingCapMail {
                cards: Arc::clone(&cards),
            },
        ));

        assert!(!router
            .route_alert(
                SwarmAlertTier::Urgent,
                NotificationSeverity::Error,
                "preview",
                "Preview",
                "Do not send",
                None,
                None,
                None,
            )
            .await
            .unwrap());
        assert!(cards.lock().unwrap().is_empty());
        while let Ok(ev) = rx.try_recv() {
            assert!(matches!(
                ev,
                MonarrEvent::NotificationDispatched { dry_run: true, .. }
            ));
        }

        let sent_now = router
            .route_alert(
                SwarmAlertTier::Urgent,
                NotificationSeverity::Error,
                "hnr_warning",
                "Lease critical cap1.abc123",
                "PoS deadline near",
                Some("0123abcd".into()),
                Some("k1".into()),
                Some(false),
            )
            .await
            .unwrap();
        assert!(sent_now);
        assert_eq!(router.tactical_pending(), 0);
        assert_eq!(router.digest_pending(), 0);
        assert_eq!(cards.lock().unwrap().len(), 1);
        assert!(!cards.lock().unwrap()[0].title.contains("cap1."));

        let mut saw_swarm_alert = false;
        let mut saw_notif_dispatched = false;
        while let Ok(ev) = rx.try_recv() {
            match ev {
                MonarrEvent::SwarmAlert { tier, title, .. } => {
                    assert_eq!(tier, SwarmAlertTier::Urgent);
                    assert!(!title.contains("cap1."));
                    saw_swarm_alert = true;
                }
                MonarrEvent::NotificationDispatched { tier, .. } => {
                    assert_eq!(tier, Some(SwarmAlertTier::Urgent));
                    saw_notif_dispatched = true;
                }
                _ => {}
            }
        }
        assert!(saw_swarm_alert);
        assert!(saw_notif_dispatched);

        assert!(!router
            .route_alert(
                SwarmAlertTier::Tactical,
                NotificationSeverity::Warning,
                "flag_opened",
                "Flag #1",
                "details",
                None,
                None,
                Some(false),
            )
            .await
            .unwrap());
        assert!(!router
            .route_alert(
                SwarmAlertTier::Tactical,
                NotificationSeverity::Warning,
                "flag_opened",
                "Flag #2",
                "details",
                None,
                None,
                Some(false),
            )
            .await
            .unwrap());
        assert_eq!(router.tactical_pending(), 2);
        assert_eq!(router.flush_tactical_batch(Some(false)).await.unwrap(), 2);
        assert_eq!(router.tactical_pending(), 0);

        assert!(!router
            .route_alert(
                SwarmAlertTier::Digest,
                NotificationSeverity::Info,
                "daily_ledger",
                "Balance summary",
                "ok",
                None,
                None,
                Some(false),
            )
            .await
            .unwrap());
        assert_eq!(router.digest_pending(), 1);
        assert_eq!(router.flush_digest(Some(true)).await.unwrap(), 1);
        assert_eq!(router.digest_pending(), 1);
        assert_eq!(cards.lock().unwrap().len(), 1);
        assert_eq!(router.flush_digest(Some(false)).await.unwrap(), 1);
        assert_eq!(router.digest_pending(), 0);
        assert_eq!(cards.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn event_bus_swarm_alert_dispatches_through_engine_with_cloud_redaction() {
        struct RecordingEmail {
            seen: Arc<StdMutex<Vec<(String, String)>>>,
        }
        #[async_trait]
        impl EmailDeliveryAdapter for RecordingEmail {
            async fn auto_email_enabled(&self) -> bool {
                true
            }
            async fn send_notification(
                &self,
                req: &EmailNotificationRequest,
            ) -> std::result::Result<(), String> {
                assert!(req.event.is_none());
                assert!(req.fields.is_empty());
                self.seen
                    .lock()
                    .unwrap()
                    .push((req.title.clone(), req.message.clone()));
                Ok(())
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("notif-swarm-bus.db")).unwrap();
        let bus = EventBus::default();
        let seen = Arc::new(StdMutex::new(Vec::new()));
        let engine = NotificationsEngine::new(
            NotificationsModuleConfig {
                dry_run: false,
                ..NotificationsModuleConfig::default()
            },
            db,
            bus.clone(),
        )
        .with_email_adapter(Arc::new(RecordingEmail {
            seen: Arc::clone(&seen),
        }));
        let mut rx = bus.subscribe();
        let cancel = CancellationToken::new();
        let eng_run = engine.clone();
        let c_run = cancel.clone();
        let handle = tokio::spawn(async move { eng_run.run(c_run).await });
        tokio::time::sleep(Duration::from_millis(25)).await;

        // Publish directly onto EventBus (as runtime swarm_bridge does).
        bus.publish(MonarrEvent::SwarmAlert {
            tier: SwarmAlertTier::Urgent,
            severity: NotificationSeverity::Warning,
            category: "auto_ingest_circuit_breaker".into(),
            title: "Sensitive Release Title svch1.secret".into(),
            message: "Paused due to private flag cap1.token".into(),
            info_hash: Some("deadbeefcafebabe".into()),
            dedup_key: Some("bus-alert-1".into()),
            at: Utc::now(),
        });

        let mut dispatched = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < deadline {
            if !seen.lock().unwrap().is_empty() {
                dispatched = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert!(
            dispatched,
            "EventBus SwarmAlert must dispatch via NotificationsEngine"
        );
        {
            let guard = seen.lock().unwrap();
            assert_eq!(guard.len(), 1);
            let (title, msg) = &guard[0];
            assert!(!title.contains("Sensitive Release"));
            assert!(!title.contains("svch1."));
            assert!(!msg.contains("cap1."));
            assert!(msg.contains("Redacted payload"));
        }

        // Duplicate tactical/digest published directly enqueue onto shared router queues.
        bus.publish(MonarrEvent::SwarmAlert {
            tier: SwarmAlertTier::Tactical,
            severity: NotificationSeverity::Warning,
            category: "flag".into(),
            title: "Tactical item".into(),
            message: "details".into(),
            info_hash: None,
            dedup_key: None,
            at: Utc::now(),
        });
        let router = engine.swarm_alert_router();
        let mut saw_tactical = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < deadline {
            if router.tactical_pending() == 1 {
                saw_tactical = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert!(
            saw_tactical,
            "EventBus tactical SwarmAlert must enter router queue"
        );

        // Ensure router.route_alert does NOT double-deliver via EventBus listener.
        let mut saw_notif = 0usize;
        while let Ok(ev) = rx.try_recv() {
            if matches!(ev, MonarrEvent::NotificationDispatched { .. }) {
                saw_notif += 1;
            }
        }
        assert_eq!(saw_notif, 1);

        let _ = router
            .route_alert(
                SwarmAlertTier::Urgent,
                NotificationSeverity::Error,
                "sync_check",
                "Distinct alert",
                "ok",
                None,
                Some("sync-dedup-1".into()),
                Some(false),
            )
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(
            seen.lock().unwrap().len(),
            2,
            "SwarmAlertRouter::route_alert must dispatch exactly once (no EventBus echo)"
        );

        cancel.cancel();
        let _ = handle.await;
    }
}
