//! Single-owner scheduling. Manual pauses remain transfer state. Time and space
//! gates only affect admission and cannot resume a user-paused group or file.
use super::*;
use chrono::DateTime;
use monarr_db::UsenetQueueIdentity;
use std::cmp::Reverse;
use std::time::Duration;

const RATE_KEY: &str = "usenet.native.body_pacing.v1";
const FREE_FLOOR: u64 = 16 * 1024 * 1024;
pub(super) const TIME_HOLD: &str = "scheduled_resume";

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub(super) struct GroupSchedule {
    pub priority: i32,
    pub resume_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct NativeGroupSchedule {
    pub info_hash: String,
    pub added_at: DateTime<Utc>,
    pub priority: i32,
    pub resume_at: Option<DateTime<Utc>>,
    pub eligible_at: Option<DateTime<Utc>>,
    pub space_blocked: bool,
    pub editable: bool,
    pub state: TransferState,
}

pub(super) fn validate(cfg: &UsenetConfig) -> Result<()> {
    if cfg.processing.encrypted_zip && cfg.processing.archive_bin != "monarr-archive" {
        return Err(MonarrError::Config(
            "encrypted ZIP requires the native archive worker".into(),
        ));
    }
    if cfg.speed_limit_bytes_per_second == Some(0)
        || cfg.propagation_delay_secs > 365 * 24 * 3600
        || (!cfg!(unix) && cfg.min_free_space_bytes.is_some())
    {
        return Err(MonarrError::Policy(
            "native Usenet needs positive speed, at most one year of propagation delay and Unix for disk reservations".into(),
        ));
    }
    Ok(())
}

impl JobRecord {
    // Administrative front jobs remain a separate admission class. NZBGet
    // append-to-top changes the displayed position, not the job's priority.
    fn initial_top(&self) -> bool {
        self.at_front
            || self.initial_sab_priority == Some(2)
            || self.duplicate.as_ref().is_some_and(|p| p.initial_top)
    }

    pub(super) fn initial_slot(&self) -> monarr_db::UsenetGroupSlot {
        monarr_db::UsenetGroupSlot {
            top: self.initial_top(),
            added_at: self.info.added_at,
            info_hash: self.info.info_hash.clone(),
        }
    }

    pub(super) fn queue_position(&self) -> QueuePosition<'_> {
        let (top, added_at, id) = match self.group_slot.as_ref() {
            Some(slot) => (slot.top, slot.added_at, slot.info_hash.as_str()),
            None => (
                self.initial_top(),
                self.info.added_at,
                self.info.info_hash.as_str(),
            ),
        };
        if top {
            QueuePosition::Front(Reverse(added_at), id)
        } else {
            QueuePosition::Tail(added_at, id)
        }
    }

    pub(super) fn queue_schedule_editable(&self) -> bool {
        self.duplicate.is_some() && self.waiting_upload()
    }

    pub(super) fn sab_schedule_editable(&self) -> bool {
        self.initial_sab_priority.is_some()
            && (-1..=2).contains(&self.schedule.priority)
            && self.waiting_upload()
    }

    pub(super) fn sab_position(&self) -> (Reverse<i32>, QueuePosition<'_>) {
        (Reverse(self.schedule.priority), self.queue_position())
    }

    fn waiting_upload(&self) -> bool {
        duplicate::valid_record(self)
            && self.schedule_editable()
            && self.info.client_state.as_deref() != Some("retrying")
            && self.pending_backup.is_none()
            && self.history_mark.is_none()
            && self.history_hidden_at.is_none()
    }

    pub(super) fn schedule_editable(&self) -> bool {
        self.generation != 0
            && self.backup.is_none()
            && self.info.client_state.as_deref() != Some("dupe_good")
            && !self.active
            && self.promotion.is_none()
            && matches!(
                self.info.state,
                TransferState::Queued | TransferState::Paused
            )
            && !matches!(
                self.info.client_state.as_deref(),
                Some("held" | "recheck" | "publishing" | "verifying" | "pending_unpack")
            )
    }

    fn needs_articles(&self, cfg: &UsenetConfig) -> bool {
        self.promotion.is_none()
            && self.info.client_state.as_deref() != Some("recheck")
            && !self.interrupted_verification(cfg)
            && self.completed_segments.len() != self.total_segment_count()
    }

    fn eligible_at(&self, cfg: &UsenetConfig) -> Option<DateTime<Utc>> {
        let deadline = self
            .schedule
            .resume_at
            .max(cfg.pause_until)
            .max(self.retry_after);
        if cfg.propagation_delay_secs == 0 || !self.needs_articles(cfg) {
            return deadline;
        }
        // A missing or future posting date gets the full configured wait
        // from intake. A malicious date cannot lock a group for centuries.
        let newest = self
            .doc
            .files
            .iter()
            .map(|f| {
                f.posted_at
                    .and_then(|t| DateTime::<Utc>::from_timestamp(t, 0))
                    .unwrap_or(self.info.added_at)
                    .min(self.info.added_at)
            })
            .max()
            .unwrap_or(self.info.added_at);
        let delay = chrono::Duration::seconds(cfg.propagation_delay_secs as i64);
        deadline.max(Some(
            newest
                .checked_add_signed(delay)
                .unwrap_or(DateTime::<Utc>::MAX_UTC),
        ))
    }
}

#[derive(Eq, PartialEq, Ord, PartialOrd)]
pub(super) enum QueuePosition<'a> {
    Front(Reverse<DateTime<Utc>>, &'a str),
    Tail(DateTime<Utc>, &'a str),
}

impl UsenetEngine {
    pub async fn group_schedule(&self, hash: &str) -> Result<NativeGroupSchedule> {
        self.ensure_jobs_loaded().await?;
        let persistent = self.inner.db.read().await.is_some();
        let jobs = self.inner.jobs.read().await;
        let rec = jobs
            .get(hash)
            .ok_or_else(|| MonarrError::NotFound("unknown native group".into()))?;
        Ok(NativeGroupSchedule {
            info_hash: rec.info.info_hash.clone(),
            added_at: rec.info.added_at,
            priority: rec.schedule.priority,
            resume_at: rec.schedule.resume_at,
            eligible_at: rec.eligible_at(&self.cfg),
            space_blocked: rec.space.blocked,
            editable: persistent && rec.schedule_editable(),
            state: rec.info.state,
        })
    }

    /// Administrative, generation-scoped replacement of a waiting group's
    /// priority and time gate. Neither field changes any manual pause.
    pub async fn set_group_schedule(
        &self,
        hash: &str,
        added_at: DateTime<Utc>,
        priority: i32,
        resume_at: Option<DateTime<Utc>>,
    ) -> Result<()> {
        self.ensure_jobs_loaded().await?;
        if self.inner.db.read().await.is_none() {
            return Err(MonarrError::Policy("group schedules require SQLite".into()));
        }
        let mut jobs = self.inner.jobs.write().await;
        let rec = jobs
            .get_mut(hash)
            .filter(|rec| {
                rec.info.added_at == added_at && rec.info.info_hash == hash && rec.generation != 0
            })
            .ok_or_else(|| MonarrError::NotFound("unknown native group generation".into()))?;
        if !rec.schedule_editable() {
            return Err(MonarrError::Policy(
                "schedule requires an inactive native group".into(),
            ));
        }
        let previous = rec.schedule;
        rec.schedule = GroupSchedule {
            priority,
            resume_at,
        };
        if let Err(err) = checkpoint(&self.inner, rec).await {
            rec.schedule = previous;
            return Err(err);
        }
        self.inner.wake.notify_one();
        Ok(())
    }

    /// The dispatcher supplies a Handoff identity. Its unbound-only guard
    /// is checked again by SQLite when committing this priority change.
    pub(super) async fn set_queue_priority(
        &self,
        db: &Database,
        owner: &UsenetQueueIdentity,
        categories: &[String],
        priority: i32,
    ) -> Result<bool> {
        let mut jobs = self.inner.jobs.write().await;
        let Some(rec) = jobs.get_mut(&owner.info_hash) else {
            return Ok(false);
        };
        if !compat::visible(&rec.info, owner, categories) || !rec.queue_schedule_editable() {
            return Ok(false);
        }

        // Stage only the new rank. Keep the deadline, group pause and
        // generation-owned file controls intact even on a failed save.
        let mut proposed = checkpoint_state(rec);
        proposed.schedule.priority = priority;
        let data =
            serde_json::to_value(proposed).map_err(|e| MonarrError::Database(e.to_string()))?;
        match db
            .save_usenet_queue_control(&rec.info, &data, owner, None)
            .await
        {
            Ok(()) => {
                rec.schedule.priority = priority;
                self.inner.wake.notify_one();
                Ok(true)
            }
            Err(MonarrError::Policy(_)) => Ok(false),
            Err(err) => Err(err),
        }
    }

    pub(super) async fn dispatch_queued_jobs(
        &self,
        module_cancel: &CancellationToken,
        workers: &mut JoinSet<()>,
    ) -> Duration {
        // Also observe UTC rollover, clock adjustments and storage recovery.
        let mut retry = Duration::from_secs(60);
        if module_cancel.is_cancelled() {
            return retry;
        }
        if self.inner.global_paused.load(AtomicOrdering::Acquire) {
            return retry;
        }
        let now = Utc::now();
        let daily_quota_blocked = self.daily_quota_status().await.is_some_and(|q| q.blocked);
        let active_server_names: Vec<String> = self
            .inner
            .servers
            .iter()
            .filter(|s| !s.history().auth_rejected)
            .map(|s| s.cfg.name.clone())
            .collect();
        let provider_quota_delay = self
            .inner
            .provider_quotas
            .earliest_reset_delay(&active_server_names, now);
        if let Some(delay) = provider_quota_delay {
            retry = retry.min(delay);
        }
        let quota_blocked = daily_quota_blocked || provider_quota_delay.is_some();
        let mut jobs = self.inner.jobs.write().await;
        let mut running = 0usize;
        let mut checking = 0usize;
        let mut reserved = BTreeMap::new();
        for rec in jobs.values().filter(|r| r.active) {
            if rec.info.state == TransferState::Checking {
                checking += 1;
            } else {
                running += 1;
            }
            rec.space.include(&mut reserved);
        }
        // One independent scratch slot. Count additional waiting workers
        // against the network cap to bound the total number of live jobs.
        let mut slots = self
            .cfg
            .max_active_downloads
            .saturating_sub(running + checking.saturating_sub(1));
        if slots == 0 {
            return retry;
        }
        let mut candidates: Vec<_> = jobs
            .values_mut()
            .filter(|rec| {
                rec.info.state == TransferState::Queued
                    && rec.backup.is_none()
                    && !rec.active
                    && !(quota_blocked && rec.needs_articles(&self.cfg))
            })
            .collect();
        candidates.sort_unstable_by(|a, b| {
            b.at_front
                .cmp(&a.at_front)
                .then_with(|| b.schedule.priority.cmp(&a.schedule.priority))
                .then_with(|| a.queue_position().cmp(&b.queue_position()))
        });
        for rec in candidates {
            if let Some(at) = rec.eligible_at(&self.cfg).filter(|at| *at > now) {
                retry = retry.min((at - now).to_std().unwrap_or(retry));
                continue;
            }
            if !rec.reserve_space(&self.cfg, &mut reserved) {
                retry = retry.min(Duration::from_secs(15));
                continue;
            }
            rec.active = true;
            rec.retry_after = None;
            rec.info.state = TransferState::Downloading;
            if matches!(
                rec.info.client_state.as_deref(),
                Some("daily_quota" | "provider_quota" | "rate_limited")
            ) {
                rec.info.client_state = None;
                rec.info.tracker_status = None;
            }
            workers.spawn(run_download_job(
                self.inner.clone(),
                rec.info.id.clone(),
                rec.job_cancel.clone(),
                module_cancel.clone(),
            ));
            slots -= 1;
            if slots == 0 {
                break;
            }
        }
        retry
    }
}

// Serialize BODY requests only when a speed limit is enabled. Before each
// command, persist enough debt for a maximum response. Shorten it after the
// reply. An aborted future can only delay the next admission.
pub(super) struct BodyPacer {
    bytes_per_second: std::sync::atomic::AtomicU64,
    state: Mutex<Option<PaceState>>,
}

struct PaceState {
    db: Database,
    next: DateTime<Utc>,
    monotonic: Instant,
}

pub(super) struct BodyPermit<'a> {
    state: Option<tokio::sync::MutexGuard<'a, Option<PaceState>>>,
    bytes_per_second: u64,
}

impl BodyPacer {
    pub fn new(bytes_per_second: u64) -> Self {
        Self {
            bytes_per_second: std::sync::atomic::AtomicU64::new(bytes_per_second),
            state: Mutex::new(None),
        }
    }

    pub fn set_rate(&self, bytes_per_second: Option<u64>) {
        self.bytes_per_second
            .store(bytes_per_second.unwrap_or(0), AtomicOrdering::Release);
    }

    pub fn current_rate(&self) -> Option<u64> {
        let rate = self.bytes_per_second.load(AtomicOrdering::Acquire);
        (rate > 0).then_some(rate)
    }

    pub async fn load(&self, database: Option<&Database>) -> Result<()> {
        let Some(db) = database else {
            if self.current_rate().is_some() {
                return Err(MonarrError::Policy("NNTP pacing requires SQLite".into()));
            }
            return Ok(());
        };
        let mut state = self.state.lock().await;
        let next = match db.get_kv(RATE_KEY).await? {
            Some(value) => serde_json::from_value(value)
                .map_err(|_| MonarrError::Database("invalid NNTP pacing deadline".into()))?,
            None => Utc::now(),
        };
        *state = Some(PaceState {
            db: db.clone(),
            next,
            monotonic: Instant::now(),
        });
        Ok(())
    }

    pub async fn wait(&self) -> std::result::Result<BodyPermit<'_>, NntpError> {
        let rate = self.bytes_per_second.load(AtomicOrdering::Acquire);
        if rate == 0 {
            return Ok(BodyPermit {
                state: None,
                bytes_per_second: 0,
            });
        }
        let lock = self.state.lock().await;
        let state = lock.as_ref().ok_or(NntpError::QuotaUnavailable)?;
        loop {
            let live_rate = self.bytes_per_second.load(AtomicOrdering::Acquire);
            if live_rate == 0 {
                return Ok(BodyPermit {
                    state: None,
                    bytes_per_second: 0,
                });
            }
            let wait = (state.next - Utc::now())
                .to_std()
                .unwrap_or_default()
                .max(state.monotonic.saturating_duration_since(Instant::now()));
            if wait.is_zero() {
                return Ok(BodyPermit {
                    state: Some(lock),
                    bytes_per_second: live_rate,
                });
            }
            tokio::time::sleep(wait.min(Duration::from_secs(1))).await;
        }
    }
}

impl BodyPermit<'_> {
    pub async fn charge(&mut self, bytes: u64) -> std::result::Result<(), NntpError> {
        if self.bytes_per_second == 0 {
            return Ok(());
        }
        let Some(guard) = self.state.as_mut() else {
            return Ok(());
        };
        let state = guard.as_mut().ok_or(NntpError::QuotaUnavailable)?;
        let nanos = bytes.min(nntp::MAX_BODY_WIRE_BYTES) * 1_000_000_000;
        let delay = Duration::from_nanos(nanos.div_ceil(self.bytes_per_second));
        let next = Utc::now()
            + chrono::Duration::from_std(delay).map_err(|_| NntpError::QuotaUnavailable)?;
        let monotonic = Instant::now() + delay;
        let value = serde_json::to_value(next).map_err(|_| NntpError::QuotaUnavailable)?;
        state
            .db
            .set_kv(RATE_KEY, &value)
            .await
            .map_err(|_| NntpError::QuotaUnavailable)?;
        state.next = next;
        state.monotonic = monotonic;
        Ok(())
    }
}

type Devices = BTreeMap<u64, u64>;

// Only active records count toward the device total. Rebuild it under the
// same queue lock as admission. Data already on disk reduces measured free
// space and is subtracted from the pending write estimate on every pass.
#[derive(Default)]
pub(super) struct Space {
    held: Devices,
    growth: BTreeMap<usize, u64>,
    blocked: bool,
}

impl Space {
    fn include(&self, reserved: &mut Devices) {
        for (&dev, &amount) in &self.held {
            let entry = reserved.entry(dev).or_default();
            *entry = entry.saturating_add(amount);
        }
    }
}

#[derive(Default)]
struct DiskPlan {
    required: Devices,
    free: Devices,
}

impl DiskPlan {
    fn add(&mut self, dev: u64, free: u64, bytes: u64) -> Option<()> {
        let amount = self.required.entry(dev).or_default();
        *amount = amount.checked_add(bytes)?;
        self.free
            .entry(dev)
            .and_modify(|n| *n = (*n).min(free))
            .or_insert(free);
        Some(())
    }

    #[cfg(unix)]
    fn request(&mut self, root: &Path, bytes: u64) -> Option<()> {
        use std::os::unix::fs::MetadataExt;
        let meta = root.symlink_metadata().ok()?;
        if !meta.is_dir() {
            return None;
        }
        let disk = rustix::fs::statvfs(root).ok()?;
        let free = disk.f_bavail.checked_mul(disk.f_frsize)?;
        self.add(meta.dev(), free, bytes)
    }

    #[cfg(not(unix))]
    fn request(&mut self, _: &Path, _: u64) -> Option<()> {
        None
    }

    fn fits(&self, held: &Devices, minimum: u64) -> bool {
        self.required.iter().all(|(dev, bytes)| {
            self.free
                .get(dev)
                .and_then(|free| free.checked_sub(minimum.max(FREE_FLOOR)))
                .and_then(|free| free.checked_sub(held.get(dev).copied().unwrap_or(0)))
                .is_some_and(|free| free >= *bytes)
        })
    }
}

impl JobRecord {
    fn disk_plan(&self, cfg: &UsenetConfig) -> Option<DiskPlan> {
        let mut plan = DiskPlan::default();
        let raw = &self.info.save_path;
        let remaining = if self.needs_articles(cfg) {
            self.file_states
                .iter()
                .enumerate()
                .try_fold(0u64, |sum, (idx, file)| {
                    let expected = file
                        .expected_size
                        .max(self.space.growth.get(&idx).copied().unwrap_or(0));
                    sum.checked_add(expected.saturating_sub(file.downloaded_bytes))
                })?
        } else {
            0
        };
        plan.request(raw, remaining)?;
        if cfg.processing.enabled
            && self.promotion.is_none()
            && processing::requires_work(&self.file_states, cfg.verify_par2)
        {
            let cap = cfg.processing.max_output_bytes;
            // Output stages on the raw filesystem even with an isolated worker.
            // Scratch holds inputs, optional repairs and external volume joins.
            let scratch = cfg.processing.worker_dir.as_deref().unwrap_or(raw);
            let mut work = cap;
            if cfg.verify_par2 && cfg.processing.repair {
                work = work.checked_add(cap)?;
            }
            if cfg.processing.archive_bin != "monarr-archive" {
                work = work.checked_mul(2)?;
            }
            plan.request(raw, cap)?;
            plan.request(scratch, work)?;
        }
        Some(plan)
    }

    fn reserve_space(&mut self, cfg: &UsenetConfig, held: &mut Devices) -> bool {
        let Some(minimum) = cfg.min_free_space_bytes else {
            self.space.held.clear();
            self.space.blocked = false;
            return true;
        };
        let Some(plan) = self.disk_plan(cfg).filter(|p| p.fits(held, minimum)) else {
            self.space.held.clear();
            self.space.blocked = true;
            return false;
        };
        self.space.held = plan.required;
        self.space.blocked = false;
        self.space.include(held);
        true
    }
}

/// Actual yEnc sizes can exceed NZB claims. Recheck across *all* active jobs
/// before each write and again before scratch work after waiting for a permit.
/// A refused write leaves the article incomplete and the worker yields.
pub(super) async fn recheck_space(
    inner: &EngineInner,
    job: &str,
    actual: Option<(usize, u64)>,
) -> bool {
    if inner.cfg.min_free_space_bytes.is_none() {
        return true;
    }
    let mut jobs = inner.jobs.write().await;
    let mut held = Devices::new();
    for rec in jobs.values().filter(|r| r.active && r.info.id != job) {
        rec.space.include(&mut held);
    }
    let Some(rec) = jobs.get_mut(job) else {
        return false;
    };
    if !rec.active
        || !matches!(
            rec.info.state,
            TransferState::Downloading | TransferState::Checking
        )
    {
        return false;
    }
    if let Some((idx, size)) = actual {
        if size > rec.file_states[idx].expected_size {
            rec.space.growth.insert(idx, size);
        }
    }
    rec.reserve_space(&inner.cfg, &mut held)
}

const RECURRING_SCHEDULE_KEY: &str = "usenet.native.recurring_schedule.v1";

/// Day of week in UTC for recurring Usenet schedules.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ScheduleDay {
    Mon,
    Tue,
    Wed,
    Thu,
    Fri,
    Sat,
    Sun,
}

impl ScheduleDay {
    pub fn from_chrono(day: chrono::Weekday) -> Self {
        match day {
            chrono::Weekday::Mon => Self::Mon,
            chrono::Weekday::Tue => Self::Tue,
            chrono::Weekday::Wed => Self::Wed,
            chrono::Weekday::Thu => Self::Thu,
            chrono::Weekday::Fri => Self::Fri,
            chrono::Weekday::Sat => Self::Sat,
            chrono::Weekday::Sun => Self::Sun,
        }
    }
}

/// Action applied when a recurring UTC schedule boundary fires.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ScheduleAction {
    Pause,
    Resume,
    SpeedLimit { bytes_per_second: u64 },
}

/// A recurring day-of-week + UTC time-of-day rule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecurringScheduleRule {
    pub id: String,
    pub days: Vec<ScheduleDay>,
    pub hour_utc: u8,
    pub minute_utc: u8,
    pub action: ScheduleAction,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

fn default_true() -> bool {
    true
}

impl RecurringScheduleRule {
    pub fn validate(&self) -> Result<()> {
        if self.id.trim().is_empty()
            || self.days.is_empty()
            || self.hour_utc >= 24
            || self.minute_utc >= 60
        {
            return Err(MonarrError::Config(
                "invalid recurring Usenet schedule rule".into(),
            ));
        }
        if let ScheduleAction::SpeedLimit { bytes_per_second } = self.action {
            if bytes_per_second == 0 {
                return Err(MonarrError::Config(
                    "recurring schedule speed limit must be positive".into(),
                ));
            }
        }
        Ok(())
    }
}

/// Explicit distinction between operator manual pause and schedule-driven pause.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueuePauseState {
    Active,
    ScheduledPaused,
    ManualPaused,
    ManualAndScheduledPaused,
}

/// Active pause source surfaced to operators so manual overrides stay visible.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivePauseSource {
    None,
    Manual,
    Schedule,
    Both,
}

/// Evaluated recurring schedule state at a specific UTC instant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleSnapshot {
    pub pause_state: QueuePauseState,
    pub pause_source: ActivePauseSource,
    pub manual_paused: bool,
    pub scheduled_paused: bool,
    pub dispatch_allowed: bool,
    pub effective_speed_limit_bps: Option<u64>,
    pub active_rule_id: Option<String>,
    pub next_transition_at_utc: Option<DateTime<Utc>>,
    pub next_transition_countdown_secs: Option<u64>,
    pub next_action: Option<ScheduleAction>,
}

/// Deterministic controller for recurring UTC speed/pause schedules.
///
/// Invariant: an explicit operator `manual_paused` state is NEVER cleared by any
/// recurring schedule `Resume` or `SpeedLimit` transition.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RecurringScheduleController {
    manual_paused: bool,
    scheduled_paused: bool,
    base_speed_limit_bps: Option<u64>,
    scheduled_speed_limit_bps: Option<u64>,
    rules: Vec<RecurringScheduleRule>,
    active_rule_id: Option<String>,
}

impl RecurringScheduleController {
    pub fn new(
        base_speed_limit_bps: Option<u64>,
        rules: Vec<RecurringScheduleRule>,
    ) -> Result<Self> {
        if base_speed_limit_bps == Some(0) {
            return Err(MonarrError::Config(
                "base speed limit must be positive".into(),
            ));
        }
        let mut seen_ids = BTreeSet::new();
        for rule in &rules {
            rule.validate()?;
            if !seen_ids.insert(rule.id.clone()) {
                return Err(MonarrError::Config(format!(
                    "duplicate recurring schedule rule id '{}'",
                    rule.id
                )));
            }
        }
        Ok(Self {
            manual_paused: false,
            scheduled_paused: false,
            base_speed_limit_bps,
            scheduled_speed_limit_bps: None,
            rules,
            active_rule_id: None,
        })
    }

    pub async fn load(db: &Database) -> Result<Option<Self>> {
        let Some(value) = db.get_kv(RECURRING_SCHEDULE_KEY).await? else {
            return Ok(None);
        };
        let loaded: Self = serde_json::from_value(value)
            .map_err(|_| MonarrError::Database("invalid recurring schedule state".into()))?;
        for rule in &loaded.rules {
            rule.validate()?;
        }
        Ok(Some(loaded))
    }

    pub async fn save(&self, db: &Database) -> Result<()> {
        let value = serde_json::to_value(self)
            .map_err(|e| MonarrError::Database(format!("serialize recurring schedule: {e}")))?;
        db.set_kv(RECURRING_SCHEDULE_KEY, &value).await
    }

    /// Operator manual pause override. Independent of recurring schedules.
    pub fn set_manual_pause(&mut self, paused: bool) {
        self.manual_paused = paused;
    }

    pub fn manual_paused(&self) -> bool {
        self.manual_paused
    }

    /// Update the configured global base speed limit while preserving manual pause and rules.
    pub fn set_base_speed_limit(&mut self, bytes_per_second: Option<u64>) -> Result<()> {
        if bytes_per_second == Some(0) {
            return Err(MonarrError::Config(
                "base speed limit must be positive".into(),
            ));
        }
        self.base_speed_limit_bps = bytes_per_second;
        Ok(())
    }

    /// Apply a discrete schedule action transition while strictly preserving `manual_paused`.
    pub fn apply_scheduled_action(&mut self, rule_id: Option<String>, action: ScheduleAction) {
        match action {
            ScheduleAction::Pause => {
                self.scheduled_paused = true;
            }
            ScheduleAction::Resume => {
                // NEVER clear `self.manual_paused` on scheduled resume!
                self.scheduled_paused = false;
                self.scheduled_speed_limit_bps = None;
            }
            ScheduleAction::SpeedLimit { bytes_per_second } => {
                // SpeedLimit lifts a scheduled pause window, never an operator manual pause.
                self.scheduled_paused = false;
                self.scheduled_speed_limit_bps = Some(bytes_per_second);
            }
        }
        self.active_rule_id = rule_id;
    }

    /// Evaluate the recurring schedule at `now` (UTC), updating scheduled pause/speed state
    /// while preserving explicit operator manual pause, and computing the exact next transition.
    pub fn evaluate_at(&mut self, now: DateTime<Utc>) -> ScheduleSnapshot {
        use chrono::{Datelike, TimeDelta, TimeZone};

        let mut latest: Option<(DateTime<Utc>, usize, String, ScheduleAction)> = None;
        let mut upcoming: Option<(DateTime<Utc>, usize, ScheduleAction)> = None;
        let today = now.date_naive();

        for (idx, rule) in self.rules.iter().enumerate() {
            if !rule.enabled {
                continue;
            }
            // Scan 7 days back through 7 days forward to capture exact UTC boundaries across week wraparound.
            for day_offset in -7..=7 {
                let candidate_date = today + TimeDelta::days(day_offset);
                let sched_day = ScheduleDay::from_chrono(candidate_date.weekday());
                if !rule.days.contains(&sched_day) {
                    continue;
                }
                let Some(naive) = candidate_date.and_hms_opt(
                    u32::from(rule.hour_utc),
                    u32::from(rule.minute_utc),
                    0,
                ) else {
                    continue;
                };
                let at = Utc.from_utc_datetime(&naive);
                if at <= now {
                    if latest
                        .as_ref()
                        .is_none_or(|(best_at, best_idx, _, _)| (at, idx) > (*best_at, *best_idx))
                    {
                        latest = Some((at, idx, rule.id.clone(), rule.action));
                    }
                } else if upcoming
                    .as_ref()
                    .is_none_or(|(next_at, next_idx, _)| (at, idx) < (*next_at, *next_idx))
                {
                    upcoming = Some((at, idx, rule.action));
                }
            }
        }

        if let Some((_, _, rule_id, action)) = latest {
            self.apply_scheduled_action(Some(rule_id), action);
        } else {
            self.scheduled_paused = false;
            self.scheduled_speed_limit_bps = None;
            self.active_rule_id = None;
        }

        let (pause_state, pause_source) = match (self.manual_paused, self.scheduled_paused) {
            (false, false) => (QueuePauseState::Active, ActivePauseSource::None),
            (false, true) => (
                QueuePauseState::ScheduledPaused,
                ActivePauseSource::Schedule,
            ),
            (true, false) => (QueuePauseState::ManualPaused, ActivePauseSource::Manual),
            (true, true) => (
                QueuePauseState::ManualAndScheduledPaused,
                ActivePauseSource::Both,
            ),
        };
        let (next_transition_at_utc, next_transition_countdown_secs, next_action) = match upcoming {
            Some((at, _, action)) => {
                let secs = (at - now).num_seconds().max(0).try_into().unwrap_or(0);
                (Some(at), Some(secs), Some(action))
            }
            None => (None, None, None),
        };
        let effective_speed_limit_bps =
            match (self.base_speed_limit_bps, self.scheduled_speed_limit_bps) {
                (Some(base), Some(sched)) => Some(base.min(sched)),
                (None, Some(sched)) => Some(sched),
                (Some(base), None) => Some(base),
                (None, None) => None,
            };

        ScheduleSnapshot {
            pause_state,
            pause_source,
            manual_paused: self.manual_paused,
            scheduled_paused: self.scheduled_paused,
            dispatch_allowed: !self.manual_paused && !self.scheduled_paused,
            effective_speed_limit_bps,
            active_rule_id: self.active_rule_id.clone(),
            next_transition_at_utc,
            next_transition_countdown_secs,
            next_action,
        }
    }
}

const LIVE_SCHEDULE_KEY: &str = "usenet.schedule_controller.v1";

/// Live operator-visible schedule, pause-source, and speed-limit status owned by `UsenetEngine`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveScheduleStatus {
    pub paused: bool,
    pub manual_paused: bool,
    pub scheduled_paused: bool,
    pub manual_pause_preserved: bool,
    pub pause_source: ActivePauseSource,
    pub pause_state: QueuePauseState,
    pub base_speed_limit_bps: Option<u64>,
    pub effective_speed_limit_bps: Option<u64>,
    pub timed_pause_until: Option<DateTime<Utc>>,
    pub next_transition_at_utc: Option<DateTime<Utc>>,
    pub next_transition_countdown_secs: Option<u64>,
    pub rules: Vec<RecurringScheduleRule>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(super) struct LiveScheduleState {
    pub controller: RecurringScheduleController,
    #[serde(default)]
    pub rules: Vec<RecurringScheduleRule>,
    #[serde(default)]
    pub base_speed_limit_bps: Option<u64>,
    #[serde(default)]
    pub timed_pause_until: Option<DateTime<Utc>>,
    #[serde(default)]
    pub manual_pause_preserved: bool,
}

impl LiveScheduleState {
    pub fn with_base_speed(base_speed_limit_bps: Option<u64>) -> Self {
        let sanitized = base_speed_limit_bps.filter(|&v| v > 0);
        Self {
            controller: RecurringScheduleController::new(sanitized, Vec::new()).unwrap_or_default(),
            rules: Vec::new(),
            base_speed_limit_bps: sanitized,
            timed_pause_until: None,
            manual_pause_preserved: false,
        }
    }

    pub async fn load(db: &Database, default_speed_bps: Option<u64>) -> Result<Self> {
        if let Some(val) = db.get_kv(LIVE_SCHEDULE_KEY).await? {
            let mut state: Self = serde_json::from_value(val).map_err(|_| {
                MonarrError::Database("corrupt usenet.schedule_controller.v1 state".into())
            })?;
            for rule in &state.rules {
                rule.validate()?;
            }
            if state.rules.is_empty() && !state.controller.rules.is_empty() {
                state.rules = state.controller.rules.clone();
            } else {
                state.controller.rules = state.rules.clone();
            }
            if state.base_speed_limit_bps.is_none()
                && state.controller.base_speed_limit_bps.is_some()
            {
                state.base_speed_limit_bps = state.controller.base_speed_limit_bps;
            }
            state.controller.base_speed_limit_bps = state.base_speed_limit_bps;
            return Ok(state);
        }
        if let Some(ctrl) = RecurringScheduleController::load(db).await? {
            let rules = ctrl.rules.clone();
            let base = ctrl.base_speed_limit_bps.or(default_speed_bps);
            return Ok(Self {
                controller: ctrl,
                rules,
                base_speed_limit_bps: base,
                timed_pause_until: None,
                manual_pause_preserved: false,
            });
        }
        Ok(Self::with_base_speed(default_speed_bps))
    }

    pub async fn save(&self, db: &Database) -> Result<()> {
        let value = serde_json::to_value(self)
            .map_err(|e| MonarrError::Database(format!("serialize live schedule state: {e}")))?;
        db.set_kv(LIVE_SCHEDULE_KEY, &value).await
    }

    pub fn evaluate(
        &mut self,
        now: DateTime<Utc>,
        preserved_override: Option<bool>,
    ) -> (LiveScheduleStatus, Option<Duration>, bool) {
        let prev_scheduled = self.controller.scheduled_paused || self.timed_pause_until.is_some();
        let mut timed_expired = false;
        if self.timed_pause_until.is_some_and(|until| until <= now) {
            self.timed_pause_until = None;
            timed_expired = true;
        }
        self.controller.rules = self.rules.clone();
        self.controller.base_speed_limit_bps = self.base_speed_limit_bps;
        let snap = self.controller.evaluate_at(now);
        let timed_active = self.timed_pause_until.is_some_and(|u| u > now);
        let manual_paused = snap.manual_paused;
        let scheduled_paused = snap.scheduled_paused || timed_active;
        let paused = manual_paused || scheduled_paused;

        let (pause_state, pause_source) = match (manual_paused, scheduled_paused) {
            (false, false) => (QueuePauseState::Active, ActivePauseSource::None),
            (false, true) => (
                QueuePauseState::ScheduledPaused,
                ActivePauseSource::Schedule,
            ),
            (true, false) => (QueuePauseState::ManualPaused, ActivePauseSource::Manual),
            (true, true) => (
                QueuePauseState::ManualAndScheduledPaused,
                ActivePauseSource::Both,
            ),
        };

        if let Some(flag) = preserved_override {
            self.manual_pause_preserved = flag && manual_paused;
        } else if !manual_paused {
            self.manual_pause_preserved = false;
        } else if prev_scheduled && !scheduled_paused {
            // An autonomous scheduled Resume or timed-pause expiry occurred while manual pause remained active.
            self.manual_pause_preserved = true;
        }

        let next_transition_at_utc = match (
            snap.next_transition_at_utc,
            self.timed_pause_until.filter(|u| *u > now),
        ) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        let next_transition_countdown_secs = next_transition_at_utc
            .map(|at| (at - now).num_seconds().max(0).try_into().unwrap_or(0u64));
        let next_delay = next_transition_at_utc.map(|at| {
            (at - now)
                .to_std()
                .unwrap_or_else(|_| Duration::from_millis(50))
                .max(Duration::from_millis(50))
        });

        let status = LiveScheduleStatus {
            paused,
            manual_paused,
            scheduled_paused,
            manual_pause_preserved: self.manual_pause_preserved,
            pause_source,
            pause_state,
            base_speed_limit_bps: self.base_speed_limit_bps,
            effective_speed_limit_bps: snap.effective_speed_limit_bps,
            timed_pause_until: self.timed_pause_until,
            next_transition_at_utc,
            next_transition_countdown_secs,
            rules: self.rules.clone(),
        };
        (status, next_delay, timed_expired)
    }
}

async fn cancel_active_downloads(inner: &EngineInner) {
    let mut jobs = inner.jobs.write().await;
    for rec in jobs.values_mut() {
        if rec.active && rec.info.state == TransferState::Downloading {
            rec.job_cancel.cancel();
            rec.job_cancel = CancellationToken::new();
        }
    }
}

impl UsenetEngine {
    pub(super) async fn apply_autonomous_schedule_tick(&self) -> Duration {
        let now = Utc::now();
        let db_opt = self.inner.db.read().await.clone();
        let (status, next_delay) = {
            let mut state = self.inner.live_schedule.lock().await;
            let (status, next_delay, timed_expired) = state.evaluate(now, None);
            if let (true, Some(db)) = (timed_expired, db_opt.as_ref()) {
                let _ = state.save(db).await;
            }
            (status, next_delay)
        };
        self.inner.pacer.set_rate(status.effective_speed_limit_bps);
        self.inner
            .global_paused
            .store(status.paused, AtomicOrdering::Release);
        if status.paused {
            cancel_active_downloads(&self.inner).await;
        }
        let mut delay = Duration::from_secs(60);
        if let Some(next) = next_delay {
            delay = delay.min(next);
        }
        delay
    }

    pub async fn set_provider_quota_policies(
        &self,
        policies: Vec<compat::ProviderQuotaPolicy>,
    ) -> Result<()> {
        self.replace_provider_quota_policies(policies, None).await
    }

    /// A workflow editor can replace only the policy it actually loaded.
    pub async fn replace_provider_quota_policies(
        &self,
        policies: Vec<compat::ProviderQuotaPolicy>,
        expected: Option<Vec<compat::ProviderQuotaPolicy>>,
    ) -> Result<()> {
        self.ensure_jobs_loaded().await?;
        self.inner
            .provider_quotas
            .replace_policies(policies, expected)?;
        if let Some(db) = self.inner.db.read().await.clone() {
            self.inner.provider_quotas.save_policies(&db).await?;
        }
        self.inner.wake.notify_one();
        Ok(())
    }

    pub async fn provider_quota_statuses(
        &self,
        now: DateTime<Utc>,
    ) -> Vec<compat::ProviderQuotaStatus> {
        let _ = self.ensure_jobs_loaded().await;
        self.inner.provider_quotas.statuses(now)
    }

    pub async fn live_schedule_snapshot(&self, now: DateTime<Utc>) -> compat::LiveScheduleStatus {
        let _ = self.ensure_jobs_loaded().await;
        // Evaluate on a clone so read-only snapshot calls never mutate live state
        // or suppress timed-pause expiry persistence in apply_autonomous_schedule_tick().
        let mut snapshot = self.inner.live_schedule.lock().await.clone();
        let (status, _, _) = snapshot.evaluate(now, None);
        status
    }

    pub async fn set_recurring_schedule(
        &self,
        rules: Vec<compat::RecurringScheduleRule>,
        base_speed_limit_bps: Option<u64>,
        now: DateTime<Utc>,
    ) -> Result<compat::LiveScheduleStatus> {
        self.replace_recurring_schedule(rules, base_speed_limit_bps, now, None)
            .await
    }

    /// Check the editable values under the same lock used for replacement.
    pub async fn replace_recurring_schedule(
        &self,
        rules: Vec<compat::RecurringScheduleRule>,
        base_speed_limit_bps: Option<u64>,
        now: DateTime<Utc>,
        expected: Option<(Vec<compat::RecurringScheduleRule>, Option<u64>)>,
    ) -> Result<compat::LiveScheduleStatus> {
        self.ensure_jobs_loaded().await?;
        let mut fresh_ctrl = RecurringScheduleController::new(base_speed_limit_bps, rules.clone())?;
        let db_opt = self.inner.db.read().await.clone();
        let status = {
            let mut state = self.inner.live_schedule.lock().await;
            if expected.is_some_and(|(prior_rules, prior_limit)| {
                prior_rules != state.rules || prior_limit != state.base_speed_limit_bps
            }) {
                return Err(MonarrError::Policy(
                    "Schedule changed since review. Reload and try again.".into(),
                ));
            }
            fresh_ctrl.set_manual_pause(state.controller.manual_paused());
            state.controller = fresh_ctrl;
            state.rules = rules;
            state.base_speed_limit_bps = base_speed_limit_bps;
            let (status, _, _) = state.evaluate(now, None);
            if let Some(db) = db_opt.as_ref() {
                state.save(db).await?;
            }
            status
        };
        self.inner.pacer.set_rate(status.effective_speed_limit_bps);
        self.inner
            .global_paused
            .store(status.paused, AtomicOrdering::Release);
        if status.paused {
            cancel_active_downloads(&self.inner).await;
        }
        self.inner.wake.notify_one();
        Ok(status)
    }

    pub async fn set_global_pause(
        &self,
        paused: bool,
        duration_secs: Option<u64>,
        clear_manual: bool,
        now: DateTime<Utc>,
    ) -> Result<compat::LiveScheduleStatus> {
        self.ensure_jobs_loaded().await?;
        if duration_secs.is_some_and(|s| s == 0 || s > 365 * 24 * 3600) {
            return Err(MonarrError::Config(
                "pause duration_secs must be between 1 second and 1 year".into(),
            ));
        }
        let db_opt = self.inner.db.read().await.clone();
        let status = {
            let mut state = self.inner.live_schedule.lock().await;
            let preserved = if paused {
                match duration_secs {
                    None => {
                        state.controller.set_manual_pause(true);
                        Some(false)
                    }
                    Some(secs) => {
                        let until = now + chrono::TimeDelta::seconds(secs as i64);
                        state.timed_pause_until = Some(
                            state
                                .timed_pause_until
                                .map_or(until, |existing| existing.max(until)),
                        );
                        Some(state.controller.manual_paused())
                    }
                }
            } else {
                state.timed_pause_until = None;
                if clear_manual {
                    state.controller.set_manual_pause(false);
                    Some(false)
                } else {
                    Some(state.controller.manual_paused())
                }
            };
            let (status, _, _) = state.evaluate(now, preserved);
            if let Some(db) = db_opt.as_ref() {
                state.save(db).await?;
            }
            status
        };
        self.inner.pacer.set_rate(status.effective_speed_limit_bps);
        self.inner
            .global_paused
            .store(status.paused, AtomicOrdering::Release);
        if status.paused {
            cancel_active_downloads(&self.inner).await;
        }
        self.inner.wake.notify_one();
        Ok(status)
    }

    pub async fn set_base_speed_limit(
        &self,
        bytes_per_second: Option<u64>,
        now: DateTime<Utc>,
    ) -> Result<compat::LiveScheduleStatus> {
        self.ensure_jobs_loaded().await?;
        if bytes_per_second == Some(0) {
            return Err(MonarrError::Config(
                "base speed limit must be positive".into(),
            ));
        }
        let db_opt = self.inner.db.read().await.clone();
        let status = {
            let mut state = self.inner.live_schedule.lock().await;
            state.base_speed_limit_bps = bytes_per_second;
            state.controller.set_base_speed_limit(bytes_per_second)?;
            let (status, _, _) = state.evaluate(now, None);
            if let Some(db) = db_opt.as_ref() {
                state.save(db).await?;
            }
            status
        };
        self.inner.pacer.set_rate(status.effective_speed_limit_bps);
        self.inner.wake.notify_one();
        Ok(status)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scheduler_reservations_aggregate_scratch_and_downloads_on_same_device_without_overflow() {
        let mut plan = DiskPlan::default();
        plan.add(1, FREE_FLOOR + 100, 20).unwrap();
        plan.add(1, FREE_FLOOR + 90, 30).unwrap();
        plan.add(2, FREE_FLOOR + 40, 35).unwrap();
        let mut active = Devices::from([(1, 40), (2, 5)]);
        assert!(plan.fits(&active, 0));
        active.insert(1, 41);
        assert!(!plan.fits(&active, 0));
        active.insert(1, 0);
        active.insert(2, 6);
        assert!(!plan.fits(&active, 0));
        assert!(plan.add(2, u64::MAX, u64::MAX).is_none());
        assert!(!plan.fits(&Devices::new(), u64::MAX));
    }

    #[tokio::test]
    async fn scheduler_interruption_preserves_maximum_debit_and_prevents_restart_burst() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ledger.db");
        {
            let pacer = BodyPacer::new(1024);
            pacer
                .load(Some(&Database::open(&path).unwrap()))
                .await
                .unwrap();
            let mut permit = pacer.wait().await.unwrap();
            permit.charge(nntp::MAX_BODY_WIRE_BYTES).await.unwrap();
            // Drop the unsettled request as if the task died mid-read.
        }
        let pacer = BodyPacer::new(1024);
        pacer
            .load(Some(&Database::open(&path).unwrap()))
            .await
            .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(20), pacer.wait())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn operator_pause_resume_rejects_forged_generation_and_preserves_time_gate_across_restart(
    ) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("jobs.db");
        let cfg = UsenetConfig {
            download_dir: dir.path().join("raw"),
            verify_par2: false,
            servers: vec![NntpServerConfig {
                name: "fixture".into(),
                host: "127.0.0.1".into(),
                port: 1,
                use_tls: false,
                username: None,
                password: None,
                connections: 1,
                priority: 0,
            }],
            ..Default::default()
        };
        let nzb = br#"<?xml version="1.0" encoding="utf-8"?><nzb><file poster="p@test" subject="item.bin"><groups><group>alt.test</group></groups><segments><segment bytes="8" number="1">seg1@test</segment></segments></file></nzb>"#.to_vec();

        let engine = UsenetEngine::new_with_db(cfg.clone(), Database::open(&path).unwrap());
        let job = engine
            .add_transfer(AddTransferRequest::from_source(TransferSource::NzbBytes(
                nzb,
            )))
            .await
            .unwrap();

        let deadline = Utc::now() + chrono::TimeDelta::hours(1);
        engine
            .set_group_schedule(&job.id, job.added_at, 5, Some(deadline))
            .await
            .unwrap();

        assert!(matches!(
            engine
                .set_operator_pause(&job.id, job.added_at + chrono::TimeDelta::seconds(1), true)
                .await,
            Err(MonarrError::NotFound(_))
        ));
        assert!(matches!(
            engine
                .set_operator_pause(
                    "0000000000000000000000000000000000000000",
                    job.added_at,
                    true,
                )
                .await,
            Err(MonarrError::NotFound(_))
        ));
        assert!(matches!(
            engine
                .set_operator_pause(&job.id, job.added_at, false)
                .await,
            Err(MonarrError::Policy(_))
        ));

        engine
            .set_operator_pause(&job.id, job.added_at, true)
            .await
            .unwrap();
        assert!(matches!(
            engine.set_operator_pause(&job.id, job.added_at, true).await,
            Err(MonarrError::Policy(_))
        ));
        let paused = engine.group_schedule(&job.id).await.unwrap();
        assert_eq!(paused.state, TransferState::Paused);
        assert!(paused.editable);
        assert_eq!(paused.priority, 5);
        assert_eq!(paused.resume_at, Some(deadline));
        assert_eq!(paused.eligible_at, Some(deadline));
        drop(engine);

        let engine = UsenetEngine::new_with_db(cfg.clone(), Database::open(&path).unwrap());
        let restored_paused = engine.group_schedule(&job.id).await.unwrap();
        assert_eq!(restored_paused, paused);

        engine
            .set_operator_pause(&job.id, job.added_at, false)
            .await
            .unwrap();
        let resumed = engine.group_schedule(&job.id).await.unwrap();
        assert_eq!(resumed.state, TransferState::Queued);
        assert!(resumed.editable);
        assert_eq!(resumed.priority, 5);
        assert_eq!(resumed.resume_at, Some(deadline));
        assert_eq!(resumed.eligible_at, Some(deadline));

        let cancel = CancellationToken::new();
        let mut workers = JoinSet::new();
        engine.dispatch_queued_jobs(&cancel, &mut workers).await;
        assert!(workers.is_empty());
        assert_eq!(
            engine.group_schedule(&job.id).await.unwrap().state,
            TransferState::Queued
        );
        drop(engine);

        let engine = UsenetEngine::new_with_db(cfg, Database::open(&path).unwrap());
        let restored_queued = engine.group_schedule(&job.id).await.unwrap();
        assert_eq!(restored_queued, resumed);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn scheduler_recheck_space_aborts_yenc_growth_and_releases_device_reservation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("recheck-growth.db");
        let cfg = UsenetConfig {
            download_dir: dir.path().join("raw"),
            servers: vec![NntpServerConfig {
                name: "fixture".into(),
                host: "127.0.0.1".into(),
                port: 1,
                use_tls: false,
                username: None,
                password: None,
                connections: 1,
                priority: 0,
            }],
            min_free_space_bytes: Some(0),
            verify_par2: false,
            ..Default::default()
        };
        let nzb = br#"<?xml version="1.0" encoding="utf-8"?><nzb><file poster="p@test" subject="grow.bin"><groups><group>alt.test</group></groups><segments><segment bytes="8" number="1">grow1@test</segment></segments></file></nzb>"#.to_vec();
        let engine = UsenetEngine::new_with_db(cfg, Database::open(&path).unwrap());
        let job = engine
            .add_transfer(AddTransferRequest::from_source(TransferSource::NzbBytes(
                nzb,
            )))
            .await
            .unwrap();
        {
            let mut jobs = engine.inner.jobs.write().await;
            let rec = jobs.get_mut(&job.id).unwrap();
            rec.active = true;
            rec.info.state = TransferState::Downloading;
            let mut held = Devices::new();
            assert!(rec.reserve_space(&engine.cfg, &mut held));
            assert!(!held.is_empty());
        }
        assert!(!recheck_space(&engine.inner, &job.id, Some((0, u64::MAX / 2))).await);
        let sched = engine.group_schedule(&job.id).await.unwrap();
        assert!(sched.space_blocked);
        let jobs = engine.inner.jobs.read().await;
        let mut held_after = Devices::new();
        jobs[&job.id].space.include(&mut held_after);
        assert!(held_after.is_empty());
    }

    #[tokio::test]
    async fn recurring_schedule_preserves_manual_pause_across_pause_to_resume_and_restart() {
        use chrono::TimeZone;

        let utc = |y, m, d, hh, mm| Utc.with_ymd_and_hms(y, m, d, hh, mm, 0).unwrap();
        let all_days = vec![
            ScheduleDay::Mon,
            ScheduleDay::Tue,
            ScheduleDay::Wed,
            ScheduleDay::Thu,
            ScheduleDay::Fri,
            ScheduleDay::Sat,
            ScheduleDay::Sun,
        ];
        let rules = vec![
            RecurringScheduleRule {
                id: "night-pause".into(),
                days: all_days.clone(),
                hour_utc: 22,
                minute_utc: 0,
                action: ScheduleAction::Pause,
                enabled: true,
            },
            RecurringScheduleRule {
                id: "morning-resume".into(),
                days: all_days.clone(),
                hour_utc: 6,
                minute_utc: 0,
                action: ScheduleAction::Resume,
                enabled: true,
            },
            RecurringScheduleRule {
                id: "day-throttle".into(),
                days: vec![ScheduleDay::Mon, ScheduleDay::Tue, ScheduleDay::Wed],
                hour_utc: 9,
                minute_utc: 0,
                action: ScheduleAction::SpeedLimit {
                    bytes_per_second: 2_500_000,
                },
                enabled: true,
            },
        ];

        let mut ctrl = RecurringScheduleController::new(Some(10_000_000), rules).unwrap();

        // 2026-12-14 (Monday) 23:00Z -> ScheduledPaused only; next transition is Tue 06:00Z Resume.
        let s1 = ctrl.evaluate_at(utc(2026, 12, 14, 23, 0));
        assert_eq!(s1.pause_state, QueuePauseState::ScheduledPaused);
        assert_eq!(s1.pause_source, ActivePauseSource::Schedule);
        assert!(!s1.dispatch_allowed);
        assert_eq!(s1.active_rule_id.as_deref(), Some("night-pause"));
        assert_eq!(s1.next_transition_at_utc, Some(utc(2026, 12, 15, 6, 0)));
        assert_eq!(s1.next_transition_countdown_secs, Some(7 * 3600));
        assert_eq!(s1.next_action, Some(ScheduleAction::Resume));

        // Operator enables explicit manual pause while inside the scheduled pause window.
        ctrl.set_manual_pause(true);
        let s2 = ctrl.evaluate_at(utc(2026, 12, 15, 2, 0));
        assert_eq!(s2.pause_state, QueuePauseState::ManualAndScheduledPaused);
        assert_eq!(s2.pause_source, ActivePauseSource::Both);
        assert!(!s2.dispatch_allowed);

        // Persist across simulated daemon restart.
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("sched.db")).unwrap();
        ctrl.save(&db).await.unwrap();
        let mut reopened = RecurringScheduleController::load(&db)
            .await
            .unwrap()
            .unwrap();

        // Scheduled 06:00Z Resume fires -> MUST clear scheduled_paused while preserving manual_paused!
        let s3 = reopened.evaluate_at(utc(2026, 12, 15, 6, 5));
        assert_eq!(s3.pause_state, QueuePauseState::ManualPaused);
        assert_eq!(s3.pause_source, ActivePauseSource::Manual);
        assert!(s3.manual_paused);
        assert!(!s3.scheduled_paused);
        assert!(!s3.dispatch_allowed);
        assert_eq!(s3.active_rule_id.as_deref(), Some("morning-resume"));
        assert_eq!(s3.next_transition_at_utc, Some(utc(2026, 12, 15, 9, 0)));

        // Scheduled 09:00Z SpeedLimit fires -> updates speed limit but STILL preserves manual_paused!
        let s4 = reopened.evaluate_at(utc(2026, 12, 15, 9, 30));
        assert_eq!(s4.pause_state, QueuePauseState::ManualPaused);
        assert_eq!(s4.pause_source, ActivePauseSource::Manual);
        assert!(!s4.dispatch_allowed);
        assert_eq!(s4.effective_speed_limit_bps, Some(2_500_000));

        // Only explicit operator unpause resumes dispatch (with scheduled speed limit active).
        reopened.set_manual_pause(false);
        let s5 = reopened.evaluate_at(utc(2026, 12, 15, 9, 31));
        assert_eq!(s5.pause_state, QueuePauseState::Active);
        assert_eq!(s5.pause_source, ActivePauseSource::None);
        assert!(s5.dispatch_allowed);
        assert_eq!(s5.effective_speed_limit_bps, Some(2_500_000));
    }

    #[test]
    fn recurring_schedule_rejects_invalid_times_zero_speed_and_duplicate_ids() {
        assert!(RecurringScheduleController::new(Some(0), vec![]).is_err());
        for bad in [
            RecurringScheduleRule {
                id: "".into(),
                days: vec![ScheduleDay::Mon],
                hour_utc: 8,
                minute_utc: 0,
                action: ScheduleAction::Pause,
                enabled: true,
            },
            RecurringScheduleRule {
                id: "bad-hour".into(),
                days: vec![ScheduleDay::Mon],
                hour_utc: 24,
                minute_utc: 0,
                action: ScheduleAction::Pause,
                enabled: true,
            },
            RecurringScheduleRule {
                id: "bad-min".into(),
                days: vec![ScheduleDay::Mon],
                hour_utc: 8,
                minute_utc: 60,
                action: ScheduleAction::Pause,
                enabled: true,
            },
            RecurringScheduleRule {
                id: "zero-speed".into(),
                days: vec![ScheduleDay::Mon],
                hour_utc: 8,
                minute_utc: 0,
                action: ScheduleAction::SpeedLimit {
                    bytes_per_second: 0,
                },
                enabled: true,
            },
        ] {
            assert!(RecurringScheduleController::new(None, vec![bad]).is_err());
        }
    }
}
