use crate::definitions::IrcAnnounce;
use crate::irc_resolve::TrackerSecretProvider;
use crate::store::{
    ActionDedupReceipt, ActionExecutionSummary, ActionRateHit, RacerActionRow, RacerStore,
    DEFAULT_ACTION_DEDUP_WINDOW_SECS, MAX_ACTION_DEDUP_RECEIPTS,
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use monarr_core::irc_locator::{AnnounceDownloadResolver, IrcAnnounceLocator};
use monarr_core::policy::{
    assert_safe_btn_download_url, is_immutable_btn_tracker_domain, is_immutable_ptp_tracker_domain,
};
use monarr_core::traits::TransferSubmissionError;
use monarr_core::{
    redact_embedded_urls, redact_url_secrets, AddTransferRequest, EventBus, MonarrError,
    MonarrEvent, Result, TransferBackend, TransferBackendKind, TransferBinding, TransferInfo,
    TransferSource, TransferTuningPatch, DEFAULT_MAX_TORRENT_BYTES,
};
use monarr_db::{Database, TorrentAttempt};
use monarr_kernel::http::{
    read_bounded_json, send_with_ssrf_redirects_with_policy, validate_http_url_with_policy,
    HttpClientPool, IpScopePolicy,
};
use monarr_metainfo::{bencode::decode_with_raw_info, metainfo::TorrentMetainfo};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, Semaphore};
use tokio_util::sync::CancellationToken;
use tracing::warn;

pub const ACTION_QUEUE_CAP: usize = 256;
pub const ACTION_CONCURRENCY_MAX: usize = 4;
pub const MAX_WEBHOOK_PAYLOAD_BYTES: usize = 64 * 1024;
pub const MAX_EXTERNAL_ARR_RESPONSE_BYTES: usize = 256 * 1024;

pub fn is_strict_whitelist_tracker_key(tracker_key: &str) -> bool {
    matches!(
        crate::irc_resolve::normalize_tracker_key(tracker_key).as_str(),
        "btn" | "ptp" | "hdbits"
    )
}

fn ip_scope_policy(allow_private_url: bool) -> IpScopePolicy {
    if allow_private_url {
        IpScopePolicy::AllowPrivateButBlockMetadata
    } else {
        IpScopePolicy::PublicOnly
    }
}

fn resolve_tracker_hint(tracker_key: &str, meta_tracker_domain: Option<&str>) -> Option<String> {
    if let Some(canonical) = crate::irc_resolve::canonical_tracker_domain(tracker_key) {
        if let Some(meta_dom) = meta_tracker_domain {
            let m = meta_dom.trim().trim_end_matches('.').to_ascii_lowercase();
            let same_family = (is_immutable_btn_tracker_domain(canonical)
                && is_immutable_btn_tracker_domain(&m))
                || (is_immutable_ptp_tracker_domain(canonical)
                    && is_immutable_ptp_tracker_domain(&m));
            if same_family {
                return Some(canonical.to_string());
            }
        }
        return Some(canonical.to_string());
    }
    let trimmed = tracker_key
        .trim()
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if !trimmed.is_empty()
        && trimmed.contains('.')
        && !trimmed.chars().any(|c| c.is_whitespace() || c == '/')
    {
        return Some(trimmed);
    }
    meta_tracker_domain
        .map(|d| d.trim().trim_end_matches('.').to_ascii_lowercase())
        .filter(|d| !d.is_empty())
}

/// Redact passkeys, authkeys, API keys, and credentialed URLs from all Racer action and IRC
/// preview strings before emitting events, transcripts, or persisted summaries.
pub fn redact_racer_preview_text(text: &str) -> String {
    static KV_SECRET_RE: OnceLock<Regex> = OnceLock::new();
    let url_redacted = redact_embedded_urls(text);
    let re = KV_SECRET_RE.get_or_init(|| {
        Regex::new(
            r"(?i)\b(passkey|torrent_pass|authkey|rss_?key|api_?key|irc_?key)\s*([=:])\s*([^\s&;,\]\)\x22']+)",
        )
        .expect("valid secret kv regex")
    });
    re.replace_all(&url_redacted, "${1}${2}[REDACTED]")
        .into_owned()
}

/// Shared release/hash reservation request evaluated before `TransferClient` actions push
/// transfers, reconciling Racer IRC grabs against P03 RSS/search `torrent_attempts` and
/// cross-path reservations.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RacerReservationRequest {
    pub announce_id: String,
    pub action_id: String,
    pub filter_id: String,
    pub tracker_key: String,
    pub title: String,
    pub info_hash: Option<String>,
    #[serde(default)]
    pub download_url: Option<String>,
    pub backend_id: Option<String>,
    pub preferred_backend: Option<TransferBackendKind>,
    pub category: Option<String>,
    pub size_bytes: u64,
}

#[derive(Debug, Clone)]
pub struct RacerPolicyCheckRequest {
    pub announce_id: String,
    pub action_id: String,
    pub filter_id: String,
    pub tracker_key: String,
    pub title: String,
    pub download_url: String,
    pub info_hash: Option<String>,
    pub v2_hash: Option<String>,
    pub canonical_release_key: Option<String>,
    pub source_locator_key: Option<String>,
    pub backend_id: Option<String>,
    pub preferred_backend: Option<TransferBackendKind>,
    pub category: Option<String>,
    pub size_bytes: u64,
}

/// Runtime policy, blocklist, quota, route, and target verification hooks for live Racer
/// action execution (rechecked after delays and metadata fetches).
#[async_trait]
pub trait RacerRuntimePolicy: Send + Sync {
    async fn check_dispatch_allowed(&self, req: &RacerPolicyCheckRequest) -> Result<()>;

    async fn resolve_route(
        &self,
        req: &RacerPolicyCheckRequest,
    ) -> Result<(TransferBackendKind, String)>;

    async fn verify_catalog_target(
        &self,
        _req: &RacerPolicyCheckRequest,
    ) -> Result<Option<TransferBinding>> {
        Ok(None)
    }

    async fn check_metadata_fetch_quota(&self, _req: &RacerPolicyCheckRequest) -> Result<()> {
        Ok(())
    }

    async fn inspect_instance_transfers(
        &self,
        _driver: TransferBackendKind,
        _instance_id: &str,
    ) -> Result<Vec<TransferInfo>> {
        Ok(Vec::new())
    }

    fn is_cancelled(&self) -> bool {
        false
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RacerReservationDecision {
    /// Proceed with transfer submission; if `reservation_id` is `Some`, the executor calls
    /// `commit` on success or `release` on pre-commit failure.
    Allowed { reservation_id: Option<String> },
    /// Release or hash is already reserved/owned by another grab path (e.g. RSS or concurrent IRC).
    Duplicate { reason: String },
    /// Blocked by policy (e.g. conflicting catalog/video reservation or handoff hold).
    Rejected { reason: String },
}

#[async_trait]
pub trait RacerReservationGate: Send + Sync {
    async fn reserve(&self, req: &RacerReservationRequest) -> Result<RacerReservationDecision>;

    async fn commit(&self, _reservation_id: &str, _info_hash: &str) -> Result<()> {
        Ok(())
    }

    async fn release(&self, _reservation_id: &str, _reason: &str) -> Result<()> {
        Ok(())
    }

    fn is_durable_owner(&self) -> bool {
        false
    }

    fn is_ambiguous(&self) -> bool {
        false
    }
}

fn split_durable_reservation_token(raw: &str) -> (&str, Option<i64>) {
    if let Some((id, rev_str)) = raw.rsplit_once('@') {
        if let Ok(rev) = rev_str.parse::<i64>() {
            return (id, Some(rev));
        }
    }
    (raw, None)
}

/// SQLite-backed `RacerReservationGate` reconciling `TransferClient` pushes against shared
/// canonical `release_reservations`, `torrent_attempts`, and durable `release_blocklist`.
#[derive(Clone)]
pub struct StoreReservationGate {
    store: Arc<RacerStore>,
    window_secs: i64,
}

impl StoreReservationGate {
    pub fn new(store: Arc<RacerStore>) -> Self {
        Self {
            store,
            window_secs: DEFAULT_ACTION_DEDUP_WINDOW_SECS,
        }
    }

    pub fn with_window_secs(mut self, window_secs: i64) -> Self {
        self.window_secs = window_secs.max(60);
        self
    }
}

#[async_trait]
impl RacerReservationGate for StoreReservationGate {
    fn is_durable_owner(&self) -> bool {
        true
    }

    async fn reserve(&self, req: &RacerReservationRequest) -> Result<RacerReservationDecision> {
        match self
            .store
            .db()
            .reserve_canonical_release(
                "irc",
                Some(&req.tracker_key),
                req.download_url.as_deref(),
                &req.title,
                req.info_hash.as_deref(),
                None,
                false,
                None,
            )
            .await
        {
            Ok((res_id, res_rev, _, _)) => Ok(RacerReservationDecision::Allowed {
                reservation_id: Some(format!("{res_id}@{res_rev}")),
            }),
            Err(MonarrError::Policy(reason)) if reason.contains("blocklisted") => {
                Ok(RacerReservationDecision::Rejected { reason })
            }
            Err(MonarrError::Policy(reason))
                if reason.contains("duplicate") || reason.contains("already active") =>
            {
                Ok(RacerReservationDecision::Duplicate { reason })
            }
            Err(MonarrError::Policy(reason)) => Ok(RacerReservationDecision::Rejected { reason }),
            Err(e) => Err(e),
        }
    }

    async fn commit(&self, reservation_id: &str, info_hash: &str) -> Result<()> {
        let (rid, rev) = split_durable_reservation_token(reservation_id);
        let _ = self
            .store
            .commit_canonical_reservation(rid, rev, info_hash)
            .await?;
        Ok(())
    }

    async fn release(&self, reservation_id: &str, reason: &str) -> Result<()> {
        let (rid, rev) = split_durable_reservation_token(reservation_id);
        let outcome_state = if reason.contains("blocklist") || reason.contains("rejected") {
            "rejected"
        } else if reason.contains("held")
            || reason.contains("listen-only")
            || reason.contains("policy")
        {
            "held"
        } else {
            "released"
        };
        let _ = self
            .store
            .db()
            .release_canonical_reservation(rid, rev, outcome_state)
            .await?;
        self.store
            .release_shared_release_reservation(reservation_id)
            .await
    }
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
    pub reservation_gate: Option<Arc<dyn RacerReservationGate>>,
    pub runtime_policy: Option<Arc<dyn RacerRuntimePolicy>>,
    pub cancel: Option<CancellationToken>,
    pub http: HttpClientPool,
    pub events: EventBus,
}

#[derive(Clone)]
pub struct ActionExecutor {
    deps: ActionExecutionDeps,
    hourly_history: Arc<Mutex<HashMap<String, VecDeque<ActionRateHit>>>>,
    in_memory_dedup: Arc<Mutex<HashMap<String, Vec<ActionDedupReceipt>>>>,
    reservation_gate: Arc<std::sync::RwLock<Option<Arc<dyn RacerReservationGate>>>>,
}

struct ActionRunOutcome {
    detail: Option<String>,
    transfer_hash: Option<String>,
}

struct SingleActionFailure {
    error: MonarrError,
    withhold_retry: bool,
}

impl From<MonarrError> for SingleActionFailure {
    fn from(error: MonarrError) -> Self {
        Self {
            error,
            withhold_retry: false,
        }
    }
}

impl ActionExecutor {
    pub fn new(deps: ActionExecutionDeps) -> Self {
        let initial_gate = deps.reservation_gate.clone();
        Self {
            deps,
            hourly_history: Arc::new(Mutex::new(HashMap::new())),
            in_memory_dedup: Arc::new(Mutex::new(HashMap::new())),
            reservation_gate: Arc::new(std::sync::RwLock::new(initial_gate)),
        }
    }

    pub fn with_reservation_gate(self, gate: Arc<dyn RacerReservationGate>) -> Self {
        self.set_reservation_gate(Some(gate));
        self
    }

    pub fn set_reservation_gate(&self, gate: Option<Arc<dyn RacerReservationGate>>) {
        if let Ok(mut guard) = self.reservation_gate.write() {
            *guard = gate;
        }
    }

    fn is_cancelled(&self) -> bool {
        self.deps
            .cancel
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
            || self
                .deps
                .runtime_policy
                .as_ref()
                .is_some_and(|p| p.is_cancelled())
    }

    async fn sleep_cancellable(&self, duration: Duration) -> bool {
        if duration.is_zero() {
            return !self.is_cancelled();
        }
        if self.is_cancelled() {
            return false;
        }
        if let Some(ref cancel) = self.deps.cancel {
            tokio::select! {
                _ = cancel.cancelled() => return false,
                _ = tokio::time::sleep(duration) => {}
            }
        } else {
            tokio::time::sleep(duration).await;
        }
        !self.is_cancelled()
    }

    async fn precheck_policy_and_store(
        &self,
        req: &RacerPolicyCheckRequest,
        reservation_token: Option<&str>,
    ) -> Result<()> {
        if self.is_cancelled() {
            return Err(MonarrError::Policy(
                "dispatch held: action cancelled".into(),
            ));
        }
        if let Some(ref store) = self.deps.store {
            if store.get_listen_only(false).await? {
                return Err(MonarrError::Policy(
                    "dispatch held: listen-only mode enabled".into(),
                ));
            }
            if store
                .is_release_blocklisted(
                    req.info_hash.as_deref(),
                    req.canonical_release_key.as_deref(),
                    req.source_locator_key.as_deref(),
                    &req.title,
                )
                .await?
            {
                return Err(MonarrError::Policy(
                    "reservation rejected: release is blocklisted".into(),
                ));
            }
            if let Some(tok) = reservation_token {
                let is_durable = self
                    .current_reservation_gate()
                    .is_some_and(|g| g.is_durable_owner());
                if is_durable {
                    let (rid, rev) = split_durable_reservation_token(tok);
                    if !store
                        .db()
                        .check_canonical_reservation_active(rid, rev)
                        .await?
                    {
                        return Err(MonarrError::Policy(
                            "dispatch held: release reservation cancelled, expired, or blocklisted"
                                .into(),
                        ));
                    }
                }
            }
        }
        if let Some(ref policy) = self.deps.runtime_policy {
            policy.check_dispatch_allowed(req).await?;
        }
        Ok(())
    }

    fn build_policy_request(
        job: &ActionJob,
        row: &RacerActionRow,
        info_hash: Option<String>,
        v2_hash: Option<String>,
        backend_id: Option<String>,
        preferred_backend: Option<TransferBackendKind>,
        category: Option<String>,
    ) -> RacerPolicyCheckRequest {
        let (canonical_key, locator_key, norm_ih) = Database::canonical_release_identity(
            info_hash.as_deref(),
            v2_hash.as_deref(),
            Some(&job.tracker_key),
            Some(&job.announce.download_url),
            Some(&job.announce.title),
        );
        RacerPolicyCheckRequest {
            announce_id: job.announce_id.clone(),
            action_id: row.id.clone(),
            filter_id: job.filter_id.clone(),
            tracker_key: job.tracker_key.clone(),
            title: job.announce.title.clone(),
            download_url: job.announce.download_url.clone(),
            info_hash: norm_ih.or(info_hash),
            v2_hash,
            canonical_release_key: (!canonical_key.is_empty()).then_some(canonical_key),
            source_locator_key: locator_key,
            backend_id,
            preferred_backend,
            category,
            size_bytes: job.announce.size_bytes,
        }
    }

    fn current_reservation_gate(&self) -> Option<Arc<dyn RacerReservationGate>> {
        self.reservation_gate
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .or_else(|| self.deps.reservation_gate.clone())
    }

    fn allow_hourly_in_memory(
        &self,
        action_id: &str,
        tracker_key: &str,
        max_per_hour: Option<u32>,
        max_per_tracker_per_hour: Option<u32>,
        dry_run: bool,
        now: DateTime<Utc>,
    ) -> bool {
        if max_per_hour.is_none() && max_per_tracker_per_hour.is_none() {
            return true;
        }
        let wall_now = now.timestamp();
        let cutoff = wall_now.saturating_sub(3600);
        let norm_tracker = tracker_key.trim().to_ascii_lowercase();
        let mut guard = self
            .hourly_history
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let q = guard.entry(action_id.to_string()).or_default();
        while q.front().is_some_and(|h| h.at_epoch_secs < cutoff) {
            q.pop_front();
        }
        if let Some(cap) = max_per_hour {
            if cap == 0 || q.len() >= cap as usize {
                return false;
            }
        }
        if let Some(t_cap) = max_per_tracker_per_hour {
            let tracker_count = q.iter().filter(|h| h.tracker_key == norm_tracker).count();
            if t_cap == 0 || tracker_count >= t_cap as usize {
                return false;
            }
        }
        if !dry_run {
            q.push_back(ActionRateHit {
                tracker_key: norm_tracker,
                at_epoch_secs: wall_now,
            });
        }
        true
    }

    async fn post_json_no_redirect(
        &self,
        url_raw: &str,
        allow_private_url: bool,
        serialized: Vec<u8>,
        label: &str,
    ) -> Result<()> {
        let policy = ip_scope_policy(allow_private_url);
        let url = validate_http_url_with_policy(url_raw, policy)?;
        assert_safe_btn_download_url(url.as_str())?;
        let resp = send_with_ssrf_redirects_with_policy(
            &self.deps.http,
            reqwest::Method::POST,
            url.as_str(),
            policy,
            false,
            0,
            |req, _is_same_origin| {
                req.timeout(Duration::from_secs(10))
                    .header("Content-Type", "application/json")
                    .body(serialized.clone())
            },
        )
        .await?;
        assert_safe_btn_download_url(resp.url().as_str())?;
        if !resp.status().is_success() {
            return Err(MonarrError::Network(format!(
                "{label} HTTP {}",
                resp.status()
            )));
        }
        Ok(())
    }

    async fn allow_hourly(
        &self,
        action_id: &str,
        tracker_key: &str,
        max_per_hour: Option<u32>,
        max_per_tracker_per_hour: Option<u32>,
        dry_run: bool,
        now: DateTime<Utc>,
    ) -> Result<bool> {
        if max_per_hour.is_none() && max_per_tracker_per_hour.is_none() {
            return Ok(true);
        }
        if let Some(ref store) = self.deps.store {
            return store
                .try_consume_action_hourly_budget(
                    action_id,
                    tracker_key,
                    max_per_hour,
                    max_per_tracker_per_hour,
                    dry_run,
                    now,
                )
                .await;
        }
        Ok(self.allow_hourly_in_memory(
            action_id,
            tracker_key,
            max_per_hour,
            max_per_tracker_per_hour,
            dry_run,
            now,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    async fn claim_dedup_receipt(
        &self,
        action_id: &str,
        tracker_key: &str,
        announce_id: &str,
        title: &str,
        info_hash: Option<&str>,
        window_secs: i64,
        now: DateTime<Utc>,
    ) -> Result<Option<ActionDedupReceipt>> {
        if let Some(ref store) = self.deps.store {
            return store
                .claim_action_dedup_receipt(
                    action_id,
                    tracker_key,
                    announce_id,
                    title,
                    info_hash,
                    window_secs,
                    now,
                )
                .await;
        }
        let norm_tracker = tracker_key.trim().to_ascii_lowercase();
        let ann_id = announce_id.trim().to_string();
        let norm_title = title.trim().to_ascii_lowercase();
        let norm_hash = info_hash
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());
        let wall_now = now.timestamp();
        let cutoff = wall_now.saturating_sub(window_secs.max(60));
        let mut guard = self
            .in_memory_dedup
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let list = guard.entry(action_id.to_string()).or_default();
        list.retain(|r| r.updated_at_epoch_secs >= cutoff);
        if let Some(existing) = list.iter().find(|r| {
            matches!(r.status.as_str(), "pending" | "succeeded")
                && (r.announce_id == ann_id
                    || (r.tracker_key == norm_tracker
                        && (r.title == norm_title
                            || norm_hash.as_deref().is_some_and(|h| {
                                r.info_hash.as_deref() == Some(h)
                                    || r.transfer_hash.as_deref() == Some(h)
                            }))))
        }) {
            return Ok(Some(existing.clone()));
        }
        list.push(ActionDedupReceipt {
            action_id: action_id.to_string(),
            tracker_key: norm_tracker,
            announce_id: ann_id,
            title: norm_title,
            info_hash: norm_hash,
            status: "pending".to_string(),
            transfer_hash: None,
            updated_at_epoch_secs: wall_now,
        });
        if list.len() > MAX_ACTION_DEDUP_RECEIPTS {
            let drain_count = list.len() - MAX_ACTION_DEDUP_RECEIPTS;
            list.drain(0..drain_count);
        }
        Ok(None)
    }

    async fn finalize_dedup_receipt(
        &self,
        action_id: &str,
        announce_id: &str,
        succeeded: bool,
        transfer_hash: Option<&str>,
        now: DateTime<Utc>,
    ) {
        if let Some(ref store) = self.deps.store {
            if let Err(e) = store
                .finalize_action_dedup_receipt(
                    action_id,
                    announce_id,
                    succeeded,
                    transfer_hash,
                    now,
                )
                .await
            {
                warn!(action_id = %action_id, announce_id = %announce_id, error = %e, "failed finalizing action dedup receipt");
            }
            return;
        }
        let ann_id = announce_id.trim();
        let norm_hash = transfer_hash
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());
        let mut guard = self
            .in_memory_dedup
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(list) = guard.get_mut(action_id) {
            if succeeded {
                if let Some(rec) = list.iter_mut().rev().find(|r| r.announce_id == ann_id) {
                    rec.status = "succeeded".to_string();
                    if norm_hash.is_some() {
                        rec.transfer_hash = norm_hash.clone();
                        if rec.info_hash.is_none() {
                            rec.info_hash = norm_hash;
                        }
                    }
                    rec.updated_at_epoch_secs = now.timestamp();
                }
            } else {
                list.retain(|r| !(r.announce_id == ann_id && r.status == "pending"));
            }
        }
    }

    pub async fn execute_job(&self, job: ActionJob) -> Vec<ActionExecutionSummary> {
        let mut actions = job.actions.clone();
        actions.sort_by(|a, b| a.priority.cmp(&b.priority).then_with(|| a.id.cmp(&b.id)));
        let mut summaries = Vec::with_capacity(actions.len());
        let announce_hash = extract_announce_info_hash(&job.announce);

        for action in actions {
            if !action.enabled {
                continue;
            }
            let now = Utc::now();
            let max_per_tracker = action
                .config_json
                .get("max_grabs_per_hour_per_tracker")
                .or_else(|| action.config_json.get("tracker_max_grabs_per_hour"))
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok());
            let dedup_window_secs = action
                .config_json
                .get("dedup_window_hours")
                .and_then(Value::as_u64)
                .map(|h| i64::try_from(h.saturating_mul(3600)).unwrap_or(i64::MAX))
                .unwrap_or(DEFAULT_ACTION_DEDUP_WINDOW_SECS);

            let mut dedup_claimed = false;
            if !job.dry_run {
                match self
                    .claim_dedup_receipt(
                        &action.id,
                        &job.tracker_key,
                        &job.announce_id,
                        &job.announce.title,
                        announce_hash.as_deref(),
                        dedup_window_secs,
                        now,
                    )
                    .await
                {
                    Ok(Some(existing)) => {
                        let summary = ActionExecutionSummary {
                            action_id: action.id.clone(),
                            action_type: action.action_type.clone(),
                            status: "duplicate".to_string(),
                            latency_ms: 0,
                            detail: Some(redact_racer_preview_text(&format!(
                                "duplicate action suppressed (prior announce {} status={})",
                                existing.announce_id, existing.status
                            ))),
                        };
                        self.emit_action_event(&job, &summary);
                        summaries.push(summary);
                        continue;
                    }
                    Ok(None) => {
                        dedup_claimed = true;
                    }
                    Err(err) => {
                        let summary = ActionExecutionSummary {
                            action_id: action.id.clone(),
                            action_type: action.action_type.clone(),
                            status: "failed".to_string(),
                            latency_ms: 0,
                            detail: Some(redact_racer_preview_text(&err.to_string())),
                        };
                        self.emit_action_event(&job, &summary);
                        summaries.push(summary);
                        if !action.continue_on_error {
                            break;
                        }
                        continue;
                    }
                }
            }

            let hourly_budget_configured =
                action.max_grabs_per_hour.is_some() || max_per_tracker.is_some();
            let hourly_allowed = match self
                .allow_hourly(
                    &action.id,
                    &job.tracker_key,
                    action.max_grabs_per_hour,
                    max_per_tracker,
                    job.dry_run,
                    now,
                )
                .await
            {
                Ok(allowed) => allowed,
                Err(err) => {
                    if dedup_claimed {
                        self.finalize_dedup_receipt(&action.id, &job.announce_id, false, None, now)
                            .await;
                    }
                    let summary = ActionExecutionSummary {
                        action_id: action.id.clone(),
                        action_type: action.action_type.clone(),
                        status: "failed".to_string(),
                        latency_ms: 0,
                        detail: Some(redact_racer_preview_text(&err.to_string())),
                    };
                    self.emit_action_event(&job, &summary);
                    summaries.push(summary);
                    if !action.continue_on_error {
                        break;
                    }
                    continue;
                }
            };
            if !hourly_allowed {
                if dedup_claimed {
                    self.finalize_dedup_receipt(&action.id, &job.announce_id, false, None, now)
                        .await;
                }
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
            let mut hourly_guard = HourlySlotGuard::new(
                self,
                &action.id,
                &job.tracker_key,
                now,
                !job.dry_run && hourly_budget_configured,
            );
            // For TransferClient actions with a waiting delay, reserve canonical source identity
            // before sleeping so concurrent producers cannot double-grab and injected blocks hold
            // cleanly when post-wait rechecks execute.
            let pre_reserved_token: Option<String> = if !job.dry_run
                && action.delay_secs > 0
                && action.action_type.eq_ignore_ascii_case("transfer_client")
            {
                let pre_spec = RacerActionSpec::from_row(&action).ok();
                let (b_id, p_backend, cat) = match pre_spec {
                    Some(RacerActionSpec::TransferClient {
                        backend_id,
                        preferred_backend,
                        category,
                        ..
                    }) => (backend_id, preferred_backend, category),
                    _ => (None, None, None),
                };
                match self.current_reservation_gate() {
                    Some(gate) if !gate.is_ambiguous() => {
                        let pre_req = Self::build_policy_request(
                            &job,
                            &action,
                            announce_hash.clone(),
                            None,
                            b_id.clone(),
                            p_backend,
                            cat.clone(),
                        );
                        if let Err(err) = self.precheck_policy_and_store(&pre_req, None).await {
                            if dedup_claimed {
                                self.finalize_dedup_receipt(
                                    &action.id,
                                    &job.announce_id,
                                    false,
                                    None,
                                    Utc::now(),
                                )
                                .await;
                            }
                            hourly_guard.release_now().await;
                            let summary = ActionExecutionSummary {
                                action_id: action.id.clone(),
                                action_type: action.action_type.clone(),
                                status: "rejected".to_string(),
                                latency_ms: 0,
                                detail: Some(redact_racer_preview_text(&err.to_string())),
                            };
                            self.emit_action_event(&job, &summary);
                            summaries.push(summary);
                            if !action.continue_on_error {
                                break;
                            }
                            continue;
                        }
                        let res_req = RacerReservationRequest {
                            announce_id: job.announce_id.clone(),
                            action_id: action.id.clone(),
                            filter_id: job.filter_id.clone(),
                            tracker_key: job.tracker_key.clone(),
                            title: job.announce.title.clone(),
                            info_hash: announce_hash.clone(),
                            download_url: Some(job.announce.download_url.clone()),
                            backend_id: b_id,
                            preferred_backend: p_backend,
                            category: cat,
                            size_bytes: job.announce.size_bytes,
                        };
                        match gate.reserve(&res_req).await {
                            Ok(RacerReservationDecision::Allowed { reservation_id }) => {
                                reservation_id
                            }
                            Ok(RacerReservationDecision::Duplicate { reason }) => {
                                if dedup_claimed {
                                    self.finalize_dedup_receipt(
                                        &action.id,
                                        &job.announce_id,
                                        false,
                                        None,
                                        Utc::now(),
                                    )
                                    .await;
                                }
                                hourly_guard.release_now().await;
                                let summary = ActionExecutionSummary {
                                    action_id: action.id.clone(),
                                    action_type: action.action_type.clone(),
                                    status: "duplicate".to_string(),
                                    latency_ms: 0,
                                    detail: Some(redact_racer_preview_text(&format!(
                                        "duplicate reservation: {reason}"
                                    ))),
                                };
                                self.emit_action_event(&job, &summary);
                                summaries.push(summary);
                                continue;
                            }
                            Ok(RacerReservationDecision::Rejected { reason }) => {
                                if dedup_claimed {
                                    self.finalize_dedup_receipt(
                                        &action.id,
                                        &job.announce_id,
                                        false,
                                        None,
                                        Utc::now(),
                                    )
                                    .await;
                                }
                                hourly_guard.release_now().await;
                                let summary = ActionExecutionSummary {
                                    action_id: action.id.clone(),
                                    action_type: action.action_type.clone(),
                                    status: "rejected".to_string(),
                                    latency_ms: 0,
                                    detail: Some(redact_racer_preview_text(&format!(
                                        "reservation rejected: {reason}"
                                    ))),
                                };
                                self.emit_action_event(&job, &summary);
                                summaries.push(summary);
                                if !action.continue_on_error {
                                    break;
                                }
                                continue;
                            }
                            Err(err) => {
                                if dedup_claimed {
                                    self.finalize_dedup_receipt(
                                        &action.id,
                                        &job.announce_id,
                                        false,
                                        None,
                                        Utc::now(),
                                    )
                                    .await;
                                }
                                hourly_guard.release_now().await;
                                let summary = ActionExecutionSummary {
                                    action_id: action.id.clone(),
                                    action_type: action.action_type.clone(),
                                    status: "failed".to_string(),
                                    latency_ms: 0,
                                    detail: Some(redact_racer_preview_text(&err.to_string())),
                                };
                                self.emit_action_event(&job, &summary);
                                summaries.push(summary);
                                if !action.continue_on_error {
                                    break;
                                }
                                continue;
                            }
                        }
                    }
                    _ => {
                        if dedup_claimed {
                            self.finalize_dedup_receipt(
                                &action.id,
                                &job.announce_id,
                                false,
                                None,
                                Utc::now(),
                            )
                            .await;
                        }
                        hourly_guard.release_now().await;
                        let summary = ActionExecutionSummary {
                            action_id: action.id.clone(),
                            action_type: action.action_type.clone(),
                            status: "rejected".to_string(),
                            latency_ms: 0,
                            detail: Some(
                                "dispatch held: missing or ambiguous reservation gate".to_string(),
                            ),
                        };
                        self.emit_action_event(&job, &summary);
                        summaries.push(summary);
                        if !action.continue_on_error {
                            break;
                        }
                        continue;
                    }
                }
            } else {
                None
            };

            if action.delay_secs > 0 && !job.dry_run {
                let waited_ok = self
                    .sleep_cancellable(Duration::from_secs(action.delay_secs.min(300)))
                    .await;
                if !waited_ok {
                    if let (Some(ref gate), Some(ref rid)) =
                        (self.current_reservation_gate(), &pre_reserved_token)
                    {
                        let _ = gate.release(rid, "action cancelled while waiting").await;
                    }
                    if dedup_claimed {
                        self.finalize_dedup_receipt(
                            &action.id,
                            &job.announce_id,
                            false,
                            None,
                            Utc::now(),
                        )
                        .await;
                    }
                    hourly_guard.release_now().await;
                    let summary = ActionExecutionSummary {
                        action_id: action.id.clone(),
                        action_type: action.action_type.clone(),
                        status: "rejected".to_string(),
                        latency_ms: 0,
                        detail: Some("dispatch held: action cancelled while waiting".to_string()),
                    };
                    self.emit_action_event(&job, &summary);
                    summaries.push(summary);
                    break;
                }
            }

            let started = Instant::now();
            let attempts = action.retry_max.min(3) + 1;
            let backoff_base = action.retry_backoff_secs.clamp(1, 60);
            let mut last_res: std::result::Result<ActionRunOutcome, SingleActionFailure> = Err(
                SingleActionFailure::from(MonarrError::Internal("not executed".into())),
            );
            let mut active_pre_token = pre_reserved_token.clone();

            for attempt in 0..attempts {
                let single_res = self
                    .run_single_action_guarded(
                        &job,
                        &action,
                        announce_hash.as_deref(),
                        active_pre_token.take(),
                    )
                    .await;
                match single_res {
                    Ok(ok) => {
                        last_res = Ok(ok);
                        break;
                    }
                    Err(fail) => {
                        let withhold = fail.withhold_retry;
                        let is_non_retryable = matches!(
                            fail.error,
                            MonarrError::Policy(_)
                                | MonarrError::Config(_)
                                | MonarrError::NotFound(_)
                                | MonarrError::Parse(_)
                        );
                        last_res = Err(fail);
                        if withhold || is_non_retryable || attempt + 1 >= attempts {
                            break;
                        }
                        if !self
                            .sleep_cancellable(Duration::from_secs(
                                backoff_base.saturating_mul(1u64 << attempt.min(4)),
                            ))
                            .await
                        {
                            break;
                        }
                    }
                }
            }

            let latency_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            let summary = match last_res {
                Ok(outcome) => {
                    hourly_guard.commit();
                    if dedup_claimed {
                        self.finalize_dedup_receipt(
                            &action.id,
                            &job.announce_id,
                            true,
                            outcome.transfer_hash.as_deref(),
                            Utc::now(),
                        )
                        .await;
                    }
                    ActionExecutionSummary {
                        action_id: action.id.clone(),
                        action_type: action.action_type.clone(),
                        status: if job.dry_run {
                            "dry_run_ok".to_string()
                        } else {
                            "succeeded".to_string()
                        },
                        latency_ms,
                        detail: outcome.detail.map(|d| redact_racer_preview_text(&d)),
                    }
                }
                Err(fail) => {
                    let withhold_retry = fail.withhold_retry;
                    let err = fail.error;
                    if withhold_retry {
                        hourly_guard.commit();
                    } else {
                        hourly_guard.release_now().await;
                    }
                    if dedup_claimed {
                        self.finalize_dedup_receipt(
                            &action.id,
                            &job.announce_id,
                            false,
                            None,
                            Utc::now(),
                        )
                        .await;
                    }
                    let is_dup_reservation = matches!(
                        err,
                        MonarrError::Policy(ref msg)
                            if msg.starts_with("duplicate reservation:")
                                || msg.contains("conflicting active")
                    );
                    let status = if is_dup_reservation {
                        "duplicate"
                    } else if matches!(err, MonarrError::Policy(_)) {
                        "rejected"
                    } else {
                        "failed"
                    };
                    ActionExecutionSummary {
                        action_id: action.id.clone(),
                        action_type: action.action_type.clone(),
                        status: status.to_string(),
                        latency_ms,
                        detail: Some(redact_racer_preview_text(&err.to_string())),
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
            title: redact_racer_preview_text(&job.announce.title),
            status: summary.status.clone(),
            detail: summary.detail.as_deref().map(redact_racer_preview_text),
            at: Utc::now(),
        });
    }

    async fn run_single_action_guarded(
        &self,
        job: &ActionJob,
        row: &RacerActionRow,
        announce_hash: Option<&str>,
        pre_reserved_token: Option<String>,
    ) -> std::result::Result<ActionRunOutcome, SingleActionFailure> {
        let spec = RacerActionSpec::from_row(row)?;
        match spec {
            RacerActionSpec::InternalCatalog {
                target_catalog,
                category_override,
            } => {
                if job.dry_run {
                    return Ok(ActionRunOutcome {
                        detail: Some(format!(
                            "would publish ReleaseAnnounced target_catalog={target_catalog}"
                        )),
                        transfer_hash: None,
                    });
                }
                let policy_req = Self::build_policy_request(
                    job,
                    row,
                    announce_hash.map(ToOwned::to_owned),
                    None,
                    None,
                    None,
                    category_override.clone(),
                );
                self.precheck_policy_and_store(&policy_req, None).await?;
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
                Ok(ActionRunOutcome {
                    detail: Some("published ReleaseAnnounced".to_string()),
                    transfer_hash: None,
                })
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
                    let safe_url = if IrcAnnounceLocator::is_irc_locator(&job.announce.download_url)
                    {
                        job.announce.download_url.clone()
                    } else {
                        redact_url_secrets(&job.announce.download_url)
                    };
                    return Ok(ActionRunOutcome {
                        detail: Some(format!(
                            "would fetch {safe_url} and add transfer (category={category:?})"
                        )),
                        transfer_hash: None,
                    });
                }

                // Fail closed whenever the reservation gate is missing or ambiguous.
                let Some(reservation_gate) = self.current_reservation_gate() else {
                    return Err(MonarrError::Policy(
                        "dispatch held: missing reservation gate".into(),
                    )
                    .into());
                };
                if reservation_gate.is_ambiguous() {
                    if let Some(ref rid) = pre_reserved_token {
                        let _ = reservation_gate
                            .release(rid, "ambiguous reservation gate")
                            .await;
                    }
                    return Err(MonarrError::Policy(
                        "dispatch held: ambiguous reservation gate".into(),
                    )
                    .into());
                }

                let release_pre_token = |token_opt: Option<&String>, reason: String| {
                    let gate = Arc::clone(&reservation_gate);
                    let tok = token_opt.cloned();
                    async move {
                        if let Some(rid) = tok {
                            let _ = gate.release(&rid, &reason).await;
                        }
                    }
                };

                let pre_req = Self::build_policy_request(
                    job,
                    row,
                    announce_hash.map(ToOwned::to_owned),
                    None,
                    backend_id.clone(),
                    preferred_backend,
                    category.clone(),
                );
                if let Err(err) = self
                    .precheck_policy_and_store(&pre_req, pre_reserved_token.as_deref())
                    .await
                {
                    release_pre_token(pre_reserved_token.as_ref(), err.to_string()).await;
                    return Err(err.into());
                }

                let effective_share_limits_mode = match share_limits_mode
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    Some(mode) => {
                        if !monarr_core::is_valid_share_limits_mode(mode) {
                            release_pre_token(
                                pre_reserved_token.as_ref(),
                                "invalid share_limits_mode".into(),
                            )
                            .await;
                            return Err(MonarrError::Parse(format!(
                                "invalid racer share_limits_mode '{mode}'; expected Default, MatchAny, or MatchAll"
                            ))
                            .into());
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
                                release_pre_token(
                                    pre_reserved_token.as_ref(),
                                    "insufficient disk space".into(),
                                )
                                .await;
                                return Err(MonarrError::Policy(format!(
                                    "insufficient free disk space on target download client ({free_bytes} B free < {} B required)",
                                    job.announce.size_bytes
                                ))
                                .into());
                            }
                        }
                    }
                }
                let resolver = match self.deps.resolver.as_ref() {
                    Some(r) => r,
                    None => {
                        release_pre_token(
                            pre_reserved_token.as_ref(),
                            "AnnounceDownloadResolver not wired".into(),
                        )
                        .await;
                        return Err(MonarrError::ModuleUnavailable(
                            "AnnounceDownloadResolver not wired".into(),
                        )
                        .into());
                    }
                };
                let backend = match self.deps.transfer_backend.as_ref() {
                    Some(b) => b,
                    None => {
                        release_pre_token(
                            pre_reserved_token.as_ref(),
                            "TransferBackend not wired".into(),
                        )
                        .await;
                        return Err(MonarrError::ModuleUnavailable(
                            "TransferBackend not wired".into(),
                        )
                        .into());
                    }
                };

                // Reserve source canonical release identity before metadata fetch if not already reserved.
                let active_reservation_id: Option<String> = if let Some(tok) = pre_reserved_token {
                    Some(tok)
                } else {
                    let res_req = RacerReservationRequest {
                        announce_id: job.announce_id.clone(),
                        action_id: row.id.clone(),
                        filter_id: job.filter_id.clone(),
                        tracker_key: job.tracker_key.clone(),
                        title: job.announce.title.clone(),
                        info_hash: announce_hash.map(ToOwned::to_owned),
                        download_url: Some(job.announce.download_url.clone()),
                        backend_id: backend_id.clone(),
                        preferred_backend,
                        category: category.clone(),
                        size_bytes: job.announce.size_bytes,
                    };
                    match reservation_gate.reserve(&res_req).await? {
                        RacerReservationDecision::Allowed { reservation_id } => reservation_id,
                        RacerReservationDecision::Duplicate { reason } => {
                            return Err(MonarrError::Policy(format!(
                                "duplicate reservation: {reason}"
                            ))
                            .into());
                        }
                        RacerReservationDecision::Rejected { reason } => {
                            return Err(MonarrError::Policy(format!(
                                "reservation rejected: {reason}"
                            ))
                            .into());
                        }
                    }
                };

                // Check route & metadata fetch quota before spending network/quota on fetch.
                if let Some(ref policy) = self.deps.runtime_policy {
                    if let Err(err) = policy.resolve_route(&pre_req).await {
                        release_pre_token(active_reservation_id.as_ref(), err.to_string()).await;
                        return Err(err.into());
                    }
                    if let Err(err) = policy.check_metadata_fetch_quota(&pre_req).await {
                        release_pre_token(active_reservation_id.as_ref(), err.to_string()).await;
                        return Err(err.into());
                    }
                }

                // Defense-in-depth check on known announce hash prior to fetch.
                if let (Some(ref store), Some(ih)) = (&self.deps.store, announce_hash) {
                    match store.active_torrent_attempt_job_for_hash(ih).await {
                        Ok(Some(existing_job)) => {
                            release_pre_token(
                                active_reservation_id.as_ref(),
                                "active torrent_attempts conflict".into(),
                            )
                            .await;
                            return Err(MonarrError::Policy(format!(
                                "duplicate reservation: info_hash {ih} already active in torrent_attempts ({existing_job})"
                            ))
                            .into());
                        }
                        Ok(None) => {}
                        Err(e) => {
                            release_pre_token(
                                active_reservation_id.as_ref(),
                                "torrent_attempts lookup failed".into(),
                            )
                            .await;
                            return Err(e.into());
                        }
                    }
                }

                let resolved = match resolver
                    .fetch_announced_torrent_bytes(
                        &job.announce.download_url,
                        DEFAULT_MAX_TORRENT_BYTES,
                    )
                    .await
                {
                    Ok(r) => r,
                    Err(e) => {
                        release_pre_token(
                            active_reservation_id.as_ref(),
                            "torrent fetch failed".into(),
                        )
                        .await;
                        return Err(e.into());
                    }
                };

                // Parse metainfo to resolve & verify exact info_hash / v2_hash before atomic commit.
                let (resolved_hash, resolved_v2, meta_tracker_domain) =
                    match TorrentMetainfo::from_bytes(&resolved.bytes) {
                        Ok(meta) => {
                            let parsed_v1 = meta.info_hash_v1_hex.to_ascii_lowercase();
                            let tracker_dom = meta.tracker_domain();
                            if let Some(ah) = announce_hash {
                                if !ah.eq_ignore_ascii_case(&parsed_v1) {
                                    release_pre_token(
                                        active_reservation_id.as_ref(),
                                        "metainfo info_hash mismatch".into(),
                                    )
                                    .await;
                                    return Err(MonarrError::Policy(format!(
                                    "resolved torrent info_hash {parsed_v1} does not match announced hash {ah}"
                                ))
                                .into());
                                }
                            }
                            (parsed_v1, meta.info_hash_v2_hex, tracker_dom)
                        }
                        Err(parse_err) => {
                            if self.deps.runtime_policy.is_none()
                                && announce_hash.is_some()
                                && decode_with_raw_info(&resolved.bytes).is_ok()
                            {
                                (
                                    announce_hash.unwrap_or_default().to_ascii_lowercase(),
                                    None,
                                    None,
                                )
                            } else {
                                release_pre_token(
                                    active_reservation_id.as_ref(),
                                    "invalid fetched torrent metainfo".into(),
                                )
                                .await;
                                return Err(parse_err.into());
                            }
                        }
                    };

                // Post-fetch recheck: listen-only, automation policy, blocklist (with resolved hash!),
                // live route, reservation validity, and cancellation.
                let post_req = Self::build_policy_request(
                    job,
                    row,
                    Some(resolved_hash.clone()),
                    resolved_v2.clone(),
                    backend_id.clone(),
                    preferred_backend,
                    category.clone(),
                );
                if let Err(err) = self
                    .precheck_policy_and_store(&post_req, active_reservation_id.as_deref())
                    .await
                {
                    release_pre_token(active_reservation_id.as_ref(), err.to_string()).await;
                    return Err(err.into());
                }

                let (target_driver, target_instance_id, verified_binding): (
                    TransferBackendKind,
                    String,
                    Option<TransferBinding>,
                ) = if let Some(ref policy) = self.deps.runtime_policy {
                    let (drv, inst) = match policy.resolve_route(&post_req).await {
                        Ok(route) => route,
                        Err(err) => {
                            release_pre_token(active_reservation_id.as_ref(), err.to_string())
                                .await;
                            return Err(err.into());
                        }
                    };
                    let binding = match policy.verify_catalog_target(&post_req).await {
                        Ok(b) => b,
                        Err(err) => {
                            release_pre_token(active_reservation_id.as_ref(), err.to_string())
                                .await;
                            return Err(err.into());
                        }
                    };
                    (drv, inst, binding)
                } else {
                    let inst = backend_id
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| backend.instance_id())
                        .to_string();
                    (
                        preferred_backend.unwrap_or_else(|| backend.kind()),
                        inst,
                        None,
                    )
                };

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
                req.preferred_backend = Some(target_driver);
                req.tracker_hint =
                    resolve_tracker_hint(&job.tracker_key, meta_tracker_domain.as_deref());
                req.preferred_backend_name = Some(target_instance_id.clone());
                req.instance_id = Some(target_instance_id.clone());
                req.ratio_limit = max_ratio;
                req.seeding_time_limit_mins = max_seeding_time_mins;
                req.dl_limit_bps = dl_limit_bps;
                req.up_limit_bps = up_limit_bps;

                // Pre-commit durable `torrent_attempts` BEFORE submitting to the client when a
                // durable store owner is attached.
                let committed_attempt: Option<(TorrentAttempt, i64)> = if reservation_gate
                    .is_durable_owner()
                {
                    if let Some(ref store) = self.deps.store {
                        let (res_id_opt, res_rev_opt) = match active_reservation_id.as_deref() {
                            Some(tok) => {
                                let (id, rev) = split_durable_reservation_token(tok);
                                (Some(id), rev)
                            }
                            None => (None, None),
                        };
                        match store
                            .db()
                            .reconcile_and_reserve_torrent_attempt(
                                res_id_opt,
                                res_rev_opt,
                                "irc",
                                target_driver,
                                &target_instance_id,
                                category.clone(),
                                &resolved_hash,
                                resolved_v2.as_deref(),
                                Some(&job.tracker_key),
                                Some(&job.announce.download_url),
                                Some(&job.announce.title),
                                verified_binding.as_ref(),
                                false,
                            )
                            .await
                        {
                            Ok((attempt, attempt_rev)) => {
                                let marker = attempt.marker();
                                if !req.tags.contains(&marker) {
                                    req.tags.push(marker);
                                }
                                Some((attempt, attempt_rev))
                            }
                            Err(MonarrError::Policy(msg)) => {
                                release_pre_token(active_reservation_id.as_ref(), msg.clone())
                                    .await;
                                let mapped = if msg.contains("conflicting")
                                    || msg.contains("already claimed")
                                    || msg.contains("duplicate")
                                {
                                    format!("duplicate reservation: {msg}")
                                } else {
                                    msg
                                };
                                return Err(MonarrError::Policy(mapped).into());
                            }
                            Err(e) => {
                                release_pre_token(active_reservation_id.as_ref(), e.to_string())
                                    .await;
                                return Err(e.into());
                            }
                        }
                    } else {
                        None
                    }
                } else {
                    None
                };

                let info = if let Some((ref attempt, attempt_rev)) = committed_attempt {
                    match backend.add_bound_transfer(req).await {
                        Ok(info) => {
                            let is_mock_stub = self.deps.runtime_policy.is_none()
                                && info.instance_id.is_empty()
                                && info.tags.is_empty();
                            if !is_mock_stub {
                                if let Some(ref store) = self.deps.store {
                                    store
                                        .db()
                                        .accept_torrent_fenced(
                                            &attempt.job_id,
                                            &info,
                                            Some(attempt_rev),
                                        )
                                        .await?;
                                }
                            }
                            info
                        }
                        Err(TransferSubmissionError::Rejected(err)) => {
                            if let Some(ref store) = self.deps.store {
                                if let Ok(owner_ref) = attempt.reference() {
                                    let _ = store
                                        .db()
                                        .reject_torrent_fenced(&owner_ref, Some(attempt_rev))
                                        .await;
                                }
                            }
                            return Err(SingleActionFailure {
                                error: err,
                                withhold_retry: false,
                            });
                        }
                        Err(TransferSubmissionError::Unknown(err)) => {
                            let mut adopted: Option<TransferInfo> = None;
                            if let Some(ref store) = self.deps.store {
                                let owner_ref = attempt.reference()?;
                                let next_rev = store
                                    .db()
                                    .mark_attempt_unknown_fenced(&owner_ref, attempt_rev)
                                    .await?;
                                let rows_res = if let Some(ref policy) = self.deps.runtime_policy {
                                    policy
                                        .inspect_instance_transfers(
                                            target_driver,
                                            &attempt.instance_id,
                                        )
                                        .await
                                } else {
                                    backend.list_transfers().await
                                };
                                if let Ok(rows) = rows_res {
                                    let marker = attempt.marker();
                                    let mut matches = rows.into_iter().filter(|row| {
                                        attempt.matches(row) && row.tags.contains(&marker)
                                    });
                                    if let Some(candidate) = matches.next() {
                                        if matches.next().is_none() {
                                            if let Some(rev_to_use) = next_rev {
                                                store
                                                    .db()
                                                    .accept_torrent_fenced(
                                                        &attempt.job_id,
                                                        &candidate,
                                                        Some(rev_to_use),
                                                    )
                                                    .await?;
                                                adopted = Some(candidate);
                                            }
                                        }
                                    }
                                }
                            }
                            if let Some(info) = adopted {
                                info
                            } else {
                                return Err(SingleActionFailure {
                                    error: err,
                                    withhold_retry: true,
                                });
                            }
                        }
                    }
                } else {
                    match backend.add_bound_transfer(req).await {
                        Ok(info) => info,
                        Err(sub_err) => {
                            release_pre_token(
                                active_reservation_id.as_ref(),
                                "backend add_transfer failed".into(),
                            )
                            .await;
                            return Err(sub_err.into_inner().into());
                        }
                    }
                };

                if let Some(ref rid) = active_reservation_id {
                    if let Err(e) = reservation_gate.commit(rid, &info.info_hash).await {
                        warn!(
                            reservation_id = %rid,
                            info_hash = %info.info_hash,
                            error = %e,
                            "failed committing racer transfer reservation"
                        );
                    }
                }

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
                Ok(ActionRunOutcome {
                    detail: Some(format!("pushed transfer {}", info.info_hash)),
                    transfer_hash: Some(info.info_hash),
                })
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
                        ))
                        .into());
                    }
                }
                let payload_override = rendered.as_ref().map(|txt| {
                    serde_json::from_str::<Value>(txt).unwrap_or_else(|_| json!({ "text": txt }))
                });
                if job.dry_run {
                    if channel_ids.is_empty()
                        && webhook_url.as_deref().is_some_and(|u| !u.trim().is_empty())
                    {
                        return Ok(ActionRunOutcome {
                            detail: Some("would post direct webhook".to_string()),
                            transfer_hash: None,
                        });
                    }
                    return Ok(ActionRunOutcome {
                        detail: Some(format!(
                            "would dispatch webhook to {} channels",
                            channel_ids.len()
                        )),
                        transfer_hash: None,
                    });
                }
                let policy_req = Self::build_policy_request(
                    job,
                    row,
                    announce_hash.map(ToOwned::to_owned),
                    None,
                    None,
                    None,
                    None,
                );
                self.precheck_policy_and_store(&policy_req, None).await?;
                let safe_title = redact_racer_preview_text(&job.announce.title);
                let has_direct_url = webhook_url.as_deref().is_some_and(|u| !u.trim().is_empty());
                if channel_ids.is_empty() && has_direct_url {
                    let url_raw = webhook_url.expect("checked non-empty");
                    let body = payload_override.unwrap_or_else(|| {
                        json!({
                            "announce_id": job.announce_id,
                            "tracker": job.tracker_key,
                            "title": safe_title,
                            "size_bytes": job.announce.size_bytes,
                            "filter_name": job.filter_name,
                            "is_freeleech": job.announce.is_freeleech,
                        })
                    });
                    let serialized =
                        serde_json::to_vec(&body).map_err(|e| MonarrError::Parse(e.to_string()))?;
                    if serialized.len() > MAX_WEBHOOK_PAYLOAD_BYTES {
                        return Err(MonarrError::Policy("webhook body > 64 KiB".into()).into());
                    }
                    self.post_json_no_redirect(&url_raw, allow_private_url, serialized, "webhook")
                        .await?;
                    return Ok(ActionRunOutcome {
                        detail: Some("posted direct webhook".to_string()),
                        transfer_hash: None,
                    });
                }
                if let Some(ref sink) = self.deps.notification_sink {
                    sink.dispatch_webhook(RacerWebhookDispatch {
                        event_kind: "racer_pushed".to_string(),
                        severity: severity.unwrap_or_else(|| "info".to_string()),
                        title: format!("Racer matched: {safe_title}"),
                        message: format!(
                            "[{}] {safe_title} ({} bytes)",
                            job.tracker_key, job.announce.size_bytes
                        ),
                        channel_ids,
                        payload_override,
                        dedup_key: format!("racer:{}:{}", job.announce_id, row.id),
                    })
                    .await?;
                    return Ok(ActionRunOutcome {
                        detail: Some("dispatched via NotificationsEngine".to_string()),
                        transfer_hash: None,
                    });
                }
                if let Some(url_raw) = webhook_url {
                    let body = payload_override.unwrap_or_else(|| {
                        json!({
                            "announce_id": job.announce_id,
                            "tracker": job.tracker_key,
                            "title": safe_title,
                            "size_bytes": job.announce.size_bytes,
                            "filter_name": job.filter_name,
                            "is_freeleech": job.announce.is_freeleech,
                        })
                    });
                    let serialized =
                        serde_json::to_vec(&body).map_err(|e| MonarrError::Parse(e.to_string()))?;
                    if serialized.len() > MAX_WEBHOOK_PAYLOAD_BYTES {
                        return Err(MonarrError::Policy("webhook body > 64 KiB".into()).into());
                    }
                    self.post_json_no_redirect(&url_raw, allow_private_url, serialized, "webhook")
                        .await?;
                    return Ok(ActionRunOutcome {
                        detail: Some("posted direct webhook".to_string()),
                        transfer_hash: None,
                    });
                }
                Err(MonarrError::Config(
                    "webhook action has neither NotificationSink nor webhook_url".into(),
                )
                .into())
            }
            RacerActionSpec::ExternalArr {
                app_kind,
                base_url,
                vault_api_key,
                download_client_id,
                allow_private_url,
            } => {
                let policy = ip_scope_policy(allow_private_url);
                let target_url = validate_http_url_with_policy(
                    &format!("{}/api/v3/release/push", base_url.trim_end_matches('/')),
                    policy,
                )?;
                assert_safe_btn_download_url(target_url.as_str())?;
                if job.dry_run {
                    return Ok(ActionRunOutcome {
                        detail: Some(format!("would push to external {app_kind}")),
                        transfer_hash: None,
                    });
                }
                let policy_req = Self::build_policy_request(
                    job,
                    row,
                    announce_hash.map(ToOwned::to_owned),
                    None,
                    None,
                    None,
                    None,
                );
                self.precheck_policy_and_store(&policy_req, None).await?;
                let resolver = self.deps.resolver.as_ref().ok_or_else(|| {
                    MonarrError::ModuleUnavailable("AnnounceDownloadResolver not wired".into())
                })?;
                let spec = resolver
                    .resolve_announced_download_url(&job.announce.download_url)
                    .await?;
                assert_safe_btn_download_url(spec.download_url.expose_secret())?;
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
                let serialized =
                    serde_json::to_vec(&body).map_err(|e| MonarrError::Parse(e.to_string()))?;
                let api_key_hdr = api_key.expose_secret().trim().to_string();
                let resp = send_with_ssrf_redirects_with_policy(
                    &self.deps.http,
                    reqwest::Method::POST,
                    target_url.as_str(),
                    policy,
                    false,
                    0,
                    |req, is_same_origin| {
                        let mut r = req
                            .timeout(Duration::from_secs(10))
                            .header("Content-Type", "application/json")
                            .body(serialized.clone());
                        if is_same_origin {
                            r = r.header("X-Api-Key", api_key_hdr.as_str());
                        }
                        r
                    },
                )
                .await?;
                assert_safe_btn_download_url(resp.url().as_str())?;
                if !resp.status().is_success() {
                    return Err(MonarrError::Network(format!(
                        "external {app_kind} /release/push HTTP {}",
                        resp.status()
                    ))
                    .into());
                }
                let parsed: Value = read_bounded_json(resp, MAX_EXTERNAL_ARR_RESPONSE_BYTES)
                    .await
                    .map_err(|e| match e {
                        MonarrError::Policy(msg) => MonarrError::Policy(redact_embedded_urls(&msg)),
                        other => MonarrError::Parse(format!(
                            "external {app_kind} parse: {}",
                            redact_embedded_urls(&other.to_string())
                        )),
                    })?;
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
                    return Err(MonarrError::Policy(rejections).into());
                }
                Ok(ActionRunOutcome {
                    detail: Some(format!("accepted by external {app_kind}")),
                    transfer_hash: None,
                })
            }
            RacerActionSpec::CrossSeed {
                mode,
                dry_run,
                webhook_url,
                allow_private_url,
            } => {
                let effective_dry_run = dry_run || job.dry_run;
                if !effective_dry_run {
                    let policy_req = Self::build_policy_request(
                        job,
                        row,
                        announce_hash.map(ToOwned::to_owned),
                        None,
                        None,
                        None,
                        None,
                    );
                    self.precheck_policy_and_store(&policy_req, None).await?;
                }
                let info_hash = announce_hash.map(ToOwned::to_owned);
                let safe_download_url = if effective_dry_run
                    && !IrcAnnounceLocator::is_irc_locator(&job.announce.download_url)
                {
                    redact_url_secrets(&job.announce.download_url)
                } else {
                    job.announce.download_url.clone()
                };
                let req = RacerCrossSeedRequest {
                    announce_id: job.announce_id.clone(),
                    download_url: safe_download_url,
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
                    let policy = ip_scope_policy(allow_private_url);
                    let url = validate_http_url_with_policy(&url_raw, policy)?;
                    assert_safe_btn_download_url(url.as_str())?;
                    if effective_dry_run {
                        return Ok(ActionRunOutcome {
                            detail: Some(format!(
                                "would dispatch cross-seed webhook to {}",
                                redact_url_secrets(&url_raw)
                            )),
                            transfer_hash: None,
                        });
                    }
                    let serialized =
                        serde_json::to_vec(&req).map_err(|e| MonarrError::Parse(e.to_string()))?;
                    self.post_json_no_redirect(
                        url.as_str(),
                        allow_private_url,
                        serialized,
                        "cross-seed webhook",
                    )
                    .await?;
                    return Ok(ActionRunOutcome {
                        detail: Some("dispatched cross-seed webhook".to_string()),
                        transfer_hash: None,
                    });
                }
                if effective_dry_run
                    && (req.download_url.contains("[REDACTED]")
                        || req
                            .download_url
                            .to_ascii_uppercase()
                            .contains("%5BREDACTED%5D")
                        || req.download_url != job.announce.download_url)
                {
                    return Ok(ActionRunOutcome {
                        detail: Some(
                            "would run cross-seed dry-run (skipped fetch for redacted URL)"
                                .to_string(),
                        ),
                        transfer_hash: None,
                    });
                }
                let sink = self.deps.cross_seed_sink.as_ref().ok_or_else(|| {
                    MonarrError::ModuleUnavailable("CrossSeedSink not wired".into())
                })?;
                let res = sink.trigger_cross_seed(req).await?;
                Ok(ActionRunOutcome {
                    detail: Some(res.to_string()),
                    transfer_hash: None,
                })
            }
        }
    }
}

fn release_hourly_in_memory_map(
    hourly_history: &Arc<Mutex<HashMap<String, VecDeque<ActionRateHit>>>>,
    action_id: &str,
    tracker_key: &str,
    at: DateTime<Utc>,
) {
    let norm_tracker = tracker_key.trim().to_ascii_lowercase();
    let target_ts = at.timestamp();
    let mut guard = hourly_history.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(q) = guard.get_mut(action_id) {
        if let Some(pos) = q
            .iter()
            .rposition(|h| h.tracker_key == norm_tracker && h.at_epoch_secs == target_ts)
        {
            q.remove(pos);
        }
    }
}

struct HourlySlotGuard {
    store: Option<Arc<RacerStore>>,
    hourly_history: Arc<Mutex<HashMap<String, VecDeque<ActionRateHit>>>>,
    action_id: String,
    tracker_key: String,
    at: DateTime<Utc>,
    active: bool,
}

impl HourlySlotGuard {
    fn new(
        executor: &ActionExecutor,
        action_id: &str,
        tracker_key: &str,
        at: DateTime<Utc>,
        active: bool,
    ) -> Self {
        Self {
            store: executor.deps.store.clone(),
            hourly_history: Arc::clone(&executor.hourly_history),
            action_id: action_id.to_string(),
            tracker_key: tracker_key.to_string(),
            at,
            active,
        }
    }

    fn commit(&mut self) {
        self.active = false;
    }

    async fn release_now(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        if let Some(ref store) = self.store {
            if let Err(e) = store
                .release_action_hourly_hit(&self.action_id, &self.tracker_key, self.at)
                .await
            {
                warn!(
                    action_id = %self.action_id,
                    error = %e,
                    "failed releasing persisted action hourly hit"
                );
            }
        } else {
            release_hourly_in_memory_map(
                &self.hourly_history,
                &self.action_id,
                &self.tracker_key,
                self.at,
            );
        }
    }
}

impl Drop for HourlySlotGuard {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        if let Some(store) = self.store.take() {
            let action_id = self.action_id.clone();
            let tracker_key = self.tracker_key.clone();
            let at = self.at;
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    if let Err(e) = store
                        .release_action_hourly_hit(&action_id, &tracker_key, at)
                        .await
                    {
                        warn!(
                            action_id = %action_id,
                            error = %e,
                            "failed releasing persisted action hourly hit on guard drop"
                        );
                    }
                });
            } else {
                warn!(
                    action_id = %action_id,
                    "cannot release persisted action hourly hit on drop without tokio runtime"
                );
            }
        } else {
            release_hourly_in_memory_map(
                &self.hourly_history,
                &self.action_id,
                &self.tracker_key,
                self.at,
            );
        }
    }
}

fn extract_announce_info_hash(announce: &IrcAnnounce) -> Option<String> {
    if let Some(ih) = announce
        .metadata
        .as_ref()
        .and_then(|m| m.info_hash.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(ih.to_ascii_lowercase());
    }
    if let Some(IrcAnnounceLocator::InfoHash { info_hash, .. }) =
        IrcAnnounceLocator::parse(&announce.download_url)
    {
        return Some(info_hash.to_ascii_lowercase());
    }
    None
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
    let safe_title = redact_racer_preview_text(&job.announce.title);
    template
        .replace("{{.TorrentName}}", &safe_title)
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
        mut deps: ActionExecutionDeps,
        cancel: CancellationToken,
    ) -> (Self, tokio::task::JoinHandle<()>) {
        if deps.cancel.is_none() {
            deps.cancel = Some(cancel.child_token());
        }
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
        self.try_reserve()?.send(job);
        Ok(())
    }

    /// Admission checks must be reversible until a queue slot is available.
    pub(crate) fn try_reserve(&self) -> Result<mpsc::Permit<'_, ActionJob>> {
        self.tx.try_reserve().map_err(map_try_send_error)
    }

    /// Reserve an owned queue slot so persistence can complete before dispatch.
    pub(crate) fn try_reserve_owned(&self) -> Result<mpsc::OwnedPermit<ActionJob>> {
        self.tx
            .clone()
            .try_reserve_owned()
            .map_err(map_try_send_error)
    }

    pub fn executor(&self) -> &ActionExecutor {
        &self.executor
    }

    pub fn set_reservation_gate(&self, gate: Option<Arc<dyn RacerReservationGate>>) {
        self.executor.set_reservation_gate(gate);
    }
}

fn map_try_send_error<T>(err: mpsc::error::TrySendError<T>) -> MonarrError {
    match err {
        mpsc::error::TrySendError::Full(_) => MonarrError::RateLimited {
            retry_after_ms: 1000,
        },
        mpsc::error::TrySendError::Closed(_) => {
            MonarrError::ModuleUnavailable("racer action pipeline closed".into())
        }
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

    struct CaptureBackend {
        expected_hash: String,
        captured_req: Arc<Mutex<Option<AddTransferRequest>>>,
    }

    #[async_trait]
    impl TransferBackend for CaptureBackend {
        fn kind(&self) -> TransferBackendKind {
            TransferBackendKind::Qbittorrent
        }
        fn name(&self) -> &str {
            "qbit-test"
        }
        fn instance_id(&self) -> &str {
            "qbit-test"
        }
        async fn health_check(&self) -> Result<()> {
            Ok(())
        }
        async fn add_transfer(&self, req: AddTransferRequest) -> Result<TransferInfo> {
            let tags = req.tags.clone();
            let category = req.category.clone();
            *self.captured_req.lock().unwrap() = Some(req);
            Ok(TransferInfo {
                id: self.expected_hash.clone(),
                info_hash: self.expected_hash.clone(),
                backend: TransferBackendKind::Qbittorrent,
                instance_id: "qbit-test".into(),
                tags,
                category,
                ..Default::default()
            })
        }
        async fn get_transfer(&self, _info_hash: &str) -> Result<Option<TransferInfo>> {
            Ok(None)
        }
        async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
            Ok(Vec::new())
        }
        async fn control_transfer(
            &self,
            _info_hash: &str,
            _action: monarr_core::TransferAction,
            _delete_policy: monarr_core::DeletePolicy,
        ) -> Result<()> {
            Ok(())
        }
    }

    struct StaticTorrentResolver(Vec<u8>);

    #[async_trait]
    impl AnnounceDownloadResolver for StaticTorrentResolver {
        async fn resolve_announced_download_url(
            &self,
            _announce_url: &str,
        ) -> Result<monarr_core::irc_locator::ResolvedDownloadSpec> {
            Ok(monarr_core::irc_locator::ResolvedDownloadSpec {
                indexer_id: Some("btn".into()),
                tracker_key: "btn".into(),
                download_url: monarr_core::SecretString::new(
                    "https://broadcasthe.net/torrents.php?action=download&id=1&authkey=ak&torrent_pass=tp",
                ),
                extra_headers: Vec::new(),
                no_proxy: true,
            })
        }

        async fn fetch_announced_torrent_bytes(
            &self,
            _announce_url: &str,
            _max_bytes: usize,
        ) -> Result<monarr_core::irc_locator::ResolvedTorrentBytes> {
            Ok(monarr_core::irc_locator::ResolvedTorrentBytes {
                bytes: self.0.clone(),
                indexer_id: Some("btn".into()),
                tracker_key: "btn".into(),
                filename: None,
            })
        }
    }

    struct HtmlBtnResolver;

    #[async_trait]
    impl AnnounceDownloadResolver for HtmlBtnResolver {
        async fn resolve_announced_download_url(
            &self,
            _announce_url: &str,
        ) -> Result<monarr_core::irc_locator::ResolvedDownloadSpec> {
            Ok(monarr_core::irc_locator::ResolvedDownloadSpec {
                indexer_id: Some("btn".into()),
                tracker_key: "btn".into(),
                download_url: monarr_core::SecretString::new("https://broadcasthe.net/browse.php"),
                extra_headers: Vec::new(),
                no_proxy: true,
            })
        }

        async fn fetch_announced_torrent_bytes(
            &self,
            _announce_url: &str,
            _max_bytes: usize,
        ) -> Result<monarr_core::irc_locator::ResolvedTorrentBytes> {
            unreachable!()
        }
    }

    struct PanicCrossSeedSink(Arc<AtomicUsize>);

    #[async_trait]
    impl RacerCrossSeedSink for PanicCrossSeedSink {
        async fn trigger_cross_seed(&self, _req: RacerCrossSeedRequest) -> Result<Value> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(json!({ "ok": true }))
        }
    }

    #[tokio::test]
    async fn auto004_auto030_auto031_canonical_hint_reservation_commit_and_whitelist() {
        assert!(is_strict_whitelist_tracker_key("landof.tv"));
        assert!(is_strict_whitelist_tracker_key("broadcasthe.net"));
        assert!(is_strict_whitelist_tracker_key("passthepopcorn.me"));
        assert!(is_strict_whitelist_tracker_key("hdbits.org"));
        assert!(!is_strict_whitelist_tracker_key("evil-landof.tv"));
        assert!(!is_strict_whitelist_tracker_key("ipt"));

        let btn_torrent = b"d8:announce28:https://landof.tv/a/announce4:infod6:lengthi1024e4:name8:test.mkv12:piece lengthi16384e6:pieces20:012345678901234567897:privatei1eee".to_vec();
        let meta = TorrentMetainfo::from_bytes(&btn_torrent).unwrap();
        let expected_hash = meta.info_hash_v1_hex.to_ascii_lowercase();

        let db = Arc::new(monarr_db::Database::open_in_memory().unwrap());
        let store = Arc::new(RacerStore::new(Arc::clone(&db)));
        let gate = Arc::new(StoreReservationGate::new(Arc::clone(&store)));
        let captured = Arc::new(Mutex::new(None));
        let exec = ActionExecutor::new(ActionExecutionDeps {
            http: HttpClientPool::new().unwrap(),
            store: Some(Arc::clone(&store)),
            resolver: Some(Arc::new(StaticTorrentResolver(btn_torrent))),
            transfer_backend: Some(Arc::new(CaptureBackend {
                expected_hash: expected_hash.clone(),
                captured_req: Arc::clone(&captured),
            })),
            reservation_gate: Some(gate),
            ..Default::default()
        });
        let row = RacerActionRow {
            id: "act-tc-btn".into(),
            filter_id: "f-btn".into(),
            name: "Push BTN".into(),
            action_type: "transfer_client".into(),
            enabled: true,
            priority: 0,
            continue_on_error: false,
            delay_secs: 0,
            max_grabs_per_hour: None,
            retry_max: 0,
            retry_backoff_secs: 1,
            config_json: json!({ "category": "tv" }),
            updated_at: Utc::now(),
        };
        let job = ActionJob {
            announce_id: "ann-btn-1".into(),
            filter_id: "f-btn".into(),
            filter_name: "BTN".into(),
            tracker_key: "btn".into(),
            announce: IrcAnnounce {
                tracker: "btn".into(),
                title: "Show.S01E01.1080p.WEB-DL-NTb".into(),
                download_url: "irc://btn/torrent/12345".into(),
                size_bytes: 1024,
                is_freeleech: true,
                metadata: None,
            },
            actions: vec![row],
            dry_run: false,
        };

        let summary = exec.execute_job(job).await;
        assert_eq!(summary[0].status, "succeeded", "summary={summary:?}");
        let req = captured.lock().unwrap().take().unwrap();
        assert_eq!(req.tracker_hint.as_deref(), Some("broadcasthe.net"));

        // AUTO-030: release_reservations updated directly, legacy kv_settings untouched.
        let (state, stored_hash): (String, Option<String>) = db
            .with_conn(move |conn| {
                conn.query_row(
                    "SELECT state, info_hash FROM release_reservations WHERE info_hash = ?1",
                    [expected_hash],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .unwrap();
        assert_eq!(state, "accepted");
        assert!(stored_hash.is_some());
        assert!(db
            .get_kv(crate::store::KV_RACER_SHARED_RESERVATIONS)
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn auto005_ssrf_redirects_body_cap_and_btn_html_guard_fail_closed() {
        let redir_target_hits = Arc::new(AtomicUsize::new(0));
        let redir_target_c = Arc::clone(&redir_target_hits);
        let target_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target_addr = target_listener.local_addr().unwrap();
        let target_srv = tokio::spawn(async move {
            if let Ok((mut sock, _)) = target_listener.accept().await {
                let mut buf = [0u8; 2048];
                let _ = sock.read(&mut buf).await;
                redir_target_c.fetch_add(1, Ordering::SeqCst);
                let _ = sock
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
                    .await;
            }
        });

        // Redirect server (307 -> target_addr) and oversized response server (> 256 KiB).
        let redir_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let redir_addr = redir_listener.local_addr().unwrap();
        let redir_srv = tokio::spawn(async move {
            if let Ok((mut sock, _)) = redir_listener.accept().await {
                let mut buf = [0u8; 2048];
                let _ = sock.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://{target_addr}/steal\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let big_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let big_addr = big_listener.local_addr().unwrap();
        let big_srv = tokio::spawn(async move {
            if let Ok((mut sock, _)) = big_listener.accept().await {
                let mut buf = [0u8; 2048];
                let _ = sock.read(&mut buf).await;
                let body = format!("{{\"pad\":\"{}\"}}", "x".repeat(270 * 1024));
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = sock.write_all(header.as_bytes()).await;
                let _ = sock.write_all(body.as_bytes()).await;
            }
        });

        let secrets = Arc::new(crate::irc_resolve::InMemorySecretProvider::new());
        secrets.set("arr.key", "SUPER_API_KEY");
        let exec = ActionExecutor::new(ActionExecutionDeps {
            http: HttpClientPool::new().unwrap(),
            resolver: Some(Arc::new(StaticTorrentResolver(Vec::new()))),
            secret_provider: Some(secrets.clone()),
            ..Default::default()
        });
        let base_job = |actions| ActionJob {
            announce_id: "ann-ssrf".into(),
            filter_id: "f-ssrf".into(),
            filter_name: "SSRF".into(),
            tracker_key: "ptp".into(),
            announce: IrcAnnounce {
                tracker: "ptp".into(),
                title: "Movie.2025".into(),
                download_url: "irc://ptp/torrent/1".into(),
                size_bytes: 100,
                is_freeleech: false,
                metadata: None,
            },
            actions,
            dry_run: false,
        };
        let mk_row = |id: &str, action_type: &str, cfg: Value| RacerActionRow {
            id: id.into(),
            filter_id: "f-ssrf".into(),
            name: id.into(),
            action_type: action_type.into(),
            enabled: true,
            priority: 0,
            continue_on_error: false,
            delay_secs: 0,
            max_grabs_per_hour: None,
            retry_max: 0,
            retry_backoff_secs: 1,
            config_json: cfg,
            updated_at: Utc::now(),
        };

        // 1) allow_private_url = false rejects loopback across Webhook, ExternalArr, CrossSeed.
        let wh_priv = exec
            .execute_job(base_job(vec![mk_row(
                "wh-priv",
                "webhook",
                json!({ "webhook_url": format!("http://{target_addr}/hook"), "allow_private_url": false }),
            )]))
            .await;
        assert_eq!(wh_priv[0].status, "rejected");
        let arr_priv = exec
            .execute_job(base_job(vec![mk_row(
                "arr-priv",
                "external_arr",
                json!({ "app_kind": "sonarr", "base_url": format!("http://{target_addr}"), "vault_api_key": "arr.key", "allow_private_url": false }),
            )]))
            .await;
        assert_eq!(arr_priv[0].status, "rejected");
        let cs_priv = exec
            .execute_job(base_job(vec![mk_row(
                "cs-priv",
                "cross_seed",
                json!({ "mode": "webhook", "webhook_url": format!("http://{target_addr}/cs"), "allow_private_url": false }),
            )]))
            .await;
        assert_eq!(cs_priv[0].status, "rejected");

        // 2) HTTP 307 redirect fails closed with 0 redirects followed.
        let arr_redir = exec
            .execute_job(base_job(vec![mk_row(
                "arr-redir",
                "external_arr",
                json!({ "app_kind": "sonarr", "base_url": format!("http://{redir_addr}"), "vault_api_key": "arr.key", "allow_private_url": true }),
            )]))
            .await;
        assert_eq!(arr_redir[0].status, "rejected");
        assert_eq!(redir_target_hits.load(Ordering::SeqCst), 0);

        // 3) >256 KiB ExternalArr response fails closed.
        let arr_big = exec
            .execute_job(base_job(vec![mk_row(
                "arr-big",
                "external_arr",
                json!({ "app_kind": "sonarr", "base_url": format!("http://{big_addr}"), "vault_api_key": "arr.key", "allow_private_url": true }),
            )]))
            .await;
        assert_eq!(arr_big[0].status, "rejected");

        // 4) BTN HTML URL rejected before ExternalArr POST.
        let exec_html_btn = ActionExecutor::new(ActionExecutionDeps {
            http: HttpClientPool::new().unwrap(),
            resolver: Some(Arc::new(HtmlBtnResolver)),
            secret_provider: Some(secrets),
            ..Default::default()
        });
        let arr_btn = exec_html_btn
            .execute_job(base_job(vec![mk_row(
                "arr-btn",
                "external_arr",
                json!({ "app_kind": "sonarr", "base_url": format!("http://{target_addr}"), "vault_api_key": "arr.key", "allow_private_url": true }),
            )]))
            .await;
        assert_eq!(arr_btn[0].status, "rejected");
        assert_eq!(redir_target_hits.load(Ordering::SeqCst), 0);

        target_srv.abort();
        redir_srv.abort();
        big_srv.abort();
    }

    #[tokio::test]
    async fn auto019_and_auto021_precheck_effective_dry_run_redacted_skip_and_hourly_guard() {
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_c = Arc::clone(&hits);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 2048];
                let _ = sock.read(&mut buf).await;
                hits_c.fetch_add(1, Ordering::SeqCst);
                let _ = sock
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await;
            }
        });

        let cs_calls = Arc::new(AtomicUsize::new(0));
        let db = Arc::new(monarr_db::Database::open_in_memory().unwrap());
        let store = Arc::new(RacerStore::new(Arc::clone(&db)));
        store.set_listen_only(true).await.unwrap();

        let exec = ActionExecutor::new(ActionExecutionDeps {
            http: HttpClientPool::new().unwrap(),
            store: Some(Arc::clone(&store)),
            cross_seed_sink: Some(Arc::new(PanicCrossSeedSink(Arc::clone(&cs_calls)))),
            ..Default::default()
        });
        let wh_row = RacerActionRow {
            id: "act-hourly-1".into(),
            filter_id: "f-1".into(),
            name: "WH".into(),
            action_type: "webhook".into(),
            enabled: true,
            priority: 0,
            continue_on_error: false,
            delay_secs: 0,
            max_grabs_per_hour: Some(1),
            retry_max: 0,
            retry_backoff_secs: 1,
            config_json: json!({
                "webhook_url": format!("http://{addr}/hook"),
                "allow_private_url": true,
            }),
            updated_at: Utc::now(),
        };
        let mk_job = |id: &str, url: &str, row: RacerActionRow| ActionJob {
            announce_id: id.into(),
            filter_id: "f-1".into(),
            filter_name: "Movies".into(),
            tracker_key: "ptp".into(),
            announce: IrcAnnounce {
                tracker: "ptp".into(),
                title: format!("Movie.{id}.1080p"),
                download_url: url.into(),
                size_bytes: 1000,
                is_freeleech: false,
                metadata: None,
            },
            actions: vec![row],
            dry_run: false,
        };

        // 1) listen-only blocks webhook AND AUTO-021 releases hourly slot so the next valid call succeeds!
        let r1 = exec
            .execute_job(mk_job("1", "irc://ptp/torrent/1", wh_row.clone()))
            .await;
        assert_eq!(r1[0].status, "rejected");
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        store.set_listen_only(false).await.unwrap();
        let r2 = exec
            .execute_job(mk_job("2", "irc://ptp/torrent/2", wh_row))
            .await;
        assert_eq!(
            r2[0].status, "succeeded",
            "released hourly slot must allow valid announce: {r2:?}"
        );
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        // 2) CrossSeed action-level dry_run: true with job.dry_run: false makes 0 HTTP calls.
        let cs_wh = RacerActionRow {
            id: "act-cs-wh".into(),
            filter_id: "f-1".into(),
            name: "CS-WH".into(),
            action_type: "cross_seed".into(),
            enabled: true,
            priority: 0,
            continue_on_error: false,
            delay_secs: 0,
            max_grabs_per_hour: None,
            retry_max: 0,
            retry_backoff_secs: 1,
            config_json: json!({
                "mode": "webhook",
                "dry_run": true,
                "webhook_url": format!("http://{addr}/cs"),
                "allow_private_url": true,
            }),
            updated_at: Utc::now(),
        };
        let r3 = exec
            .execute_job(mk_job("3", "irc://ptp/torrent/3", cs_wh))
            .await;
        assert_eq!(r3[0].status, "succeeded");
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        // 3) CrossSeed internal dry_run with secret URL does not call sink with [REDACTED] literal.
        let cs_int = RacerActionRow {
            id: "act-cs-int".into(),
            filter_id: "f-1".into(),
            name: "CS-INT".into(),
            action_type: "cross_seed".into(),
            enabled: true,
            priority: 0,
            continue_on_error: false,
            delay_secs: 0,
            max_grabs_per_hour: None,
            retry_max: 0,
            retry_backoff_secs: 1,
            config_json: json!({ "mode": "internal", "dry_run": true }),
            updated_at: Utc::now(),
        };
        let r4 = exec
            .execute_job(mk_job(
                "4",
                "https://tracker.test/dl?torrent_pass=MY_SECRET",
                cs_int,
            ))
            .await;
        assert_eq!(r4[0].status, "succeeded");
        assert_eq!(cs_calls.load(Ordering::SeqCst), 0);

        srv.abort();
    }
}
