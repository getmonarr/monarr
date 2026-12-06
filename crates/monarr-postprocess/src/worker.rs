use async_trait::async_trait;
use chrono::{DateTime, Duration as ChronoDuration, SecondsFormat, Utc};
use monarr_core::config::PostProcessWorkerConfig;
use monarr_core::{
    EventBus, ModuleId, ModuleState, MonarrError, MonarrEvent, PostProcessJobKind, Result,
};
use monarr_db::rusqlite::{params, OptionalExtension, Row};
use monarr_db::Database;
use monarr_kernel::{
    AdmissionKind, AdmissionPermit, ContainerMemoryBudget, MemoryPressureLevel,
    MemoryPressureMonitor, ModuleRegistry, SharedAdmissionController,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

const MAX_BACKOFF_SECS: u64 = 6 * 3600;
const BASE_BACKOFF_SECS: u64 = 30;
const PROGRESS_THROTTLE_MS: u64 = 2_000;
const REAPER_INTERVAL_SECS: u64 = 60;
const SHUTDOWN_DRAIN_SECS: u64 = 10;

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

    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "planned" => Self::Planned,
            "queued" => Self::Queued,
            "running" => Self::Running,
            "retry_wait" => Self::RetryWait,
            "succeeded" | "done" | "completed" => Self::Succeeded,
            "dead_letter" | "failed" | "error" => Self::DeadLetter,
            "cancelled" | "canceled" => Self::Cancelled,
            "blocked" => Self::Blocked,
            _ => Self::Queued,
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
    pub job_id: String,
    pub cancel: CancellationToken,
    pub admission: SharedAdmissionController,
    pub budget: ContainerMemoryBudget,
    heavy_subprocess_sem: Arc<Semaphore>,
    last_progress_ms: Arc<AtomicU64>,
}

impl JobContext {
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
        update_postprocess_progress(&self.db, &self.job_id, &self.boot_id, &progress).await
    }
}

/// Handler trait implemented by each domain module (`subtitles`, `collections`, `feeds`, `transcode`, `integrity`).
#[async_trait]
pub trait PostProcessJobHandler: Send + Sync {
    fn module_id(&self) -> &'static str;
    fn job_kinds(&self) -> &'static [&'static str];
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
    let s = spec.clone();
    db.with_conn(move |conn| {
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

        let existing: Option<PostProcessJobRecord> = conn
            .query_row(
                &format!("SELECT {SELECT_JOB_COLUMNS} FROM postprocess_jobs WHERE id = ?1"),
                params![s.id],
                map_postprocess_job_row,
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))?;

        if let Some(cur) = existing {
            if cur.status.is_active() {
                return Ok(cur);
            }
            if !s.force_requeue {
                // Allow upgrading a planned dry-run job into a queued live job when dry_run flips false.
                if cur.status == PostProcessJobStatus::Planned && !s.dry_run {
                    conn.execute(
                        "UPDATE postprocess_jobs
                         SET status = 'queued',
                             dry_run = 0,
                             priority = ?2,
                             next_run_at = ?3,
                             detail_json = ?4,
                             updated_at = ?5
                         WHERE id = ?1",
                        params![s.id, s.priority, next_s, detail_s, now_s],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                } else {
                    return Ok(cur);
                }
            } else {
                conn.execute(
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
            conn.execute(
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

        conn.query_row(
            &format!("SELECT {SELECT_JOB_COLUMNS} FROM postprocess_jobs WHERE id = ?1"),
            params![s.id],
            map_postprocess_job_row,
        )
        .map_err(|e| MonarrError::Database(e.to_string()))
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
            &format!("SELECT {SELECT_JOB_COLUMNS} FROM postprocess_jobs WHERE id = ?1"),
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
    let st_f = status_filter.map(str::to_string);
    let item_f = item_filter.map(str::to_string);
    let lim = i64::try_from(limit.clamp(1, 500)).unwrap_or(100);
    let off = i64::try_from(offset).unwrap_or(0);

    db.with_conn(move |conn| {
        let mut clauses = Vec::new();
        let mut bind: Vec<monarr_db::rusqlite::types::Value> = Vec::new();
        if let Some(m) = mod_f {
            clauses.push(format!("module_id = ?{}", bind.len() + 1));
            bind.push(m.into());
        }
        if let Some(s) = st_f {
            clauses.push(format!("status = ?{}", bind.len() + 1));
            bind.push(s.into());
        }
        if let Some(i) = item_f {
            clauses.push(format!("catalog_item_id = ?{}", bind.len() + 1));
            bind.push(i.into());
        }
        let where_sql = if clauses.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", clauses.join(" AND "))
        };
        let lim_idx = bind.len() + 1;
        let off_idx = bind.len() + 2;
        bind.push(lim.into());
        bind.push(off.into());

        let sql = format!(
            "SELECT {SELECT_JOB_COLUMNS}
             FROM postprocess_jobs
             {where_sql}
             ORDER BY priority DESC, updated_at DESC, created_at ASC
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

/// Reclaim stale `running` leases whose `lease_expires_at < now` (or optionally owned by a dead `boot_id`).
pub async fn recover_stale_postprocess_leases(
    db: &Database,
    current_boot_id: &str,
    now: DateTime<Utc>,
    include_foreign_owners: bool,
) -> Result<usize> {
    let boot = current_boot_id.to_string();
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
                   AND (lease_expires_at IS NULL OR lease_expires_at < ?1 OR lease_owner IS NULL OR lease_owner != ?2)"
            } else {
                "SELECT id, attempts, max_attempts
                 FROM postprocess_jobs
                 WHERE status = 'running'
                   AND (lease_expires_at IS NULL OR lease_expires_at < ?1)"
            };
            let mut stmt = tx
                .prepare(sql)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let map_stale = |r: &Row<'_>| -> monarr_db::rusqlite::Result<(String, i32, i32)> {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            };
            let rows = if include_foreign_owners {
                stmt.query_map(params![now_s, boot], map_stale)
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
                let next_run =
                    now + ChronoDuration::from_std(backoff).unwrap_or_else(|_| ChronoDuration::seconds(30));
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
pub async fn claim_next_postprocess_job(
    db: &Database,
    eligible_modules: &[&str],
    boot_id: &str,
    lease_ttl_secs: i64,
    now: DateTime<Utc>,
) -> Result<Option<PostProcessJobRecord>> {
    if eligible_modules.is_empty() {
        return Ok(None);
    }
    let mods: Vec<String> = eligible_modules.iter().map(|s| (*s).to_string()).collect();
    let boot = boot_id.to_string();
    let now_s = fmt_utc(now);
    let expires_s = fmt_utc(now + ChronoDuration::seconds(lease_ttl_secs.max(10)));

    db.with_conn(move |conn| {
        let mut placeholders = Vec::with_capacity(mods.len());
        let mut bind: Vec<monarr_db::rusqlite::types::Value> = Vec::with_capacity(mods.len() + 3);
        bind.push(now_s.into());
        bind.push(boot.into());
        bind.push(expires_s.into());
        for m in mods {
            placeholders.push(format!("?{}", bind.len() + 1));
            bind.push(m.into());
        }
        let in_list = placeholders.join(", ");
        let sql = format!(
            "UPDATE postprocess_jobs
             SET status = 'running',
                 attempts = attempts + 1,
                 started_at = COALESCE(started_at, ?1),
                 lease_owner = ?2,
                 lease_expires_at = ?3,
                 updated_at = ?1
             WHERE id = (
                 SELECT id FROM postprocess_jobs
                 WHERE status IN ('queued', 'retry_wait')
                   AND dry_run = 0
                   AND next_run_at <= ?1
                   AND module_id IN ({in_list})
                 ORDER BY priority DESC, created_at ASC
                 LIMIT 1
             )
             RETURNING {SELECT_JOB_COLUMNS}"
        );

        let mut stmt = conn
            .prepare(&sql)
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

pub async fn renew_postprocess_lease(
    db: &Database,
    job_id: &str,
    boot_id: &str,
    new_expires_at: DateTime<Utc>,
) -> Result<bool> {
    let id = job_id.to_string();
    let boot = boot_id.to_string();
    let exp_s = fmt_utc(new_expires_at);
    let now_s = fmt_utc(Utc::now());

    db.with_conn(move |conn| {
        let updated = conn
            .execute(
                "UPDATE postprocess_jobs
                 SET lease_expires_at = ?3,
                     updated_at = ?4
                 WHERE id = ?1 AND status = 'running' AND lease_owner = ?2",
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
    boot_id: &str,
    result_json: &Value,
) -> Result<()> {
    let id = job_id.to_string();
    let boot = boot_id.to_string();
    let res_s =
        serde_json::to_string(result_json).map_err(|e| MonarrError::Database(e.to_string()))?;
    let now_s = fmt_utc(Utc::now());

    db.with_conn(move |conn| {
        conn.execute(
            "UPDATE postprocess_jobs
             SET result_json = ?3,
                 updated_at = ?4
             WHERE id = ?1 AND status = 'running' AND lease_owner = ?2",
            params![id, boot, res_s, now_s],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    })
    .await
}

pub async fn complete_postprocess_job(
    db: &Database,
    job_id: &str,
    boot_id: Option<&str>,
    completion: PostprocessCompletion,
) -> Result<bool> {
    let id = job_id.to_string();
    let boot = boot_id.map(str::to_string);
    let now_s = fmt_utc(Utc::now());

    db.with_conn(move |conn| {
        let owner_clause = if boot.is_some() {
            " AND lease_owner = ?4"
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
                     WHERE id = ?1{owner_clause}"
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
                         WHERE id = ?1 AND lease_owner = ?4"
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
        let updated = conn
            .execute(
                "UPDATE postprocess_jobs
                 SET status = 'queued',
                     dry_run = 0,
                     attempts = 0,
                     next_run_at = ?2,
                     started_at = NULL,
                     finished_at = NULL,
                     lease_owner = NULL,
                     lease_expires_at = NULL,
                     last_error = NULL,
                     updated_at = ?2
                 WHERE id = ?1",
                params![id, now_s],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        if updated == 0 {
            return Err(MonarrError::NotFound(format!(
                "postprocess job '{id}' not found"
            )));
        }
        conn.query_row(
            &format!("SELECT {SELECT_JOB_COLUMNS} FROM postprocess_jobs WHERE id = ?1"),
            params![id],
            map_postprocess_job_row,
        )
        .map_err(|e| MonarrError::Database(e.to_string()))
    })
    .await
}

pub async fn cancel_postprocess_job(db: &Database, job_id: &str) -> Result<PostProcessJobRecord> {
    let id = job_id.to_string();
    let now_s = fmt_utc(Utc::now());
    db.with_conn(move |conn| {
        let updated = conn
            .execute(
                "UPDATE postprocess_jobs
                 SET status = 'cancelled',
                     finished_at = COALESCE(finished_at, ?2),
                     lease_owner = NULL,
                     lease_expires_at = NULL,
                     updated_at = ?2
                 WHERE id = ?1 AND status NOT IN ('succeeded', 'cancelled')",
                params![id, now_s],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        if updated == 0 {
            let existing: Option<PostProcessJobRecord> = conn
                .query_row(
                    &format!("SELECT {SELECT_JOB_COLUMNS} FROM postprocess_jobs WHERE id = ?1"),
                    params![id],
                    map_postprocess_job_row,
                )
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            return existing
                .ok_or_else(|| MonarrError::NotFound(format!("postprocess job '{id}' not found")));
        }
        conn.query_row(
            &format!("SELECT {SELECT_JOB_COLUMNS} FROM postprocess_jobs WHERE id = ?1"),
            params![id],
            map_postprocess_job_row,
        )
        .map_err(|e| MonarrError::Database(e.to_string()))
    })
    .await
}

pub async fn prune_old_postprocess_jobs(
    db: &Database,
    retain_days: i64,
    max_rows: usize,
) -> Result<usize> {
    let cutoff_s = fmt_utc(Utc::now() - ChronoDuration::days(retain_days.max(1)));
    let keep = i64::try_from(max_rows.max(50)).unwrap_or(10_000);

    db.with_conn(move |conn| {
        let mut deleted = conn
            .execute(
                "DELETE FROM postprocess_jobs
                 WHERE status IN ('succeeded', 'dead_letter', 'cancelled', 'blocked')
                   AND updated_at < ?1",
                params![cutoff_s],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;

        deleted += conn
            .execute(
                "DELETE FROM postprocess_jobs
                 WHERE id IN (
                     SELECT id FROM postprocess_jobs
                     WHERE status IN ('succeeded', 'dead_letter', 'cancelled', 'blocked')
                     ORDER BY updated_at DESC
                     LIMIT -1 OFFSET ?1
                 )",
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
        if let Some(ref reg) = self.registry {
            if let Some(id) = ModuleId::parse(mod_id) {
                return reg.is_enabled_sync(id);
            }
        }
        true
    }

    fn has_any_enabled_handlers(&self) -> bool {
        let handlers_guard = match self.handlers.read() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        handlers_guard
            .keys()
            .any(|mod_id| self.is_module_enabled(mod_id))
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

    fn handle_bus_event(
        &self,
        ev: std::result::Result<MonarrEvent, tokio::sync::broadcast::error::RecvError>,
    ) {
        if let Ok(MonarrEvent::ModuleStateChanged { module, state, .. }) = ev {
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
                }
                _ => {}
            }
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
            if !self.is_module_enabled(mod_id) {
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

        let eligible_mods = self.collect_eligible_modules(false);
        if eligible_mods.is_empty() {
            return Ok(None);
        }
        let refs: Vec<&str> = eligible_mods.iter().map(String::as_str).collect();
        let ttl_secs = eligible_mods
            .iter()
            .filter_map(|m| self.handler_for(m))
            .map(|h| i64::try_from(h.lease_ttl().as_secs()).unwrap_or(90))
            .min()
            .unwrap_or(90);

        let Some(job) =
            claim_next_postprocess_job(&self.db, &refs, &self.boot_id, ttl_secs, Utc::now())
                .await?
        else {
            return Ok(None);
        };

        let Some(handler) = self.handler_for(&job.module_id) else {
            let _ = complete_postprocess_job(
                &self.db,
                &job.id,
                Some(&self.boot_id),
                PostprocessCompletion::DeadLetter {
                    error: format!("no handler registered for module '{}'", job.module_id),
                },
            )
            .await;
            return Ok(None);
        };

        let Some(mod_sem) = self.module_semaphore_for(&job.module_id) else {
            return Ok(None);
        };
        let Ok(mod_permit) = mod_sem.try_acquire_owned() else {
            // Rare race: requeue immediately without burning an attempt.
            let _ = complete_postprocess_job(
                &self.db,
                &job.id,
                Some(&self.boot_id),
                PostprocessCompletion::RetryWait {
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
                Some(&self.boot_id),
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
                &self.boot_id,
                Utc::now() + ChronoDuration::seconds(exact_ttl),
            )
            .await;
        }

        drop(global_permit);
        let global_permit = match Arc::clone(&self.global_sem).try_acquire_owned() {
            Ok(p) => p,
            Err(_) => {
                let _ = complete_postprocess_job(
                    &self.db,
                    &job.id,
                    Some(&self.boot_id),
                    PostprocessCompletion::RetryWait {
                        error: "global semaphore contended".to_string(),
                        next_run_at: Utc::now(),
                    },
                )
                .await;
                return Ok(None);
            }
        };

        Ok(Some((job, handler, global_permit, mod_permit)))
    }

    async fn requeue_without_burning_attempt(&self, job_id: &str) {
        let id = job_id.to_string();
        let boot = self.boot_id.clone();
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

    async fn execute_claimed_job(
        &self,
        job: PostProcessJobRecord,
        handler: Arc<dyn PostProcessJobHandler>,
        root_cancel: CancellationToken,
    ) {
        let job_cancel = self.token_for_module(&root_cancel, &job.module_id);
        let ctx = JobContext {
            db: self.db.clone(),
            boot_id: self.boot_id.clone(),
            job_id: job.id.clone(),
            cancel: job_cancel.clone(),
            admission: self.admission.clone(),
            budget: self.memory_monitor.budget().clone(),
            heavy_subprocess_sem: Arc::clone(&self.heavy_subprocess_sem),
            last_progress_ms: Arc::new(AtomicU64::new(0)),
        };

        let lease_ttl = handler.lease_ttl();
        let hb_interval = (lease_ttl / 3).max(Duration::from_secs(1));
        let hb_db = self.db.clone();
        let hb_job_id = job.id.clone();
        let hb_boot_id = self.boot_id.clone();
        let hb_cancel = job_cancel.clone();
        let hb_handle = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(hb_interval);
            ticker.tick().await;
            loop {
                tokio::select! {
                    _ = hb_cancel.cancelled() => break,
                    _ = ticker.tick() => {
                        let exp = Utc::now() + ChronoDuration::from_std(lease_ttl).unwrap_or_else(|_| ChronoDuration::seconds(90));
                        if let Ok(false) = renew_postprocess_lease(&hb_db, &hb_job_id, &hb_boot_id, exp).await {
                            break;
                        }
                    }
                }
            }
        });

        let timeout_dur = handler.timeout_for(&job);
        let aborted_by_disable = if !self.is_module_enabled(&job.module_id) {
            true
        } else {
            let exec_res = tokio::select! {
                biased;
                _ = job_cancel.cancelled(), if !root_cancel.is_cancelled() && !self.is_module_enabled(&job.module_id) => None,
                res = tokio::time::timeout(timeout_dur, handler.execute(&ctx, &job)) => Some(res),
            };
            match exec_res {
                None => true,
                Some(Ok(_))
                    if job_cancel.is_cancelled()
                        && !root_cancel.is_cancelled()
                        && !self.is_module_enabled(&job.module_id) =>
                {
                    true
                }
                Some(Ok(outcome)) => {
                    job_cancel.cancel();
                    let _ = hb_handle.await;
                    self.finalize_job_outcome(job, outcome).await;
                    return;
                }
                Some(Err(_)) => {
                    job_cancel.cancel();
                    let _ = hb_handle.await;
                    self.finalize_job_outcome(
                        job,
                        JobOutcome::Retry {
                            reason: format!("job timed out after {}s", timeout_dur.as_secs()),
                            retry_after: None,
                        },
                    )
                    .await;
                    return;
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
            self.requeue_without_burning_attempt(&job.id).await;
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
        if let Err(e) =
            complete_postprocess_job(&self.db, &job.id, Some(&self.boot_id), completion).await
        {
            warn!(job_id = %job.id, error = %e, "failed to persist postprocess job completion");
        }

        if is_terminal {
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
                        self.handle_bus_event(ev);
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
                    self.handle_bus_event(ev);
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
        worker.set_simulated_rss_bytes(None);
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
}
