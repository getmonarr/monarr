use async_trait::async_trait;
use chrono::{DateTime, Duration as ChronoDuration, SecondsFormat, Utc};
use monarr_core::config::PostProcessWorkerConfig;
use monarr_core::{
    EventBus, ModuleId, ModuleState, MonarrError, MonarrEvent, PostProcessJobKind, Result,
};
use monarr_db::rusqlite::{params, OptionalExtension, Row, TransactionBehavior};
use monarr_db::Database;
use monarr_kernel::{
    AdmissionKind, AdmissionPermit, ContainerMemoryBudget, MemoryPressureLevel,
    MemoryPressureMonitor, ModuleRegistry, SharedAdmissionController,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

mod recipe;
use recipe::PreflightOutcome;
pub use recipe::{OutputManifest, OutputManifestEntry, PostProcessStage, StageProvenance};

const MAX_BACKOFF_SECS: u64 = 6 * 3600;
const BASE_BACKOFF_SECS: u64 = 30;
const PROGRESS_THROTTLE_MS: u64 = 2_000;
const REAPER_INTERVAL_SECS: u64 = 60;
const SHUTDOWN_DRAIN_SECS: u64 = 10;
/// Separator between the boot ID and the per-claim sequence stored in `lease_owner`.
const CLAIM_OWNER_SEP: &str = "#claim-";
static CLAIM_SEQ: AtomicU64 = AtomicU64::new(0);

/// Unique lease owner for one claim (`<boot_id>#claim-<seq>`).
///
/// A boot ID alone cannot fence a same-boot claimant whose job was manually retried or
/// reclaimed and then claimed again, because `attempts` resets and repeats.
fn next_claim_owner(boot_id: &str) -> String {
    let seq = CLAIM_SEQ.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
    format!("{boot_id}{CLAIM_OWNER_SEP}{seq}")
}

/// Canonical status values enforced by migration `0021` on `postprocess_jobs`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PostProcessJobStatus {
    Planned,
    Queued,
    Running,
    RetryWait,
    Succeeded,
    DeadLetter,
    Cancelled,
    Blocked,
}

impl PostProcessJobStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Planned => "planned",
            Self::Queued => "queued",
            Self::Running => "running",
            Self::RetryWait => "retry_wait",
            Self::Succeeded => "succeeded",
            Self::DeadLetter => "dead_letter",
            Self::Cancelled => "cancelled",
            Self::Blocked => "blocked",
        }
    }

    /// Parses strictly canonical `postprocess_jobs` status names (`dry_run` maps to `Planned`).
    pub fn parse_strict(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "planned" | "dry_run" => Some(Self::Planned),
            "queued" => Some(Self::Queued),
            "running" => Some(Self::Running),
            "retry_wait" => Some(Self::RetryWait),
            "succeeded" => Some(Self::Succeeded),
            "dead_letter" => Some(Self::DeadLetter),
            "cancelled" | "canceled" => Some(Self::Cancelled),
            "blocked" => Some(Self::Blocked),
            _ => None,
        }
    }

    pub fn parse(raw: &str) -> Self {
        if let Some(canonical) = Self::parse_strict(raw) {
            return canonical;
        }
        match raw.trim().to_ascii_lowercase().as_str() {
            "done" | "completed" | "completed_copy_on_write" | "completed_in_place" => {
                Self::Succeeded
            }
            "failed" | "error" => Self::DeadLetter,
            s if s.starts_with("planned") || s.starts_with("dry_run") => Self::Planned,
            // Unknown or legacy mixed-mode strings (e.g. `queued_in_place`) never silently queue.
            _ => Self::Blocked,
        }
    }

    pub fn is_active(self) -> bool {
        matches!(self, Self::Queued | Self::Running)
    }
}

/// Canonical normalized job kind parsing supporting all `monarr_core::PostProcessJobKind`
/// variants plus Bazarr/MediaServer aliases (`overlay_render`, `thumbnail_generate`,
/// `media_transcode`, `media_audit`, `library_scan`).
pub fn parse_job_kind(raw: &str) -> PostProcessJobKind {
    match raw.trim().to_ascii_lowercase().as_str() {
        "overlay_render" | "kometa_overlay_render" | "kometa_overlay_sweep" => {
            PostProcessJobKind::KometaOverlayRender
        }
        "media_transcode" | "transcode" => PostProcessJobKind::Transcode,
        "media_audit" | "integrity_check" => PostProcessJobKind::IntegrityCheck,
        other => PostProcessJobKind::parse(other),
    }
}

/// Full `0021` `postprocess_jobs` record.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PostProcessJobRecord {
    pub id: String,
    pub module_id: String,
    pub catalog_item_id: Option<String>,
    pub media_file_id: Option<String>,
    pub job_kind: String,
    pub status: PostProcessJobStatus,
    pub priority: i32,
    pub attempts: i32,
    pub max_attempts: i32,
    pub next_run_at: DateTime<Utc>,
    pub started_at: Option<DateTime<Utc>>,
    pub finished_at: Option<DateTime<Utc>>,
    pub lease_owner: Option<String>,
    pub lease_expires_at: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
    pub inode_lock_checked: bool,
    pub dry_run: bool,
    pub detail_json: Value,
    pub result_json: Value,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

fn parse_claim_revision(lease_owner: Option<&str>) -> Option<u64> {
    let raw = lease_owner?;
    let (_, seq_str) = raw.rsplit_once(CLAIM_OWNER_SEP)?;
    seq_str.parse::<u64>().ok()
}

impl PostProcessJobRecord {
    pub fn parsed_kind(&self) -> PostProcessJobKind {
        parse_job_kind(&self.job_kind)
    }

    pub fn force_during_streams(&self) -> bool {
        self.detail_json
            .get("force")
            .and_then(Value::as_bool)
            .or_else(|| {
                self.detail_json
                    .get("force_during_streams")
                    .and_then(Value::as_bool)
            })
            .unwrap_or(false)
    }

    pub fn stage_provenance(&self) -> Result<Option<StageProvenance>> {
        recipe::parse_provenance(&self.detail_json)
    }

    pub fn output_manifest(&self) -> Option<OutputManifest> {
        if let Some(val) = self.result_json.get(recipe::RESULT_OUTPUT_MANIFEST_KEY) {
            if let Ok(manifest) = recipe::validate_output_manifest_value(val) {
                return Some(manifest);
            }
        }
        self.stage_provenance()
            .ok()
            .flatten()
            .and_then(|p| p.output_manifest)
    }

    pub fn claim_revision(&self) -> Option<u64> {
        parse_claim_revision(self.lease_owner.as_deref()).or_else(|| {
            self.stage_provenance()
                .ok()
                .flatten()
                .and_then(|p| p.lease_revision)
        })
    }
}

/// Input specification for idempotent `enqueue_or_requeue_postprocess_job`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnqueuePostprocessJob {
    pub id: String,
    pub module_id: String,
    pub catalog_item_id: Option<String>,
    pub media_file_id: Option<String>,
    pub job_kind: PostProcessJobKind,
    pub priority: i32,
    pub max_attempts: i32,
    pub inode_lock_checked: bool,
    pub dry_run: bool,
    pub detail_json: Value,
    pub force_requeue: bool,
    pub next_run_at: Option<DateTime<Utc>>,
}

impl EnqueuePostprocessJob {
    /// Binds canonical deduplication identity `(source_revision, operation, policy_or_recipe_revision)`
    /// into `detail_json` alongside a deterministic `dedup_key`.
    pub fn with_dedup_identity(
        mut self,
        source_revision: impl Into<String>,
        operation: impl Into<String>,
        policy_or_recipe_revision: impl Into<String>,
    ) -> Self {
        let src = source_revision.into();
        let op = operation.into();
        let pol = policy_or_recipe_revision.into();
        let key = Database::postprocess_dedup_key(&src, &op, &pol);
        if self.detail_json.is_null() {
            self.detail_json = json!({});
        }
        if let Some(obj) = self.detail_json.as_object_mut() {
            obj.insert("source_revision".into(), Value::String(src));
            obj.insert("operation".into(), Value::String(op));
            obj.insert("policy_or_recipe_revision".into(), Value::String(pol));
            obj.insert("dedup_key".into(), Value::String(key));
        }
        self
    }

    pub fn new(
        id: impl Into<String>,
        module_id: impl Into<String>,
        job_kind: PostProcessJobKind,
        dry_run: bool,
    ) -> Self {
        Self {
            id: id.into(),
            module_id: module_id.into(),
            catalog_item_id: None,
            media_file_id: None,
            job_kind,
            priority: 50,
            max_attempts: 5,
            inode_lock_checked: true,
            dry_run,
            detail_json: json!({}),
            force_requeue: false,
            next_run_at: None,
        }
    }

    pub fn set_stage_provenance(&mut self, provenance: &StageProvenance) -> Result<()> {
        provenance.validate()?;
        let val = serde_json::to_value(provenance).map_err(|e| {
            MonarrError::Internal(format!("serialize stage provenance failed: {e}"))
        })?;
        if self.detail_json.is_null() {
            self.detail_json = json!({});
        }
        let Some(obj) = self.detail_json.as_object_mut() else {
            return Err(MonarrError::Policy(
                "detail_json must be a JSON object to attach stage provenance".into(),
            ));
        };
        obj.insert(recipe::PROVENANCE_KEY.to_string(), val);
        Ok(())
    }

    pub fn with_stage_provenance(mut self, provenance: &StageProvenance) -> Result<Self> {
        self.set_stage_provenance(provenance)?;
        Ok(self)
    }

    pub fn stage_provenance(&self) -> Result<Option<StageProvenance>> {
        recipe::parse_provenance(&self.detail_json)
    }
}

/// Completion state transition persisted at the end of job execution.
#[derive(Debug, Clone)]
pub enum PostprocessCompletion {
    Succeeded {
        result_json: Value,
    },
    RetryWait {
        error: String,
        next_run_at: DateTime<Utc>,
    },
    /// Re-park in `retry_wait` until `next_run_at` without burning an attempt (e.g. provider cooldown).
    DeferWait {
        error: String,
        next_run_at: DateTime<Utc>,
    },
    DeadLetter {
        error: String,
    },
    Blocked {
        reason: String,
    },
}

/// Outcome returned by a [`PostProcessJobHandler`] implementation.
#[derive(Debug, Clone)]
pub enum JobOutcome {
    Succeeded {
        result_json: Value,
    },
    Retry {
        reason: String,
        retry_after: Option<Duration>,
    },
    /// Defer execution until `retry_after` without consuming `attempts` or emitting terminal events.
    Defer {
        reason: String,
        retry_after: Duration,
    },
    PermanentFail {
        reason: String,
    },
    Blocked {
        reason: String,
    },
}

/// Execution context passed to a [`PostProcessJobHandler`].
#[derive(Clone)]
pub struct JobContext {
    pub db: Database,
    pub boot_id: String,
    /// Per-claim lease owner fencing progress writes and completion for this execution.
    pub lease_owner: String,
    pub job_id: String,
    pub cancel: CancellationToken,
    pub admission: SharedAdmissionController,
    pub budget: ContainerMemoryBudget,
    module_id: String,
    registry: Option<ModuleRegistry>,
    heavy_subprocess_sem: Arc<Semaphore>,
    last_progress_ms: Arc<AtomicU64>,
    publish_check: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    media_file_id: Option<String>,
    expected_input_digest: Option<String>,
    expected_provenance: Option<Value>,
    installed_in_claim: Arc<AtomicBool>,
}

fn is_module_enabled_in_registry(registry: Option<&ModuleRegistry>, module_id: &str) -> bool {
    if let Some(reg) = registry {
        if let Some(id) = ModuleId::parse(module_id) {
            return reg.is_enabled_sync(id);
        }
    }
    true
}

impl JobContext {
    /// Return the monotonic claim sequence parsed from `lease_owner` (`<boot_id>#claim-<seq>`).
    pub fn lease_revision(&self) -> Option<u64> {
        parse_claim_revision(Some(&self.lease_owner))
    }

    /// Validate and attach an [`OutputManifest`] onto `result_json["output_manifest"]`.
    pub fn attach_output_manifest(
        mut result_json: Value,
        manifest: &OutputManifest,
    ) -> Result<Value> {
        manifest.validate()?;
        let manifest_val = serde_json::to_value(manifest)
            .map_err(|e| MonarrError::Internal(format!("serialize output_manifest failed: {e}")))?;
        if result_json.is_null() {
            result_json = json!({});
        }
        let Some(obj) = result_json.as_object_mut() else {
            return Err(MonarrError::Policy(
                "result_json must be a JSON object to attach output_manifest".into(),
            ));
        };
        obj.insert(recipe::RESULT_OUTPUT_MANIFEST_KEY.to_string(), manifest_val);
        Ok(result_json)
    }

    /// Parse and validate `result_json["output_manifest"]` if present.
    pub fn extract_output_manifest(result_json: &Value) -> Result<Option<OutputManifest>> {
        let Some(val) = result_json.get(recipe::RESULT_OUTPUT_MANIFEST_KEY) else {
            return Ok(None);
        };
        if val.is_null() {
            return Ok(None);
        }
        recipe::validate_output_manifest_value(val).map(Some)
    }

    /// Acquire the process-wide heavy subprocess permit (`alass`, `ffsubsync`, `ffmpeg`, `yt-dlp`).
    pub async fn acquire_heavy_subprocess_permit(&self) -> Result<OwnedSemaphorePermit> {
        Arc::clone(&self.heavy_subprocess_sem)
            .acquire_owned()
            .await
            .map_err(|_| MonarrError::Internal("heavy subprocess semaphore closed".into()))
    }

    /// Acquire a two-tier memory admission permit from [`SharedAdmissionController`].
    pub async fn acquire_admission(&self, kind: AdmissionKind) -> Result<AdmissionPermit> {
        self.admission.acquire(kind).await
    }

    /// Throttled progress writer (minimum 2s interval between SQLite WAL writes).
    pub async fn update_progress(&self, progress: Value) -> Result<()> {
        let now_ms = u64::try_from(Utc::now().timestamp_millis().max(0)).unwrap_or(0);
        let prev = self.last_progress_ms.load(Ordering::Relaxed);
        if now_ms.saturating_sub(prev) < PROGRESS_THROTTLE_MS {
            return Ok(());
        }
        if self
            .last_progress_ms
            .compare_exchange(prev, now_ms, Ordering::AcqRel, Ordering::Relaxed)
            .is_err()
        {
            return Ok(());
        }
        update_postprocess_progress(&self.db, &self.job_id, &self.lease_owner, &progress).await
    }

    fn is_module_enabled(&self) -> bool {
        is_module_enabled_in_registry(self.registry.as_ref(), &self.module_id)
    }

    fn is_publish_allowed(&self) -> bool {
        self.publish_check.as_ref().is_none_or(|check| check())
    }

    #[allow(dead_code)]
    pub(crate) fn with_publish_check(&self, check: Arc<dyn Fn() -> bool + Send + Sync>) -> Self {
        let mut next = self.clone();
        next.publish_check = Some(match &self.publish_check {
            Some(prev) => {
                let prev = Arc::clone(prev);
                Arc::new(move || prev() && check())
            }
            None => check,
        });
        next
    }

    /// Keep manual retry and lease reassignment out of the final install while
    /// allowing the caller to persist DB state inside the guarded immediate transaction.
    /// Stage, flush and verify content before entering the database actor.
    pub async fn install_in_claim(
        &self,
        install: impl FnOnce(&monarr_db::rusqlite::Transaction<'_>) -> Result<()> + Send + 'static,
    ) -> Result<()> {
        if self.cancel.is_cancelled() || !self.is_module_enabled() || !self.is_publish_allowed() {
            return Err(MonarrError::Policy("postprocess job lost its claim".into()));
        }

        let live_digest_guard = if let (Some(mf_id), Some(expected_raw)) = (
            self.media_file_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty()),
            self.expected_input_digest.as_deref(),
        ) {
            let Some(expected_hex) = recipe::normalize_sha256_digest(expected_raw) else {
                return Err(MonarrError::Policy(
                    "invalid input_manifest_digest before install".into(),
                ));
            };
            let Some((verified_file, revision)) =
                self.db.verified_media_file_revision(mf_id).await?
            else {
                return Err(MonarrError::Policy(
                    "media file revision unavailable before install".into(),
                ));
            };
            if revision.sha256() != expected_hex {
                return Err(MonarrError::Policy(
                    "input_manifest_digest / source_sha256 mismatch before install".into(),
                ));
            }
            Some((verified_file, revision, expected_hex))
        } else {
            None
        };

        let id = self.job_id.clone();
        let owner = self.lease_owner.clone();
        let cancel = self.cancel.clone();
        let registry = self.registry.clone();
        let module_id = self.module_id.clone();
        let publish_check = self.publish_check.clone();
        let expected_provenance = self.expected_provenance.clone();
        let expected_input_digest = self.expected_input_digest.clone();
        let installed_in_claim = Arc::clone(&self.installed_in_claim);
        self.db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(monarr_db::rusqlite::TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let row: Option<(String, Option<String>, String)> = tx
                    .query_row(
                        "SELECT module_id, media_file_id, detail_json FROM postprocess_jobs
                 WHERE id=?1 AND status='running' AND lease_owner=?2 AND dry_run=0
                   AND julianday(lease_expires_at) > julianday('now')",
                        params![id, owner],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let Some((row_module_id, row_media_file_id, row_detail_s)) = row else {
                    return Err(MonarrError::Policy(
                        "postprocess job lost its claim".into(),
                    ));
                };
                if cancel.is_cancelled()
                    || !is_module_enabled_in_registry(registry.as_ref(), &module_id)
                    || !is_module_enabled_in_registry(registry.as_ref(), &row_module_id)
                    || publish_check.as_ref().is_some_and(|check| !check())
                {
                    return Err(MonarrError::Policy(
                        "postprocess job lost its claim".into(),
                    ));
                }

                let row_detail: Value = serde_json::from_str(&row_detail_s).map_err(|e| {
                    MonarrError::Policy(format!("invalid persisted detail_json: {e}"))
                })?;
                if let Some(ref exp_prov) = expected_provenance {
                    if row_detail.get(recipe::PROVENANCE_KEY) != Some(exp_prov) {
                        return Err(MonarrError::Policy(
                            "postprocess stage provenance mutated before install".into(),
                        ));
                    }
                }

                let db_digest_guard = match live_digest_guard {
                    Some((file, revision, exp_hex)) => {
                        revision.check_current(&file)?;
                        Some((file.id, exp_hex))
                    },
                    None => {
                        let raw_digest = expected_input_digest
                            .clone()
                            .or_else(|| recipe::extract_expected_input_digest(&row_detail));
                        match (
                            row_media_file_id
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty()),
                            raw_digest,
                        ) {
                            (Some(mf_id), Some(raw)) => {
                                let Some(exp_hex) = recipe::normalize_sha256_digest(&raw) else {
                                    return Err(MonarrError::Policy(
                                        "invalid input_manifest_digest before install".into(),
                                    ));
                                };
                                Some((mf_id.to_string(), exp_hex))
                            }
                            _ => None,
                        }
                    }
                };

                if let Some((mf_id, exp_hex)) = db_digest_guard {
                    if row_media_file_id.as_deref() != Some(mf_id.as_str()) {
                        return Err(MonarrError::Policy(
                            "postprocess media_file_id mutated before install".into(),
                        ));
                    }
                    let current_sha: Option<String> = tx
                        .query_row(
                            "SELECT lower(hex(r.sha256))
                             FROM media_files f
                             JOIN catalog_items c ON c.id = f.catalog_item_id
                             JOIN media_file_revisions r ON r.media_file_id = f.id
                             WHERE f.id = ?1 AND f.superseded = 0 AND NOT monarr_restricted_kind(c.kind)",
                            params![mf_id],
                            |r| r.get(0),
                        )
                        .optional()
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    if current_sha.as_deref() != Some(exp_hex.as_str()) {
                        return Err(MonarrError::Policy(
                            "input_manifest_digest / source_sha256 changed before install".into(),
                        ));
                    }
                }

                install(&tx)?;
                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                installed_in_claim.store(true, Ordering::Release);
                Ok(())
            })
            .await
    }

    /// Keep manual retry and lease reassignment out of the final install.
    /// Stage, flush and verify content before entering the database actor.
    pub async fn install_if_claimed(
        &self,
        install: impl FnOnce() -> Result<()> + Send + 'static,
    ) -> Result<()> {
        self.install_in_claim(move |_tx| install()).await
    }

    /// Return `true` only while cancellation has not fired, the assigned module remains enabled,
    /// any claim-specific publish predicate holds, and this claim still owns an unexpired `running` row.
    pub async fn is_claim_active(&self) -> bool {
        if self.cancel.is_cancelled() || !self.is_module_enabled() || !self.is_publish_allowed() {
            return false;
        }
        let id = self.job_id.clone();
        let owner = self.lease_owner.clone();
        let cancel = self.cancel.clone();
        let registry = self.registry.clone();
        let module_id = self.module_id.clone();
        let publish_check = self.publish_check.clone();
        self.db
            .with_conn(move |conn| {
                let active: Option<i64> = conn
                    .query_row(
                        "SELECT 1 FROM postprocess_jobs
                         WHERE id = ?1 AND status = 'running' AND lease_owner = ?2
                           AND julianday(lease_expires_at) > julianday('now')",
                        params![id, owner],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(active.is_some()
                    && !cancel.is_cancelled()
                    && is_module_enabled_in_registry(registry.as_ref(), &module_id)
                    && publish_check.as_ref().is_none_or(|check| check()))
            })
            .await
            .unwrap_or(false)
    }
}

/// Handler trait implemented by each domain module (`subtitles`, `collections`, `feeds`, `transcode`, `integrity`).
#[async_trait]
pub trait PostProcessJobHandler: Send + Sync {
    fn module_id(&self) -> &'static str;
    fn job_kinds(&self) -> &'static [&'static str];
    fn capabilities(&self) -> &'static [&'static str] {
        &[]
    }
    fn is_enabled(&self) -> bool {
        true
    }
    fn max_concurrency(&self) -> usize {
        1
    }
    fn lease_ttl(&self) -> Duration {
        Duration::from_secs(90)
    }
    fn default_timeout(&self) -> Duration {
        Duration::from_secs(300)
    }
    fn timeout_for(&self, _job: &PostProcessJobRecord) -> Duration {
        self.default_timeout()
    }
    fn defer_during_plex_streams(&self) -> bool {
        false
    }
    /// Only discovery can use the stored file identity. The handler must
    /// verify bytes before any installation or recovery.
    fn is_subtitle_search(&self, _job: &PostProcessJobRecord) -> bool {
        false
    }
    /// A known external cooldown can only postpone work. It cannot grant
    /// access, publish anything or mark a job successful.
    async fn cooldown_before_verification(
        &self,
        _job: &PostProcessJobRecord,
    ) -> Option<(Duration, &'static str)> {
        None
    }
    async fn execute(&self, ctx: &JobContext, job: &PostProcessJobRecord) -> JobOutcome;
}

fn fmt_utc(dt: DateTime<Utc>) -> String {
    dt.to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn parse_utc(raw: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(raw)
        .map(|d| d.with_timezone(&Utc))
        .unwrap_or_else(|_| Utc::now())
}

fn parse_opt_utc(raw: Option<String>) -> Option<DateTime<Utc>> {
    raw.as_deref().map(parse_utc)
}

/// Deterministic FNV-1a jitter/stagger in `1..=max_secs` seconds for a `job_id`.
pub fn compute_job_stagger_secs(job_id: &str, max_secs: u64) -> Duration {
    let cap = max_secs.max(1);
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in job_id.bytes() {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    Duration::from_secs(1 + (hash % cap))
}

/// Deterministic exponential backoff `min(30s * 2^(attempts-1), 6h) + 0..=15% jitter`.
pub fn compute_retry_backoff(attempts: i32, job_id: &str) -> Duration {
    let exp = u32::try_from(attempts.saturating_sub(1))
        .unwrap_or(0)
        .min(12);
    let base = BASE_BACKOFF_SECS
        .saturating_mul(1u64 << exp)
        .min(MAX_BACKOFF_SECS);
    // Deterministic FNV-1a mix of job_id + attempts for jitter in 0..=15%.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in job_id.bytes().chain(attempts.to_le_bytes()) {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    let jitter_pct = hash % 16; // 0..=15
    let jitter_secs = (base.saturating_mul(jitter_pct)) / 100;
    Duration::from_secs(base.saturating_add(jitter_secs))
}

const SELECT_JOB_COLUMNS: &str = "id, module_id, catalog_item_id, media_file_id, job_kind, status,
    priority, attempts, max_attempts, next_run_at, started_at, finished_at,
    lease_owner, lease_expires_at, last_error, inode_lock_checked, dry_run,
    detail_json, result_json, created_at, updated_at";

const VISIBLE_POSTPROCESS_JOB: &str = "NOT EXISTS (
         SELECT 1 FROM catalog_items c
         WHERE c.id = p.catalog_item_id
           AND monarr_restricted_kind(c.kind)
     )
     AND NOT EXISTS (
         SELECT 1 FROM media_files f
         JOIN catalog_items c ON c.id = f.catalog_item_id
         WHERE f.id = p.media_file_id
           AND monarr_restricted_kind(c.kind)
     )";

fn map_postprocess_job_row(row: &Row<'_>) -> monarr_db::rusqlite::Result<PostProcessJobRecord> {
    let status_s: String = row.get(5)?;
    let next_run_s: String = row.get(9)?;
    let started_s: Option<String> = row.get(10)?;
    let finished_s: Option<String> = row.get(11)?;
    let lease_exp_s: Option<String> = row.get(13)?;
    let detail_s: String = row.get(17)?;
    let result_s: String = row.get(18)?;
    let created_s: String = row.get(19)?;
    let updated_s: String = row.get(20)?;

    Ok(PostProcessJobRecord {
        id: row.get(0)?,
        module_id: row.get(1)?,
        catalog_item_id: row.get(2)?,
        media_file_id: row.get(3)?,
        job_kind: row.get(4)?,
        status: PostProcessJobStatus::parse(&status_s),
        priority: row.get(6)?,
        attempts: row.get(7)?,
        max_attempts: row.get(8)?,
        next_run_at: parse_utc(&next_run_s),
        started_at: parse_opt_utc(started_s),
        finished_at: parse_opt_utc(finished_s),
        lease_owner: row.get(12)?,
        lease_expires_at: parse_opt_utc(lease_exp_s),
        last_error: row.get(14)?,
        inode_lock_checked: row.get::<_, i64>(15)? != 0,
        dry_run: row.get::<_, i64>(16)? != 0,
        detail_json: serde_json::from_str(&detail_s).unwrap_or_else(|_| json!({})),
        result_json: serde_json::from_str(&result_s).unwrap_or_else(|_| json!({})),
        created_at: parse_utc(&created_s),
        updated_at: parse_utc(&updated_s),
    })
}

fn has_recipe_payload(detail_json: &Value) -> bool {
    detail_json.get("recipe").is_some_and(|v| !v.is_null())
        || detail_json
            .get("_recipe_state")
            .is_some_and(|v| !v.is_null())
}

fn detail_without_recipe_state(detail_json: &Value) -> Value {
    match detail_json {
        Value::Object(map) => {
            let mut filtered = map.clone();
            filtered.remove("_recipe_state");
            Value::Object(filtered)
        }
        other => other.clone(),
    }
}

fn same_recipe_payload(cur: &PostProcessJobRecord, spec: &EnqueuePostprocessJob) -> bool {
    cur.module_id == spec.module_id
        && cur.catalog_item_id == spec.catalog_item_id
        && cur.media_file_id == spec.media_file_id
        && cur.job_kind == spec.job_kind.as_str()
        && detail_without_recipe_state(&cur.detail_json)
            == detail_without_recipe_state(&spec.detail_json)
}

/// Idempotently enqueue or requeue a job in `postprocess_jobs`.
///
/// - If an existing row is already `queued` or `running`, leaves it untouched (coalescing).
/// - If `force_requeue` is true and the row exists in a non-active state (`planned`, `retry_wait`,
///   `succeeded`, `dead_letter`, `cancelled`, `blocked`), resets `attempts = 0`, `status`,
///   `next_run_at`, `last_error = NULL`, `started_at = NULL`, `finished_at = NULL`, and lease fields.
pub async fn enqueue_or_requeue_postprocess_job(
    db: &Database,
    spec: &EnqueuePostprocessJob,
) -> Result<PostProcessJobRecord> {
    enqueue_guarded(db, spec, |_| Ok(())).await
}

fn ensure_no_pending_caption_job(
    tx: &monarr_db::rusqlite::Connection,
    dry_run: bool,
    module_id: &str,
    catalog_item_id: Option<&str>,
    media_file_id: Option<&String>,
    detail_json: &Value,
) -> Result<()> {
    #[cfg(feature = "subtitles")]
    if !dry_run
        && module_id == "subtitles"
        && crate::postprocess::captions::is_caption_job(detail_json)
    {
        if let (Some(item), Some(file), Some(lang)) = (
            catalog_item_id,
            media_file_id,
            detail_json["language"].as_str(),
        ) {
            if crate::postprocess::captions::pending(tx, item, lang)?.contains(file) {
                return Err(MonarrError::Policy(
                    "Subtitles for this video and language are already queued.".into(),
                ));
            }
        }
    }
    #[cfg(not(feature = "subtitles"))]
    let _ = (
        tx,
        dry_run,
        module_id,
        catalog_item_id,
        media_file_id,
        detail_json,
    );
    Ok(())
}

/// Recovery callers must recheck their expected non-active job and source
/// inside the same immediate transaction that changes the queue.
pub(crate) async fn enqueue_guarded(
    db: &Database,
    spec: &EnqueuePostprocessJob,
    guard: impl FnOnce(&monarr_db::rusqlite::Connection) -> Result<()> + Send + 'static,
) -> Result<PostProcessJobRecord> {
    recipe::validate_enqueue(spec)?;
    let mut s = spec.clone();
    db.with_conn(move |conn| {
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        guard(&tx)?;
        recipe::validate_enqueue_dependencies(&tx, &s)?;
        let (dedup_key_opt, normalized_detail) =
            Database::normalize_postprocess_dedup_detail(s.job_kind.as_str(), &s.detail_json)?;
        s.detail_json = normalized_detail;
        let now = Utc::now();
        let now_s = fmt_utc(now);
        let next_s = fmt_utc(s.next_run_at.unwrap_or(now));
        let target_status = if s.dry_run {
            PostProcessJobStatus::Planned
        } else {
            PostProcessJobStatus::Queued
        };
        let detail_s = serde_json::to_string(&s.detail_json)
            .map_err(|e| MonarrError::Database(e.to_string()))?;

        if let Some(ref dkey) = dedup_key_opt {
            if !s.force_requeue {
                let dedup_existing: Option<PostProcessJobRecord> = tx
                    .query_row(
                        &format!(
                            "SELECT {SELECT_JOB_COLUMNS} FROM postprocess_jobs
                             WHERE json_extract(detail_json, '$.dedup_key') = ?1
                               AND dry_run = ?2
                               AND status IN ('queued','retry_wait','running','succeeded')
                             LIMIT 1"
                        ),
                        params![dkey, i64::from(s.dry_run)],
                        map_postprocess_job_row,
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                if let Some(found) = dedup_existing {
                    tx.commit().map_err(|e| MonarrError::Database(e.to_string()))?;
                    return Ok(found);
                }
            }
        }

        let existing: Option<(PostProcessJobRecord, String)> = tx
            .query_row(
                &format!("SELECT {SELECT_JOB_COLUMNS}, status FROM postprocess_jobs WHERE id = ?1"),
                params![s.id],
                |row| Ok((map_postprocess_job_row(row)?, row.get::<_, String>(21)?)),
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))?;

        if let Some((cur, raw_status)) = existing {
            let either_recipe =
                has_recipe_payload(&cur.detail_json) || has_recipe_payload(&s.detail_json);
            if either_recipe {
                if s.force_requeue {
                    return Err(MonarrError::Policy(
                        "force_requeue is not permitted for recipe postprocess jobs".into(),
                    ));
                }
                if !same_recipe_payload(&cur, &s) {
                    return Err(MonarrError::Policy(
                        "cannot reuse or replace postprocess job id across different recipe payloads"
                            .into(),
                    ));
                }
                if cur.dry_run == s.dry_run {
                    tx.commit().map_err(|e| MonarrError::Database(e.to_string()))?;
                    return Ok(cur);
                }
                if cur.status == PostProcessJobStatus::Planned
                    && raw_status == "planned"
                    && cur.dry_run
                    && !s.dry_run
                    && cur.attempts == 0
                    && cur.started_at.is_none()
                    && cur.finished_at.is_none()
                    && cur.detail_json.get("_recipe_state").is_none()
                {
                    let updated = tx
                        .execute(
                            "UPDATE postprocess_jobs
                             SET status = 'queued',
                                 dry_run = 0,
                                 priority = ?2,
                                 next_run_at = ?3,
                                 detail_json = ?4,
                                 updated_at = ?5
                             WHERE id = ?1
                               AND status = 'planned'
                               AND dry_run = 1
                               AND attempts = 0
                               AND started_at IS NULL
                               AND finished_at IS NULL",
                            params![s.id, s.priority, next_s, detail_s, now_s],
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    if updated == 0 {
                        return Err(MonarrError::Policy(
                            "recipe postprocess job changed concurrently during planned-to-live upgrade"
                                .into(),
                        ));
                    }
                } else {
                    return Err(MonarrError::Policy(
                        "cannot upgrade or alter existing recipe postprocess job".into(),
                    ));
                }
            } else if cur.status.is_active() || (cur.status == PostProcessJobStatus::Succeeded && !s.force_requeue) {
                let cur_dkey = cur.detail_json.get("dedup_key").and_then(Value::as_str);
                if dedup_key_opt.as_deref() != cur_dkey && dedup_key_opt.is_some() && !s.force_requeue {
                    return Err(MonarrError::Policy(
                        "cannot reuse postprocess job id across different source/operation/policy revision"
                            .into(),
                    ));
                }
                tx.commit().map_err(|e| MonarrError::Database(e.to_string()))?;
                return Ok(cur);
            } else if !s.force_requeue {
                let cur_dkey = cur.detail_json.get("dedup_key").and_then(Value::as_str);
                let matching_planned = raw_status == "planned"
                    && cur.status == PostProcessJobStatus::Planned
                    && cur.dry_run
                    && !s.dry_run
                    && cur.module_id == s.module_id
                    && cur.catalog_item_id == s.catalog_item_id
                    && cur.media_file_id == s.media_file_id
                    && cur.job_kind == s.job_kind.as_str()
                    && (dedup_key_opt.is_none() || cur_dkey.is_none() || dedup_key_opt.as_deref() == cur_dkey);
                if matching_planned {
                    ensure_no_pending_caption_job(
                        &tx,
                        s.dry_run,
                        &s.module_id,
                        s.catalog_item_id.as_deref(),
                        s.media_file_id.as_ref(),
                        &s.detail_json,
                    )?;
                    tx.execute(
                        "UPDATE postprocess_jobs
                         SET status = 'queued',
                             dry_run = 0,
                             priority = ?2,
                             next_run_at = ?3,
                             detail_json = ?4,
                             updated_at = ?5
                         WHERE id = ?1 AND status = 'planned' AND dry_run = 1",
                        params![s.id, s.priority, next_s, detail_s, now_s],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                } else if raw_status.starts_with("planned") && !s.dry_run {
                    return Err(MonarrError::Policy(
                        "refusing implicit activation of legacy or mismatched planned postprocess job"
                            .into(),
                    ));
                } else {
                    tx.commit().map_err(|e| MonarrError::Database(e.to_string()))?;
                    return Ok(cur);
                }
            } else {
                ensure_no_pending_caption_job(
                    &tx,
                    s.dry_run,
                    &s.module_id,
                    s.catalog_item_id.as_deref(),
                    s.media_file_id.as_ref(),
                    &s.detail_json,
                )?;
                tx.execute(
                    "UPDATE postprocess_jobs
                     SET module_id = ?2,
                         catalog_item_id = ?3,
                         media_file_id = ?4,
                         job_kind = ?5,
                         status = ?6,
                         priority = ?7,
                         attempts = 0,
                         max_attempts = ?8,
                         next_run_at = ?9,
                         started_at = NULL,
                         finished_at = NULL,
                         lease_owner = NULL,
                         lease_expires_at = NULL,
                         last_error = NULL,
                         inode_lock_checked = ?10,
                         dry_run = ?11,
                         detail_json = ?12,
                         result_json = '{}',
                         updated_at = ?13
                     WHERE id = ?1",
                    params![
                        s.id,
                        s.module_id,
                        s.catalog_item_id,
                        s.media_file_id,
                        s.job_kind.as_str(),
                        target_status.as_str(),
                        s.priority,
                        s.max_attempts.max(1),
                        next_s,
                        i64::from(s.inode_lock_checked),
                        i64::from(s.dry_run),
                        detail_s,
                        now_s,
                    ],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            }
        } else {
            ensure_no_pending_caption_job(
                &tx,
                s.dry_run,
                &s.module_id,
                s.catalog_item_id.as_deref(),
                s.media_file_id.as_ref(),
                &s.detail_json,
            )?;
            tx.execute(
                "INSERT INTO postprocess_jobs (
                    id, module_id, catalog_item_id, media_file_id, job_kind, status,
                    priority, attempts, max_attempts, next_run_at,
                    inode_lock_checked, dry_run, detail_json, result_json, created_at, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0, ?8, ?9, ?10, ?11, ?12, '{}', ?13, ?13)",
                params![
                    s.id,
                    s.module_id,
                    s.catalog_item_id,
                    s.media_file_id,
                    s.job_kind.as_str(),
                    target_status.as_str(),
                    s.priority,
                    s.max_attempts.max(1),
                    next_s,
                    i64::from(s.inode_lock_checked),
                    i64::from(s.dry_run),
                    detail_s,
                    now_s,
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        }

        let out = tx
            .query_row(
                &format!("SELECT {SELECT_JOB_COLUMNS} FROM postprocess_jobs WHERE id = ?1"),
                params![s.id],
                map_postprocess_job_row,
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        tx.commit().map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(out)
    })
    .await
}

pub async fn get_postprocess_job(
    db: &Database,
    job_id: &str,
) -> Result<Option<PostProcessJobRecord>> {
    let id = job_id.to_string();
    db.with_conn(move |conn| {
        conn.query_row(
            &format!(
                "SELECT {SELECT_JOB_COLUMNS}
                 FROM postprocess_jobs p
                 WHERE p.id = ?1 AND {VISIBLE_POSTPROCESS_JOB}"
            ),
            params![id],
            map_postprocess_job_row,
        )
        .optional()
        .map_err(|e| MonarrError::Database(e.to_string()))
    })
    .await
}

pub async fn list_postprocess_jobs_filtered(
    db: &Database,
    module_filter: Option<&str>,
    status_filter: Option<&str>,
    item_filter: Option<&str>,
    limit: usize,
    offset: usize,
) -> Result<Vec<PostProcessJobRecord>> {
    let mod_f = module_filter.map(str::to_string);
    let statuses = match status_filter {
        Some(raw) => match parse_status_filter_tokens(raw) {
            Some(tokens) => Some(tokens),
            None => return Ok(Vec::new()),
        },
        None => None,
    };
    let item_f = item_filter.map(str::to_string);
    let lim = i64::try_from(limit.clamp(1, 500)).unwrap_or(100);
    let off = i64::try_from(offset).unwrap_or(0);

    db.with_conn(move |conn| {
        let mut clauses = vec![VISIBLE_POSTPROCESS_JOB.to_string()];
        let mut bind: Vec<monarr_db::rusqlite::types::Value> = Vec::new();
        if let Some(m) = mod_f {
            clauses.push(format!("p.module_id = ?{}", bind.len() + 1));
            bind.push(m.into());
        }
        let attention_first = statuses.is_none();
        if let Some(tokens) = statuses {
            if tokens.len() == 1 {
                clauses.push(format!("p.status = ?{}", bind.len() + 1));
                bind.push(tokens[0].clone().into());
            } else {
                let mut ph = Vec::with_capacity(tokens.len());
                for tok in tokens {
                    ph.push(format!("?{}", bind.len() + 1));
                    bind.push(tok.into());
                }
                clauses.push(format!("p.status IN ({})", ph.join(", ")));
            }
        }
        if let Some(i) = item_f {
            clauses.push(format!("p.catalog_item_id = ?{}", bind.len() + 1));
            bind.push(i.into());
        }
        let where_sql = format!("WHERE {}", clauses.join(" AND "));
        let order_sql = if attention_first {
            "CASE p.status
                 WHEN 'running' THEN 0
                 WHEN 'retry_wait' THEN 1
                 WHEN 'queued' THEN 2
                 WHEN 'planned' THEN 3
                 WHEN 'dead_letter' THEN 4
                 WHEN 'blocked' THEN 5
                 WHEN 'failed' THEN 6
                 WHEN 'error' THEN 6
                 ELSE 7
             END ASC, p.priority DESC, p.updated_at DESC, p.created_at ASC"
        } else {
            "p.priority DESC, p.updated_at DESC, p.created_at ASC"
        };
        let lim_idx = bind.len() + 1;
        let off_idx = bind.len() + 2;
        bind.push(lim.into());
        bind.push(off.into());

        let sql = format!(
            "SELECT {SELECT_JOB_COLUMNS}
             FROM postprocess_jobs p
             {where_sql}
             ORDER BY {order_sql}
             LIMIT ?{lim_idx} OFFSET ?{off_idx}"
        );
        let mut stmt = conn
            .prepare(&sql)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let rows = stmt
            .query_map(
                monarr_db::rusqlite::params_from_iter(bind),
                map_postprocess_job_row,
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
        }
        Ok(out)
    })
    .await
}

/// Aggregated counts of visible `postprocess_jobs` across all statuses.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PostProcessJobCounts {
    pub total: usize,
    pub running: usize,
    pub queued: usize,
    pub retry_wait: usize,
    pub failed: usize,
    pub dead_letter: usize,
    pub blocked: usize,
    pub done: usize,
}

fn parse_status_filter_tokens(raw: &str) -> Option<Vec<String>> {
    let mut tokens = Vec::new();
    for seg in raw.split(',') {
        let tok = seg.trim().to_ascii_lowercase();
        if tok.is_empty() {
            continue;
        }
        if tok.len() > 32 || !tok.bytes().all(|b| b.is_ascii_lowercase() || b == b'_') {
            return None;
        }
        if tokens.len() >= 8 {
            return None;
        }
        tokens.push(tok);
    }
    if tokens.is_empty() {
        None
    } else {
        Some(tokens)
    }
}

pub async fn count_visible_postprocess_jobs(db: &Database) -> Result<PostProcessJobCounts> {
    db.with_conn(|conn| {
        let sql = format!(
            "SELECT lower(trim(p.status)), COUNT(*)
             FROM postprocess_jobs p
             WHERE {VISIBLE_POSTPROCESS_JOB}
             GROUP BY lower(trim(p.status))"
        );
        let mut stmt = conn
            .prepare(&sql)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let rows = stmt
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let mut counts = PostProcessJobCounts::default();
        for row in rows {
            let (status, raw_n) = row.map_err(|e| MonarrError::Database(e.to_string()))?;
            let n = usize::try_from(raw_n.max(0)).unwrap_or(0);
            counts.total = counts.total.saturating_add(n);
            match status.as_str() {
                "running" => counts.running = counts.running.saturating_add(n),
                "queued" | "planned" => counts.queued = counts.queued.saturating_add(n),
                "retry_wait" => counts.retry_wait = counts.retry_wait.saturating_add(n),
                "dead_letter" => {
                    counts.dead_letter = counts.dead_letter.saturating_add(n);
                    counts.failed = counts.failed.saturating_add(n);
                }
                "blocked" => {
                    counts.blocked = counts.blocked.saturating_add(n);
                    counts.failed = counts.failed.saturating_add(n);
                }
                "failed" | "error" => counts.failed = counts.failed.saturating_add(n),
                "succeeded" | "done" | "completed" | "cancelled" | "canceled" => {
                    counts.done = counts.done.saturating_add(n);
                }
                _ => counts.queued = counts.queued.saturating_add(n),
            }
        }
        Ok(counts)
    })
    .await
}

/// Reclaim stale `running` leases whose `lease_expires_at < now` (or optionally owned by a dead `boot_id`).
///
/// Per-claim owners of `current_boot_id` (`<boot_id>#claim-<seq>`) count as live, not foreign.
pub async fn recover_stale_postprocess_leases(
    db: &Database,
    current_boot_id: &str,
    now: DateTime<Utc>,
    include_foreign_owners: bool,
) -> Result<usize> {
    let boot = current_boot_id.to_string();
    let boot_claim_prefix = format!("{current_boot_id}{CLAIM_OWNER_SEP}");
    let now_s = fmt_utc(now);

    db.with_conn(move |conn| {
        let tx = conn
            .unchecked_transaction()
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let stale: Vec<(String, i32, i32)> = {
            let sql = if include_foreign_owners {
                "SELECT id, attempts, max_attempts
                 FROM postprocess_jobs
                 WHERE status = 'running'
                   AND (lease_expires_at IS NULL
                        OR julianday(lease_expires_at) IS NULL
                        OR julianday(lease_expires_at) < julianday(?1)
                        OR lease_owner IS NULL
                        OR (lease_owner != ?2 AND substr(lease_owner, 1, length(?3)) != ?3))"
            } else {
                "SELECT id, attempts, max_attempts
                 FROM postprocess_jobs
                 WHERE status = 'running'
                   AND (lease_expires_at IS NULL
                        OR julianday(lease_expires_at) IS NULL
                        OR julianday(lease_expires_at) < julianday(?1))"
            };
            let mut stmt = tx
                .prepare(sql)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let map_stale = |r: &Row<'_>| -> monarr_db::rusqlite::Result<(String, i32, i32)> {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            };
            let rows = if include_foreign_owners {
                stmt.query_map(params![now_s, boot, boot_claim_prefix], map_stale)
            } else {
                stmt.query_map(params![now_s], map_stale)
            }
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut acc = Vec::new();
            for row in rows {
                acc.push(row.map_err(|e| MonarrError::Database(e.to_string()))?);
            }
            acc
        };

        let mut recovered = 0usize;
        for (job_id, attempts, max_attempts) in stale {
            let eff_attempts = attempts.max(1);
            if eff_attempts >= max_attempts {
                tx.execute(
                    "UPDATE postprocess_jobs
                     SET status = 'dead_letter',
                         finished_at = ?2,
                         lease_owner = NULL,
                         lease_expires_at = NULL,
                         last_error = 'lease expired after crash/timeout',
                         updated_at = ?2
                     WHERE id = ?1 AND status = 'running'",
                    params![job_id, now_s],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            } else {
                let backoff = compute_retry_backoff(eff_attempts, &job_id);
                let next_run = now
                    + ChronoDuration::from_std(backoff)
                        .unwrap_or_else(|_| ChronoDuration::seconds(30));
                tx.execute(
                    "UPDATE postprocess_jobs
                     SET status = 'retry_wait',
                         next_run_at = ?2,
                         lease_owner = NULL,
                         lease_expires_at = NULL,
                         last_error = 'lease expired after crash/timeout',
                         updated_at = ?3
                     WHERE id = ?1 AND status = 'running'",
                    params![job_id, fmt_utc(next_run), now_s],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            }
            recovered += 1;
        }
        tx.commit()
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(recovered)
    })
    .await
}

/// Atomically claim the highest-priority due job for one of `eligible_modules`.
///
/// The returned record carries a unique per-claim `lease_owner`. Renewal, progress and
/// completion must use that owner so a superseded claim of the same boot is fenced out.
pub async fn claim_next_postprocess_job(
    db: &Database,
    eligible_modules: &[&str],
    boot_id: &str,
    lease_ttl_secs: i64,
    now: DateTime<Utc>,
) -> Result<Option<PostProcessJobRecord>> {
    claim_next_postprocess_job_with_plex_filter(
        db,
        eligible_modules,
        &[],
        boot_id,
        lease_ttl_secs,
        now,
    )
    .await
}

async fn claim_next_postprocess_job_with_plex_filter(
    db: &Database,
    eligible_modules: &[&str],
    plex_deferred_modules: &[&str],
    boot_id: &str,
    lease_ttl_secs: i64,
    now: DateTime<Utc>,
) -> Result<Option<PostProcessJobRecord>> {
    if eligible_modules.is_empty() {
        return Ok(None);
    }
    let mods: Vec<String> = eligible_modules.iter().map(|s| (*s).to_string()).collect();
    let deferred: Vec<String> = plex_deferred_modules
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    let claim_owner = next_claim_owner(boot_id);
    let now_s = fmt_utc(now);
    let expires_s = fmt_utc(now + ChronoDuration::seconds(lease_ttl_secs.max(10)));

    db.with_conn(move |conn| {
        let mut placeholders = Vec::with_capacity(mods.len());
        let mut bind: Vec<monarr_db::rusqlite::types::Value> =
            Vec::with_capacity(mods.len() + deferred.len() + 3);
        bind.push(now_s.into());
        bind.push(claim_owner.into());
        bind.push(expires_s.into());
        for m in mods {
            placeholders.push(format!("?{}", bind.len() + 1));
            bind.push(m.into());
        }
        let in_list = placeholders.join(", ");
        let plex_clause = if deferred.is_empty() {
            String::new()
        } else {
            let mut def_placeholders = Vec::with_capacity(deferred.len());
            for m in deferred {
                def_placeholders.push(format!("?{}", bind.len() + 1));
                bind.push(m.into());
            }
            let def_in = def_placeholders.join(", ");
            format!(
                " AND (cand.module_id NOT IN ({def_in})
                   OR (json_valid(cand.detail_json)
                       AND (json_type(cand.detail_json, '$.force') = 'true'
                            OR (json_type(cand.detail_json, '$.force') IS NULL
                                AND json_type(cand.detail_json, '$.force_during_streams') = 'true'))))"
            )
        };
        // A busy or disabled module can own the entire backlog. Probe by
        // module and due time first, then lazily walk the priority/age index
        // only when an eligible module has work. Keep the dependency check
        // and the claim in the same atomic statement.
        let sql = format!(
            "UPDATE postprocess_jobs
             SET status = 'running',
                 attempts = attempts + 1,
                 started_at = COALESCE(started_at, ?1),
                 lease_owner = ?2,
                 lease_expires_at = ?3,
                 updated_at = ?1
             WHERE id = CASE WHEN EXISTS (
                 SELECT 1 FROM postprocess_jobs INDEXED BY idx_postprocess_jobs_ready_module
                 WHERE module_id IN ({in_list}) AND status IN ('queued', 'retry_wait')
                   AND dry_run = 0 AND next_run_at <= ?1
             ) THEN (
                 SELECT cand.id FROM postprocess_jobs cand INDEXED BY idx_postprocess_jobs_claim_due_active
                 WHERE cand.status IN ('queued', 'retry_wait')
                   AND cand.dry_run = 0
                   AND cand.next_run_at <= ?1
                   AND cand.module_id IN ({in_list}){plex_clause}
                   AND NOT (
                       json_valid(cand.detail_json)
                       AND json_type(cand.detail_json, '$._p09_provenance.depends_on_job_ids') = 'array'
                       AND EXISTS (
                           SELECT 1
                           FROM json_each(cand.detail_json, '$._p09_provenance.depends_on_job_ids') dep
                           JOIN postprocess_jobs pj ON pj.id = dep.value
                           WHERE pj.status IN ('planned', 'queued', 'running', 'retry_wait')
                       )
                   )
                 ORDER BY cand.priority DESC, cand.created_at ASC
                 LIMIT 1
             ) END
             RETURNING {SELECT_JOB_COLUMNS}"
        );

        let mut stmt = conn
            .prepare_cached(&sql)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        stmt.query_row(
            monarr_db::rusqlite::params_from_iter(bind),
            map_postprocess_job_row,
        )
        .optional()
        .map_err(|e| MonarrError::Database(e.to_string()))
    })
    .await
}

/// Extend the lease only while `lease_owner` still holds the running claim.
pub async fn renew_postprocess_lease(
    db: &Database,
    job_id: &str,
    lease_owner: &str,
    new_expires_at: DateTime<Utc>,
) -> Result<bool> {
    let id = job_id.to_string();
    let boot = lease_owner.to_string();
    let exp_s = fmt_utc(new_expires_at);
    let now_s = fmt_utc(Utc::now());

    db.with_conn(move |conn| {
        let updated = conn
            .execute(
                "UPDATE postprocess_jobs
                 SET lease_expires_at = ?3,
                     updated_at = ?4
                 WHERE id = ?1
                   AND status = 'running'
                   AND lease_owner = ?2
                   AND dry_run = 0
                   AND lease_expires_at IS NOT NULL
                   AND julianday(lease_expires_at) > julianday(?4)",
                params![id, boot, exp_s, now_s],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(updated > 0)
    })
    .await
}

pub async fn update_postprocess_progress(
    db: &Database,
    job_id: &str,
    lease_owner: &str,
    result_json: &Value,
) -> Result<()> {
    let id = job_id.to_string();
    let boot = lease_owner.to_string();
    let res_s =
        serde_json::to_string(result_json).map_err(|e| MonarrError::Database(e.to_string()))?;
    let now_s = fmt_utc(Utc::now());

    db.with_conn(move |conn| {
        conn.execute(
            "UPDATE postprocess_jobs
             SET result_json = ?3,
                 updated_at = ?4
             WHERE id = ?1
               AND status = 'running'
               AND lease_owner = ?2
               AND dry_run = 0
               AND lease_expires_at IS NOT NULL
               AND julianday(lease_expires_at) > julianday(?4)",
            params![id, boot, res_s, now_s],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    })
    .await
}

/// Persist a completion. With `Some(lease_owner)` only that unexpired running claim
/// can transition the row. Duplicate completion and expired leases return `Ok(false)`.
pub async fn complete_postprocess_job(
    db: &Database,
    job_id: &str,
    lease_owner: Option<&str>,
    completion: PostprocessCompletion,
) -> Result<bool> {
    let id = job_id.to_string();
    let boot = lease_owner.map(str::to_string);
    let now_s = fmt_utc(Utc::now());

    db.with_conn(move |conn| {
        let owner_clause = if boot.is_some() {
            " AND status = 'running' AND lease_owner = ?4 AND dry_run = 0 AND lease_expires_at IS NOT NULL AND julianday(lease_expires_at) > julianday(?2)"
        } else {
            ""
        };
        let refund_attempt = matches!(completion, PostprocessCompletion::DeferWait { .. });
        let changed = match completion {
            PostprocessCompletion::Succeeded { result_json } => {
                let res_s = serde_json::to_string(&result_json)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let sql = format!(
                    "UPDATE postprocess_jobs
                     SET status = 'succeeded',
                         finished_at = ?2,
                         lease_owner = NULL,
                         lease_expires_at = NULL,
                         last_error = NULL,
                         result_json = ?3,
                         updated_at = ?2
                     WHERE id = ?1 AND status NOT IN ('blocked', 'succeeded'){owner_clause}"
                );
                if let Some(ref b) = boot {
                    conn.execute(&sql, params![id, now_s, res_s, b])
                } else {
                    conn.execute(&sql, params![id, now_s, res_s])
                }
            }
            PostprocessCompletion::RetryWait { error, next_run_at }
            | PostprocessCompletion::DeferWait { error, next_run_at } => {
                let next_s = fmt_utc(next_run_at);
                let attempts_expr = if refund_attempt {
                    "MAX(0, attempts - 1)"
                } else {
                    "attempts"
                };
                if let Some(ref b) = boot {
                    let sql = format!(
                        "UPDATE postprocess_jobs
                         SET status = 'retry_wait',
                             attempts = {attempts_expr},
                             next_run_at = ?3,
                             lease_owner = NULL,
                             lease_expires_at = NULL,
                             last_error = ?5,
                             updated_at = ?2
                         WHERE id = ?1 AND status = 'running' AND lease_owner = ?4 AND dry_run = 0 AND lease_expires_at IS NOT NULL AND julianday(lease_expires_at) > julianday(?2)"
                    );
                    conn.execute(&sql, params![id, now_s, next_s, b, error])
                } else {
                    let sql = format!(
                        "UPDATE postprocess_jobs
                         SET status = 'retry_wait',
                             attempts = {attempts_expr},
                             next_run_at = ?3,
                             lease_owner = NULL,
                             lease_expires_at = NULL,
                             last_error = ?4,
                             updated_at = ?2
                         WHERE id = ?1"
                    );
                    conn.execute(&sql, params![id, now_s, next_s, error])
                }
            }
            PostprocessCompletion::DeadLetter { error } => {
                let sql = format!(
                    "UPDATE postprocess_jobs
                     SET status = 'dead_letter',
                         finished_at = ?2,
                         lease_owner = NULL,
                         lease_expires_at = NULL,
                         last_error = ?3,
                         updated_at = ?2
                     WHERE id = ?1{owner_clause}"
                );
                if let Some(ref b) = boot {
                    conn.execute(&sql, params![id, now_s, error, b])
                } else {
                    conn.execute(&sql, params![id, now_s, error])
                }
            }
            PostprocessCompletion::Blocked { reason } => {
                let sql = format!(
                    "UPDATE postprocess_jobs
                     SET status = 'blocked',
                         finished_at = ?2,
                         lease_owner = NULL,
                         lease_expires_at = NULL,
                         last_error = ?3,
                         updated_at = ?2
                     WHERE id = ?1{owner_clause}"
                );
                if let Some(ref b) = boot {
                    conn.execute(&sql, params![id, now_s, reason, b])
                } else {
                    conn.execute(&sql, params![id, now_s, reason])
                }
            }
        }
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(changed > 0)
    })
    .await
}

pub async fn retry_postprocess_job_manual(
    db: &Database,
    job_id: &str,
) -> Result<PostProcessJobRecord> {
    let id = job_id.to_string();
    let now_s = fmt_utc(Utc::now());
    db.with_conn(move |conn| {
        let tx = conn
            .transaction_with_behavior(monarr_db::rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        type RetryCandidateRow = (String, String, Option<String>, Option<String>, i64, String);
        let candidate: Option<RetryCandidateRow> = tx
            .query_row(
                &format!(
                    "SELECT p.module_id, p.status, p.catalog_item_id, p.media_file_id, p.dry_run, p.detail_json
                     FROM postprocess_jobs p
                     WHERE p.id = ?1 AND {VISIBLE_POSTPROCESS_JOB}"
                ),
                params![id],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                    ))
                },
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let Some((module_id, status_s, catalog_item_id, media_file_id, dry_run, detail_s)) =
            candidate
        else {
            return Err(MonarrError::NotFound(format!(
                "postprocess job '{id}' not found"
            )));
        };
        let parsed_detail = serde_json::from_str::<Value>(&detail_s).ok();
        if parsed_detail.as_ref().is_some_and(has_recipe_payload) {
            return Err(MonarrError::Policy(format!(
                "cannot manually retry recipe postprocess job '{id}'"
            )));
        }
        if status_s == "planned" || dry_run != 0 {
            return Err(MonarrError::Policy(format!(
                "cannot manually retry planned/dry-run postprocess job '{id}'; submit an explicit live job instead"
            )));
        }
        if !matches!(status_s.as_str(), "queued" | "running" | "retry_wait") {
            if let Some(ref detail_val) = parsed_detail {
                ensure_no_pending_caption_job(
                    &tx,
                    false,
                    &module_id,
                    catalog_item_id.as_deref(),
                    media_file_id.as_ref(),
                    detail_val,
                )?;
            }
        }
        let updated = tx
            .execute(
                &format!(
                    "UPDATE postprocess_jobs AS p
                     SET status = 'queued',
                         attempts = 0,
                         next_run_at = ?2,
                         started_at = NULL,
                         finished_at = NULL,
                         lease_owner = NULL,
                         lease_expires_at = NULL,
                         last_error = NULL,
                         updated_at = ?2
                     WHERE p.id = ?1
                       AND {VISIBLE_POSTPROCESS_JOB}
                       AND p.status != 'planned'
                       AND p.dry_run = 0
                       AND NOT (
                           json_valid(p.detail_json)
                           AND (
                               json_extract(p.detail_json, '$._recipe_state') IS NOT NULL
                               OR json_extract(p.detail_json, '$.recipe') IS NOT NULL
                           )
                       )"
                ),
                params![id, now_s],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        if updated == 0 {
            return Err(MonarrError::NotFound(format!(
                "postprocess job '{id}' not found"
            )));
        }
        let row = tx
            .query_row(
                &format!(
                    "SELECT {SELECT_JOB_COLUMNS} FROM postprocess_jobs p
                     WHERE p.id = ?1 AND {VISIBLE_POSTPROCESS_JOB}"
                ),
                params![id],
                map_postprocess_job_row,
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        tx.commit()
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(row)
    })
    .await
}

pub async fn cancel_postprocess_job(db: &Database, job_id: &str) -> Result<PostProcessJobRecord> {
    let id = job_id.to_string();
    let now_s = fmt_utc(Utc::now());
    db.with_conn(move |conn| {
        let tx = conn
            .transaction_with_behavior(monarr_db::rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let updated = tx
            .execute(
                &format!(
                    "UPDATE postprocess_jobs AS p
                     SET status = 'cancelled',
                         finished_at = COALESCE(finished_at, ?2),
                         lease_owner = NULL,
                         lease_expires_at = NULL,
                         updated_at = ?2
                     WHERE p.id = ?1
                       AND p.status NOT IN ('succeeded', 'cancelled')
                       AND {VISIBLE_POSTPROCESS_JOB}"
                ),
                params![id, now_s],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        if updated == 0 {
            let existing: Option<PostProcessJobRecord> = tx
                .query_row(
                    &format!(
                        "SELECT {SELECT_JOB_COLUMNS} FROM postprocess_jobs p
                         WHERE p.id = ?1 AND {VISIBLE_POSTPROCESS_JOB}"
                    ),
                    params![id],
                    map_postprocess_job_row,
                )
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            return existing
                .ok_or_else(|| MonarrError::NotFound(format!("postprocess job '{id}' not found")));
        }
        let row = tx
            .query_row(
                &format!(
                    "SELECT {SELECT_JOB_COLUMNS} FROM postprocess_jobs p
                     WHERE p.id = ?1 AND {VISIBLE_POSTPROCESS_JOB}"
                ),
                params![id],
                map_postprocess_job_row,
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        tx.commit()
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(row)
    })
    .await
}

pub async fn prune_old_postprocess_jobs(
    db: &Database,
    retain_days: i64,
    max_rows: usize,
) -> Result<usize> {
    let cutoff_s = fmt_utc(monarr_core::utc_days_ago(
        Utc::now(),
        retain_days.max(1).unsigned_abs(),
    ));
    let keep = i64::try_from(max_rows.max(50)).unwrap_or(10_000);

    db.with_conn(move |conn| {
        let preserve_recipe = "NOT (
            json_valid(p_del.detail_json)
            AND (
                json_extract(p_del.detail_json, '$._recipe_state') IS NOT NULL
                OR json_extract(p_del.detail_json, '$.recipe') IS NOT NULL
            )
        )";
        let preserve_dep = "NOT EXISTS (
            SELECT 1 FROM postprocess_jobs dep_owner
            WHERE dep_owner.status IN ('planned', 'queued', 'running', 'retry_wait', 'blocked')
              AND json_valid(dep_owner.detail_json)
              AND json_type(dep_owner.detail_json, '$._p09_provenance.depends_on_job_ids') = 'array'
              AND EXISTS (
                  SELECT 1 FROM json_each(dep_owner.detail_json, '$._p09_provenance.depends_on_job_ids') dep
                  WHERE dep.value = p_del.id
              )
        )";
        let mut deleted = conn
            .execute(
                &format!(
                    "DELETE FROM postprocess_jobs AS p_del
                     WHERE p_del.status IN ('succeeded', 'dead_letter', 'cancelled', 'blocked')
                       AND julianday(p_del.updated_at) < julianday(?1)
                       AND {preserve_recipe}
                       AND {preserve_dep}"
                ),
                params![cutoff_s],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;

        deleted += conn
            .execute(
                &format!(
                    "DELETE FROM postprocess_jobs
                     WHERE id IN (
                         SELECT p_del.id FROM postprocess_jobs p_del
                         WHERE p_del.status IN ('succeeded', 'dead_letter', 'cancelled', 'blocked')
                           AND {preserve_recipe}
                           AND {preserve_dep}
                         ORDER BY p_del.updated_at DESC
                         LIMIT -1 OFFSET ?1
                     )"
                ),
                params![keep],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(deleted)
    })
    .await
}

/// Shared crash-resumable multi-module worker pool backed by `postprocess_jobs`.
#[derive(Clone)]
pub struct PostProcessWorker {
    db: Database,
    boot_id: String,
    config: PostProcessWorkerConfig,
    handlers: Arc<RwLock<HashMap<String, Arc<dyn PostProcessJobHandler>>>>,
    module_semaphores: Arc<RwLock<HashMap<String, Arc<Semaphore>>>>,
    module_cancels: Arc<RwLock<HashMap<ModuleId, CancellationToken>>>,
    global_sem: Arc<Semaphore>,
    heavy_subprocess_sem: Arc<Semaphore>,
    admission: SharedAdmissionController,
    memory_monitor: MemoryPressureMonitor,
    notify: Arc<Notify>,
    plex_deferral_fn: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    events: Option<EventBus>,
    registry: Option<ModuleRegistry>,
    test_rss_override_bytes: Arc<AtomicI64>,
    intake_stopped: Arc<std::sync::atomic::AtomicBool>,
}

#[derive(Clone, Copy)]
enum BusEventAction {
    Continue,
    Wake,
    Closed,
}

impl PostProcessWorker {
    pub fn new(
        db: Database,
        config: PostProcessWorkerConfig,
        admission: SharedAdmissionController,
        budget: ContainerMemoryBudget,
    ) -> Self {
        let global_cap = config.max_concurrent_jobs.clamp(1, 6);
        let heavy_cap = config.max_heavy_subprocesses.clamp(1, 2);
        let boot_id = format!(
            "boot-{}-{}",
            std::process::id(),
            Utc::now().timestamp_millis()
        );
        Self {
            db,
            boot_id,
            config,
            handlers: Arc::new(RwLock::new(HashMap::new())),
            module_semaphores: Arc::new(RwLock::new(HashMap::new())),
            module_cancels: Arc::new(RwLock::new(HashMap::new())),
            global_sem: Arc::new(Semaphore::new(global_cap)),
            heavy_subprocess_sem: Arc::new(Semaphore::new(heavy_cap)),
            admission,
            memory_monitor: MemoryPressureMonitor::new(budget),
            notify: Arc::new(Notify::new()),
            plex_deferral_fn: None,
            events: None,
            registry: None,
            test_rss_override_bytes: Arc::new(AtomicI64::new(-1)),
            intake_stopped: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    pub fn with_boot_id(mut self, boot_id: impl Into<String>) -> Self {
        self.boot_id = boot_id.into();
        self
    }

    pub fn with_events(mut self, events: EventBus) -> Self {
        self.events = Some(events);
        self
    }

    pub fn with_registry(mut self, registry: ModuleRegistry) -> Self {
        self.registry = Some(registry);
        self
    }

    pub fn with_plex_deferral(mut self, check: Arc<dyn Fn() -> bool + Send + Sync>) -> Self {
        self.plex_deferral_fn = Some(check);
        self
    }

    /// Expose a test/diagnostic override for simulated RSS bytes (negative clears override).
    pub fn set_simulated_rss_bytes(&self, rss_bytes: Option<u64>) {
        let val = rss_bytes.and_then(|v| i64::try_from(v).ok()).unwrap_or(-1);
        self.test_rss_override_bytes.store(val, Ordering::Relaxed);
    }

    pub fn boot_id(&self) -> &str {
        &self.boot_id
    }

    pub fn heavy_subprocess_semaphore(&self) -> Arc<Semaphore> {
        Arc::clone(&self.heavy_subprocess_sem)
    }

    pub fn admission(&self) -> &SharedAdmissionController {
        &self.admission
    }

    pub fn wakeup_handle(&self) -> Arc<Notify> {
        Arc::clone(&self.notify)
    }

    pub fn memory_budget(&self) -> &ContainerMemoryBudget {
        self.memory_monitor.budget()
    }

    pub fn memory_pressure_level(&self) -> MemoryPressureLevel {
        let override_val = self.test_rss_override_bytes.load(Ordering::Relaxed);
        if override_val >= 0 {
            return self.memory_monitor.evaluate_rss(Some(override_val as u64));
        }
        self.memory_monitor.pressure_level()
    }

    pub fn register_handler(&self, handler: Arc<dyn PostProcessJobHandler>) {
        let mod_id = handler.module_id().to_string();
        let conc = handler.max_concurrency().clamp(1, 6);
        if let Ok(mut guard) = self.handlers.write() {
            guard.insert(mod_id.clone(), handler);
        }
        if let Ok(mut guard) = self.module_semaphores.write() {
            guard.insert(mod_id, Arc::new(Semaphore::new(conc)));
        }
        self.notify.notify_one();
    }

    pub fn notify_wakeup(&self) {
        self.notify.notify_one();
    }

    /// Stop claiming new jobs and enter the graceful in-flight drain loop immediately
    /// (called at the start of `MonarrRuntime::shutdown` Phase 1 so active postprocess
    /// jobs drain concurrently with module shutdown rather than truncating to Phase 2's tail).
    pub fn stop_intake(&self) {
        self.intake_stopped.store(true, Ordering::Release);
        self.notify.notify_waiters();
    }

    pub fn is_intake_stopped(&self) -> bool {
        self.intake_stopped.load(Ordering::Acquire)
    }

    pub async fn enqueue(&self, spec: &EnqueuePostprocessJob) -> Result<PostProcessJobRecord> {
        let row = enqueue_or_requeue_postprocess_job(&self.db, spec).await?;
        if !row.dry_run && row.status == PostProcessJobStatus::Queued {
            self.notify.notify_one();
        }
        Ok(row)
    }

    pub async fn recover_on_startup(&self) -> Result<usize> {
        recover_stale_postprocess_leases(&self.db, &self.boot_id, Utc::now(), true).await
    }

    pub async fn reap_expired_leases(&self) -> Result<usize> {
        recover_stale_postprocess_leases(&self.db, &self.boot_id, Utc::now(), false).await
    }

    fn is_plex_deferred(&self) -> bool {
        self.plex_deferral_fn.as_ref().is_some_and(|f| f())
    }

    fn is_module_enabled(&self, mod_id: &str) -> bool {
        is_module_enabled_in_registry(self.registry.as_ref(), mod_id)
    }

    fn has_any_enabled_handlers(&self) -> bool {
        let handlers_guard = match self.handlers.read() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        handlers_guard
            .iter()
            .any(|(mod_id, handler)| self.is_module_enabled(mod_id) && handler.is_enabled())
    }

    fn token_for_module(&self, root_cancel: &CancellationToken, mod_id: &str) -> CancellationToken {
        let Some(id) = ModuleId::parse(mod_id) else {
            return root_cancel.child_token();
        };
        let mut guard = self
            .module_cancels
            .write()
            .unwrap_or_else(|e| e.into_inner());
        let entry = guard.entry(id).or_insert_with(|| root_cancel.child_token());
        if entry.is_cancelled() && !root_cancel.is_cancelled() && self.is_module_enabled(mod_id) {
            *entry = root_cancel.child_token();
        }
        entry.child_token()
    }

    fn reconcile_module_cancels_from_registry(&self) {
        if self.registry.is_none() {
            return;
        }
        let handlers_guard = match self.handlers.read() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        let mut cancel_guard = self
            .module_cancels
            .write()
            .unwrap_or_else(|e| e.into_inner());
        for mod_id in handlers_guard.keys() {
            if self.is_module_enabled(mod_id) {
                if let Some(id) = ModuleId::parse(mod_id) {
                    cancel_guard.remove(&id);
                }
            }
        }
    }

    fn handle_bus_event(
        &self,
        ev: std::result::Result<MonarrEvent, tokio::sync::broadcast::error::RecvError>,
    ) -> BusEventAction {
        match ev {
            Ok(MonarrEvent::ModuleStateChanged { module, state, .. }) => {
                match state {
                    ModuleState::Disabled | ModuleState::Stopping => {
                        let mut guard = self
                            .module_cancels
                            .write()
                            .unwrap_or_else(|e| e.into_inner());
                        if let Some(tok) = guard.remove(&module) {
                            tok.cancel();
                        }
                    }
                    ModuleState::Running => {
                        let mut guard = self
                            .module_cancels
                            .write()
                            .unwrap_or_else(|e| e.into_inner());
                        guard.remove(&module);
                        drop(guard);
                        self.notify.notify_one();
                        return BusEventAction::Wake;
                    }
                    _ => {}
                }
                BusEventAction::Continue
            }
            Ok(MonarrEvent::FileImported { .. }) => {
                self.notify.notify_one();
                BusEventAction::Wake
            }
            Ok(_) => BusEventAction::Continue,
            Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                debug!(
                    skipped,
                    boot_id = %self.boot_id,
                    "event bus lagged; resyncing module state and DB queue"
                );
                self.reconcile_module_cancels_from_registry();
                self.notify.notify_one();
                BusEventAction::Wake
            }
            Err(tokio::sync::broadcast::error::RecvError::Closed) => BusEventAction::Closed,
        }
    }

    fn collect_eligible_modules(&self, allow_plex_deferred: bool) -> Vec<String> {
        let handlers_guard = match self.handlers.read() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        let sems_guard = match self.module_semaphores.read() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        let plex_busy = self.is_plex_deferred();
        let mut eligible = Vec::new();
        for (mod_id, handler) in handlers_guard.iter() {
            if !self.is_module_enabled(mod_id) || !handler.is_enabled() {
                continue;
            }
            let has_permits = sems_guard
                .get(mod_id)
                .is_some_and(|s| s.available_permits() > 0);
            if !has_permits {
                continue;
            }
            if !allow_plex_deferred && plex_busy && handler.defer_during_plex_streams() {
                continue;
            }
            eligible.push(mod_id.clone());
        }
        eligible
    }

    fn handler_for(&self, module_id: &str) -> Option<Arc<dyn PostProcessJobHandler>> {
        self.handlers
            .read()
            .ok()
            .and_then(|g| g.get(module_id).cloned())
    }

    fn module_semaphore_for(&self, module_id: &str) -> Option<Arc<Semaphore>> {
        self.module_semaphores
            .read()
            .ok()
            .and_then(|g| g.get(module_id).cloned())
    }

    /// Claim and execute a single due job inline (useful for deterministic tests or single-step drains).
    pub async fn process_once(&self, root_cancel: &CancellationToken) -> Result<bool> {
        let Some((job, handler, _global_permit, _mod_permit)) = self.try_claim_next().await? else {
            return Ok(false);
        };
        self.execute_claimed_job(job, handler, root_cancel.clone())
            .await;
        Ok(true)
    }

    async fn try_claim_next(
        &self,
    ) -> Result<
        Option<(
            PostProcessJobRecord,
            Arc<dyn PostProcessJobHandler>,
            OwnedSemaphorePermit,
            OwnedSemaphorePermit,
        )>,
    > {
        let pressure = self.memory_pressure_level();
        if pressure == MemoryPressureLevel::Hard {
            warn!("postprocess worker pausing job claims under hard memory pressure");
            return Ok(None);
        }
        if pressure == MemoryPressureLevel::Soft {
            let max_global = self.config.max_concurrent_jobs.clamp(1, 6);
            let active = max_global.saturating_sub(self.global_sem.available_permits());
            if active >= 1 {
                debug!("postprocess worker throttling concurrency to 1 under soft memory pressure");
                return Ok(None);
            }
        }

        let Ok(global_permit) = Arc::clone(&self.global_sem).try_acquire_owned() else {
            return Ok(None);
        };

        let eligible_mods = self.collect_eligible_modules(true);
        if eligible_mods.is_empty() {
            return Ok(None);
        }
        let plex_busy = self.is_plex_deferred();
        let plex_deferred_mods: Vec<String> = if plex_busy {
            eligible_mods
                .iter()
                .filter(|m| {
                    self.handler_for(m)
                        .is_some_and(|h| h.defer_during_plex_streams())
                })
                .cloned()
                .collect()
        } else {
            Vec::new()
        };
        let refs: Vec<&str> = eligible_mods.iter().map(String::as_str).collect();
        let deferred_refs: Vec<&str> = plex_deferred_mods.iter().map(String::as_str).collect();
        let ttl_secs = eligible_mods
            .iter()
            .filter_map(|m| self.handler_for(m))
            .map(|h| i64::try_from(h.lease_ttl().as_secs()).unwrap_or(90))
            .min()
            .unwrap_or(90);

        let Some(job) = claim_next_postprocess_job_with_plex_filter(
            &self.db,
            &refs,
            &deferred_refs,
            &self.boot_id,
            ttl_secs,
            Utc::now(),
        )
        .await?
        else {
            return Ok(None);
        };
        let Some(owner) = job.lease_owner.clone() else {
            return Err(MonarrError::Internal(format!(
                "claimed postprocess job '{}' has no lease owner",
                job.id
            )));
        };

        let Some(handler) = self.handler_for(&job.module_id) else {
            let _ = complete_postprocess_job(
                &self.db,
                &job.id,
                Some(&owner),
                PostprocessCompletion::DeadLetter {
                    error: format!("no handler registered for module '{}'", job.module_id),
                },
            )
            .await;
            return Ok(None);
        };

        let Some(mod_sem) = self.module_semaphore_for(&job.module_id) else {
            let _ = complete_postprocess_job(
                &self.db,
                &job.id,
                Some(&owner),
                PostprocessCompletion::DeferWait {
                    error: "module semaphore missing during claim".to_string(),
                    next_run_at: Utc::now() + ChronoDuration::seconds(5),
                },
            )
            .await;
            return Ok(None);
        };
        let Ok(mod_permit) = mod_sem.try_acquire_owned() else {
            // Rare race: requeue immediately without burning an attempt.
            let _ = complete_postprocess_job(
                &self.db,
                &job.id,
                Some(&owner),
                PostprocessCompletion::DeferWait {
                    error: "module semaphore contended during claim".to_string(),
                    next_run_at: Utc::now(),
                },
            )
            .await;
            return Ok(None);
        };

        // Ensure handler actually supports the claimed job kind (or accept if handler claims all).
        let supports_kind = handler.job_kinds().is_empty()
            || handler
                .job_kinds()
                .iter()
                .any(|k| *k == job.job_kind || parse_job_kind(k) == job.parsed_kind());
        if !supports_kind {
            let _ = complete_postprocess_job(
                &self.db,
                &job.id,
                Some(&owner),
                PostprocessCompletion::DeadLetter {
                    error: format!(
                        "module '{}' handler does not support job_kind '{}'",
                        job.module_id, job.job_kind
                    ),
                },
            )
            .await;
            return Ok(None);
        }

        // Renew lease with the exact handler TTL if different from min.
        let exact_ttl = i64::try_from(handler.lease_ttl().as_secs()).unwrap_or(90);
        if exact_ttl != ttl_secs {
            let _ = renew_postprocess_lease(
                &self.db,
                &job.id,
                &owner,
                Utc::now() + ChronoDuration::seconds(exact_ttl),
            )
            .await;
        }

        Ok(Some((job, handler, global_permit, mod_permit)))
    }

    async fn requeue_without_burning_attempt(&self, job_id: &str, lease_owner: &str) {
        let id = job_id.to_string();
        let boot = lease_owner.to_string();
        let now_s = fmt_utc(Utc::now());
        if let Err(e) = self
            .db
            .with_conn(move |conn| {
                conn.execute(
                    "UPDATE postprocess_jobs
                     SET status = 'queued',
                         attempts = MAX(0, attempts - 1),
                         next_run_at = ?3,
                         lease_owner = NULL,
                         lease_expires_at = NULL,
                         updated_at = ?3
                     WHERE id = ?1 AND lease_owner = ?2 AND status = 'running'",
                    params![id, boot, now_s],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await
        {
            warn!(job_id = %job_id, error = %e, "failed to requeue postprocess job after module disable");
        }
    }

    async fn media_revision_available(&self, job: &PostProcessJobRecord, search: bool) -> bool {
        let Some(id) = job.media_file_id.as_deref() else {
            return true;
        };
        let file = if search {
            let Ok(Some((file, sha))) = self.db.subtitle_search_candidate(id).await else {
                return false;
            };
            if let Some(pin) = job.detail_json.get("media_fingerprint") {
                if pin["sha256"] != sha
                    || pin["dev"] != file.dev
                    || pin["ino"] != file.ino
                    || pin["size_bytes"] != file.size_bytes
                {
                    return false;
                }
            }
            file
        } else {
            let Ok(Some(file)) = self.db.verified_media_file(id).await else {
                return false;
            };
            file
        };
        job.catalog_item_id
            .as_ref()
            .is_none_or(|owner| owner == &file.catalog_item_id)
    }

    async fn verify_expected_input_digest_still_matches(
        &self,
        media_file_id: &str,
        expected_raw: &str,
    ) -> bool {
        let Some(expected_hex) = recipe::normalize_sha256_digest(expected_raw) else {
            return false;
        };
        matches!(self.db.verified_media_file_revision(media_file_id).await,
            Ok(Some((_, revision))) if revision.sha256() == expected_hex)
    }

    async fn execute_claimed_job(
        &self,
        job: PostProcessJobRecord,
        handler: Arc<dyn PostProcessJobHandler>,
        root_cancel: CancellationToken,
    ) {
        let Some(owner) = job.lease_owner.clone() else {
            warn!(job_id = %job.id, "refusing to execute postprocess job without a claim owner");
            return;
        };
        let job_cancel = self.token_for_module(&root_cancel, &job.module_id);
        let mut ctx = JobContext {
            db: self.db.clone(),
            boot_id: self.boot_id.clone(),
            lease_owner: owner.clone(),
            job_id: job.id.clone(),
            cancel: job_cancel.clone(),
            admission: self.admission.clone(),
            budget: self.memory_monitor.budget().clone(),
            module_id: job.module_id.clone(),
            registry: self.registry.clone(),
            heavy_subprocess_sem: Arc::clone(&self.heavy_subprocess_sem),
            last_progress_ms: Arc::new(AtomicU64::new(0)),
            publish_check: None,
            media_file_id: job.media_file_id.clone(),
            expected_input_digest: recipe::extract_expected_input_digest(&job.detail_json),
            expected_provenance: job.detail_json.get(recipe::PROVENANCE_KEY).cloned(),
            installed_in_claim: Arc::new(AtomicBool::new(false)),
        };

        let lease_ttl = handler.lease_ttl();
        let hb_interval = (lease_ttl / 3).max(Duration::from_secs(1));
        let hb_db = self.db.clone();
        let hb_job_id = job.id.clone();
        let hb_owner = owner.clone();
        let hb_cancel = job_cancel.clone();
        let hb_handle = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(hb_interval);
            ticker.tick().await;
            loop {
                tokio::select! {
                    _ = hb_cancel.cancelled() => break,
                    _ = ticker.tick() => {
                        let exp = Utc::now() + ChronoDuration::from_std(lease_ttl).unwrap_or_else(|_| ChronoDuration::seconds(90));
                        if let Ok(false) = renew_postprocess_lease(&hb_db, &hb_job_id, &hb_owner, exp).await {
                            // The claim was revoked or superseded. Signal the handler to stop.
                            hb_cancel.cancel();
                            break;
                        }
                    }
                }
            }
        });

        if let Some((retry_after, reason)) = handler.cooldown_before_verification(&job).await {
            if !job_cancel.is_cancelled()
                && self.is_module_enabled(&job.module_id)
                && handler.is_enabled()
                && ctx.is_claim_active().await
            {
                job_cancel.cancel();
                let _ = hb_handle.await;
                self.finalize_job_outcome(
                    job,
                    JobOutcome::Defer {
                        reason: reason.into(),
                        retry_after,
                    },
                )
                .await;
                return;
            }
        }

        let search = handler.is_subtitle_search(&job);
        if !self.media_revision_available(&job, search).await {
            job_cancel.cancel();
            let _ = hb_handle.await;
            self.finalize_job_outcome(
                job,
                JobOutcome::Blocked {
                    reason: "media file revision unavailable before processing".into(),
                },
            )
            .await;
            return;
        }
        let capability_mismatch = match (job.stage_provenance(), handler.capabilities()) {
            (Ok(Some(prov)), caps) => prov
                .worker_capability
                .as_deref()
                .map(str::trim)
                .filter(|c| !c.is_empty())
                .filter(|req| !caps.iter().any(|cap| cap.eq_ignore_ascii_case(req)))
                .map(|req| format!("missing required worker capability '{req}'")),
            (Err(e), _) => Some(e.to_string()),
            _ => None,
        };
        if let Some(reason) = capability_mismatch {
            job_cancel.cancel();
            let _ = hb_handle.await;
            self.finalize_job_outcome(job, JobOutcome::Blocked { reason })
                .await;
            return;
        }
        let timeout_dur = handler.timeout_for(&job);
        let aborted_by_disable = if !self.is_module_enabled(&job.module_id) || !handler.is_enabled()
        {
            true
        } else if !ctx.is_claim_active().await {
            job_cancel.cancel();
            let _ = hb_handle.await;
            self.finalize_job_outcome(
                job,
                JobOutcome::Retry {
                    reason: "postprocess claim no longer active before handler execution".into(),
                    retry_after: Some(Duration::from_secs(5)),
                },
            )
            .await;
            return;
        } else {
            let preflight_res = recipe::preflight(&ctx, &job).await;
            if !root_cancel.is_cancelled()
                && (!self.is_module_enabled(&job.module_id) || !handler.is_enabled())
            {
                true
            } else {
                match preflight_res {
                    Ok(PreflightOutcome::Proceed {
                        verified_source_sha256,
                    }) => {
                        ctx.installed_in_claim.store(false, Ordering::Release);
                        if let Some(sha) = verified_source_sha256 {
                            ctx.expected_input_digest = Some(sha);
                        }
                        if !ctx.is_claim_active().await {
                            job_cancel.cancel();
                            let _ = hb_handle.await;
                            self.finalize_job_outcome(
                                    job,
                                    JobOutcome::Retry {
                                        reason:
                                            "postprocess claim no longer active before handler execution"
                                                .into(),
                                        retry_after: Some(Duration::from_secs(5)),
                                    },
                                )
                                .await;
                            return;
                        }
                        let disable_watch = async {
                            let mut interval = tokio::time::interval(Duration::from_millis(50));
                            interval
                                .set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                            interval.tick().await;
                            loop {
                                tokio::select! {
                                    _ = job_cancel.cancelled() => {
                                        if !root_cancel.is_cancelled()
                                            && (!self.is_module_enabled(&job.module_id)
                                                || !handler.is_enabled())
                                        {
                                            return;
                                        }
                                        std::future::pending::<()>().await;
                                    }
                                    _ = interval.tick() => {
                                        if root_cancel.is_cancelled() {
                                            std::future::pending::<()>().await;
                                        }
                                        if !self.is_module_enabled(&job.module_id)
                                            || !handler.is_enabled()
                                        {
                                            job_cancel.cancel();
                                            return;
                                        }
                                    }
                                }
                            }
                        };
                        let exec_res = tokio::select! {
                            biased;
                            _ = disable_watch => None,
                            res = tokio::time::timeout(timeout_dur, handler.execute(&ctx, &job)) => Some(res),
                        };
                        match exec_res {
                            None => true,
                            Some(Ok(ref outcome))
                                if root_cancel.is_cancelled()
                                    && !matches!(outcome, JobOutcome::Succeeded { .. }) =>
                            {
                                true
                            }
                            Some(Ok(_))
                                if !root_cancel.is_cancelled()
                                    && (!self.is_module_enabled(&job.module_id)
                                        || !handler.is_enabled()) =>
                            {
                                true
                            }
                            Some(Ok(mut outcome)) => {
                                if let JobOutcome::Succeeded { ref result_json } = outcome {
                                    if let Some(manifest_val) =
                                        result_json.get(recipe::RESULT_OUTPUT_MANIFEST_KEY)
                                    {
                                        if let Err(e) =
                                            recipe::validate_output_manifest_value(manifest_val)
                                        {
                                            outcome = JobOutcome::Blocked {
                                                reason: e.to_string(),
                                            };
                                        }
                                    }
                                }
                                // Retries and empty searches must not hash the movie on exit.
                                let discovery_only =
                                    search && !ctx.installed_in_claim.load(Ordering::Acquire);
                                let outcome = if !self
                                    .media_revision_available(&job, discovery_only)
                                    .await
                                {
                                    JobOutcome::Blocked {
                                        reason: "media file revision changed during processing"
                                            .into(),
                                    }
                                } else if matches!(outcome, JobOutcome::Succeeded { .. })
                                    && !ctx.installed_in_claim.load(Ordering::Acquire)
                                {
                                    if let (Some(mf_id), Some(exp_raw)) = (
                                        job.media_file_id
                                            .as_deref()
                                            .map(str::trim)
                                            .filter(|s| !s.is_empty()),
                                        ctx.expected_input_digest.as_deref(),
                                    ) {
                                        if self
                                            .verify_expected_input_digest_still_matches(
                                                mf_id, exp_raw,
                                            )
                                            .await
                                        {
                                            outcome
                                        } else {
                                            JobOutcome::Blocked {
                                                    reason: "input_manifest_digest / source_sha256 changed during processing"
                                                        .into(),
                                                }
                                        }
                                    } else {
                                        outcome
                                    }
                                } else {
                                    outcome
                                };
                                if (root_cancel.is_cancelled()
                                    && !matches!(outcome, JobOutcome::Succeeded { .. }))
                                    || (!root_cancel.is_cancelled()
                                        && (!self.is_module_enabled(&job.module_id)
                                            || !handler.is_enabled()))
                                {
                                    true
                                } else {
                                    job_cancel.cancel();
                                    let _ = hb_handle.await;
                                    self.finalize_job_outcome(job, outcome).await;
                                    return;
                                }
                            }
                            Some(Err(_)) => {
                                if root_cancel.is_cancelled() {
                                    true
                                } else {
                                    job_cancel.cancel();
                                    let _ = hb_handle.await;
                                    self.finalize_job_outcome(
                                        job,
                                        JobOutcome::Retry {
                                            reason: format!(
                                                "job timed out after {}s",
                                                timeout_dur.as_secs()
                                            ),
                                            retry_after: None,
                                        },
                                    )
                                    .await;
                                    return;
                                }
                            }
                        }
                    }
                    Ok(PreflightOutcome::Defer {
                        reason,
                        retry_after,
                    }) => {
                        job_cancel.cancel();
                        let _ = hb_handle.await;
                        self.finalize_job_outcome(
                            job,
                            JobOutcome::Defer {
                                reason,
                                retry_after,
                            },
                        )
                        .await;
                        return;
                    }
                    Ok(PreflightOutcome::Block { reason }) => {
                        job_cancel.cancel();
                        let _ = hb_handle.await;
                        self.finalize_job_outcome(job, JobOutcome::Blocked { reason })
                            .await;
                        return;
                    }
                    Err(_) => {
                        warn!(job_id = %job.id, "recipe preflight failed");
                        job_cancel.cancel();
                        let _ = hb_handle.await;
                        self.finalize_job_outcome(
                            job,
                            JobOutcome::Blocked {
                                reason: "recipe preflight failed".into(),
                            },
                        )
                        .await;
                        return;
                    }
                }
            }
        };

        job_cancel.cancel();
        let _ = hb_handle.await;
        if aborted_by_disable {
            debug!(
                job_id = %job.id,
                module_id = %job.module_id,
                "module disabled while postprocess job was running; returning job to queued without burning attempts"
            );
            self.requeue_without_burning_attempt(&job.id, &owner).await;
        }
    }

    async fn finalize_job_outcome(&self, job: PostProcessJobRecord, outcome: JobOutcome) {
        let (completion, summary_msg) = match outcome {
            JobOutcome::Succeeded { result_json } => {
                let s = format!("postprocess '{}' succeeded", job.job_kind);
                (PostprocessCompletion::Succeeded { result_json }, s)
            }
            JobOutcome::Retry {
                reason,
                retry_after,
            } => {
                if job.attempts >= job.max_attempts {
                    let msg = format!("exhausted {} attempts: {reason}", job.max_attempts);
                    (
                        PostprocessCompletion::DeadLetter { error: msg.clone() },
                        msg,
                    )
                } else {
                    let delay =
                        retry_after.unwrap_or_else(|| compute_retry_backoff(job.attempts, &job.id));
                    let next_run_at = Utc::now()
                        + ChronoDuration::from_std(delay)
                            .unwrap_or_else(|_| ChronoDuration::seconds(30));
                    (
                        PostprocessCompletion::RetryWait {
                            error: reason.clone(),
                            next_run_at,
                        },
                        format!("retry scheduled: {reason}"),
                    )
                }
            }
            JobOutcome::Defer {
                reason,
                retry_after,
            } => {
                let next_run_at = Utc::now()
                    + ChronoDuration::from_std(retry_after)
                        .unwrap_or_else(|_| ChronoDuration::seconds(60));
                (
                    PostprocessCompletion::DeferWait {
                        error: reason.clone(),
                        next_run_at,
                    },
                    format!("deferred: {reason}"),
                )
            }
            JobOutcome::PermanentFail { reason } => (
                PostprocessCompletion::DeadLetter {
                    error: reason.clone(),
                },
                format!("permanent failure: {reason}"),
            ),
            JobOutcome::Blocked { reason } => (
                PostprocessCompletion::Blocked {
                    reason: reason.clone(),
                },
                format!("blocked: {reason}"),
            ),
        };

        let is_terminal = matches!(
            completion,
            PostprocessCompletion::Succeeded { .. }
                | PostprocessCompletion::DeadLetter { .. }
                | PostprocessCompletion::Blocked { .. }
        );
        let Some(owner) = job.lease_owner.as_deref() else {
            warn!(job_id = %job.id, "refusing unfenced postprocess completion without a claim owner");
            return;
        };
        match complete_postprocess_job(&self.db, &job.id, Some(owner), completion).await {
            Ok(true) => {}
            // Discovery can revoke a running job while its handler is active, and a manual
            // retry or reclaim can hand it to a newer claim of the same boot.
            // A stale completion must not publish a success event.
            Ok(false) => return,
            Err(e) => {
                warn!(job_id = %job.id, error = %e, "failed to persist postprocess job completion");
                return;
            }
        }

        if is_terminal && !job.dry_run {
            if let Some(ref bus) = self.events {
                let mod_enum = ModuleId::parse(&job.module_id).unwrap_or(ModuleId::MediaSubtitles);
                bus.publish(MonarrEvent::PostProcessCompleted {
                    module: mod_enum,
                    catalog_item_id: job.catalog_item_id.clone().unwrap_or_default(),
                    media_file_id: job.media_file_id.clone().unwrap_or_default(),
                    dry_run: job.dry_run,
                    summary: summary_msg,
                    at: Utc::now(),
                });
            }
        }
    }

    /// Run the background wakeup-driven poll loop + periodic stale-lease reaper until `cancel`.
    pub async fn run(&self, cancel: CancellationToken) -> Result<()> {
        match self.recover_on_startup().await {
            Ok(n) if n > 0 => info!(
                recovered = n,
                "recovered stale postprocess leases at startup"
            ),
            Ok(_) => {}
            Err(e) => warn!(error = %e, "startup postprocess lease recovery failed"),
        }

        let poll_dur = Duration::from_secs(self.config.poll_interval_secs.clamp(1, 60));
        let mut poll_tick = tokio::time::interval(poll_dur);
        let mut reaper_tick = tokio::time::interval(Duration::from_secs(REAPER_INTERVAL_SECS));
        let mut ev_rx = self.events.as_ref().map(EventBus::subscribe);
        let mut tasks = JoinSet::new();

        loop {
            // Reap finished task handles without blocking.
            while let Some(res) = tasks.try_join_next() {
                if let Err(e) = res {
                    warn!(error = %e, "postprocess worker task panicked");
                }
            }

            if self.is_intake_stopped() || cancel.is_cancelled() {
                break;
            }

            // Park with zero SQLite polls when no registered handler's module is enabled.
            if !self.has_any_enabled_handlers() {
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    _ = self.notify.notified() => {},
                    ev = async {
                        match ev_rx.as_mut() {
                            Some(rx) => rx.recv().await,
                            None => std::future::pending().await,
                        }
                    } => {
                        if matches!(self.handle_bus_event(ev), BusEventAction::Closed) {
                            ev_rx = None;
                        }
                    }
                }
                continue;
            }

            // Fill available concurrency slots while work exists.
            loop {
                match self.try_claim_next().await {
                    Ok(Some((job, handler, global_permit, mod_permit))) => {
                        let worker = self.clone();
                        let child_cancel = cancel.clone();
                        tasks.spawn(async move {
                            let _g = global_permit;
                            let _m = mod_permit;
                            worker.execute_claimed_job(job, handler, child_cancel).await;
                        });
                    }
                    Ok(None) => break,
                    Err(e) => {
                        warn!(error = %e, "failed to claim postprocess job");
                        break;
                    }
                }
            }

            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = self.notify.notified() => {},
                ev = async {
                    match ev_rx.as_mut() {
                        Some(rx) => rx.recv().await,
                        None => std::future::pending().await,
                    }
                } => {
                    match self.handle_bus_event(ev) {
                        BusEventAction::Closed => ev_rx = None,
                        BusEventAction::Wake | BusEventAction::Continue => {}
                    }
                }
                _ = poll_tick.tick() => {},
                _ = reaper_tick.tick() => {
                    if let Err(e) = self.reap_expired_leases().await {
                        warn!(error = %e, "periodic postprocess lease reaper failed");
                    }
                }
            }
        }

        // Graceful shutdown drain up to 10s.
        let _ = tokio::time::timeout(Duration::from_secs(SHUTDOWN_DRAIN_SECS), async {
            while let Some(res) = tasks.join_next().await {
                if let Err(e) = res {
                    warn!(error = %e, "postprocess worker task join error on shutdown");
                }
            }
        })
        .await;
        tasks.abort_all();
        debug!(boot_id = %self.boot_id, "postprocess worker pool stopped");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    struct EchoHandler {
        calls: Arc<AtomicUsize>,
        delay: Duration,
        fail_times: usize,
    }

    #[async_trait]
    impl PostProcessJobHandler for EchoHandler {
        fn module_id(&self) -> &'static str {
            "subtitles"
        }

        fn job_kinds(&self) -> &'static [&'static str] {
            &["subtitle_fetch", "subtitle_sync", "library_scan"]
        }

        fn max_concurrency(&self) -> usize {
            2
        }

        fn lease_ttl(&self) -> Duration {
            Duration::from_secs(30)
        }

        async fn execute(&self, ctx: &JobContext, job: &PostProcessJobRecord) -> JobOutcome {
            let n = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
            let _ = ctx
                .update_progress(json!({ "step": "running", "attempt": n }))
                .await;
            if !self.delay.is_zero() {
                tokio::time::sleep(self.delay).await;
            }
            if n <= self.fail_times {
                JobOutcome::Retry {
                    reason: format!("transient failure #{n}"),
                    retry_after: Some(Duration::from_millis(1)),
                }
            } else {
                JobOutcome::Succeeded {
                    result_json: json!({ "ok": true, "kind": job.job_kind }),
                }
            }
        }
    }

    #[tokio::test]
    async fn worker_claims_by_priority_coalesces_and_skips_dry_run() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("worker.db")).unwrap();
        let worker = PostProcessWorker::new(
            db.clone(),
            PostProcessWorkerConfig::default(),
            SharedAdmissionController::detect(),
            ContainerMemoryBudget::from_cgroup_limit(None),
        );
        let calls = Arc::new(AtomicUsize::new(0));
        worker.register_handler(Arc::new(EchoHandler {
            calls: Arc::clone(&calls),
            delay: Duration::ZERO,
            fail_times: 0,
        }));

        // Dry-run job must never be claimed.
        let dry = EnqueuePostprocessJob::new(
            "job-dry",
            "subtitles",
            PostProcessJobKind::SubtitleFetch,
            true,
        );
        worker.enqueue(&dry).await.unwrap();

        let mut low = EnqueuePostprocessJob::new(
            "job-low",
            "subtitles",
            PostProcessJobKind::SubtitleFetch,
            false,
        );
        low.priority = 10;
        worker.enqueue(&low).await.unwrap();

        let mut high = EnqueuePostprocessJob::new(
            "job-high",
            "subtitles",
            PostProcessJobKind::SubtitleSync,
            false,
        );
        high.priority = 90;
        // Nullable catalog_item_id allowed in 0021.
        high.catalog_item_id = None;
        worker.enqueue(&high).await.unwrap();

        // Coalescing: re-enqueueing an already-queued job keeps existing state intact.
        let mut high_dup = high.clone();
        high_dup.priority = 1;
        let coalesced = worker.enqueue(&high_dup).await.unwrap();
        assert_eq!(coalesced.priority, 90);

        // The whole backlog belongs to a module with no eligible slot.
        assert!(claim_next_postprocess_job(
            &db,
            &["integrity", "archive"],
            "other",
            30,
            Utc::now()
        )
        .await
        .unwrap()
        .is_none());

        let cancel = CancellationToken::new();
        assert!(worker.process_once(&cancel).await.unwrap());
        let j_high = get_postprocess_job(&db, "job-high").await.unwrap().unwrap();
        assert_eq!(j_high.status, PostProcessJobStatus::Succeeded);
        assert_eq!(j_high.catalog_item_id, None);

        assert!(worker.process_once(&cancel).await.unwrap());
        let j_low = get_postprocess_job(&db, "job-low").await.unwrap().unwrap();
        assert_eq!(j_low.status, PostProcessJobStatus::Succeeded);

        // Dry-run remains untouched.
        assert!(!worker.process_once(&cancel).await.unwrap());
        let j_dry = get_postprocess_job(&db, "job-dry").await.unwrap().unwrap();
        assert_eq!(j_dry.status, PostProcessJobStatus::Planned);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn worker_rejects_revision_changed_during_handler_and_revokes_lease() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Database::open_in_memory()?;
        let path = dir.path().join("movie.mkv");
        std::fs::write(&path, b"original")?;
        let now = Utc::now();
        let item = monarr_core::CatalogItem {
            id: "movie".into(),
            kind: monarr_core::MediaKind::Movie,
            title: "Movie".into(),
            year: None,
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: dir.path().to_owned(),
            status: "available".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        let file = monarr_db::MediaFileEntry::discovered(
            "movie",
            path.clone(),
            &std::fs::metadata(&path)?,
        );
        db.register_discovered_media(&[item], vec![file.clone()])
            .await?;
        let events = EventBus::default();
        let worker = PostProcessWorker::new(
            db.clone(),
            PostProcessWorkerConfig::default(),
            SharedAdmissionController::detect(),
            ContainerMemoryBudget::from_cgroup_limit(None),
        )
        .with_events(events.clone());
        struct Rewrite(std::path::PathBuf);
        #[async_trait]
        impl PostProcessJobHandler for Rewrite {
            fn module_id(&self) -> &'static str {
                "subtitles"
            }
            fn job_kinds(&self) -> &'static [&'static str] {
                &["subtitle_fetch"]
            }
            async fn execute(&self, _: &JobContext, _: &PostProcessJobRecord) -> JobOutcome {
                let modified = std::fs::metadata(&self.0).unwrap().modified().unwrap();
                std::fs::write(&self.0, b"replaced").unwrap();
                std::fs::File::options()
                    .write(true)
                    .open(&self.0)
                    .unwrap()
                    .set_modified(modified)
                    .unwrap();
                JobOutcome::Succeeded {
                    result_json: json!({"bad":true}),
                }
            }
        }
        worker.register_handler(Arc::new(Rewrite(path.clone())));
        let mut spec = EnqueuePostprocessJob::new(
            "revision",
            "subtitles",
            PostProcessJobKind::SubtitleFetch,
            false,
        );
        spec.catalog_item_id = Some("movie".into());
        spec.media_file_id = Some(file.id);
        worker.enqueue(&spec).await?;
        assert!(worker.process_once(&CancellationToken::new()).await?);
        let job = get_postprocess_job(&db, "revision").await?.unwrap();
        assert_eq!(job.status, PostProcessJobStatus::Blocked);
        assert!(job.lease_owner.is_none());
        assert!(db.catalog_item_has_identity_hold("movie").await?);
        assert!(
            !complete_postprocess_job(
                &db,
                "revision",
                Some(worker.boot_id()),
                PostprocessCompletion::Succeeded {
                    result_json: json!({})
                }
            )
            .await?
        );
        assert!(!events
            .recent(10)
            .iter()
            .any(|event| matches!(event, MonarrEvent::PostProcessCompleted { .. })));
        assert_eq!(std::fs::read(&path)?, b"replaced");
        Ok(())
    }

    #[tokio::test]
    async fn stale_same_boot_claim_is_fenced_after_manual_retry() -> Result<()> {
        struct GatedHandler {
            started: Arc<Notify>,
            release: Arc<Notify>,
        }
        #[async_trait]
        impl PostProcessJobHandler for GatedHandler {
            fn module_id(&self) -> &'static str {
                "subtitles"
            }
            fn job_kinds(&self) -> &'static [&'static str] {
                &["subtitle_fetch"]
            }
            async fn execute(&self, _: &JobContext, _: &PostProcessJobRecord) -> JobOutcome {
                self.started.notify_one();
                self.release.notified().await;
                JobOutcome::Succeeded {
                    result_json: json!({ "claim": "stale" }),
                }
            }
        }

        let db = Database::open_in_memory()?;
        let events = EventBus::default();
        let worker = PostProcessWorker::new(
            db.clone(),
            PostProcessWorkerConfig::default(),
            SharedAdmissionController::detect(),
            ContainerMemoryBudget::from_cgroup_limit(None),
        )
        .with_boot_id("boot-fence")
        .with_events(events.clone());
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        worker.register_handler(Arc::new(GatedHandler {
            started: Arc::clone(&started),
            release: Arc::clone(&release),
        }));
        worker
            .enqueue(&EnqueuePostprocessJob::new(
                "job-fence",
                "subtitles",
                PostProcessJobKind::SubtitleFetch,
                false,
            ))
            .await?;

        // Claim A parks inside its handler.
        let stale_run = {
            let w = worker.clone();
            tokio::spawn(async move { w.process_once(&CancellationToken::new()).await })
        };
        tokio::time::timeout(Duration::from_secs(2), started.notified())
            .await
            .expect("stale claim should start its handler");
        let stale = get_postprocess_job(&db, "job-fence").await?.unwrap();
        let stale_owner = stale
            .lease_owner
            .clone()
            .expect("running claim has an owner");

        // Same-boot manual retry, then competing claim B.
        retry_postprocess_job_manual(&db, "job-fence").await?;
        let current =
            claim_next_postprocess_job(&db, &["subtitles"], worker.boot_id(), 30, Utc::now())
                .await?
                .expect("retried job is claimable");
        let current_owner = current
            .lease_owner
            .clone()
            .expect("current claim has an owner");
        assert_ne!(stale_owner, current_owner);
        assert_eq!(
            stale.attempts, current.attempts,
            "attempts repeat after retry"
        );

        // Renewal, progress and failure from claim A are rejected.
        let lease = Utc::now() + ChronoDuration::seconds(60);
        assert!(!renew_postprocess_lease(&db, "job-fence", &stale_owner, lease).await?);
        assert!(renew_postprocess_lease(&db, "job-fence", &current_owner, lease).await?);
        update_postprocess_progress(&db, "job-fence", &stale_owner, &json!({ "claim": "stale" }))
            .await?;
        for failure in [
            PostprocessCompletion::RetryWait {
                error: "stale".into(),
                next_run_at: Utc::now(),
            },
            PostprocessCompletion::DeadLetter {
                error: "stale".into(),
            },
            PostprocessCompletion::Blocked {
                reason: "stale".into(),
            },
        ] {
            assert!(
                !complete_postprocess_job(&db, "job-fence", Some(&stale_owner), failure).await?
            );
        }

        // Startup orphan recovery keeps the live claim of the current boot.
        assert_eq!(
            recover_stale_postprocess_leases(&db, worker.boot_id(), Utc::now(), true).await?,
            0
        );

        // Releasing claim A installs nothing and emits no completion event.
        release.notify_one();
        assert!(stale_run.await.expect("stale run joins")?);
        let row = get_postprocess_job(&db, "job-fence").await?.unwrap();
        assert_eq!(row.status, PostProcessJobStatus::Running);
        assert_eq!(row.lease_owner.as_deref(), Some(current_owner.as_str()));
        assert_eq!(row.result_json, json!({}));
        assert!(!events
            .recent(10)
            .iter()
            .any(|event| matches!(event, MonarrEvent::PostProcessCompleted { .. })));

        // Claim B still completes.
        assert!(
            complete_postprocess_job(
                &db,
                "job-fence",
                Some(&current_owner),
                PostprocessCompletion::Succeeded {
                    result_json: json!({ "claim": "current" }),
                },
            )
            .await?
        );
        let done = get_postprocess_job(&db, "job-fence").await?.unwrap();
        assert_eq!(done.status, PostProcessJobStatus::Succeeded);
        assert_eq!(done.result_json, json!({ "claim": "current" }));

        // A later boot treats the leftover owner of this boot as foreign.
        worker
            .enqueue(&EnqueuePostprocessJob::new(
                "job-orphan",
                "subtitles",
                PostProcessJobKind::SubtitleFetch,
                false,
            ))
            .await?;
        let orphan =
            claim_next_postprocess_job(&db, &["subtitles"], worker.boot_id(), 30, Utc::now())
                .await?
                .expect("orphan job is claimable");
        assert_eq!(orphan.id, "job-orphan");
        assert_eq!(
            recover_stale_postprocess_leases(&db, "boot-fence-next", Utc::now(), true).await?,
            1
        );
        let recovered = get_postprocess_job(&db, "job-orphan").await?.unwrap();
        assert_eq!(recovered.status, PostProcessJobStatus::RetryWait);
        assert!(recovered.lease_owner.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn worker_recovers_stale_leases_retries_and_dead_letters() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("reaper.db")).unwrap();

        // Insert two expired running rows directly: one with attempts=1/3 -> retry_wait,
        // one with attempts=3/3 -> dead_letter.
        let old = fmt_utc(Utc::now() - ChronoDuration::minutes(10));
        db.with_conn({
            let old = old.clone();
            move |conn| {
                conn.execute(
                    "INSERT INTO postprocess_jobs (
                        id, module_id, catalog_item_id, media_file_id, job_kind, status,
                        priority, attempts, max_attempts, next_run_at, started_at,
                        lease_owner, lease_expires_at, inode_lock_checked, dry_run,
                        detail_json, result_json, created_at, updated_at
                     ) VALUES
                     ('stale-retry', 'subtitles', NULL, NULL, 'subtitle_fetch', 'running', 50, 1, 3, ?1, ?1, 'dead-boot', ?1, 1, 0, '{}', '{}', ?1, ?1),
                     ('stale-dead',  'subtitles', NULL, NULL, 'subtitle_fetch', 'running', 50, 3, 3, ?1, ?1, 'dead-boot', ?1, 1, 0, '{}', '{}', ?1, ?1)",
                    params![old],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            }
        })
        .await
        .unwrap();

        let recovered = recover_stale_postprocess_leases(&db, "new-boot", Utc::now(), true)
            .await
            .unwrap();
        assert_eq!(recovered, 2);

        let r1 = get_postprocess_job(&db, "stale-retry")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(r1.status, PostProcessJobStatus::RetryWait);
        assert!(r1.lease_owner.is_none());

        let r2 = get_postprocess_job(&db, "stale-dead")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(r2.status, PostProcessJobStatus::DeadLetter);
        assert!(r2.finished_at.is_some());

        // Manual retry revives dead_letter job.
        let revived = retry_postprocess_job_manual(&db, "stale-dead")
            .await
            .unwrap();
        assert_eq!(revived.status, PostProcessJobStatus::Queued);
        assert_eq!(revived.attempts, 0);

        // Cancel transitions queued job cleanly.
        let cancelled = cancel_postprocess_job(&db, "stale-dead").await.unwrap();
        assert_eq!(cancelled.status, PostProcessJobStatus::Cancelled);
    }

    #[tokio::test]
    async fn worker_backs_off_under_hard_memory_pressure_and_retries_to_dead_letter() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("pressure.db")).unwrap();
        let budget = ContainerMemoryBudget::from_cgroup_limit(Some(256 * monarr_kernel::MIB));
        let worker = PostProcessWorker::new(
            db.clone(),
            PostProcessWorkerConfig::default(),
            SharedAdmissionController::new(&budget),
            budget.clone(),
        );
        worker.register_handler(Arc::new(EchoHandler {
            calls: Arc::new(AtomicUsize::new(0)),
            delay: Duration::ZERO,
            fail_times: 10,
        }));

        let mut spec = EnqueuePostprocessJob::new(
            "job-fail",
            "subtitles",
            PostProcessJobKind::Custom("library_scan".into()),
            false,
        );
        spec.max_attempts = 2;
        worker.enqueue(&spec).await.unwrap();

        let cancel = CancellationToken::new();
        // Simulate hard memory pressure: worker refuses to claim jobs.
        worker.set_simulated_rss_bytes(Some(budget.hard_rss_bytes + 1024));
        assert!(!worker.process_once(&cancel).await.unwrap());

        // Clear pressure: attempt 1 fails -> retry_wait, attempt 2 fails -> dead_letter.
        worker.set_simulated_rss_bytes(Some(16 * monarr_kernel::MIB));
        assert!(worker.process_once(&cancel).await.unwrap());
        let after_1 = get_postprocess_job(&db, "job-fail").await.unwrap().unwrap();
        assert_eq!(after_1.status, PostProcessJobStatus::RetryWait);
        assert_eq!(after_1.attempts, 1);

        tokio::time::sleep(Duration::from_millis(10)).await;
        assert!(worker.process_once(&cancel).await.unwrap());
        let after_2 = get_postprocess_job(&db, "job-fail").await.unwrap().unwrap();
        assert_eq!(after_2.status, PostProcessJobStatus::DeadLetter);
        assert_eq!(after_2.attempts, 2);
    }

    #[tokio::test]
    async fn postprocess_worker_skips_disabled_module_and_resumes_on_toggle() {
        struct NoopSubtitlesModule;
        #[async_trait]
        impl monarr_core::Module for NoopSubtitlesModule {
            fn id(&self) -> ModuleId {
                ModuleId::MediaSubtitles
            }
            fn display_name(&self) -> &'static str {
                "Subtitles"
            }
            fn description(&self) -> &'static str {
                "test stub"
            }
            async fn run(&self, cancel: CancellationToken) -> Result<()> {
                cancel.cancelled().await;
                Ok(())
            }
        }

        struct CancellableSubtitlesHandler {
            calls: Arc<AtomicUsize>,
            started: Arc<Notify>,
            block_first_for_disable: Arc<std::sync::atomic::AtomicBool>,
        }

        #[async_trait]
        impl PostProcessJobHandler for CancellableSubtitlesHandler {
            fn module_id(&self) -> &'static str {
                "subtitles"
            }
            fn job_kinds(&self) -> &'static [&'static str] {
                &["subtitle_fetch"]
            }
            async fn execute(&self, ctx: &JobContext, job: &PostProcessJobRecord) -> JobOutcome {
                self.calls.fetch_add(1, Ordering::SeqCst);
                self.started.notify_waiters();
                if self.block_first_for_disable.swap(false, Ordering::SeqCst) {
                    ctx.cancel.cancelled().await;
                    return JobOutcome::Retry {
                        reason: "cancelled".into(),
                        retry_after: Some(Duration::from_secs(60)),
                    };
                }
                JobOutcome::Succeeded {
                    result_json: json!({ "ok": true, "id": job.id }),
                }
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("toggle.db")).unwrap();
        let events = EventBus::default();
        let root_cancel = CancellationToken::new();
        let registry = ModuleRegistry::new(events.clone(), root_cancel.clone());
        registry
            .register(Arc::new(NoopSubtitlesModule), false)
            .await;

        let worker = PostProcessWorker::new(
            db.clone(),
            PostProcessWorkerConfig::default(),
            SharedAdmissionController::detect(),
            ContainerMemoryBudget::from_cgroup_limit(None),
        )
        .with_events(events.clone())
        .with_registry(registry.clone());

        let calls = Arc::new(AtomicUsize::new(0));
        let started = Arc::new(Notify::new());
        let block_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        worker.register_handler(Arc::new(CancellableSubtitlesHandler {
            calls: Arc::clone(&calls),
            started: Arc::clone(&started),
            block_first_for_disable: Arc::clone(&block_flag),
        }));

        // 1. Enqueue subtitle job while MediaSubtitles is disabled -> 0 claims.
        let spec1 = EnqueuePostprocessJob::new(
            "job-sub-disabled",
            "subtitles",
            PostProcessJobKind::SubtitleFetch,
            false,
        );
        worker.enqueue(&spec1).await.unwrap();

        let worker_cancel = root_cancel.child_token();
        let worker_task = {
            let w = worker.clone();
            let c = worker_cancel.clone();
            tokio::spawn(async move { w.run(c).await.unwrap() })
        };

        tokio::time::sleep(Duration::from_millis(120)).await;
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        let j1 = get_postprocess_job(&db, "job-sub-disabled")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(j1.status, PostProcessJobStatus::Queued);
        assert_eq!(j1.attempts, 0);

        // 2. Toggle MediaSubtitles ON -> job is claimed & succeeds.
        registry
            .set_enabled(ModuleId::MediaSubtitles, true)
            .await
            .unwrap();

        let mut completed = false;
        for _ in 0..40 {
            let row = get_postprocess_job(&db, "job-sub-disabled")
                .await
                .unwrap()
                .unwrap();
            if row.status == PostProcessJobStatus::Succeeded {
                completed = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(
            completed,
            "job should complete after MediaSubtitles toggled ON"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // 3. Mid-flight disable cancels per-module child token and returns job to Queued with 0 attempts burned.
        block_flag.store(true, Ordering::SeqCst);
        let spec2 = EnqueuePostprocessJob::new(
            "job-sub-inflight",
            "subtitles",
            PostProcessJobKind::SubtitleFetch,
            false,
        );
        let started_fut = started.notified();
        worker.enqueue(&spec2).await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), started_fut)
            .await
            .expect("inflight job should start");

        registry
            .set_enabled(ModuleId::MediaSubtitles, false)
            .await
            .unwrap();

        let mut requeued = false;
        for _ in 0..40 {
            let row = get_postprocess_job(&db, "job-sub-inflight")
                .await
                .unwrap()
                .unwrap();
            if row.status == PostProcessJobStatus::Queued && row.attempts == 0 {
                requeued = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(
            requeued,
            "mid-flight disabled job must return to Queued without burning attempts"
        );

        // 4. Re-enable MediaSubtitles -> requeued job now completes.
        registry
            .set_enabled(ModuleId::MediaSubtitles, true)
            .await
            .unwrap();
        let mut completed2 = false;
        for _ in 0..40 {
            let row = get_postprocess_job(&db, "job-sub-inflight")
                .await
                .unwrap()
                .unwrap();
            if row.status == PostProcessJobStatus::Succeeded {
                completed2 = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(completed2, "requeued job should succeed on re-enable");

        worker_cancel.cancel();
        worker_task.await.unwrap();
        registry.shutdown_all(Duration::from_secs(2)).await;
    }

    #[tokio::test]
    async fn worker_defer_preserves_attempts_and_emits_no_terminal_event() {
        struct DeferHandler;

        #[async_trait]
        impl PostProcessJobHandler for DeferHandler {
            fn module_id(&self) -> &'static str {
                "subtitles"
            }

            fn job_kinds(&self) -> &'static [&'static str] {
                &["subtitle_fetch"]
            }

            async fn execute(&self, _ctx: &JobContext, _job: &PostProcessJobRecord) -> JobOutcome {
                JobOutcome::Defer {
                    reason: "provider in cooldown".into(),
                    retry_after: Duration::from_secs(120),
                }
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("defer.db")).unwrap();
        let events = EventBus::default();
        let worker = PostProcessWorker::new(
            db.clone(),
            PostProcessWorkerConfig::default(),
            SharedAdmissionController::detect(),
            ContainerMemoryBudget::from_cgroup_limit(None),
        )
        .with_events(events.clone());
        worker.register_handler(Arc::new(DeferHandler));

        let mut spec = EnqueuePostprocessJob::new(
            "job-defer-1",
            "subtitles",
            PostProcessJobKind::SubtitleFetch,
            false,
        );
        spec.max_attempts = 2;
        worker.enqueue(&spec).await.unwrap();

        let cancel = CancellationToken::new();
        for _ in 0..3 {
            // Re-make job due in DB as if cooldown elapsed, then verify Defer never consumes attempts.
            db.with_conn(|conn| {
                conn.execute(
                    "UPDATE postprocess_jobs SET next_run_at = '2020-01-01T00:00:00Z' WHERE id = 'job-defer-1'",
                    [],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await
            .unwrap();
            assert!(worker.process_once(&cancel).await.unwrap());
            let row = get_postprocess_job(&db, "job-defer-1")
                .await
                .unwrap()
                .unwrap();
            assert_eq!(row.status, PostProcessJobStatus::RetryWait);
            assert_eq!(row.attempts, 0);
            assert_eq!(row.last_error.as_deref(), Some("provider in cooldown"));
        }

        assert!(
            events.recent(10).is_empty(),
            "Defer must not emit PostProcessCompleted events"
        );
    }

    #[tokio::test]
    async fn job_context_claim_checks_enforce_expiry_reassignment_cancellation_and_dry_run(
    ) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Database::open(&dir.path().join("claim_checks.db"))?;
        let budget = ContainerMemoryBudget::from_cgroup_limit(None);
        let admission = SharedAdmissionController::new(&budget);

        let make_ctx = |job_id: &str, lease_owner: &str, cancel: CancellationToken| JobContext {
            db: db.clone(),
            boot_id: "boot-claim-test".into(),
            lease_owner: lease_owner.into(),
            job_id: job_id.into(),
            cancel,
            admission: admission.clone(),
            budget: budget.clone(),
            module_id: "integrity".into(),
            registry: None,
            heavy_subprocess_sem: Arc::new(Semaphore::new(1)),
            last_progress_ms: Arc::new(AtomicU64::new(0)),
            publish_check: None,
            media_file_id: None,
            expected_input_digest: None,
            expected_provenance: None,
            installed_in_claim: Arc::new(AtomicBool::new(false)),
        };

        enqueue_or_requeue_postprocess_job(
            &db,
            &EnqueuePostprocessJob::new(
                "job-claim-check",
                "integrity",
                PostProcessJobKind::IntegrityCheck,
                false,
            ),
        )
        .await?;

        let claim_a =
            claim_next_postprocess_job(&db, &["integrity"], "boot-claim-test", 60, Utc::now())
                .await?
                .expect("live job is claimable");
        let owner_a = claim_a.lease_owner.expect("claim A has owner");
        let ctx_a = make_ctx("job-claim-check", &owner_a, CancellationToken::new());

        // 1. Active unexpired live claim succeeds and runs the filesystem closure.
        assert!(ctx_a.is_claim_active().await);
        let ok_path = dir.path().join("installed.txt");
        let ok_path_w = ok_path.clone();
        ctx_a
            .install_if_claimed(move || {
                std::fs::write(&ok_path_w, b"installed")?;
                Ok(())
            })
            .await?;
        assert_eq!(std::fs::read(&ok_path)?, b"installed");

        // 2. Expired lease fails both is_claim_active and install_if_claimed without running closure.
        let past_exp = fmt_utc(Utc::now() - ChronoDuration::minutes(5));
        db.with_conn(move |conn| {
            conn.execute(
                "UPDATE postprocess_jobs SET lease_expires_at = ?1 WHERE id = 'job-claim-check'",
                params![past_exp],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await?;
        assert!(!ctx_a.is_claim_active().await);
        let expired_path = dir.path().join("expired.txt");
        let expired_path_w = expired_path.clone();
        let err = ctx_a
            .install_if_claimed(move || {
                std::fs::write(&expired_path_w, b"expired")?;
                Ok(())
            })
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)), "{err}");
        assert!(err.to_string().contains("lost its claim"), "{err}");
        assert!(!expired_path.exists());

        // 3. Reassigned claim fences old owner while allowing new owner.
        retry_postprocess_job_manual(&db, "job-claim-check").await?;
        let claim_b =
            claim_next_postprocess_job(&db, &["integrity"], "boot-claim-test", 60, Utc::now())
                .await?
                .expect("retried job is claimable");
        let owner_b = claim_b.lease_owner.expect("claim B has owner");
        assert_ne!(owner_a, owner_b);

        assert!(!ctx_a.is_claim_active().await);
        let stale_path = dir.path().join("stale.txt");
        let stale_path_w = stale_path.clone();
        let stale_err = ctx_a
            .install_if_claimed(move || {
                std::fs::write(&stale_path_w, b"stale")?;
                Ok(())
            })
            .await
            .unwrap_err();
        assert!(matches!(stale_err, MonarrError::Policy(_)), "{stale_err}");
        assert!(!stale_path.exists());

        let cancel_b = CancellationToken::new();
        let ctx_b = make_ctx("job-claim-check", &owner_b, cancel_b.clone());
        assert!(ctx_b.is_claim_active().await);
        let current_path = dir.path().join("current.txt");
        let current_path_w = current_path.clone();
        ctx_b
            .install_if_claimed(move || {
                std::fs::write(&current_path_w, b"current")?;
                Ok(())
            })
            .await?;
        assert_eq!(std::fs::read(&current_path)?, b"current");

        // 4. Cancellation fences both is_claim_active and install_if_claimed.
        cancel_b.cancel();
        assert!(!ctx_b.is_claim_active().await);
        let cancelled_path = dir.path().join("cancelled.txt");
        let cancelled_path_w = cancelled_path.clone();
        let cancel_err = ctx_b
            .install_if_claimed(move || {
                std::fs::write(&cancelled_path_w, b"cancelled")?;
                Ok(())
            })
            .await
            .unwrap_err();
        assert!(matches!(cancel_err, MonarrError::Policy(_)), "{cancel_err}");
        assert!(!cancelled_path.exists());

        // 5. Dry-run running claim: is_claim_active retains dry-run check, install_if_claimed forbids it.
        let future_exp = fmt_utc(Utc::now() + ChronoDuration::minutes(5));
        db.with_conn(move |conn| {
            conn.execute(
                "UPDATE postprocess_jobs
                 SET dry_run = 1, lease_expires_at = ?1
                 WHERE id = 'job-claim-check'",
                params![future_exp],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await?;
        let ctx_dry = make_ctx("job-claim-check", &owner_b, CancellationToken::new());
        assert!(ctx_dry.is_claim_active().await);
        let dry_path = dir.path().join("dry.txt");
        let dry_path_w = dry_path.clone();
        let dry_err = ctx_dry
            .install_if_claimed(move || {
                std::fs::write(&dry_path_w, b"dry")?;
                Ok(())
            })
            .await
            .unwrap_err();
        assert!(matches!(dry_err, MonarrError::Policy(_)), "{dry_err}");
        assert!(!dry_path.exists());

        Ok(())
    }

    #[tokio::test]
    async fn job_context_install_in_claim_commits_tx_and_enforces_claim_guards() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Database::open(&dir.path().join("install_in_claim.db"))?;
        let budget = ContainerMemoryBudget::from_cgroup_limit(None);
        let admission = SharedAdmissionController::new(&budget);

        enqueue_or_requeue_postprocess_job(
            &db,
            &EnqueuePostprocessJob::new(
                "job-in-claim",
                "integrity",
                PostProcessJobKind::IntegrityCheck,
                false,
            ),
        )
        .await?;

        let claim =
            claim_next_postprocess_job(&db, &["integrity"], "boot-in-claim", 60, Utc::now())
                .await?
                .expect("live job is claimable");
        let owner = claim.lease_owner.expect("claim has owner");
        let cancel = CancellationToken::new();
        let ctx = JobContext {
            db: db.clone(),
            boot_id: "boot-in-claim".into(),
            lease_owner: owner,
            job_id: "job-in-claim".into(),
            cancel: cancel.clone(),
            admission,
            budget,
            module_id: "integrity".into(),
            registry: None,
            heavy_subprocess_sem: Arc::new(Semaphore::new(1)),
            last_progress_ms: Arc::new(AtomicU64::new(0)),
            publish_check: None,
            media_file_id: None,
            expected_input_digest: None,
            expected_provenance: None,
            installed_in_claim: Arc::new(AtomicBool::new(false)),
        };

        ctx.install_in_claim(|tx| {
            tx.execute(
                "UPDATE postprocess_jobs SET result_json = '{\"via_tx\":true}' WHERE id = 'job-in-claim'",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await?;

        let updated = get_postprocess_job(&db, "job-in-claim").await?.unwrap();
        assert_eq!(updated.result_json, json!({ "via_tx": true }));

        cancel.cancel();
        let err = ctx
            .install_in_claim(|tx| {
                tx.execute(
                    "UPDATE postprocess_jobs SET result_json = '{\"via_tx\":false}' WHERE id = 'job-in-claim'",
                    [],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)), "{err}");
        let unchanged = get_postprocess_job(&db, "job-in-claim").await?.unwrap();
        assert_eq!(unchanged.result_json, json!({ "via_tx": true }));

        Ok(())
    }

    #[tokio::test]
    async fn process_once_requeues_without_burning_attempt_when_registry_disabled_mid_handler_without_bus_cancel(
    ) -> Result<()> {
        struct NoopSubtitlesModule;
        #[async_trait]
        impl monarr_core::Module for NoopSubtitlesModule {
            fn id(&self) -> ModuleId {
                ModuleId::MediaSubtitles
            }
            fn display_name(&self) -> &'static str {
                "Subtitles"
            }
            fn description(&self) -> &'static str {
                "test stub"
            }
            async fn run(&self, cancel: CancellationToken) -> Result<()> {
                cancel.cancelled().await;
                Ok(())
            }
        }

        struct GatedSuccessHandler {
            started: Arc<Notify>,
            release: Arc<Notify>,
        }
        #[async_trait]
        impl PostProcessJobHandler for GatedSuccessHandler {
            fn module_id(&self) -> &'static str {
                "subtitles"
            }
            fn job_kinds(&self) -> &'static [&'static str] {
                &["subtitle_fetch"]
            }
            async fn execute(&self, _ctx: &JobContext, _job: &PostProcessJobRecord) -> JobOutcome {
                self.started.notify_one();
                self.release.notified().await;
                JobOutcome::Succeeded {
                    result_json: json!({ "ok": true }),
                }
            }
        }

        let dir = tempfile::tempdir()?;
        let db = Database::open(&dir.path().join("disable_race.db"))?;
        let events = EventBus::default();
        let root_cancel = CancellationToken::new();
        let registry = ModuleRegistry::new(events.clone(), root_cancel.clone());
        registry.register(Arc::new(NoopSubtitlesModule), true).await;

        let worker = PostProcessWorker::new(
            db.clone(),
            PostProcessWorkerConfig::default(),
            SharedAdmissionController::detect(),
            ContainerMemoryBudget::from_cgroup_limit(None),
        )
        .with_events(events.clone())
        .with_registry(registry.clone());

        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        worker.register_handler(Arc::new(GatedSuccessHandler {
            started: Arc::clone(&started),
            release: Arc::clone(&release),
        }));

        worker
            .enqueue(&EnqueuePostprocessJob::new(
                "job-disable-race",
                "subtitles",
                PostProcessJobKind::SubtitleFetch,
                false,
            ))
            .await?;

        let run_handle = {
            let w = worker.clone();
            let c = root_cancel.clone();
            tokio::spawn(async move { w.process_once(&c).await })
        };
        tokio::time::timeout(Duration::from_secs(2), started.notified())
            .await
            .expect("handler should start");

        // Disable in registry without a run() bus listener cancelling job_cancel.
        registry
            .set_enabled(ModuleId::MediaSubtitles, false)
            .await?;
        release.notify_one();

        assert!(run_handle.await.expect("process_once joins")?);

        let row = get_postprocess_job(&db, "job-disable-race")
            .await?
            .expect("job row exists");
        assert_eq!(row.status, PostProcessJobStatus::Queued);
        assert_eq!(row.attempts, 0);
        assert!(row.lease_owner.is_none());
        assert!(!events
            .recent(10)
            .iter()
            .any(|event| matches!(event, MonarrEvent::PostProcessCompleted { .. })));

        registry.shutdown_all(Duration::from_secs(2)).await;
        Ok(())
    }

    #[tokio::test]
    async fn install_in_claim_fences_disabled_module_without_bus_listener_and_allows_active_and_custom(
    ) -> Result<()> {
        struct NoopSubtitlesModule;
        #[async_trait]
        impl monarr_core::Module for NoopSubtitlesModule {
            fn id(&self) -> ModuleId {
                ModuleId::MediaSubtitles
            }
            fn display_name(&self) -> &'static str {
                "Subtitles"
            }
            fn description(&self) -> &'static str {
                "test stub"
            }
            async fn run(&self, cancel: CancellationToken) -> Result<()> {
                cancel.cancelled().await;
                Ok(())
            }
        }

        type PublishGateMap = Arc<std::sync::Mutex<HashMap<String, (Arc<Notify>, Arc<Notify>)>>>;

        struct StagedPublishHandler {
            module_id: &'static str,
            gates: PublishGateMap,
            entered_jobs: Arc<std::sync::Mutex<Vec<String>>>,
            stage_dir: std::path::PathBuf,
            callback_invocations: Arc<AtomicUsize>,
            install_results: Arc<std::sync::Mutex<Vec<std::result::Result<(), String>>>>,
        }

        #[async_trait]
        impl PostProcessJobHandler for StagedPublishHandler {
            fn module_id(&self) -> &'static str {
                self.module_id
            }
            fn job_kinds(&self) -> &'static [&'static str] {
                &["subtitle_fetch"]
            }
            async fn execute(&self, ctx: &JobContext, job: &PostProcessJobRecord) -> JobOutcome {
                self.entered_jobs.lock().unwrap().push(job.id.clone());
                let gate = self.gates.lock().unwrap().get(&job.id).cloned();
                if let Some((started, release)) = gate {
                    started.notify_one();
                    release.notified().await;
                }
                let out_path = self.stage_dir.join(format!("{}.txt", job.id));
                let calls = Arc::clone(&self.callback_invocations);
                let job_id = job.id.clone();
                let res = ctx
                    .install_in_claim(move |tx| {
                        calls.fetch_add(1, Ordering::SeqCst);
                        tx.execute(
                            "UPDATE postprocess_jobs SET result_json = '{\"published\":true}' WHERE id = ?1",
                            params![job_id],
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                        std::fs::write(&out_path, b"published")?;
                        Ok(())
                    })
                    .await;
                let outcome = match &res {
                    Ok(()) => JobOutcome::Succeeded {
                        result_json: json!({ "published": true }),
                    },
                    Err(e) => JobOutcome::Retry {
                        reason: e.to_string(),
                        retry_after: Some(Duration::from_secs(5)),
                    },
                };
                self.install_results
                    .lock()
                    .unwrap()
                    .push(res.map_err(|e| e.to_string()));
                outcome
            }
        }

        let dir = tempfile::tempdir()?;
        let db = Database::open(&dir.path().join("pub_fence.db"))?;
        let events = EventBus::default();
        let root_cancel = CancellationToken::new();
        let registry = ModuleRegistry::new(events.clone(), root_cancel.clone());
        registry.register(Arc::new(NoopSubtitlesModule), true).await;

        let worker = PostProcessWorker::new(
            db.clone(),
            PostProcessWorkerConfig::default(),
            SharedAdmissionController::detect(),
            ContainerMemoryBudget::from_cgroup_limit(None),
        )
        .with_events(events.clone())
        .with_registry(registry.clone());

        let gates = Arc::new(std::sync::Mutex::new(HashMap::new()));
        let entered_jobs = Arc::new(std::sync::Mutex::new(Vec::new()));
        let callback_invocations = Arc::new(AtomicUsize::new(0));
        let install_results = Arc::new(std::sync::Mutex::new(Vec::new()));
        worker.register_handler(Arc::new(StagedPublishHandler {
            module_id: "subtitles",
            gates: Arc::clone(&gates),
            entered_jobs: Arc::clone(&entered_jobs),
            stage_dir: dir.path().to_path_buf(),
            callback_invocations: Arc::clone(&callback_invocations),
            install_results: Arc::clone(&install_results),
        }));

        // 1. Active module callback succeeds and persists both DB and filesystem side effects.
        worker
            .enqueue(&EnqueuePostprocessJob::new(
                "job-active",
                "subtitles",
                PostProcessJobKind::SubtitleFetch,
                false,
            ))
            .await?;
        assert!(worker.process_once(&root_cancel).await?);
        assert_eq!(
            entered_jobs.lock().unwrap().as_slice(),
            &["job-active".to_string()]
        );
        let active_row = get_postprocess_job(&db, "job-active")
            .await?
            .expect("active job exists");
        assert_eq!(active_row.status, PostProcessJobStatus::Succeeded);
        assert_eq!(callback_invocations.load(Ordering::SeqCst), 1);
        assert_eq!(
            std::fs::read(dir.path().join("job-active.txt"))?,
            b"published"
        );
        assert!(install_results.lock().unwrap().pop().unwrap().is_ok());

        // 2. Disable module in registry with NO bus listener between handler start and final publish.
        let started_disabled = Arc::new(Notify::new());
        let release_disabled = Arc::new(Notify::new());
        gates.lock().unwrap().insert(
            "job-disabled-fence".to_string(),
            (Arc::clone(&started_disabled), Arc::clone(&release_disabled)),
        );
        worker
            .enqueue(&EnqueuePostprocessJob::new(
                "job-disabled-fence",
                "subtitles",
                PostProcessJobKind::SubtitleFetch,
                false,
            ))
            .await?;
        let run_handle = {
            let w = worker.clone();
            let c = root_cancel.clone();
            tokio::spawn(async move { w.process_once(&c).await })
        };
        tokio::time::timeout(Duration::from_secs(2), started_disabled.notified())
            .await
            .expect("handler should start");
        assert_eq!(
            entered_jobs.lock().unwrap().last().map(String::as_str),
            Some("job-disabled-fence")
        );

        registry
            .set_enabled(ModuleId::MediaSubtitles, false)
            .await?;
        release_disabled.notify_one();
        assert!(run_handle.await.expect("process_once joins")?);

        assert_eq!(
            callback_invocations.load(Ordering::SeqCst),
            1,
            "disabled module must not invoke staged install callback"
        );
        assert!(
            !dir.path().join("job-disabled-fence.txt").exists(),
            "disabled module must not produce filesystem side effects"
        );
        let fence_err = install_results.lock().unwrap().pop().unwrap().unwrap_err();
        assert!(fence_err.contains("lost its claim"), "{fence_err}");

        let fenced_row = get_postprocess_job(&db, "job-disabled-fence")
            .await?
            .expect("fenced job exists");
        assert_eq!(fenced_row.status, PostProcessJobStatus::Queued);
        assert_eq!(fenced_row.attempts, 0);
        assert_eq!(fenced_row.result_json, json!({}));
        assert!(fenced_row.lease_owner.is_none());

        // 3. Custom handler (where no ModuleId registry entry applies) still succeeds.
        let custom_calls = Arc::new(AtomicUsize::new(0));
        let custom_results = Arc::new(std::sync::Mutex::new(Vec::new()));
        let custom_entered = Arc::new(std::sync::Mutex::new(Vec::new()));
        worker.register_handler(Arc::new(StagedPublishHandler {
            module_id: "custom_plugin",
            gates: Arc::new(std::sync::Mutex::new(HashMap::new())),
            entered_jobs: Arc::clone(&custom_entered),
            stage_dir: dir.path().to_path_buf(),
            callback_invocations: Arc::clone(&custom_calls),
            install_results: Arc::clone(&custom_results),
        }));
        worker
            .enqueue(&EnqueuePostprocessJob::new(
                "job-custom",
                "custom_plugin",
                PostProcessJobKind::SubtitleFetch,
                false,
            ))
            .await?;
        assert!(worker.process_once(&root_cancel).await?);
        let custom_row = get_postprocess_job(&db, "job-custom")
            .await?
            .expect("custom job exists");
        assert_eq!(custom_row.status, PostProcessJobStatus::Succeeded);
        assert_eq!(custom_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            std::fs::read(dir.path().join("job-custom.txt"))?,
            b"published"
        );

        // 4. Planned (dry_run) job cannot execute install_in_claim / install_if_claimed.
        worker
            .enqueue(&EnqueuePostprocessJob::new(
                "job-planned",
                "custom_plugin",
                PostProcessJobKind::SubtitleFetch,
                true,
            ))
            .await?;
        let planned_ctx = JobContext {
            db: db.clone(),
            boot_id: worker.boot_id().to_string(),
            lease_owner: "planned-owner".into(),
            job_id: "job-planned".into(),
            cancel: CancellationToken::new(),
            admission: worker.admission().clone(),
            budget: worker.memory_budget().clone(),
            module_id: "custom_plugin".into(),
            registry: Some(registry.clone()),
            heavy_subprocess_sem: worker.heavy_subprocess_semaphore(),
            last_progress_ms: Arc::new(AtomicU64::new(0)),
            publish_check: None,
            media_file_id: None,
            expected_input_digest: None,
            expected_provenance: None,
            installed_in_claim: Arc::new(AtomicBool::new(false)),
        };
        let planned_path = dir.path().join("planned.txt");
        let planned_path_w = planned_path.clone();
        let planned_err = planned_ctx
            .install_if_claimed(move || {
                std::fs::write(&planned_path_w, b"planned")?;
                Ok(())
            })
            .await
            .unwrap_err();
        assert!(
            matches!(planned_err, MonarrError::Policy(_)),
            "{planned_err}"
        );
        assert!(!planned_path.exists());

        registry.shutdown_all(Duration::from_secs(2)).await;
        Ok(())
    }

    #[tokio::test]
    async fn job_context_disabled_module_fences_is_claim_active_and_install_if_claimed(
    ) -> Result<()> {
        struct NoopSubtitlesModule;
        #[async_trait]
        impl monarr_core::Module for NoopSubtitlesModule {
            fn id(&self) -> ModuleId {
                ModuleId::MediaSubtitles
            }
            fn display_name(&self) -> &'static str {
                "Subtitles"
            }
            fn description(&self) -> &'static str {
                "test stub"
            }
            async fn run(&self, cancel: CancellationToken) -> Result<()> {
                cancel.cancelled().await;
                Ok(())
            }
        }

        let dir = tempfile::tempdir()?;
        let db = Database::open(&dir.path().join("mod_fence.db"))?;
        let events = EventBus::default();
        let root_cancel = CancellationToken::new();
        let registry = ModuleRegistry::new(events, root_cancel);
        registry.register(Arc::new(NoopSubtitlesModule), true).await;

        let budget = ContainerMemoryBudget::from_cgroup_limit(None);
        let admission = SharedAdmissionController::new(&budget);
        enqueue_or_requeue_postprocess_job(
            &db,
            &EnqueuePostprocessJob::new(
                "job-mod-fence",
                "subtitles",
                PostProcessJobKind::SubtitleFetch,
                false,
            ),
        )
        .await?;
        let claim =
            claim_next_postprocess_job(&db, &["subtitles"], "boot-mod-fence", 60, Utc::now())
                .await?
                .expect("live job is claimable");
        let owner = claim.lease_owner.expect("claim has owner");
        let ctx = JobContext {
            db: db.clone(),
            boot_id: "boot-mod-fence".into(),
            lease_owner: owner,
            job_id: "job-mod-fence".into(),
            cancel: CancellationToken::new(),
            admission,
            budget,
            module_id: "subtitles".into(),
            registry: Some(registry.clone()),
            heavy_subprocess_sem: Arc::new(Semaphore::new(1)),
            last_progress_ms: Arc::new(AtomicU64::new(0)),
            publish_check: None,
            media_file_id: None,
            expected_input_digest: None,
            expected_provenance: None,
            installed_in_claim: Arc::new(AtomicBool::new(false)),
        };

        assert!(ctx.is_claim_active().await);

        registry
            .set_enabled(ModuleId::MediaSubtitles, false)
            .await?;

        assert!(!ctx.is_claim_active().await);
        let blocked_path = dir.path().join("blocked.txt");
        let blocked_path_w = blocked_path.clone();
        let err = ctx
            .install_if_claimed(move || {
                std::fs::write(&blocked_path_w, b"blocked")?;
                Ok(())
            })
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)), "{err}");
        assert!(err.to_string().contains("lost its claim"), "{err}");
        assert!(!blocked_path.exists());

        registry.shutdown_all(Duration::from_secs(2)).await;
        Ok(())
    }

    #[tokio::test]
    async fn manual_retry_refuses_planned_and_dry_run_jobs_while_allowing_live_reenqueue(
    ) -> Result<()> {
        let db = Database::open_in_memory()?;

        // 1. Real planned dry-run job must be refused atomically and remain untouched.
        let planned_before = enqueue_or_requeue_postprocess_job(
            &db,
            &EnqueuePostprocessJob::new(
                "job-planned-manual",
                "subtitles",
                PostProcessJobKind::SubtitleFetch,
                true,
            ),
        )
        .await?;
        assert_eq!(planned_before.status, PostProcessJobStatus::Planned);
        assert!(planned_before.dry_run);

        let err = retry_postprocess_job_manual(&db, "job-planned-manual")
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)), "{err}");
        assert!(
            err.to_string().contains("submit an explicit live job"),
            "{err}"
        );

        let planned_after = get_postprocess_job(&db, "job-planned-manual")
            .await?
            .expect("planned job still exists");
        assert_eq!(planned_after.status, PostProcessJobStatus::Planned);
        assert!(planned_after.dry_run);
        assert_eq!(planned_after.attempts, planned_before.attempts);
        assert_eq!(planned_after.updated_at, planned_before.updated_at);
        assert_eq!(planned_after.started_at, planned_before.started_at);
        assert_eq!(planned_after.finished_at, planned_before.finished_at);
        assert_eq!(planned_after.lease_owner, planned_before.lease_owner);

        // 2. Non-planned dry_run=1 row must also be refused without side effects.
        let ts = fmt_utc(Utc::now() - ChronoDuration::minutes(5));
        db.with_conn({
            let ts = ts.clone();
            move |conn| {
                conn.execute(
                    "INSERT INTO postprocess_jobs (
                        id, module_id, catalog_item_id, media_file_id, job_kind, status,
                        priority, attempts, max_attempts, next_run_at, finished_at,
                        last_error, inode_lock_checked, dry_run, detail_json, result_json,
                        created_at, updated_at
                     ) VALUES
                     ('job-dry-dead', 'subtitles', NULL, NULL, 'subtitle_fetch', 'dead_letter', 50, 2, 3, ?1, ?1, 'dry failure', 1, 1, '{}', '{}', ?1, ?1),
                     ('job-live-dead', 'subtitles', NULL, NULL, 'subtitle_fetch', 'dead_letter', 50, 3, 3, ?1, ?1, 'live failure', 1, 0, '{}', '{}', ?1, ?1)",
                    params![ts],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            }
        })
        .await?;

        let dry_err = retry_postprocess_job_manual(&db, "job-dry-dead")
            .await
            .unwrap_err();
        assert!(matches!(dry_err, MonarrError::Policy(_)), "{dry_err}");
        let dry_after = get_postprocess_job(&db, "job-dry-dead")
            .await?
            .expect("dry dead-letter job exists");
        assert_eq!(dry_after.status, PostProcessJobStatus::DeadLetter);
        assert!(dry_after.dry_run);
        assert_eq!(dry_after.attempts, 2);
        assert_eq!(dry_after.last_error.as_deref(), Some("dry failure"));

        // 3. Missing job still returns NotFound.
        let missing_err = retry_postprocess_job_manual(&db, "job-does-not-exist")
            .await
            .unwrap_err();
        assert!(
            matches!(missing_err, MonarrError::NotFound(_)),
            "{missing_err}"
        );

        // 4. Explicit live re-enqueue via enqueue_or_requeue_postprocess_job (dry_run=false) is preserved.
        let promoted = enqueue_or_requeue_postprocess_job(
            &db,
            &EnqueuePostprocessJob::new(
                "job-planned-manual",
                "subtitles",
                PostProcessJobKind::SubtitleFetch,
                false,
            ),
        )
        .await?;
        assert_eq!(promoted.status, PostProcessJobStatus::Queued);
        assert!(!promoted.dry_run);

        // 5. Manual retry of a live dead-letter job remains supported.
        let retried_live = retry_postprocess_job_manual(&db, "job-live-dead").await?;
        assert_eq!(retried_live.status, PostProcessJobStatus::Queued);
        assert!(!retried_live.dry_run);
        assert_eq!(retried_live.attempts, 0);
        assert!(retried_live.last_error.is_none());

        Ok(())
    }

    #[tokio::test]
    async fn job_context_publish_check_fences_install_and_preserves_unguarded_context() -> Result<()>
    {
        let dir = tempfile::tempdir()?;
        let db = Database::open(&dir.path().join("publish_check.db"))?;
        let budget = ContainerMemoryBudget::from_cgroup_limit(None);
        let admission = SharedAdmissionController::new(&budget);

        enqueue_or_requeue_postprocess_job(
            &db,
            &EnqueuePostprocessJob::new(
                "job-publish-check",
                "subtitles",
                PostProcessJobKind::SubtitleFetch,
                false,
            ),
        )
        .await?;

        let claim =
            claim_next_postprocess_job(&db, &["subtitles"], "boot-pub-check", 60, Utc::now())
                .await?
                .expect("live job is claimable");
        let owner = claim.lease_owner.expect("claim has owner");

        let base_ctx = JobContext {
            db: db.clone(),
            boot_id: "boot-pub-check".into(),
            lease_owner: owner,
            job_id: "job-publish-check".into(),
            cancel: CancellationToken::new(),
            admission,
            budget,
            module_id: "subtitles".into(),
            registry: None,
            heavy_subprocess_sem: Arc::new(Semaphore::new(1)),
            last_progress_ms: Arc::new(AtomicU64::new(0)),
            publish_check: None,
            media_file_id: None,
            expected_input_digest: None,
            expected_provenance: None,
            installed_in_claim: Arc::new(AtomicBool::new(false)),
        };

        let allow_a = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let allow_b = Arc::new(std::sync::atomic::AtomicBool::new(true));

        let guarded_a = base_ctx.with_publish_check({
            let allow_a = Arc::clone(&allow_a);
            Arc::new(move || allow_a.load(Ordering::SeqCst))
        });
        let guarded_ab = guarded_a.with_publish_check({
            let allow_b = Arc::clone(&allow_b);
            Arc::new(move || allow_b.load(Ordering::SeqCst))
        });

        // 1. Initial true predicates allow is_claim_active and install_in_claim.
        assert!(base_ctx.is_claim_active().await);
        assert!(guarded_a.is_claim_active().await);
        assert!(guarded_ab.is_claim_active().await);

        let calls = Arc::new(AtomicUsize::new(0));
        let ok_path = dir.path().join("ok.txt");
        guarded_ab
            .install_in_claim({
                let calls = Arc::clone(&calls);
                let ok_path = ok_path.clone();
                move |tx| {
                    calls.fetch_add(1, Ordering::SeqCst);
                    tx.execute(
                        "UPDATE postprocess_jobs SET result_json = '{\"step\":1}' WHERE id = 'job-publish-check'",
                        [],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                    std::fs::write(&ok_path, b"ok")?;
                    Ok(())
                }
            })
            .await?;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(std::fs::read(&ok_path)?, b"ok");

        // 2. Disabling the second predicate fences guarded_ab without affecting guarded_a or base_ctx.
        allow_b.store(false, Ordering::SeqCst);
        assert!(!guarded_ab.is_claim_active().await);
        assert!(guarded_a.is_claim_active().await);
        assert!(base_ctx.is_claim_active().await);

        let blocked_path = dir.path().join("blocked_b.txt");
        let err = guarded_ab
            .install_in_claim({
                let calls = Arc::clone(&calls);
                let blocked_path = blocked_path.clone();
                move |tx| {
                    calls.fetch_add(1, Ordering::SeqCst);
                    tx.execute(
                        "UPDATE postprocess_jobs SET result_json = '{\"step\":2}' WHERE id = 'job-publish-check'",
                        [],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                    std::fs::write(&blocked_path, b"blocked")?;
                    Ok(())
                }
            })
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)), "{err}");
        assert!(err.to_string().contains("lost its claim"), "{err}");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(!blocked_path.exists());
        let row = get_postprocess_job(&db, "job-publish-check")
            .await?
            .unwrap();
        assert_eq!(row.result_json, json!({ "step": 1 }));

        // 3. Re-enabling B and disabling A fences both guarded_a and composed guarded_ab,
        //    while original unguarded base_ctx remains unaffected.
        allow_b.store(true, Ordering::SeqCst);
        allow_a.store(false, Ordering::SeqCst);
        assert!(!guarded_a.is_claim_active().await);
        assert!(!guarded_ab.is_claim_active().await);
        assert!(base_ctx.is_claim_active().await);

        let blocked_a_path = dir.path().join("blocked_a.txt");
        let err_a = guarded_ab
            .install_if_claimed({
                let calls = Arc::clone(&calls);
                let blocked_a_path = blocked_a_path.clone();
                move || {
                    calls.fetch_add(1, Ordering::SeqCst);
                    std::fs::write(&blocked_a_path, b"blocked_a")?;
                    Ok(())
                }
            })
            .await
            .unwrap_err();
        assert!(matches!(err_a, MonarrError::Policy(_)), "{err_a}");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(!blocked_a_path.exists());

        let base_path = dir.path().join("base.txt");
        base_ctx
            .install_if_claimed({
                let calls = Arc::clone(&calls);
                let base_path = base_path.clone();
                move || {
                    calls.fetch_add(1, Ordering::SeqCst);
                    std::fs::write(&base_path, b"base")?;
                    Ok(())
                }
            })
            .await?;
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(std::fs::read(&base_path)?, b"base");

        Ok(())
    }

    #[tokio::test]
    async fn list_and_get_postprocess_jobs_filter_restricted_refs_before_pagination_and_preserve_worker_ops(
    ) -> Result<()> {
        let db = Database::open_in_memory()?;
        let now_s = fmt_utc(Utc::now());

        db.with_conn({
            let now_s = now_s.clone();
            move |conn| {
                for (cid, kind) in [
                    ("cat-movie", "movie"),
                    ("cat-adult", "adult"),
                    ("cat-xxx-ws", " XXX "),
                    ("cat-flip", "movie"),
                ] {
                    conn.execute(
                        "INSERT INTO catalog_items (id, kind, title, year, external_id, monitored, quality_profile, root_path, status, metadata_json, created_at, updated_at)
                         VALUES (?1, ?2, ?3, NULL, NULL, 1, 'default', '/tmp/media', 'available', '{}', ?4, ?4)",
                        params![cid, kind, format!("Title {cid}"), now_s],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                }
                for (fid, cid) in [
                    ("file-movie", "cat-movie"),
                    ("file-adult", "cat-adult"),
                    ("file-xxx-ws", "cat-xxx-ws"),
                    ("file-flip", "cat-flip"),
                ] {
                    conn.execute(
                        "INSERT INTO media_files (id, catalog_item_id, path, size_bytes, dev, ino, quality_label, score, source_info_hash, imported_at, superseded)
                         VALUES (?1, ?2, ?3, 1024, 1, 1, '1080p', 0, NULL, ?4, 0)",
                        params![fid, cid, format!("/tmp/media/{fid}.mkv"), now_s],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                }
                type VisibilitySeedJob<'a> =
                    (&'a str, Option<&'a str>, Option<&'a str>, i32, &'a str);
                let jobs: &[VisibilitySeedJob<'_>] = &[
                    ("job-restricted-direct", Some("cat-adult"), None, 100, "queued"),
                    ("job-restricted-file", None, Some("file-xxx-ws"), 95, "queued"),
                    ("job-overlap-pub-cat", Some("cat-movie"), Some("file-adult"), 90, "queued"),
                    ("job-overlap-pub-file", Some("cat-xxx-ws"), Some("file-movie"), 85, "queued"),
                    ("job-vis-1", Some("cat-movie"), Some("file-movie"), 60, "queued"),
                    ("job-vis-2", Some("cat-flip"), Some("file-flip"), 50, "queued"),
                    ("job-vis-null", None, None, 40, "queued"),
                ];
                for (jid, cid, fid, prio, status) in jobs {
                    conn.execute(
                        "INSERT INTO postprocess_jobs (
                            id, module_id, catalog_item_id, media_file_id, job_kind, status,
                            priority, attempts, max_attempts, next_run_at,
                            inode_lock_checked, dry_run, detail_json, result_json, created_at, updated_at
                         ) VALUES (?1, 'subtitles', ?2, ?3, 'subtitle_fetch', ?4, ?5, 0, 3, ?6, 1, 0, '{}', '{}', ?6, ?6)",
                        params![jid, cid, fid, status, prio, now_s],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                }
                Ok(())
            }
        })
        .await?;

        // Restricted jobs have highest priority (100..85), so LIMIT/OFFSET must filter before paging.
        let page1 = list_postprocess_jobs_filtered(&db, None, None, None, 2, 0).await?;
        let page1_ids: Vec<&str> = page1.iter().map(|j| j.id.as_str()).collect();
        assert_eq!(page1_ids, vec!["job-vis-1", "job-vis-2"]);

        let page2 = list_postprocess_jobs_filtered(&db, None, None, None, 2, 2).await?;
        let page2_ids: Vec<&str> = page2.iter().map(|j| j.id.as_str()).collect();
        assert_eq!(page2_ids, vec!["job-vis-null"]);

        assert!(
            list_postprocess_jobs_filtered(&db, None, None, Some("cat-adult"), 50, 0)
                .await?
                .is_empty()
        );
        let movie_jobs =
            list_postprocess_jobs_filtered(&db, None, None, Some("cat-movie"), 50, 0).await?;
        let movie_ids: Vec<&str> = movie_jobs.iter().map(|j| j.id.as_str()).collect();
        assert_eq!(movie_ids, vec!["job-vis-1"]);

        // Single detail path hides restricted and overlapping-reference jobs.
        for hidden_id in [
            "job-restricted-direct",
            "job-restricted-file",
            "job-overlap-pub-cat",
            "job-overlap-pub-file",
        ] {
            assert!(
                get_postprocess_job(&db, hidden_id).await?.is_none(),
                "{hidden_id} must be hidden"
            );
        }
        assert!(get_postprocess_job(&db, "job-vis-1").await?.is_some());
        assert!(get_postprocess_job(&db, "job-vis-2").await?.is_some());
        assert!(get_postprocess_job(&db, "job-vis-null").await?.is_some());

        // Visibility change: movie -> adult hides job-vis-2; adult -> tv restores it.
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE catalog_items SET kind = ' Adult ' WHERE id = 'cat-flip'",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await?;
        assert!(get_postprocess_job(&db, "job-vis-2").await?.is_none());
        let after_hide = list_postprocess_jobs_filtered(&db, None, None, None, 50, 0).await?;
        let after_hide_ids: Vec<&str> = after_hide.iter().map(|j| j.id.as_str()).collect();
        assert_eq!(after_hide_ids, vec!["job-vis-1", "job-vis-null"]);

        db.with_conn(|conn| {
            conn.execute(
                "UPDATE catalog_items SET kind = 'tv' WHERE id = 'cat-flip'",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await?;
        assert!(get_postprocess_job(&db, "job-vis-2").await?.is_some());

        // Internal claim & lease recovery semantics remain intact.
        let claimed = claim_next_postprocess_job(&db, &["subtitles"], "boot-vis", 30, Utc::now())
            .await?
            .expect("claimable job exists");
        assert_eq!(claimed.id, "job-restricted-direct");
        let recovered = recover_stale_postprocess_leases(
            &db,
            "boot-vis-other",
            Utc::now() + ChronoDuration::minutes(5),
            true,
        )
        .await?;
        assert_eq!(recovered, 1);

        Ok(())
    }

    #[tokio::test]
    async fn counts_and_attention_first_ordering_and_status_filters_exclude_restricted(
    ) -> Result<()> {
        let db = Database::open_in_memory()?;
        let t_old = "2026-12-20T00:00:00Z";
        let t_new = "2026-12-25T12:00:00Z";

        db.with_conn(move |conn| {
            for (cid, kind) in [("cat-pub", "movie"), ("cat-adult", "adult")] {
                conn.execute(
                    "INSERT INTO catalog_items (id, kind, title, year, external_id, monitored, quality_profile, root_path, status, metadata_json, created_at, updated_at)
                     VALUES (?1, ?2, ?1, NULL, NULL, 1, 'default', '/tmp/media', 'available', '{}', ?3, ?3)",
                    params![cid, kind, t_old],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            }
            conn.execute(
                "INSERT INTO media_files (id, catalog_item_id, path, size_bytes, dev, ino, quality_label, score, source_info_hash, imported_at, superseded)
                 VALUES ('file-adult', 'cat-adult', '/tmp/media/adult.mkv', 1024, 1, 1, '1080p', 0, NULL, ?1, 0)",
                params![t_old],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;

            let rows = [
                ("j-succ-new", Some("cat-pub"), None, "succeeded", 99i32, t_new),
                ("j-running", Some("cat-pub"), None, "running", 10, t_old),
                ("j-retry", Some("cat-pub"), None, "retry_wait", 10, t_old),
                ("j-queued", Some("cat-pub"), None, "queued", 10, t_old),
                ("j-planned", Some("cat-pub"), None, "planned", 10, t_old),
                ("j-dl", Some("cat-pub"), None, "dead_letter", 10, t_old),
                ("j-blocked", Some("cat-pub"), None, "blocked", 10, t_old),
                ("j-cancelled", Some("cat-pub"), None, "cancelled", 10, t_old),
                ("j-restr-cat", Some("cat-adult"), None, "dead_letter", 99, t_new),
                ("j-restr-file", None, Some("file-adult"), "blocked", 99, t_new),
            ];
            for (id, cid, fid, status, prio, ts) in rows {
                conn.execute(
                    "INSERT INTO postprocess_jobs (
                        id, module_id, catalog_item_id, media_file_id, job_kind, status,
                        priority, attempts, max_attempts, next_run_at,
                        inode_lock_checked, dry_run, detail_json, result_json, created_at, updated_at
                     ) VALUES (?1, 'subtitles', ?2, ?3, 'subtitle_fetch', ?4, ?5, 0, 5, ?6, 1, 0, '{}', '{}', ?6, ?6)",
                    params![id, cid, fid, status, prio, ts],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            }
            Ok(())
        })
        .await?;

        let counts = count_visible_postprocess_jobs(&db).await?;
        assert_eq!(
            counts,
            PostProcessJobCounts {
                total: 8,
                running: 1,
                queued: 2,
                retry_wait: 1,
                failed: 2,
                dead_letter: 1,
                blocked: 1,
                done: 2,
            }
        );

        let all = list_postprocess_jobs_filtered(&db, None, None, None, 50, 0).await?;
        let all_ids: Vec<&str> = all.iter().map(|j| j.id.as_str()).collect();
        assert_eq!(
            all_ids,
            vec![
                "j-running",
                "j-retry",
                "j-queued",
                "j-planned",
                "j-dl",
                "j-blocked",
                "j-succ-new",
                "j-cancelled",
            ]
        );

        let failed = list_postprocess_jobs_filtered(
            &db,
            None,
            Some("dead_letter,blocked,failed,error"),
            None,
            50,
            0,
        )
        .await?;
        let failed_ids: Vec<&str> = failed.iter().map(|j| j.id.as_str()).collect();
        assert_eq!(failed_ids.len(), 2);
        assert!(failed_ids.contains(&"j-dl"));
        assert!(failed_ids.contains(&"j-blocked"));

        assert!(list_postprocess_jobs_filtered(
            &db,
            None,
            Some("dead_letter;DROP TABLE"),
            None,
            50,
            0
        )
        .await?
        .is_empty());
        assert!(
            list_postprocess_jobs_filtered(&db, None, Some("a,b,c,d,e,f,g,h,i"), None, 50, 0)
                .await?
                .is_empty()
        );
        assert!(
            list_postprocess_jobs_filtered(&db, None, Some(" , "), None, 50, 0)
                .await?
                .is_empty()
        );

        Ok(())
    }

    #[tokio::test]
    async fn recipe_parent_is_protected_against_force_requeue_cross_payload_and_prune() -> Result<()>
    {
        let db = Database::open_in_memory()?;
        let now_s = fmt_utc(Utc::now());
        db.with_conn({
            let now_s = now_s.clone();
            move |conn| {
                conn.execute(
                    "INSERT INTO catalog_items (id, kind, title, year, external_id, monitored, quality_profile, root_path, status, metadata_json, created_at, updated_at)
                     VALUES ('cat-1', 'movie', 'Title cat-1', NULL, NULL, 1, 'default', '/tmp/media', 'available', '{}', ?1, ?1)",
                    params![now_s],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                conn.execute(
                    "INSERT INTO media_files (id, catalog_item_id, path, size_bytes, dev, ino, quality_label, score, source_info_hash, imported_at, superseded)
                     VALUES ('file-1', 'cat-1', '/tmp/media/file-1.mkv', 1024, 1, 1, '1080p', 0, NULL, ?1, 0)",
                    params![now_s],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            }
        })
        .await?;
        let recipe_detail = json!({
            "recipe": {
                "version": 1,
                "steps": [
                    { "id": "min", "op": "min_bytes", "bytes": 10, "after": [] },
                    { "id": "run", "op": "dispatch", "after": ["min"] }
                ]
            }
        });

        let mut planned = EnqueuePostprocessJob::new(
            "job-recipe-prot",
            "subtitles",
            PostProcessJobKind::SubtitleFetch,
            true,
        );
        planned.catalog_item_id = Some("cat-1".into());
        planned.media_file_id = Some("file-1".into());
        planned.detail_json = recipe_detail.clone();
        let inserted = enqueue_or_requeue_postprocess_job(&db, &planned).await?;
        assert_eq!(inserted.status, PostProcessJobStatus::Planned);

        // Exact idempotent coalesce on planned job succeeds.
        let coalesced_planned = enqueue_or_requeue_postprocess_job(&db, &planned).await?;
        assert_eq!(coalesced_planned.status, PostProcessJobStatus::Planned);

        // Planned-to-identical-live upgrade succeeds when no prior attempt exists.
        let mut live = planned.clone();
        live.dry_run = false;
        let upgraded = enqueue_or_requeue_postprocess_job(&db, &live).await?;
        assert_eq!(upgraded.status, PostProcessJobStatus::Queued);
        assert!(!upgraded.dry_run);

        // force_requeue is rejected on recipe jobs.
        let mut forced = live.clone();
        forced.force_requeue = true;
        let force_err = enqueue_or_requeue_postprocess_job(&db, &forced)
            .await
            .unwrap_err();
        assert!(matches!(force_err, MonarrError::Policy(_)), "{force_err}");

        // Cross-payload / ID reuse is rejected.
        let mut other_file = live.clone();
        other_file.media_file_id = Some("file-2".into());
        let cross_err = enqueue_or_requeue_postprocess_job(&db, &other_file)
            .await
            .unwrap_err();
        assert!(matches!(cross_err, MonarrError::Policy(_)), "{cross_err}");

        // Unchanged payload re-enqueue and manual retry both respect persisted _recipe_state.
        let detail_with_state = json!({
            "recipe": recipe_detail["recipe"].clone(),
            "_recipe_state": {
                "version": 1,
                "source_sha256": "deadbeef",
                "steps": [
                    { "id": "min", "outcome": "passed" },
                    { "id": "run", "outcome": "claimed" }
                ]
            }
        });
        let detail_with_state_s = serde_json::to_string(&detail_with_state)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        db.with_conn({
            let detail_with_state_s = detail_with_state_s.clone();
            move |conn| {
                conn.execute(
                    "UPDATE postprocess_jobs
                     SET status = 'dead_letter', detail_json = ?1
                     WHERE id = 'job-recipe-prot'",
                    params![detail_with_state_s],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            }
        })
        .await?;

        let unchanged_live = enqueue_or_requeue_postprocess_job(&db, &live).await?;
        assert_eq!(unchanged_live.status, PostProcessJobStatus::DeadLetter);
        assert_eq!(
            unchanged_live.detail_json["_recipe_state"],
            detail_with_state["_recipe_state"]
        );

        let manual_err = retry_postprocess_job_manual(&db, "job-recipe-prot")
            .await
            .unwrap_err();
        assert!(matches!(manual_err, MonarrError::Policy(_)), "{manual_err}");
        let after_manual = get_postprocess_job(&db, "job-recipe-prot")
            .await?
            .expect("recipe job still exists");
        assert_eq!(after_manual.status, PostProcessJobStatus::DeadLetter);
        assert_eq!(
            after_manual.detail_json["_recipe_state"],
            detail_with_state["_recipe_state"]
        );

        // Mark recipe job as blocked in the past and verify prune_old_postprocess_jobs preserves it
        // while pruning non-recipe terminal jobs.
        let old_s = fmt_utc(Utc::now() - ChronoDuration::days(30));
        db.with_conn({
            let old_s = old_s.clone();
            move |conn| {
                conn.execute(
                    "UPDATE postprocess_jobs
                     SET status = 'blocked', updated_at = ?1
                     WHERE id = 'job-recipe-prot'",
                    params![old_s],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                conn.execute(
                    "INSERT INTO postprocess_jobs (
                        id, module_id, catalog_item_id, media_file_id, job_kind, status,
                        priority, attempts, max_attempts, next_run_at,
                        inode_lock_checked, dry_run, detail_json, result_json, created_at, updated_at
                     ) VALUES ('job-non-recipe-old', 'subtitles', NULL, NULL, 'subtitle_fetch', 'blocked', 50, 1, 3, ?1, 1, 0, '{}', '{}', ?1, ?1)",
                    params![old_s],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            }
        })
        .await?;

        let pruned = prune_old_postprocess_jobs(&db, 7, 50).await?;
        assert_eq!(pruned, 1);
        assert!(get_postprocess_job(&db, "job-recipe-prot").await?.is_some());
        assert!(get_postprocess_job(&db, "job-non-recipe-old")
            .await?
            .is_none());

        Ok(())
    }

    #[tokio::test]
    async fn w09_legacy_planned_statuses_never_queue_or_mass_activate_and_dedup_keys_apply(
    ) -> Result<()> {
        let db = Database::open_in_memory()?;

        // Unknown / legacy status strings must never silently parse into `Queued`.
        assert_eq!(
            PostProcessJobStatus::parse("planned_copy_on_write"),
            PostProcessJobStatus::Planned
        );
        assert_eq!(
            PostProcessJobStatus::parse("dry_run_copy_on_write"),
            PostProcessJobStatus::Planned
        );
        assert_eq!(
            PostProcessJobStatus::parse("queued_in_place"),
            PostProcessJobStatus::Blocked
        );
        assert_eq!(
            PostProcessJobStatus::parse("totally_unknown_status"),
            PostProcessJobStatus::Blocked
        );
        assert!(PostProcessJobStatus::parse_strict("planned_copy_on_write").is_none());

        // Seed legacy `planned_copy_on_write` row.
        let now_s = fmt_utc(Utc::now());
        db.with_conn({
            let now_s = now_s.clone();
            move |conn| {
                conn.execute(
                    "INSERT INTO postprocess_jobs (
                        id, module_id, catalog_item_id, media_file_id, job_kind, status,
                        priority, attempts, max_attempts, next_run_at,
                        inode_lock_checked, dry_run, detail_json, result_json, created_at, updated_at
                     ) VALUES ('legacy-tdarr-1', 'transcode', NULL, NULL, 'transcode', 'planned_copy_on_write', 50, 0, 5, ?1, 1, 1, '{}', '{}', ?1, ?1)",
                    params![now_s],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            }
        })
        .await?;

        // Claim must NEVER pick up legacy planned row; explicit live enqueue refuses legacy ID activation.
        assert!(
            claim_next_postprocess_job(&db, &["transcode"], "boot-test", 30, Utc::now())
                .await?
                .is_none()
        );
        let err = enqueue_or_requeue_postprocess_job(
            &db,
            &EnqueuePostprocessJob::new(
                "legacy-tdarr-1",
                "transcode",
                PostProcessJobKind::Transcode,
                false,
            ),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)), "{err}");

        // Deduplication by (source_revision, operation, policy_or_recipe_revision):
        let spec_a =
            EnqueuePostprocessJob::new("pp-a", "transcode", PostProcessJobKind::Transcode, false)
                .with_dedup_identity("sha-v1", "transcode:copy_on_write", "hevc-pol-v1");
        let first = enqueue_or_requeue_postprocess_job(&db, &spec_a).await?;
        let dup = enqueue_or_requeue_postprocess_job(
            &db,
            &EnqueuePostprocessJob::new(
                "pp-a-dup",
                "transcode",
                PostProcessJobKind::Transcode,
                false,
            )
            .with_dedup_identity("sha-v1", "transcode:copy_on_write", "hevc-pol-v1"),
        )
        .await?;
        assert_eq!(dup.id, first.id);

        // Changed policy revision or source revision creates a distinct job.
        let diff_policy = enqueue_or_requeue_postprocess_job(
            &db,
            &EnqueuePostprocessJob::new("pp-b", "transcode", PostProcessJobKind::Transcode, false)
                .with_dedup_identity("sha-v1", "transcode:copy_on_write", "av1-pol-v2"),
        )
        .await?;
        assert_ne!(diff_policy.id, first.id);

        let diff_rev = enqueue_or_requeue_postprocess_job(
            &db,
            &EnqueuePostprocessJob::new("pp-c", "transcode", PostProcessJobKind::Transcode, false)
                .with_dedup_identity("sha-v2", "transcode:copy_on_write", "hevc-pol-v1"),
        )
        .await?;
        assert_ne!(diff_rev.id, first.id);
        Ok(())
    }

    #[tokio::test]
    async fn w09_expired_lease_and_duplicate_completion_rejected_at_commit() -> Result<()> {
        let db = Database::open_in_memory()?;
        enqueue_or_requeue_postprocess_job(
            &db,
            &EnqueuePostprocessJob::new(
                "job-exp-commit",
                "subtitles",
                PostProcessJobKind::SubtitleFetch,
                false,
            ),
        )
        .await?;
        let claimed = claim_next_postprocess_job(&db, &["subtitles"], "boot-exp", 60, Utc::now())
            .await?
            .expect("claimed");
        let owner = claimed.lease_owner.clone().unwrap();

        // Force lease expiration in SQLite BEFORE reaper runs.
        let past_s = fmt_utc(Utc::now() - ChronoDuration::seconds(10));
        db.with_conn({
            let past_s = past_s.clone();
            move |conn| {
                conn.execute(
                    "UPDATE postprocess_jobs SET lease_expires_at = ?1 WHERE id = 'job-exp-commit'",
                    params![past_s],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            }
        })
        .await?;

        // Renewal and completion MUST fail closed at commit once lease_expires_at <= now.
        assert!(
            !renew_postprocess_lease(
                &db,
                "job-exp-commit",
                &owner,
                Utc::now() + ChronoDuration::seconds(60)
            )
            .await?
        );
        assert!(
            !complete_postprocess_job(
                &db,
                "job-exp-commit",
                Some(&owner),
                PostprocessCompletion::Succeeded {
                    result_json: json!({ "stale": true })
                },
            )
            .await?
        );

        // Fresh claim completes once, then duplicate completion fails closed.
        assert_eq!(
            recover_stale_postprocess_leases(&db, "boot-other", Utc::now(), true).await?,
            1
        );
        let reclaimed = claim_next_postprocess_job(
            &db,
            &["subtitles"],
            "boot-live",
            60,
            Utc::now() + ChronoDuration::seconds(120),
        )
        .await?
        .expect("reclaimed");
        let owner2 = reclaimed.lease_owner.clone().unwrap();
        assert!(
            complete_postprocess_job(
                &db,
                "job-exp-commit",
                Some(&owner2),
                PostprocessCompletion::Succeeded {
                    result_json: json!({ "ok": true })
                },
            )
            .await?
        );
        // Duplicate completion with or without owner must return false without changing result.
        assert!(
            !complete_postprocess_job(
                &db,
                "job-exp-commit",
                Some(&owner2),
                PostprocessCompletion::Succeeded {
                    result_json: json!({ "ok": "dup" })
                },
            )
            .await?
        );
        assert!(
            !complete_postprocess_job(
                &db,
                "job-exp-commit",
                None,
                PostprocessCompletion::Succeeded {
                    result_json: json!({ "ok": "dup2" })
                },
            )
            .await?
        );
        let row = get_postprocess_job(&db, "job-exp-commit").await?.unwrap();
        assert_eq!(row.result_json, json!({ "ok": true }));
        Ok(())
    }

    #[tokio::test]
    async fn w09_accepted_work_stays_discoverable_past_broadcast_lag() -> Result<()> {
        struct LagHandler;
        #[async_trait]
        impl PostProcessJobHandler for LagHandler {
            fn module_id(&self) -> &'static str {
                "subtitles"
            }
            fn job_kinds(&self) -> &'static [&'static str] {
                &["subtitle_fetch"]
            }
            fn is_enabled(&self) -> bool {
                true
            }
            async fn execute(&self, _ctx: &JobContext, _job: &PostProcessJobRecord) -> JobOutcome {
                JobOutcome::Succeeded {
                    result_json: json!({ "ok": true }),
                }
            }
        }

        let db = Database::open_in_memory()?;
        let events = EventBus::default();
        let worker = Arc::new(
            PostProcessWorker::new(
                db.clone(),
                PostProcessWorkerConfig {
                    poll_interval_secs: 60,
                    ..Default::default()
                },
                SharedAdmissionController::detect(),
                ContainerMemoryBudget::from_cgroup_limit(None),
            )
            .with_events(events.clone()),
        );
        worker.register_handler(Arc::new(LagHandler));

        let cancel = CancellationToken::new();
        let w_run = Arc::clone(&worker);
        let c_run = cancel.clone();
        let handle = tokio::spawn(async move { w_run.run(c_run).await });

        // Let the worker consume initial poll_tick and park inside select! (`poll_interval = 60s`).
        tokio::time::sleep(Duration::from_millis(50)).await;

        enqueue_or_requeue_postprocess_job(
            &db,
            &EnqueuePostprocessJob::new(
                "job-lag-discover",
                "subtitles",
                PostProcessJobKind::SubtitleFetch,
                false,
            ),
        )
        .await?;

        // Overflow EventBus broadcast buffer without calling `notify_wakeup`: `RecvError::Lagged`
        // must reconcile and wake the DB loop immediately (well under the 60s poll interval).
        for i in 0..600 {
            events.publish(MonarrEvent::NotificationDispatched {
                channel: "flood".into(),
                event_kind: format!("flood-{i}"),
                dry_run: true,
                tier: None,
                severity: None,
                at: Utc::now(),
            });
        }

        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(row) = get_postprocess_job(&db, "job-lag-discover").await? {
                if row.status == PostProcessJobStatus::Succeeded {
                    break;
                }
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for lag discovery"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        cancel.cancel();
        let _ = handle.await;
        Ok(())
    }

    #[tokio::test]
    async fn claim_next_postprocess_job_uses_active_partial_index_without_temp_btree() -> Result<()>
    {
        let db = Database::open_in_memory()?;
        let now = Utc::now();
        let past_s = fmt_utc(now - ChronoDuration::minutes(5));
        let now_s = fmt_utc(now);

        db.with_conn(move |conn| {
            let tx = conn
                .unchecked_transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            {
                let mut ins = tx
                    .prepare(
                        "INSERT INTO postprocess_jobs
                         (id, module_id, job_kind, status, priority, attempts, max_attempts,
                          next_run_at, inode_lock_checked, dry_run, detail_json, result_json,
                          created_at, updated_at)
                         VALUES (?1, 'subtitles', 'subtitle_fetch', ?2, ?3, 0, 5, ?4, 1, 0, '{}', '{}', ?5, ?6)",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                for i in 0..5_000usize {
                    ins.execute(params![
                        format!("hist-{i:05}"),
                        "succeeded",
                        100i64,
                        &past_s,
                        format!("2026-01-01T00:00:{:02}Z", i % 60),
                        &now_s,
                    ])
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                }
                ins.execute(params![
                    "due-low",
                    "queued",
                    40i64,
                    &past_s,
                    "2026-01-02T00:00:00Z",
                    &now_s,
                ])
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                ins.execute(params![
                    "due-high",
                    "retry_wait",
                    80i64,
                    &past_s,
                    "2026-01-02T00:00:05Z",
                    &now_s,
                ])
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            }
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))?;

            let mut eqp = conn
                .prepare(
                    "EXPLAIN QUERY PLAN
                     UPDATE postprocess_jobs
                     SET status = 'running'
                     WHERE id = CASE WHEN EXISTS (
                         SELECT 1 FROM postprocess_jobs INDEXED BY idx_postprocess_jobs_ready_module
                         WHERE module_id IN (?4) AND status IN ('queued', 'retry_wait')
                           AND dry_run = 0 AND next_run_at <= ?1
                     ) THEN (
                         SELECT cand.id FROM postprocess_jobs cand INDEXED BY idx_postprocess_jobs_claim_due_active
                         WHERE cand.status IN ('queued', 'retry_wait')
                           AND cand.dry_run = 0
                           AND cand.next_run_at <= ?1
                           AND cand.module_id IN (?4)
                         ORDER BY cand.priority DESC, cand.created_at ASC
                         LIMIT 1
                     ) END",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let plan = eqp
                .query_map(
                    params![now_s, "owner", now_s, "subtitles"],
                    |r| r.get::<_, String>(3),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(|e| MonarrError::Database(e.to_string()))?
                .join(" | ");
            assert!(
                plan.contains("idx_postprocess_jobs_ready_module")
                    && plan.contains("idx_postprocess_jobs_claim_due_active")
                    && !plan.contains("TEMP B-TREE"),
                "unexpected claim plan: {plan}"
            );
            Ok(())
        })
        .await?;

        let first = claim_next_postprocess_job(&db, &["subtitles"], "boot-test", 60, now)
            .await?
            .expect("expected due-high");
        assert_eq!(first.id, "due-high");
        let second = claim_next_postprocess_job(&db, &["subtitles"], "boot-test", 60, now)
            .await?
            .expect("expected due-low");
        assert_eq!(second.id, "due-low");
        let third = claim_next_postprocess_job(&db, &["subtitles"], "boot-test", 60, now).await?;
        assert!(third.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn restricted_kind_jobs_return_not_found_on_retry_and_cancel() -> Result<()> {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("restricted.db")).unwrap();
        let now_s = fmt_utc(Utc::now());
        db.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO catalog_items (id, kind, title, monitored, quality_profile, root_path, status, metadata_json, created_at, updated_at)
                 VALUES ('ci-adult', 'adult', 'Restricted', 1, 'default', '/adult', 'available', '{}', ?1, ?1)",
                params![now_s],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            conn.execute(
                "INSERT INTO postprocess_jobs (id, module_id, catalog_item_id, job_kind, status, dry_run, detail_json, result_json, created_at, updated_at)
                 VALUES ('job-adult-dead', 'subtitles', 'ci-adult', 'subtitle_fetch', 'dead_letter', 0, '{\"secret\":\"nope\"}', '{}', ?1, ?1),
                        ('job-adult-done', 'subtitles', 'ci-adult', 'subtitle_fetch', 'succeeded', 0, '{\"secret\":\"nope\"}', '{\"ok\":true}', ?1, ?1)",
                params![now_s],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await?;

        assert!(matches!(
            retry_postprocess_job_manual(&db, "job-adult-dead").await,
            Err(MonarrError::NotFound(_))
        ));
        assert!(matches!(
            retry_postprocess_job_manual(&db, "job-adult-done").await,
            Err(MonarrError::NotFound(_))
        ));
        assert!(matches!(
            cancel_postprocess_job(&db, "job-adult-dead").await,
            Err(MonarrError::NotFound(_))
        ));
        assert!(matches!(
            cancel_postprocess_job(&db, "job-adult-done").await,
            Err(MonarrError::NotFound(_))
        ));

        let statuses: (String, String) = db
            .with_conn(|conn| {
                let s1: String = conn
                    .query_row(
                        "SELECT status FROM postprocess_jobs WHERE id = 'job-adult-dead'",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let s2: String = conn
                    .query_row(
                        "SELECT status FROM postprocess_jobs WHERE id = 'job-adult-done'",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok((s1, s2))
            })
            .await?;
        assert_eq!(statuses, ("dead_letter".into(), "succeeded".into()));
        Ok(())
    }

    #[tokio::test]
    async fn graceful_shutdown_requeues_non_succeeded_job_without_burning_attempts() -> Result<()> {
        struct CancelFailHandler;
        #[async_trait]
        impl PostProcessJobHandler for CancelFailHandler {
            fn module_id(&self) -> &'static str {
                "subtitles"
            }
            fn job_kinds(&self) -> &'static [&'static str] {
                &["subtitle_fetch"]
            }
            async fn execute(&self, ctx: &JobContext, _job: &PostProcessJobRecord) -> JobOutcome {
                ctx.cancel.cancelled().await;
                JobOutcome::PermanentFail {
                    reason: "Caption job cancelled.".into(),
                }
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("shutdown.db")).unwrap();
        let worker = PostProcessWorker::new(
            db.clone(),
            PostProcessWorkerConfig::default(),
            SharedAdmissionController::detect(),
            ContainerMemoryBudget::from_cgroup_limit(None),
        );
        worker.register_handler(Arc::new(CancelFailHandler));

        let spec = EnqueuePostprocessJob::new(
            "job-shutdown-cap",
            "subtitles",
            PostProcessJobKind::SubtitleFetch,
            false,
        );
        worker.enqueue(&spec).await?;

        let root_cancel = CancellationToken::new();
        let trigger = root_cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            trigger.cancel();
        });
        assert!(worker.process_once(&root_cancel).await?);

        let after = get_postprocess_job(&db, "job-shutdown-cap")
            .await?
            .expect("job row");
        assert_eq!(after.status, PostProcessJobStatus::Queued);
        assert_eq!(after.attempts, 0);
        Ok(())
    }

    #[tokio::test]
    async fn disabling_module_mid_job_preempts_and_requeues_promptly() -> Result<()> {
        struct TogglePendingHandler {
            enabled: Arc<AtomicBool>,
        }
        #[async_trait]
        impl PostProcessJobHandler for TogglePendingHandler {
            fn module_id(&self) -> &'static str {
                "subtitles"
            }
            fn job_kinds(&self) -> &'static [&'static str] {
                &["subtitle_fetch"]
            }
            fn is_enabled(&self) -> bool {
                self.enabled.load(Ordering::Acquire)
            }
            fn default_timeout(&self) -> Duration {
                Duration::from_secs(60)
            }
            async fn execute(&self, _ctx: &JobContext, _job: &PostProcessJobRecord) -> JobOutcome {
                std::future::pending::<JobOutcome>().await
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("disable.db")).unwrap();
        let enabled = Arc::new(AtomicBool::new(true));
        let worker = PostProcessWorker::new(
            db.clone(),
            PostProcessWorkerConfig::default(),
            SharedAdmissionController::detect(),
            ContainerMemoryBudget::from_cgroup_limit(None),
        );
        worker.register_handler(Arc::new(TogglePendingHandler {
            enabled: Arc::clone(&enabled),
        }));

        let spec = EnqueuePostprocessJob::new(
            "job-disable-preempt",
            "subtitles",
            PostProcessJobKind::SubtitleFetch,
            false,
        );
        worker.enqueue(&spec).await?;

        let started = std::time::Instant::now();
        let flag = Arc::clone(&enabled);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            flag.store(false, Ordering::Release);
        });
        let cancel = CancellationToken::new();
        assert!(worker.process_once(&cancel).await?);
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "expected prompt preemption, took {:?}",
            started.elapsed()
        );

        let after = get_postprocess_job(&db, "job-disable-preempt")
            .await?
            .expect("job row");
        assert_eq!(after.status, PostProcessJobStatus::Queued);
        assert_eq!(after.attempts, 0);
        Ok(())
    }

    #[tokio::test]
    async fn empty_handler_capabilities_fail_closed_for_required_capability() -> Result<()> {
        struct NoCapHandler;
        #[async_trait]
        impl PostProcessJobHandler for NoCapHandler {
            fn module_id(&self) -> &'static str {
                "subtitles"
            }
            fn job_kinds(&self) -> &'static [&'static str] {
                &["subtitle_fetch"]
            }
            async fn execute(&self, _ctx: &JobContext, _job: &PostProcessJobRecord) -> JobOutcome {
                JobOutcome::Succeeded {
                    result_json: json!({ "ran": true }),
                }
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("nocap.db")).unwrap();
        let worker = PostProcessWorker::new(
            db.clone(),
            PostProcessWorkerConfig::default(),
            SharedAdmissionController::detect(),
            ContainerMemoryBudget::from_cgroup_limit(None),
        );
        worker.register_handler(Arc::new(NoCapHandler));

        let spec = EnqueuePostprocessJob::new(
            "job-needs-gpu",
            "subtitles",
            PostProcessJobKind::SubtitleFetch,
            false,
        )
        .with_stage_provenance(&StageProvenance::new().with_worker_capability("gpu-nvenc"))?;
        worker.enqueue(&spec).await?;

        let cancel = CancellationToken::new();
        assert!(worker.process_once(&cancel).await?);
        let after = get_postprocess_job(&db, "job-needs-gpu")
            .await?
            .expect("job row");
        assert_eq!(after.status, PostProcessJobStatus::Blocked);
        Ok(())
    }

    #[tokio::test]
    async fn plex_deferral_honors_force_and_pruner_preserves_deps_and_julianday_leases(
    ) -> Result<()> {
        struct DeferrableHandler;
        #[async_trait]
        impl PostProcessJobHandler for DeferrableHandler {
            fn module_id(&self) -> &'static str {
                "subtitles"
            }
            fn job_kinds(&self) -> &'static [&'static str] {
                &["subtitle_fetch"]
            }
            fn defer_during_plex_streams(&self) -> bool {
                true
            }
            async fn execute(&self, _ctx: &JobContext, _job: &PostProcessJobRecord) -> JobOutcome {
                JobOutcome::Succeeded {
                    result_json: json!({ "ok": true }),
                }
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("p209.db")).unwrap();
        let worker = PostProcessWorker::new(
            db.clone(),
            PostProcessWorkerConfig::default(),
            SharedAdmissionController::detect(),
            ContainerMemoryBudget::from_cgroup_limit(None),
        )
        .with_plex_deferral(Arc::new(|| true));
        worker.register_handler(Arc::new(DeferrableHandler));

        worker
            .enqueue(&EnqueuePostprocessJob::new(
                "job-normal",
                "subtitles",
                PostProcessJobKind::SubtitleFetch,
                false,
            ))
            .await?;
        let cancel = CancellationToken::new();
        assert!(!worker.process_once(&cancel).await?);

        let mut forced = EnqueuePostprocessJob::new(
            "job-forced",
            "subtitles",
            PostProcessJobKind::SubtitleFetch,
            false,
        );
        forced.detail_json = json!({ "force_during_streams": true });
        worker.enqueue(&forced).await?;
        assert!(worker.process_once(&cancel).await?);
        assert_eq!(
            get_postprocess_job(&db, "job-forced")
                .await?
                .unwrap()
                .status,
            PostProcessJobStatus::Succeeded
        );
        assert_eq!(
            get_postprocess_job(&db, "job-normal")
                .await?
                .unwrap()
                .status,
            PostProcessJobStatus::Queued
        );

        // Pruner preserves old succeeded prerequisite referenced by queued dependent.
        let old_s = fmt_utc(Utc::now() - ChronoDuration::days(120));
        db.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO postprocess_jobs (id, module_id, job_kind, status, dry_run, detail_json, result_json, created_at, updated_at)
                 VALUES ('prereq-old', 'subtitles', 'subtitle_fetch', 'succeeded', 0, '{}', '{}', ?1, ?1),
                        ('unreffed-old', 'subtitles', 'subtitle_fetch', 'succeeded', 0, '{}', '{}', ?1, ?1)",
                params![old_s],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await?;
        let dep = EnqueuePostprocessJob::new(
            "job-dep",
            "subtitles",
            PostProcessJobKind::SubtitleFetch,
            false,
        )
        .with_stage_provenance(&StageProvenance::new().with_depends_on(["prereq-old"]))?;
        worker.enqueue(&dep).await?;
        let _ = prune_old_postprocess_jobs(&db, 7, 50).await?;
        assert!(get_postprocess_job(&db, "prereq-old").await?.is_some());
        assert!(get_postprocess_job(&db, "unreffed-old").await?.is_none());

        // julianday() recovers lease whose offset timestamp sorts lexicographically greater than UTC now.
        db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO postprocess_jobs (id, module_id, job_kind, status, attempts, max_attempts, lease_owner, lease_expires_at, dry_run, detail_json, result_json, created_at, updated_at)
                 VALUES ('offset-lease', 'subtitles', 'subtitle_fetch', 'running', 1, 3, 'old-boot#1', '2026-01-01T00:00:00+05:00', 0, '{}', '{}', '2025-12-31T18:00:00Z', '2025-12-31T18:00:00Z')",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await?;
        let check_now = DateTime::parse_from_rfc3339("2025-12-31T20:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let recovered = recover_stale_postprocess_leases(&db, "new-boot", check_now, false).await?;
        assert_eq!(recovered, 1);
        assert_eq!(
            get_postprocess_job(&db, "offset-lease")
                .await?
                .unwrap()
                .status,
            PostProcessJobStatus::RetryWait
        );
        Ok(())
    }
}

#[cfg(test)]
mod recipe_tests;
