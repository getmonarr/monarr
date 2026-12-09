use crate::definitions::IrcAnnounce;
use crate::irc_resolve::TrackerSecretProvider;
use crate::store::{ActionExecutionSummary, RacerActionRow, RacerStore};
use async_trait::async_trait;
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use monarr_core::irc_locator::AnnounceDownloadResolver;
use monarr_core::{
    redact_embedded_urls, AddTransferRequest, EventBus, MonarrError, MonarrEvent, Result,
    TransferBackend, TransferBackendKind, TransferSource, TransferTuningPatch,
    DEFAULT_MAX_TORRENT_BYTES,
};
use monarr_kernel::http::{validate_http_url, HttpClientPool};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, Semaphore};
use tokio_util::sync::CancellationToken;
use tracing::warn;

pub const ACTION_QUEUE_CAP: usize = 256;
pub const ACTION_CONCURRENCY_MAX: usize = 4;
pub const MAX_WEBHOOK_PAYLOAD_BYTES: usize = 64 * 1024;

pub fn is_strict_whitelist_tracker_key(tracker_key: &str) -> bool {
    matches!(
        tracker_key.trim().to_ascii_lowercase().as_str(),
        "btn" | "broadcasthenet" | "ptp" | "passthepopcorn" | "hdbits" | "hdb"
    )
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RacerWebhookDispatch {
    pub event_kind: String,
    pub severity: String,
    pub title: String,
    pub message: String,
    pub channel_ids: Vec<String>,
    pub payload_override: Option<Value>,
    pub dedup_key: String,
}

#[async_trait]
pub trait RacerNotificationSink: Send + Sync {
    async fn dispatch_webhook(&self, req: RacerWebhookDispatch) -> Result<()>;
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RacerCrossSeedRequest {
    pub announce_id: String,
    pub download_url: String,
    pub name: String,
    pub info_hash: Option<String>,
    pub tracker: String,
    pub size_bytes: u64,
    pub dry_run: bool,
}

#[async_trait]
pub trait RacerCrossSeedSink: Send + Sync {
    async fn trigger_cross_seed(&self, req: RacerCrossSeedRequest) -> Result<Value>;
}

/// Optional live free-space probe (preferring qBittorrent `app/getFreeSpaceAtPath` on `>= 2.15.2`,
/// falling back to `sync/maindata` `free_space_on_disk`) used for pre-flight admission checks
/// before pushing raced transfers.
#[async_trait]
pub trait RacerFreeSpaceProvider: Send + Sync {
    async fn free_space_bytes(&self, instance_id: Option<&str>) -> Option<u64>;

    async fn free_space_bytes_at_path(
        &self,
        instance_id: Option<&str>,
        _save_path: Option<&str>,
    ) -> Option<u64> {
        self.free_space_bytes(instance_id).await
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RacerActionSpec {
    InternalCatalog {
        #[serde(default = "default_auto")]
        target_catalog: String,
        #[serde(default)]
        category_override: Option<String>,
    },
    TransferClient {
        #[serde(default)]
        backend_id: Option<String>,
        #[serde(default)]
        preferred_backend: Option<TransferBackendKind>,
        #[serde(default)]
        category: Option<String>,
        #[serde(default)]
        tags: Vec<String>,
        #[serde(default)]
        paused: bool,
        #[serde(default)]
        max_ratio: Option<f64>,
        #[serde(default)]
        max_seeding_time_mins: Option<i64>,
        #[serde(default)]
        upload_limit_kib: Option<u64>,
        #[serde(default)]
        download_limit_kib: Option<u64>,
        #[serde(default)]
        skip_hash_check: bool,
        #[serde(default)]
        save_path: Option<String>,
        #[serde(default)]
        share_limits_mode: Option<String>,
    },
    Webhook {
        #[serde(default)]
        channel_ids: Vec<String>,
        #[serde(default)]
        webhook_url: Option<String>,
        #[serde(default)]
        allow_private_url: bool,
        #[serde(default)]
        payload_template: Option<String>,
        #[serde(default)]
        severity: Option<String>,
    },
    ExternalArr {
        app_kind: String,
        base_url: String,
        vault_api_key: String,
        #[serde(default)]
        download_client_id: Option<i64>,
        #[serde(default)]
        allow_private_url: bool,
    },
    CrossSeed {
        #[serde(default = "default_in_process")]
        mode: String,
        #[serde(default)]
        dry_run: bool,
        #[serde(default)]
        webhook_url: Option<String>,
        #[serde(default)]
        allow_private_url: bool,
    },
}

fn default_auto() -> String {
    "auto".to_string()
}

fn default_in_process() -> String {
    "in_process".to_string()
}

impl RacerActionSpec {
    pub fn from_row(row: &RacerActionRow) -> Result<Self> {
        let kind = row.action_type.trim().to_ascii_lowercase();
        match kind.as_str() {
            "external_script" | "exec" | "script" => Err(MonarrError::Policy(
                "external_script execution is disabled by Monarr security policy".into(),
            )),
            "internal_catalog" => {
                let target_catalog = row
                    .config_json
                    .get("target_catalog")
                    .and_then(Value::as_str)
                    .unwrap_or("auto")
                    .to_string();
                let category_override = row
                    .config_json
                    .get("category_override")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned);
                Ok(Self::InternalCatalog {
                    target_catalog,
                    category_override,
                })
            }
            "transfer_client" => {
                let cfg = &row.config_json;
                let preferred_backend = cfg
                    .get("preferred_backend")
                    .cloned()
                    .and_then(|v| serde_json::from_value::<TransferBackendKind>(v).ok());
                Ok(Self::TransferClient {
                    backend_id: cfg
                        .get("backend_id")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned),
                    preferred_backend,
                    category: cfg
                        .get("category")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned),
                    tags: cfg
                        .get("tags")
                        .cloned()
                        .and_then(|v| serde_json::from_value(v).ok())
                        .unwrap_or_default(),
                    paused: cfg.get("paused").and_then(Value::as_bool).unwrap_or(false),
                    max_ratio: cfg.get("max_ratio").and_then(Value::as_f64),
                    max_seeding_time_mins: cfg.get("max_seeding_time_mins").and_then(Value::as_i64),
                    upload_limit_kib: cfg.get("upload_limit_kib").and_then(Value::as_u64),
                    download_limit_kib: cfg.get("download_limit_kib").and_then(Value::as_u64),
                    skip_hash_check: cfg
                        .get("skip_hash_check")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    save_path: cfg
                        .get("save_path")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned),
                    share_limits_mode: cfg
                        .get("share_limits_mode")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned),
                })
            }
            "webhook" => {
                let cfg = &row.config_json;
                Ok(Self::Webhook {
                    channel_ids: cfg
                        .get("channel_ids")
                        .cloned()
                        .and_then(|v| serde_json::from_value(v).ok())
                        .unwrap_or_default(),
                    webhook_url: cfg
                        .get("webhook_url")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned),
                    allow_private_url: cfg
                        .get("allow_private_url")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    payload_template: cfg
                        .get("payload_template")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned),
                    severity: cfg
                        .get("severity")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned),
                })
            }
            "external_arr" => {
                let cfg = &row.config_json;
                let app_kind = cfg
                    .get("app_kind")
                    .and_then(Value::as_str)
                    .unwrap_or("sonarr")
                    .to_string();
                let base_url = cfg
                    .get("base_url")
                    .and_then(Value::as_str)
                    .ok_or_else(|| MonarrError::Parse("external_arr missing base_url".into()))?
                    .to_string();
                let vault_api_key = cfg
                    .get("vault_api_key")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(|| format!("racer.action.{}.api_key", row.id));
                Ok(Self::ExternalArr {
                    app_kind,
                    base_url,
                    vault_api_key,
                    download_client_id: cfg.get("download_client_id").and_then(Value::as_i64),
                    allow_private_url: cfg
                        .get("allow_private_url")
                        .and_then(Value::as_bool)
                        .unwrap_or(true),
                })
            }
            "cross_seed" => {
                let cfg = &row.config_json;
                Ok(Self::CrossSeed {
                    mode: cfg
                        .get("mode")
                        .and_then(Value::as_str)
                        .unwrap_or("in_process")
                        .to_string(),
                    dry_run: cfg.get("dry_run").and_then(Value::as_bool).unwrap_or(false),
                    webhook_url: cfg
                        .get("webhook_url")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned),
                    allow_private_url: cfg
                        .get("allow_private_url")
                        .and_then(Value::as_bool)
                        .unwrap_or(true),
                })
            }
            other => Err(MonarrError::Parse(format!(
                "unsupported racer action_type '{other}'"
            ))),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ActionJob {
    pub announce_id: String,
    pub tracker_key: String,
    pub filter_id: String,
    pub filter_name: String,
    pub announce: IrcAnnounce,
    pub actions: Vec<RacerActionRow>,
    pub dry_run: bool,
}

#[derive(Clone, Default)]
pub struct ActionExecutionDeps {
    pub resolver: Option<Arc<dyn AnnounceDownloadResolver>>,
    pub transfer_backend: Option<Arc<dyn TransferBackend>>,
    pub free_space_provider: Option<Arc<dyn RacerFreeSpaceProvider>>,
    pub notification_sink: Option<Arc<dyn RacerNotificationSink>>,
    pub cross_seed_sink: Option<Arc<dyn RacerCrossSeedSink>>,
    pub secret_provider: Option<Arc<dyn TrackerSecretProvider>>,
    pub store: Option<Arc<RacerStore>>,
    pub http: HttpClientPool,
    pub events: EventBus,
}

#[derive(Clone)]
pub struct ActionExecutor {
    deps: ActionExecutionDeps,
    hourly_history: Arc<Mutex<HashMap<String, VecDeque<DateTime<Utc>>>>>,
}

impl ActionExecutor {
    pub fn new(deps: ActionExecutionDeps) -> Self {
        Self {
            deps,
            hourly_history: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn allow_hourly(&self, action_id: &str, max_per_hour: Option<u32>) -> bool {
        let Some(cap) = max_per_hour else {
            return true;
        };
        if cap == 0 {
            return false;
        }
        let now = Utc::now();
        let cutoff = now - ChronoDuration::hours(1);
        let mut guard = self
            .hourly_history
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let q = guard.entry(action_id.to_string()).or_default();
        while q.front().is_some_and(|t| *t < cutoff) {
            q.pop_front();
        }
        if q.len() >= cap as usize {
            return false;
        }
        q.push_back(now);
        true
    }

    pub async fn execute_job(&self, job: ActionJob) -> Vec<ActionExecutionSummary> {
        let mut actions = job.actions.clone();
        actions.sort_by(|a, b| a.priority.cmp(&b.priority).then_with(|| a.id.cmp(&b.id)));
        let mut summaries = Vec::with_capacity(actions.len());

        for action in actions {
            if !action.enabled {
                continue;
            }
            if !self.allow_hourly(&action.id, action.max_grabs_per_hour) {
                let summary = ActionExecutionSummary {
                    action_id: action.id.clone(),
                    action_type: action.action_type.clone(),
                    status: "rate_limited".to_string(),
                    latency_ms: 0,
                    detail: Some("per-action hourly grab limit reached".to_string()),
                };
                self.emit_action_event(&job, &summary);
                summaries.push(summary);
                continue;
            }
            if action.delay_secs > 0 && !job.dry_run {
                tokio::time::sleep(Duration::from_secs(action.delay_secs.min(300))).await;
            }

            let started = Instant::now();
            let attempts = action.retry_max.min(3) + 1;
            let backoff_base = action.retry_backoff_secs.clamp(1, 60);
            let mut last_res = Err(MonarrError::Internal("not executed".into()));

            for attempt in 0..attempts {
                last_res = self.run_single_action(&job, &action).await;
                if last_res.is_ok() || attempt + 1 >= attempts {
                    break;
                }
                if matches!(
                    last_res,
                    Err(MonarrError::Policy(_))
                        | Err(MonarrError::Config(_))
                        | Err(MonarrError::NotFound(_))
                        | Err(MonarrError::Parse(_))
                ) {
                    break;
                }
                let shift = attempt.min(4);
                tokio::time::sleep(Duration::from_secs(
                    backoff_base.saturating_mul(1u64 << shift),
                ))
                .await;
            }

            let latency_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            let summary = match last_res {
                Ok(detail) => ActionExecutionSummary {
                    action_id: action.id.clone(),
                    action_type: action.action_type.clone(),
                    status: if job.dry_run {
                        "dry_run_ok".to_string()
                    } else {
                        "succeeded".to_string()
                    },
                    latency_ms,
                    detail,
                },
                Err(err) => {
                    let status = if matches!(err, MonarrError::Policy(_)) {
                        "rejected"
                    } else {
                        "failed"
                    };
                    ActionExecutionSummary {
                        action_id: action.id.clone(),
                        action_type: action.action_type.clone(),
                        status: status.to_string(),
                        latency_ms,
                        detail: Some(redact_embedded_urls(&err.to_string())),
                    }
                }
            };
            self.emit_action_event(&job, &summary);
            let failed = summary.status == "failed" || summary.status == "rejected";
            summaries.push(summary);
            if failed && !action.continue_on_error {
                break;
            }
        }

        if let Some(ref store) = self.deps.store {
            if let Err(e) = store
                .update_announce_actions(&job.announce_id, &summaries)
                .await
            {
                warn!(announce_id = %job.announce_id, error = %e, "failed updating racer_announces action summary");
            }
        }
        summaries
    }

    fn emit_action_event(&self, job: &ActionJob, summary: &ActionExecutionSummary) {
        self.deps.events.publish(MonarrEvent::RacerActionExecuted {
            announce_id: job.announce_id.clone(),
            filter_id: job.filter_id.clone(),
            filter_name: job.filter_name.clone(),
            action_type: summary.action_type.clone(),
            tracker: job.tracker_key.clone(),
            title: job.announce.title.clone(),
            status: summary.status.clone(),
            detail: summary.detail.clone(),
            at: Utc::now(),
        });
    }

    async fn run_single_action(
        &self,
        job: &ActionJob,
        row: &RacerActionRow,
    ) -> Result<Option<String>> {
        let spec = RacerActionSpec::from_row(row)?;
        match spec {
            RacerActionSpec::InternalCatalog {
                target_catalog,
                category_override,
            } => {
                if job.dry_run {
                    return Ok(Some(format!(
                        "would publish ReleaseAnnounced target_catalog={target_catalog}"
                    )));
                }
                self.deps.events.publish(MonarrEvent::ReleaseAnnounced {
                    source: format!("racer:{}", job.filter_name),
                    tracker: job.announce.tracker.clone(),
                    title: job.announce.title.clone(),
                    download_url: job.announce.download_url.clone(),
                    size_bytes: job.announce.size_bytes,
                    is_freeleech: job.announce.is_freeleech,
                    announce_id: Some(job.announce_id.clone()),
                    filter_id: Some(job.filter_id.clone()),
                    target_catalog: Some(target_catalog),
                    category_override,
                    at: Utc::now(),
                });
                Ok(Some("published ReleaseAnnounced".to_string()))
            }
            RacerActionSpec::TransferClient {
                backend_id,
                preferred_backend,
                category,
                tags,
                paused,
                max_ratio,
                max_seeding_time_mins,
                upload_limit_kib,
                download_limit_kib,
                skip_hash_check,
                save_path,
                share_limits_mode,
            } => {
                if job.dry_run {
                    return Ok(Some(format!(
                        "would fetch {} and add transfer (category={:?})",
                        job.announce.download_url, category
                    )));
                }
                let effective_share_limits_mode = match share_limits_mode
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    Some(mode) => {
                        if !monarr_core::is_valid_share_limits_mode(mode) {
                            return Err(MonarrError::Parse(format!(
                                "invalid racer share_limits_mode '{mode}'; expected Default, MatchAny, or MatchAll"
                            )));
                        }
                        Some(mode.to_string())
                    }
                    None if max_ratio.is_some() || max_seeding_time_mins.is_some() => {
                        Some("Default".to_string())
                    }
                    None => None,
                };
                if let Some(ref fs_provider) = self.deps.free_space_provider {
                    if job.announce.size_bytes > 0 {
                        if let Some(free_bytes) = fs_provider
                            .free_space_bytes_at_path(backend_id.as_deref(), save_path.as_deref())
                            .await
                        {
                            if free_bytes < job.announce.size_bytes {
                                return Err(MonarrError::Policy(format!(
                                    "insufficient free disk space on target download client ({free_bytes} B free < {} B required)",
                                    job.announce.size_bytes
                                )));
                            }
                        }
                    }
                }
                let resolver = self.deps.resolver.as_ref().ok_or_else(|| {
                    MonarrError::ModuleUnavailable("AnnounceDownloadResolver not wired".into())
                })?;
                let backend = self.deps.transfer_backend.as_ref().ok_or_else(|| {
                    MonarrError::ModuleUnavailable("TransferBackend not wired".into())
                })?;
                let resolved = resolver
                    .fetch_announced_torrent_bytes(
                        &job.announce.download_url,
                        DEFAULT_MAX_TORRENT_BYTES,
                    )
                    .await?;

                let dl_limit_bps = download_limit_kib
                    .map(|k| i64::try_from(k.saturating_mul(1024)).unwrap_or(i64::MAX));
                let up_limit_bps = upload_limit_kib
                    .map(|k| i64::try_from(k.saturating_mul(1024)).unwrap_or(i64::MAX));

                let mut req =
                    AddTransferRequest::from_source(TransferSource::TorrentBytes(resolved.bytes));
                req.save_path = save_path.map(std::path::PathBuf::from);
                req.category = category.clone();
                req.tags = tags.clone();
                req.paused = paused;
                req.skip_hash_check = skip_hash_check;
                req.preferred_backend = preferred_backend;
                req.tracker_hint = Some(job.tracker_key.clone());
                req.preferred_backend_name = backend_id.clone();
                req.instance_id = backend_id;
                req.ratio_limit = max_ratio;
                req.seeding_time_limit_mins = max_seeding_time_mins;
                req.dl_limit_bps = dl_limit_bps;
                req.up_limit_bps = up_limit_bps;

                let info = backend.add_transfer(req).await?;

                // qBittorrent applies category, tags, limits, and default shareLimitsMode atomically
                // inside `/api/v2/torrents/add` — skip redundant post-add `tune_transfer` unless an
                // explicit non-Default `share_limits_mode` was requested.
                let explicit_custom_share_mode = effective_share_limits_mode
                    .as_deref()
                    .is_some_and(|m| !m.eq_ignore_ascii_case("Default"));
                let needs_post_add_tuning = (info.backend != TransferBackendKind::Qbittorrent
                    && (dl_limit_bps.is_some()
                        || up_limit_bps.is_some()
                        || max_ratio.is_some()
                        || max_seeding_time_mins.is_some()
                        || !tags.is_empty()
                        || category.is_some()))
                    || explicit_custom_share_mode;
                if needs_post_add_tuning {
                    let patch = TransferTuningPatch {
                        category,
                        add_tags: tags,
                        download_limit_bps: dl_limit_bps,
                        upload_limit_bps: up_limit_bps,
                        ratio_limit: max_ratio,
                        seeding_time_limit_mins: max_seeding_time_mins,
                        share_limits_mode: effective_share_limits_mode,
                        ..Default::default()
                    };
                    if let Err(e) = backend.tune_transfer(&info.info_hash, &patch).await {
                        warn!(info_hash = %info.info_hash, error = %e, "post-add transfer tuning failed");
                    }
                }
                Ok(Some(format!("pushed transfer {}", info.info_hash)))
            }
            RacerActionSpec::Webhook {
                channel_ids,
                webhook_url,
                allow_private_url,
                payload_template,
                severity,
            } => {
                let rendered = payload_template
                    .as_deref()
                    .map(|tmpl| render_allowlisted_template(tmpl, job));
                if let Some(ref s) = rendered {
                    if s.len() > MAX_WEBHOOK_PAYLOAD_BYTES {
                        return Err(MonarrError::Policy(format!(
                            "webhook payload exceeds {MAX_WEBHOOK_PAYLOAD_BYTES} byte cap"
                        )));
                    }
                }
                let payload_override = rendered.as_ref().map(|txt| {
                    serde_json::from_str::<Value>(txt).unwrap_or_else(|_| json!({ "text": txt }))
                });
                if job.dry_run {
                    if channel_ids.is_empty()
                        && webhook_url.as_deref().is_some_and(|u| !u.trim().is_empty())
                    {
                        return Ok(Some("would post direct webhook".to_string()));
                    }
                    return Ok(Some(format!(
                        "would dispatch webhook to {} channels",
                        channel_ids.len()
                    )));
                }
                let has_direct_url = webhook_url.as_deref().is_some_and(|u| !u.trim().is_empty());
                if channel_ids.is_empty() && has_direct_url {
                    let url_raw = webhook_url.expect("checked non-empty");
                    let url = validate_http_url(&url_raw, allow_private_url)?;
                    let body = payload_override.unwrap_or_else(|| {
                        json!({
                            "announce_id": job.announce_id,
                            "tracker": job.tracker_key,
                            "title": job.announce.title,
                            "size_bytes": job.announce.size_bytes,
                            "filter_name": job.filter_name,
                            "is_freeleech": job.announce.is_freeleech,
                        })
                    });
                    let serialized =
                        serde_json::to_vec(&body).map_err(|e| MonarrError::Parse(e.to_string()))?;
                    if serialized.len() > MAX_WEBHOOK_PAYLOAD_BYTES {
                        return Err(MonarrError::Policy("webhook body > 64 KiB".into()));
                    }
                    let resp = self
                        .deps
                        .http
                        .no_redirect()
                        .post(url)
                        .timeout(Duration::from_secs(10))
                        .header("Content-Type", "application/json")
                        .body(serialized)
                        .send()
                        .await
                        .map_err(|e| MonarrError::Network(redact_embedded_urls(&e.to_string())))?;
                    if !resp.status().is_success() {
                        return Err(MonarrError::Network(format!(
                            "webhook HTTP {}",
                            resp.status()
                        )));
                    }
                    return Ok(Some("posted direct webhook".to_string()));
                }
                if let Some(ref sink) = self.deps.notification_sink {
                    sink.dispatch_webhook(RacerWebhookDispatch {
                        event_kind: "racer_pushed".to_string(),
                        severity: severity.unwrap_or_else(|| "info".to_string()),
                        title: format!("Racer matched: {}", job.announce.title),
                        message: format!(
                            "[{}] {} ({} bytes)",
                            job.tracker_key, job.announce.title, job.announce.size_bytes
                        ),
                        channel_ids,
                        payload_override,
                        dedup_key: format!("racer:{}:{}", job.announce_id, row.id),
                    })
                    .await?;
                    return Ok(Some("dispatched via NotificationsEngine".to_string()));
                }
                if let Some(url_raw) = webhook_url {
                    let url = validate_http_url(&url_raw, allow_private_url)?;
                    let body = payload_override.unwrap_or_else(|| {
                        json!({
                            "announce_id": job.announce_id,
                            "tracker": job.tracker_key,
                            "title": job.announce.title,
                            "size_bytes": job.announce.size_bytes,
                            "filter_name": job.filter_name,
                            "is_freeleech": job.announce.is_freeleech,
                        })
                    });
                    let serialized =
                        serde_json::to_vec(&body).map_err(|e| MonarrError::Parse(e.to_string()))?;
                    if serialized.len() > MAX_WEBHOOK_PAYLOAD_BYTES {
                        return Err(MonarrError::Policy("webhook body > 64 KiB".into()));
                    }
                    let resp = self
                        .deps
                        .http
                        .no_redirect()
                        .post(url)
                        .timeout(Duration::from_secs(10))
                        .header("Content-Type", "application/json")
                        .body(serialized)
                        .send()
                        .await
                        .map_err(|e| MonarrError::Network(redact_embedded_urls(&e.to_string())))?;
                    if !resp.status().is_success() {
                        return Err(MonarrError::Network(format!(
                            "webhook HTTP {}",
                            resp.status()
                        )));
                    }
                    return Ok(Some("posted direct webhook".to_string()));
                }
                Err(MonarrError::Config(
                    "webhook action has neither NotificationSink nor webhook_url".into(),
                ))
            }
            RacerActionSpec::ExternalArr {
                app_kind,
                base_url,
                vault_api_key,
                download_client_id,
                allow_private_url,
            } => {
                let target_url = validate_http_url(
                    &format!("{}/api/v3/release/push", base_url.trim_end_matches('/')),
                    allow_private_url,
                )?;
                if job.dry_run {
                    return Ok(Some(format!("would push to external {app_kind}")));
                }
                let resolver = self.deps.resolver.as_ref().ok_or_else(|| {
                    MonarrError::ModuleUnavailable("AnnounceDownloadResolver not wired".into())
                })?;
                let spec = resolver
                    .resolve_announced_download_url(&job.announce.download_url)
                    .await?;
                let secrets = self.deps.secret_provider.as_ref().ok_or_else(|| {
                    MonarrError::Config(
                        "TrackerSecretProvider not configured for external_arr".into(),
                    )
                })?;
                let api_key = secrets.get_secret(&vault_api_key).await?.ok_or_else(|| {
                    MonarrError::Config(format!(
                        "missing external_arr vault secret '{vault_api_key}'"
                    ))
                })?;

                let meta = job.announce.metadata.as_ref();
                let body = json!({
                    "title": job.announce.title,
                    "downloadUrl": spec.download_url.expose_secret(),
                    "protocol": "torrent",
                    "publishDate": Utc::now().to_rfc3339(),
                    "indexer": job.tracker_key,
                    "size": job.announce.size_bytes,
                    "releaseGroup": meta.and_then(|m| m.release_group.clone()),
                    "releaseType": meta.and_then(|m| m.release_type.clone()),
                    "isFreeleech": job.announce.is_freeleech,
                    "downloadClientId": download_client_id,
                    "guid": job.announce_id,
                });
                let client = if allow_private_url {
                    self.deps.http.no_proxy()
                } else {
                    self.deps.http.standard()
                };
                let resp = client
                    .post(target_url)
                    .timeout(Duration::from_secs(10))
                    .header("X-Api-Key", api_key.expose_secret().trim())
                    .json(&body)
                    .send()
                    .await
                    .map_err(|e| MonarrError::Network(redact_embedded_urls(&e.to_string())))?;
                if !resp.status().is_success() {
                    return Err(MonarrError::Network(format!(
                        "external {app_kind} /release/push HTTP {}",
                        resp.status()
                    )));
                }
                let parsed: Value = resp
                    .json()
                    .await
                    .map_err(|e| MonarrError::Parse(format!("external {app_kind} parse: {e}")))?;
                let approved = parsed
                    .get("approved")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                if !approved {
                    let rejections = parsed
                        .get("rejections")
                        .and_then(Value::as_array)
                        .map(|arr| {
                            arr.iter()
                                .filter_map(Value::as_str)
                                .collect::<Vec<_>>()
                                .join("; ")
                        })
                        .unwrap_or_else(|| "rejected by external *arr".to_string());
                    return Err(MonarrError::Policy(rejections));
                }
                Ok(Some(format!("accepted by external {app_kind}")))
            }
            RacerActionSpec::CrossSeed {
                mode,
                dry_run,
                webhook_url,
                allow_private_url,
            } => {
                let effective_dry_run = dry_run || job.dry_run;
                let info_hash = job
                    .announce
                    .metadata
                    .as_ref()
                    .and_then(|m| m.info_hash.clone());
                let req = RacerCrossSeedRequest {
                    announce_id: job.announce_id.clone(),
                    download_url: job.announce.download_url.clone(),
                    name: job.announce.title.clone(),
                    info_hash,
                    tracker: job.tracker_key.clone(),
                    size_bytes: job.announce.size_bytes,
                    dry_run: effective_dry_run,
                };
                if mode == "webhook" {
                    let url_raw = webhook_url.ok_or_else(|| {
                        MonarrError::Parse("cross_seed webhook mode requires webhook_url".into())
                    })?;
                    let url = validate_http_url(&url_raw, allow_private_url)?;
                    let client = if allow_private_url {
                        self.deps.http.no_proxy()
                    } else {
                        self.deps.http.standard()
                    };
                    let resp = client
                        .post(url)
                        .timeout(Duration::from_secs(10))
                        .json(&req)
                        .send()
                        .await
                        .map_err(|e| MonarrError::Network(redact_embedded_urls(&e.to_string())))?;
                    if !resp.status().is_success() {
                        return Err(MonarrError::Network(format!(
                            "cross-seed webhook HTTP {}",
                            resp.status()
                        )));
                    }
                    return Ok(Some("dispatched cross-seed webhook".to_string()));
                }
                let sink = self.deps.cross_seed_sink.as_ref().ok_or_else(|| {
                    MonarrError::ModuleUnavailable("CrossSeedSink not wired".into())
                })?;
                let res = sink.trigger_cross_seed(req).await?;
                Ok(Some(res.to_string()))
            }
        }
    }
}

pub fn render_allowlisted_template(template: &str, job: &ActionJob) -> String {
    let category = job
        .announce
        .metadata
        .as_ref()
        .and_then(|m| m.category.as_deref())
        .unwrap_or("");
    let info_hash = job
        .announce
        .metadata
        .as_ref()
        .and_then(|m| m.info_hash.as_deref())
        .unwrap_or("");
    template
        .replace("{{.TorrentName}}", &job.announce.title)
        .replace("{{.Indexer}}", &job.tracker_key)
        .replace("{{.SizeBytes}}", &job.announce.size_bytes.to_string())
        .replace("{{.Category}}", category)
        .replace("{{.FilterName}}", &job.filter_name)
        .replace("{{.Freeleech}}", &job.announce.is_freeleech.to_string())
        .replace("{{.InfoHash}}", info_hash)
        .replace("{{.AnnounceId}}", &job.announce_id)
}

/// Bounded `mpsc::channel(256)` + `Semaphore(4)` action worker pool.
#[derive(Clone)]
pub struct ActionPipeline {
    tx: mpsc::Sender<ActionJob>,
    executor: ActionExecutor,
}

impl ActionPipeline {
    pub fn spawn(deps: ActionExecutionDeps, cancel: CancellationToken) -> Self {
        Self::spawn_supervised(deps, cancel).0
    }

    pub fn spawn_supervised(
        deps: ActionExecutionDeps,
        cancel: CancellationToken,
    ) -> (Self, tokio::task::JoinHandle<()>) {
        let (tx, mut rx) = mpsc::channel::<ActionJob>(ACTION_QUEUE_CAP);
        let executor = ActionExecutor::new(deps);
        let worker_exec = executor.clone();
        let sem = Arc::new(Semaphore::new(ACTION_CONCURRENCY_MAX));

        let handle = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    maybe_job = rx.recv() => {
                        let Some(job) = maybe_job else { break; };
                        let permit = match sem.clone().acquire_owned().await {
                            Ok(p) => p,
                            Err(_) => break,
                        };
                        let exec = worker_exec.clone();
                        tokio::spawn(async move {
                            let _p = permit;
                            let _ = exec.execute_job(job).await;
                        });
                    }
                }
            }
        });

        (Self { tx, executor }, handle)
    }

    pub fn try_enqueue(&self, job: ActionJob) -> Result<()> {
        self.tx.try_send(job).map_err(|e| match e {
            mpsc::error::TrySendError::Full(_) => MonarrError::RateLimited {
                retry_after_ms: 1000,
            },
            mpsc::error::TrySendError::Closed(_) => {
                MonarrError::ModuleUnavailable("racer action pipeline closed".into())
            }
        })
    }

    pub fn executor(&self) -> &ActionExecutor {
        &self.executor
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    struct StubSink(Arc<AtomicUsize>);
    #[async_trait]
    impl RacerNotificationSink for StubSink {
        async fn dispatch_webhook(&self, _req: RacerWebhookDispatch) -> Result<()> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    #[tokio::test]
    async fn direct_webhook_url_fires_http_post_when_channel_ids_empty_even_with_sink() {
        let direct_hits = Arc::new(AtomicUsize::new(0));
        let sink_hits = Arc::new(AtomicUsize::new(0));
        let hits_c = Arc::clone(&direct_hits);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 2048];
                let _ = sock.read(&mut buf).await;
                hits_c.fetch_add(1, Ordering::SeqCst);
                let _ = sock
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await;
                let _ = sock.shutdown().await;
            }
        });

        let db = Arc::new(monarr_db::Database::open_in_memory().unwrap());
        let store = Arc::new(RacerStore::new(db));
        let deps = ActionExecutionDeps {
            http: HttpClientPool::new().unwrap(),
            store: Some(store),
            notification_sink: Some(Arc::new(StubSink(Arc::clone(&sink_hits)))),
            ..Default::default()
        };
        let exec = ActionExecutor::new(deps);
        let row = RacerActionRow {
            id: "act-wh-1".into(),
            filter_id: "f-1".into(),
            name: "Direct Webhook".into(),
            action_type: "webhook".into(),
            enabled: true,
            priority: 0,
            continue_on_error: false,
            delay_secs: 0,
            max_grabs_per_hour: None,
            retry_max: 0,
            retry_backoff_secs: 1,
            config_json: json!({
                "channel_ids": [],
                "webhook_url": format!("http://{addr}/hook"),
                "allow_private_url": true,
            }),
            updated_at: Utc::now(),
        };
        let job = ActionJob {
            announce_id: "ann-1".into(),
            filter_id: "f-1".into(),
            filter_name: "Movies".into(),
            tracker_key: "ptp".into(),
            announce: IrcAnnounce {
                tracker: "ptp".into(),
                title: "Movie.2025.1080p".into(),
                download_url: "irc://ptp/torrent/1".into(),
                size_bytes: 1000,
                is_freeleech: false,
                metadata: None,
            },
            actions: vec![row],
            dry_run: false,
        };

        let summary = exec.execute_job(job).await;
        assert_eq!(summary.len(), 1);
        assert_eq!(summary[0].status, "succeeded");
        assert_eq!(direct_hits.load(Ordering::SeqCst), 1);
        assert_eq!(sink_hits.load(Ordering::SeqCst), 0);
        srv.abort();
    }
}
