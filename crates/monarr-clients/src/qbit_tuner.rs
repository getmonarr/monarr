//! Optional external Discounted-UCB (`γ = 0.95`, `+2%` keep margin, `30–60s` window)
//! adaptive tuner driving safe qBittorrent `app/setPreferences` keys.
//!
//! Defaults to `dry_run = true` (advisory recommendations only), retains an exact rollback
//! snapshot before every trial, enforces the coupled libtorrent invariant
//! `send_buffer_low_watermark <= send_buffer_watermark`, validates every emitted patch through
//! `validate_safe_qbit_preferences_json`, and optionally reads `/proc/{pid}/status` `VmRSS`.

use chrono::{DateTime, Utc};
use monarr_core::{
    validate_safe_qbit_preferences_json, MonarrError, QbitSafePreferences, QbitServerState, Result,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const DEFAULT_TUNER_GAMMA: f64 = 0.95;
pub const DEFAULT_TUNER_KEEP_MARGIN: f64 = 0.02;
pub const DEFAULT_TUNER_WINDOW_SECS: u64 = 45;
pub const MIN_TUNER_WINDOW_SECS: u64 = 30;
pub const MAX_TUNER_WINDOW_SECS: u64 = 60;
const MIN_TRIAL_SAMPLES: u32 = 3;
const MIN_GAIN_MIBS: f64 = 0.05;
const NOISE_MULTIPLIER: f64 = 2.58;
const MAX_CONSECUTIVE_REGRESSIONS: u32 = 2;
const REGRESSION_ROLLBACK_MARGIN: f64 = 0.05;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QbitTunerOwnership {
    pub instance_id: String,
    pub endpoint_url: String,
    #[serde(default)]
    pub profile_dir: Option<String>,
    #[serde(default)]
    pub credential_epoch: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QbitAdaptiveComparison {
    pub fixed_baseline_reward: f64,
    pub observed_reward: f64,
    pub cumulative_gain_ratio: f64,
    pub beats_fixed: bool,
    pub consecutive_regressions: u32,
    pub kept_trials: u64,
    pub rolled_back_trials: u64,
    pub rollback_to_fixed_patch: Option<serde_json::Value>,
}

#[derive(Debug, Clone)]
pub struct QbitOwnershipRollback {
    pub changed: bool,
    pub rollback_patch: Option<serde_json::Value>,
    pub quarantined_prior_undo: bool,
}

// Share the client diagnostics thresholds. Missing free-space telemetry is
// represented as zero in older WebAPI snapshots.
pub(crate) const CRITICAL_FREE_BYTES: u64 = 2 << 30;
pub(crate) const HIGH_IO_QUEUE: u64 = 200;

#[derive(Debug, Clone, Copy)]
pub struct QbitDialSpec {
    pub key: &'static str,
    pub min: i64,
    pub max: i64,
    pub step: i64,
    pub default_value: i64,
}

/// Safe external `libtorrent 2.1` preference dials eligible for bounded bandit trials.
/// Connection-storm dials (`max_connec*`, `connection_speed`, `peer_turnover_interval`) are
/// intentionally omitted so operator policies stay leashed.
pub const QBIT_TUNER_DIALS: &[QbitDialSpec] = &[
    QbitDialSpec {
        key: "async_io_threads",
        min: 4,
        max: 32,
        step: 4,
        default_value: 10,
    },
    QbitDialSpec {
        key: "hashing_threads",
        min: 1,
        max: 8,
        step: 1,
        default_value: 2,
    },
    QbitDialSpec {
        key: "file_pool_size",
        min: 40,
        max: 500,
        step: 40,
        default_value: 100,
    },
    QbitDialSpec {
        key: "disk_queue_size",
        min: 33_554_432,
        max: 536_870_912,
        step: 33_554_432,
        default_value: 104_857_600,
    },
    QbitDialSpec {
        key: "checking_memory_use",
        min: 32,
        max: 512,
        step: 32,
        default_value: 64,
    },
    QbitDialSpec {
        key: "send_buffer_watermark",
        min: 512,
        max: 16_384,
        step: 512,
        default_value: 512,
    },
    QbitDialSpec {
        key: "send_buffer_low_watermark",
        min: 10,
        max: 8_192,
        step: 256,
        default_value: 10,
    },
    QbitDialSpec {
        key: "send_buffer_watermark_factor",
        min: 50,
        max: 300,
        step: 25,
        default_value: 50,
    },
    QbitDialSpec {
        key: "request_queue_size",
        min: 250,
        max: 2_000,
        step: 250,
        default_value: 500,
    },
    QbitDialSpec {
        key: "socket_backlog_size",
        min: 30,
        max: 500,
        step: 50,
        default_value: 30,
    },
];

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct QbitTunerConfig {
    pub enabled: bool,
    pub dry_run: bool,
    pub gamma: f64,
    pub keep_margin: f64,
    pub trial_window_secs: u64,
    pub exploration_z: f64,
    pub max_rss_bytes: Option<u64>,
}

impl Default for QbitTunerConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            dry_run: true,
            gamma: DEFAULT_TUNER_GAMMA,
            keep_margin: DEFAULT_TUNER_KEEP_MARGIN,
            trial_window_secs: DEFAULT_TUNER_WINDOW_SECS,
            exploration_z: 2.58,
            max_rss_bytes: None,
        }
    }
}

impl QbitTunerConfig {
    pub fn normalized(mut self) -> Self {
        if !self.gamma.is_finite() {
            self.gamma = DEFAULT_TUNER_GAMMA;
        }
        if !self.keep_margin.is_finite() {
            self.keep_margin = DEFAULT_TUNER_KEEP_MARGIN;
        }
        if !self.exploration_z.is_finite() {
            self.exploration_z = Self::default().exploration_z;
        }
        self.gamma = self.gamma.clamp(0.5, 0.999);
        self.keep_margin = self.keep_margin.clamp(0.0, 0.50);
        self.trial_window_secs = self
            .trial_window_secs
            .clamp(MIN_TUNER_WINDOW_SECS, MAX_TUNER_WINDOW_SECS);
        self.exploration_z = self.exploration_z.clamp(0.1, 5.0);
        self
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct QbitTunerTelemetry {
    pub stale_or_paused: bool,
    pub dl_info_speed: u64,
    pub up_info_speed: u64,
    pub dl_info_data: u64,
    pub up_info_data: u64,
    pub total_wasted_session: u64,
    pub free_space_on_disk: u64,
    pub dl_rate_limit: u64,
    pub up_rate_limit: u64,
    pub use_alt_speed_limits: bool,
    pub queued_io_jobs: u64,
    pub average_time_queue: u64,
    pub read_cache_overload_pct: f64,
    pub write_cache_overload_pct: f64,
    pub total_buffers_size: u64,
    pub total_queued_size: u64,
    pub rss_bytes: Option<u64>,
}

impl QbitTunerTelemetry {
    fn disk_pressure(&self) -> bool {
        (1..CRITICAL_FREE_BYTES).contains(&self.free_space_on_disk)
            || self.queued_io_jobs > HIGH_IO_QUEUE
    }

    fn speed_policy(&self) -> (u64, u64, bool) {
        (
            self.dl_rate_limit,
            self.up_rate_limit,
            self.use_alt_speed_limits,
        )
    }

    pub fn from_server_state(srv: &QbitServerState, rss_bytes: Option<u64>) -> Self {
        let overload = |s: &str| {
            s.trim()
                .trim_end_matches('%')
                .trim()
                .parse::<f64>()
                .ok()
                .filter(|v| v.is_finite())
                .unwrap_or(0.0)
                .clamp(0.0, 100.0)
        };
        Self {
            stale_or_paused: srv.session_paused,
            dl_info_speed: srv.dl_info_speed,
            up_info_speed: srv.up_info_speed,
            dl_info_data: srv.dl_info_data,
            up_info_data: srv.up_info_data,
            total_wasted_session: srv.total_wasted_session,
            free_space_on_disk: srv.free_space_on_disk,
            dl_rate_limit: srv.dl_rate_limit,
            up_rate_limit: srv.up_rate_limit,
            use_alt_speed_limits: srv.use_alt_speed_limits,
            queued_io_jobs: srv.queued_io_jobs,
            average_time_queue: srv.average_time_queue,
            read_cache_overload_pct: overload(&srv.read_cache_overload),
            write_cache_overload_pct: overload(&srv.write_cache_overload),
            total_buffers_size: srv.total_buffers_size,
            total_queued_size: srv.total_queued_size,
            rss_bytes,
        }
    }
}

/// Safe read of resident memory (`VmRSS`) in bytes from Linux `/proc/{pid}/status`.
/// Returns `None` on non-Linux hosts or if the process is inaccessible.
pub fn read_process_rss_bytes(pid: u32) -> Option<u64> {
    let raw = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    parse_proc_status_vm_rss_bytes(&raw)
}

pub(crate) fn parse_proc_status_vm_rss_bytes(status_text: &str) -> Option<u64> {
    for line in status_text.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            let kib = rest.split_whitespace().next()?.parse::<u64>().ok()?;
            return Some(kib.saturating_mul(1024));
        }
    }
    None
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct ArmStats {
    discounted_count: f64,
    discounted_reward_sum: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QbitTunerProposal {
    pub arm_id: String,
    pub dial_key: String,
    pub delta: i64,
    pub dry_run: bool,
    pub patch: serde_json::Value,
    pub rollback_snapshot: BTreeMap<String, i64>,
    pub baseline_reward: f64,
    pub proposed_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QbitTrialVerdict {
    Collecting,
    Kept,
    RolledBack,
    CancelledPressure,
    NoActiveTrial,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QbitTunerEvaluation {
    pub verdict: QbitTrialVerdict,
    pub arm_id: Option<String>,
    pub baseline_reward: f64,
    pub observed_reward: f64,
    pub improvement_ratio: f64,
    pub rollback_patch: Option<serde_json::Value>,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QbitTunerStatus {
    pub enabled: bool,
    pub dry_run: bool,
    pub gamma: f64,
    pub keep_margin: f64,
    pub trial_window_secs: u64,
    pub max_rss_bytes: Option<u64>,
    pub active_trial: Option<QbitTunerProposal>,
    #[serde(default)]
    pub trial_samples: u32,
    pub rollback_available: bool,
    /// A previous process or interrupted write owns the rollback. No sampling
    /// may resume until the operator checks or explicitly abandons it.
    #[serde(default)]
    pub recovery_required: bool,
    pub total_trials: u64,
    pub kept_trials: u64,
    pub rolled_back_trials: u64,
    pub last_evaluation: Option<QbitTunerEvaluation>,
    pub last_rss_bytes: Option<u64>,
    #[serde(default)]
    pub fixed_baseline_reward: Option<f64>,
    #[serde(default)]
    pub ownership_instance_id: Option<String>,
}

fn read_dial_from_prefs(prefs: &QbitSafePreferences, spec: QbitDialSpec) -> Option<i64> {
    let val = match spec.key {
        "async_io_threads" => prefs.async_io_threads,
        "hashing_threads" => prefs.hashing_threads,
        "file_pool_size" => prefs.file_pool_size,
        "disk_queue_size" => prefs.disk_queue_size,
        "checking_memory_use" => prefs.checking_memory_use,
        "send_buffer_watermark" => prefs.send_buffer_watermark,
        "send_buffer_low_watermark" => prefs.send_buffer_low_watermark,
        "send_buffer_watermark_factor" => prefs.send_buffer_watermark_factor,
        "request_queue_size" => prefs.request_queue_size,
        "socket_backlog_size" => prefs.socket_backlog_size,
        _ => None,
    };
    // A synthesized or clamped value cannot restore the operator's settings.
    val.filter(|v| (spec.min..=spec.max).contains(v))
}

/// The tuner only owns the specific observed preferences it changed.
pub fn matches_tuner_patch(prefs: &QbitSafePreferences, patch: &serde_json::Value) -> bool {
    patch.as_object().is_some_and(|object| {
        !object.is_empty()
            && object.iter().all(|(key, value)| {
                QBIT_TUNER_DIALS
                    .iter()
                    .find(|dial| dial.key == key)
                    .and_then(|dial| read_dial_from_prefs(prefs, *dial))
                    .is_some_and(|current| value.as_i64() == Some(current))
            })
    })
}

/// Enforce coupled invariant `send_buffer_low_watermark <= send_buffer_watermark`.
pub fn enforce_send_buffer_coupling(
    proposed_low: Option<i64>,
    proposed_high: Option<i64>,
    current_low: i64,
    current_high: i64,
) -> (Option<i64>, Option<i64>) {
    let mut low = proposed_low;
    let mut high = proposed_high;
    let eff_low = low.unwrap_or(current_low);
    let eff_high = high.unwrap_or(current_high);
    if eff_low > eff_high {
        if proposed_low.is_some() && proposed_high.is_none() {
            // Bump high watermark up to at least eff_low (clamped to dial max).
            high = Some(eff_low.min(16_384));
            if eff_low > 16_384 {
                low = Some(16_384);
            }
        } else {
            // Pull low watermark down to eff_high (clamped to dial min).
            low = Some(eff_high.max(10));
            if eff_high < 10 {
                high = Some(10);
            }
        }
    }
    (low, high)
}

/// The only state that may cross a process boundary. No telemetry, arbitrary
/// WebAPI JSON, credentials or live-mode authorization belong in the journal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QbitTunerUndo {
    dial: String,
    before: i64,
    after: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    other_watermark: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    owner: Option<QbitTunerOwnership>,
}

#[derive(Debug, Clone)]
struct Rollback {
    record: QbitTunerUndo,
    before: BTreeMap<String, i64>,
    patch: serde_json::Value,
}

impl QbitTunerUndo {
    // Regenerate both patches from one bounded dial step. Loading a record
    // never grants access to additional safe preferences outside the tuner.
    fn prepare(self) -> Result<Rollback> {
        const LOW: &str = "send_buffer_low_watermark";
        const HIGH: &str = "send_buffer_watermark";
        let invalid = || MonarrError::Policy("invalid qBittorrent tuner rollback record".into());
        let dial = |key: &str| {
            QBIT_TUNER_DIALS
                .iter()
                .find(|d| d.key == key)
                .ok_or_else(invalid)
        };
        let spec = dial(&self.dial)?;
        let range = spec.min..=spec.max;
        if !range.contains(&self.before)
            || !range.contains(&self.after)
            || self.before.abs_diff(self.after) != spec.step as u64
        {
            return Err(invalid());
        }
        let mut before = BTreeMap::new();
        let patch = if matches!(spec.key, LOW | HIGH) {
            let other = self.other_watermark.ok_or_else(invalid)?;
            let (low, high) = if spec.key == LOW {
                (self.before, other)
            } else {
                (other, self.before)
            };
            let lo = dial(LOW)?;
            let hi = dial(HIGH)?;
            if low > high || !(lo.min..=lo.max).contains(&low) || !(hi.min..=hi.max).contains(&high)
            {
                return Err(invalid());
            }
            let (new_low, new_high) = enforce_send_buffer_coupling(
                (spec.key == LOW).then_some(self.after),
                (spec.key == HIGH).then_some(self.after),
                low,
                high,
            );
            before.insert(LOW.to_owned(), low);
            before.insert(HIGH.to_owned(), high);
            serde_json::json!({ (LOW): new_low.unwrap_or(low), (HIGH): new_high.unwrap_or(high) })
        } else {
            if self.other_watermark.is_some() {
                return Err(invalid());
            }
            before.insert(self.dial.clone(), self.before);
            serde_json::json!({ (spec.key): self.after })
        };
        validate_safe_qbit_preferences_json(&patch)?;
        validate_safe_qbit_preferences_json(&snapshot_to_json(&before))?;
        Ok(Rollback {
            record: self,
            before,
            patch,
        })
    }
}

/// Constant-space trial statistics. A repeated read of sync/maindata can
/// return the same cached server_state, so require advancing byte counters.
#[derive(Debug, Clone)]
struct TrialWindow {
    speed_policy: (u64, u64, bool),
    initial_direction: std::cmp::Ordering,
    started: Instant,
    last_sample: Instant,
    observed_bytes: (u64, u64),
    count: u32,
    mean: f64,
    sum_squared_deviations: f64,
}

impl TrialWindow {
    fn new(baseline: &QbitTunerTelemetry, now: Instant) -> Self {
        Self {
            speed_policy: baseline.speed_policy(),
            initial_direction: (baseline.dl_info_speed > 0).cmp(&(baseline.up_info_speed > 0)),
            started: now,
            last_sample: now,
            observed_bytes: (baseline.dl_info_data, baseline.up_info_data),
            count: 0,
            mean: 0.0,
            sum_squared_deviations: 0.0,
        }
    }

    fn record(&mut self, bytes: (u64, u64), reward: f64, now: Instant, window: Duration) {
        // A fresh poll can advance the counters too soon to train. Remember
        // it anyway so a later cached poll or partial reset cannot count.
        if bytes == self.observed_bytes {
            return;
        }
        self.observed_bytes = bytes;
        if now.saturating_duration_since(self.last_sample) < window / 6 {
            return;
        }
        self.last_sample = now;
        self.count += 1;
        let delta = reward - self.mean;
        self.mean += delta / f64::from(self.count);
        self.sum_squared_deviations += delta * (reward - self.mean);
    }

    fn noise_margin(&self) -> f64 {
        let n = f64::from(self.count);
        NOISE_MULTIPLIER * (self.sum_squared_deviations.max(0.0) / (n * (n - 1.0))).sqrt()
    }
}

/// Stateful Discounted-UCB external tuner for a single qBittorrent instance.
#[derive(Debug, Clone)]
pub struct QbitTuner {
    cfg: QbitTunerConfig,
    arms: BTreeMap<String, ArmStats>,
    active_trial: Option<QbitTunerProposal>,
    window: Option<TrialWindow>,
    last_rollback: Option<Rollback>,
    recovery_required: bool,
    control: Arc<tokio::sync::Mutex<()>>,
    total_trials: u64,
    kept_trials: u64,
    rolled_back_trials: u64,
    last_evaluation: Option<QbitTunerEvaluation>,
    last_rss_bytes: Option<u64>,
    ownership: Option<QbitTunerOwnership>,
    fixed_baseline_reward: Option<f64>,
    fixed_baseline_prefs: BTreeMap<String, i64>,
    consecutive_regressions: u32,
}

impl QbitTuner {
    pub fn new(cfg: QbitTunerConfig) -> Self {
        Self {
            cfg: cfg.normalized(),
            arms: BTreeMap::new(),
            active_trial: None,
            window: None,
            last_rollback: None,
            recovery_required: false,
            control: Arc::new(tokio::sync::Mutex::new(())),
            total_trials: 0,
            kept_trials: 0,
            rolled_back_trials: 0,
            last_evaluation: None,
            last_rss_bytes: None,
            ownership: None,
            fixed_baseline_reward: None,
            fixed_baseline_prefs: BTreeMap::new(),
            consecutive_regressions: 0,
        }
    }

    pub fn set_ownership(&mut self, owner: QbitTunerOwnership) {
        self.ownership = Some(owner);
    }

    /// Reconcile an instance/endpoint/credential ownership change cleanly: never reuse D-UCB
    /// arms or fixed baselines across instances, and emit the prior owner's rollback patch when
    /// `previous_prefs` is available (or quarantine stale undo otherwise).
    pub fn reconcile_ownership_change(
        &mut self,
        next_owner: &QbitTunerOwnership,
        previous_prefs: Option<&QbitSafePreferences>,
    ) -> Result<QbitOwnershipRollback> {
        let undo_owner_differs = self
            .last_rollback
            .as_ref()
            .and_then(|r| r.record.owner.as_ref())
            .is_some_and(|o| o != next_owner);
        let owner_differs = self.ownership.as_ref().is_some_and(|o| o != next_owner);
        if !owner_differs && !undo_owner_differs {
            if self.ownership.is_none() {
                self.ownership = Some(next_owner.clone());
            }
            return Ok(QbitOwnershipRollback {
                changed: false,
                rollback_patch: None,
                quarantined_prior_undo: false,
            });
        }
        let mut rollback_patch = None;
        let mut quarantined_prior_undo = false;
        if self.last_rollback.is_some() {
            if let Some(prefs) = previous_prefs {
                rollback_patch = self.checked_rollback(prefs)?;
            } else {
                let _ = self.force_rollback();
                quarantined_prior_undo = true;
            }
        }
        self.active_trial = None;
        self.window = None;
        self.arms.clear();
        self.fixed_baseline_reward = None;
        self.fixed_baseline_prefs.clear();
        self.consecutive_regressions = 0;
        self.recovery_required = false;
        self.ownership = Some(next_owner.clone());
        Ok(QbitOwnershipRollback {
            changed: true,
            rollback_patch,
            quarantined_prior_undo,
        })
    }

    pub fn record_fixed_baseline(
        &mut self,
        prefs: &QbitSafePreferences,
        baseline: &QbitTunerTelemetry,
    ) {
        let reward = Self::compute_reward(baseline, self.cfg.max_rss_bytes);
        if reward <= 1e-6 || baseline.stale_or_paused || baseline.disk_pressure() {
            return;
        }
        let mut snap = BTreeMap::new();
        for &spec in QBIT_TUNER_DIALS {
            if let Some(val) = read_dial_from_prefs(prefs, spec) {
                snap.insert(spec.key.to_string(), val);
            }
        }
        self.fixed_baseline_reward = Some(reward);
        self.fixed_baseline_prefs = snap;
        self.consecutive_regressions = 0;
    }

    /// Compare live adaptive performance against the fixed initial baseline and emit a
    /// verified rollback patch to fixed settings if sustained regression occurs.
    pub fn check_fixed_baseline_regression(
        &mut self,
        observed: &QbitTunerTelemetry,
        current_prefs: &QbitSafePreferences,
    ) -> QbitAdaptiveComparison {
        let observed_reward = Self::compute_reward(observed, self.cfg.max_rss_bytes);
        let fixed_reward = self.fixed_baseline_reward.unwrap_or(observed_reward);
        let threshold = fixed_reward * (1.0 - REGRESSION_ROLLBACK_MARGIN);
        let mut rollback_to_fixed_patch = None;

        if !observed.stale_or_paused
            && !observed.disk_pressure()
            && self.fixed_baseline_reward.is_some()
        {
            if observed_reward < threshold {
                self.consecutive_regressions = self.consecutive_regressions.saturating_add(1);
                if self.consecutive_regressions >= MAX_CONSECUTIVE_REGRESSIONS
                    && !self.fixed_baseline_prefs.is_empty()
                {
                    let mut diff = BTreeMap::new();
                    for &spec in QBIT_TUNER_DIALS {
                        if let Some(&orig) = self.fixed_baseline_prefs.get(spec.key) {
                            if read_dial_from_prefs(current_prefs, spec) != Some(orig) {
                                diff.insert(spec.key.to_string(), orig);
                            }
                        }
                    }
                    if let (Some(&orig_low), Some(&orig_high)) = (
                        self.fixed_baseline_prefs.get("send_buffer_low_watermark"),
                        self.fixed_baseline_prefs.get("send_buffer_watermark"),
                    ) {
                        if diff.contains_key("send_buffer_low_watermark")
                            || diff.contains_key("send_buffer_watermark")
                        {
                            diff.insert("send_buffer_low_watermark".into(), orig_low);
                            diff.insert("send_buffer_watermark".into(), orig_high);
                        }
                    }
                    if !diff.is_empty() {
                        let candidate = snapshot_to_json(&diff);
                        if validate_safe_qbit_preferences_json(&candidate).is_ok() {
                            rollback_to_fixed_patch = Some(candidate);
                        }
                    }
                    self.active_trial = None;
                    self.window = None;
                    if rollback_to_fixed_patch.is_some() {
                        self.rolled_back_trials = self.rolled_back_trials.saturating_add(1);
                        self.consecutive_regressions = 0;
                    }
                }
            } else {
                self.consecutive_regressions = 0;
            }
        }
        let cumulative_gain_ratio = if fixed_reward > 1e-6 {
            (observed_reward - fixed_reward) / fixed_reward
        } else {
            0.0
        };
        QbitAdaptiveComparison {
            fixed_baseline_reward: fixed_reward,
            observed_reward,
            cumulative_gain_ratio,
            beats_fixed: observed_reward >= fixed_reward,
            consecutive_regressions: self.consecutive_regressions,
            kept_trials: self.kept_trials,
            rolled_back_trials: self.rolled_back_trials,
            rollback_to_fixed_patch,
        }
    }

    pub fn config(&self) -> &QbitTunerConfig {
        &self.cfg
    }

    /// Serialize writes per qBittorrent instance without holding the fleet lock across HTTP.
    pub fn control_lock(&self) -> Arc<tokio::sync::Mutex<()>> {
        Arc::clone(&self.control)
    }

    pub fn update_config(&mut self, next: QbitTunerConfig) {
        if (!next.enabled || !next.dry_run) && self.active_trial.as_ref().is_some_and(|t| t.dry_run)
        {
            self.active_trial = None;
            self.window = None;
        }
        self.cfg = next.normalized();
    }

    pub fn undo_record(&self) -> Option<&QbitTunerUndo> {
        self.last_rollback.as_ref().map(|undo| &undo.record)
    }

    /// An interrupted measurement cannot be resumed safely. The durable
    /// record only authorizes comparison against a fresh preferences read.
    pub fn restore_undo(&mut self, record: QbitTunerUndo) -> Result<()> {
        let rollback = record.prepare()?;
        self.window = None;
        self.active_trial = None;
        self.last_rollback = Some(rollback);
        self.recovery_required = true;
        Ok(())
    }

    /// Compute normalized scalar reward from qBittorrent `server_state` + optional RSS.
    /// Higher is better (MiB/s effective goodput minus queue/cache-overload/RSS penalties).
    pub fn compute_reward(sample: &QbitTunerTelemetry, max_rss_bytes: Option<u64>) -> f64 {
        let throughput_mibs =
            (sample.dl_info_speed.saturating_add(sample.up_info_speed)) as f64 / (1024.0 * 1024.0);
        let io_penalty = (sample.queued_io_jobs as f64 / 200.0).min(5.0);
        let latency_penalty = (sample.average_time_queue as f64 / 500.0).min(5.0);
        let overload_penalty =
            ((sample.read_cache_overload_pct + sample.write_cache_overload_pct) / 20.0).min(10.0);
        let rss_penalty = match (sample.rss_bytes, max_rss_bytes) {
            (Some(rss), Some(cap)) if cap > 0 && rss > cap => {
                ((rss - cap) as f64 / cap as f64) * 50.0
            }
            _ => 0.0,
        };
        (throughput_mibs - io_penalty - latency_penalty - overload_penalty - rss_penalty).max(0.0)
    }

    fn under_rss_pressure(&self, sample: &QbitTunerTelemetry) -> bool {
        self.cfg
            .max_rss_bytes
            .is_some_and(|cap| sample.rss_bytes.is_none_or(|rss| rss >= cap))
    }

    /// Select the highest Discounted-UCB (`γ = 0.95`) candidate dial adjustment, validate it
    /// against `validate_safe_qbit_preferences_json`, and record the rollback snapshot.
    pub fn propose_trial(
        &mut self,
        prefs: &QbitSafePreferences,
        baseline: &QbitTunerTelemetry,
    ) -> Result<Option<QbitTunerProposal>> {
        self.last_rss_bytes = baseline.rss_bytes;
        let baseline_reward = Self::compute_reward(baseline, self.cfg.max_rss_bytes);
        if !self.cfg.enabled
            || self.recovery_required
            || self.active_trial.is_some()
            || self.under_rss_pressure(baseline)
            || baseline.disk_pressure()
            || baseline.stale_or_paused
            || baseline_reward <= 1e-6
        {
            return Ok(None);
        }

        if self.fixed_baseline_reward.is_none() {
            self.record_fixed_baseline(prefs, baseline);
        }
        let total_n: f64 = self
            .arms
            .values()
            .map(|a| a.discounted_count)
            .sum::<f64>()
            .max(1.0);

        let Some(low_spec) = QBIT_TUNER_DIALS
            .iter()
            .find(|d| d.key == "send_buffer_low_watermark")
            .copied()
        else {
            return Err(monarr_core::MonarrError::Internal(
                "missing send_buffer_low_watermark dial spec".into(),
            ));
        };
        let Some(high_spec) = QBIT_TUNER_DIALS
            .iter()
            .find(|d| d.key == "send_buffer_watermark")
            .copied()
        else {
            return Err(monarr_core::MonarrError::Internal(
                "missing send_buffer_watermark dial spec".into(),
            ));
        };
        let watermarks = read_dial_from_prefs(prefs, low_spec)
            .zip(read_dial_from_prefs(prefs, high_spec))
            .filter(|(low, high)| low <= high);

        let mut best: Option<(f64, QbitDialSpec, i64, String, i64)> = None;
        for &spec in QBIT_TUNER_DIALS {
            let Some(cur) = read_dial_from_prefs(prefs, spec) else {
                continue;
            };
            if (spec.key == low_spec.key || spec.key == high_spec.key) && watermarks.is_none() {
                continue;
            }
            for dir in [1i64, -1i64] {
                let target = cur.saturating_add(dir.saturating_mul(spec.step));
                if target < spec.min || target > spec.max || target == cur {
                    continue;
                }
                let arm_id = format!("{}:{}", spec.key, if dir > 0 { "up" } else { "down" });
                let score = match self.arms.get(&arm_id) {
                    Some(st) if st.discounted_count > 1e-6 => {
                        let mean = st.discounted_reward_sum / st.discounted_count;
                        let bonus = self.cfg.exploration_z
                            * (total_n.ln().max(0.0) / st.discounted_count).sqrt();
                        mean + bonus
                    }
                    _ => f64::INFINITY,
                };
                let replace = match &best {
                    None => true,
                    Some((b_score, _, _, b_id, _)) => {
                        score > *b_score || (score == *b_score && arm_id < *b_id)
                    }
                };
                if replace {
                    best = Some((score, spec, dir * spec.step, arm_id, target));
                }
            }
        }

        let Some((_, spec, delta, arm_id, target)) = best else {
            return Ok(None);
        };

        let rollback = QbitTunerUndo {
            dial: spec.key.to_owned(),
            before: target - delta,
            after: target,
            other_watermark: if spec.key == low_spec.key {
                watermarks.map(|(_, high)| high)
            } else if spec.key == high_spec.key {
                watermarks.map(|(low, _)| low)
            } else {
                None
            },
            owner: self.ownership.clone(),
        }
        .prepare()?;
        let proposal = QbitTunerProposal {
            arm_id,
            dial_key: spec.key.to_string(),
            delta,
            dry_run: self.cfg.dry_run,
            patch: rollback.patch.clone(),
            rollback_snapshot: rollback.before.clone(),
            baseline_reward,
            proposed_at: Utc::now(),
        };
        self.window = Some(TrialWindow::new(baseline, Instant::now()));
        if !proposal.dry_run {
            self.last_rollback = Some(rollback);
        }
        self.active_trial = Some(proposal.clone());
        self.total_trials = self.total_trials.saturating_add(1);
        Ok(Some(proposal))
    }

    /// Evaluate at most once per fresh transfer observation. A mature trial
    /// needs three samples, a material gain, and improvement above its noise.
    pub fn evaluate_active_trial(&mut self, observed: &QbitTunerTelemetry) -> QbitTunerEvaluation {
        self.evaluate_at(observed, Instant::now())
    }

    fn evaluate_at(&mut self, observed: &QbitTunerTelemetry, now: Instant) -> QbitTunerEvaluation {
        self.last_rss_bytes = observed.rss_bytes;
        let reward = Self::compute_reward(observed, self.cfg.max_rss_bytes);
        let disk_pressure = !observed.stale_or_paused && observed.disk_pressure();
        let pressure = self.under_rss_pressure(observed) || disk_pressure;
        let (Some(trial), Some(window)) = (&self.active_trial, &mut self.window) else {
            return QbitTunerEvaluation {
                verdict: QbitTrialVerdict::NoActiveTrial,
                arm_id: None,
                baseline_reward: 0.0,
                observed_reward: reward,
                improvement_ratio: 0.0,
                rollback_patch: None,
                reason: "no active tuner trial to evaluate".into(),
            };
        };
        let duration = Duration::from_secs(self.cfg.trial_window_secs);
        let elapsed = now.saturating_duration_since(window.started);
        let bytes = (observed.dl_info_data, observed.up_info_data);
        let reset = bytes.0 < window.observed_bytes.0 || bytes.1 < window.observed_bytes.1;
        let expired = elapsed >= duration * 2;
        let base = trial.baseline_reward;
        // Never attribute a switched speed schedule or a complete change
        // from upload-only to download-only (or vice versa) to our dial.
        let direction = (observed.dl_info_speed > 0).cmp(&(observed.up_info_speed > 0));
        let incomparable = !observed.stale_or_paused
            && (observed.speed_policy() != window.speed_policy
                || (direction != std::cmp::Ordering::Equal
                    && direction.reverse() == window.initial_direction));
        if !pressure && !reset && !expired && !incomparable {
            if !observed.stale_or_paused {
                window.record(bytes, reward, now, duration);
            }
            if elapsed < duration || window.count < MIN_TRIAL_SAMPLES || window.last_sample != now {
                return QbitTunerEvaluation {
                    verdict: QbitTrialVerdict::Collecting,
                    arm_id: Some(trial.arm_id.clone()),
                    baseline_reward: base,
                    observed_reward: window.mean,
                    improvement_ratio: 0.0,
                    rollback_patch: None,
                    reason: format!(
                        "{} fresh samples in {}s, need at least {} over {}s",
                        window.count,
                        elapsed.as_secs(),
                        MIN_TRIAL_SAMPLES,
                        duration.as_secs()
                    ),
                };
            }
        }

        let gain = window.mean - base;
        let ratio = gain / base;
        let (verdict, reason) = if disk_pressure {
            (
                QbitTrialVerdict::CancelledPressure,
                "critical free disk space or excessive queued disk jobs".to_owned(),
            )
        } else if pressure {
            (
                QbitTrialVerdict::CancelledPressure,
                "resident memory reached its ceiling or the required measurement is missing"
                    .to_owned(),
            )
        } else if incomparable {
            (
                QbitTrialVerdict::RolledBack,
                "speed policy or transfer direction changed during trial".to_owned(),
            )
        } else if reset || expired {
            (
                QbitTrialVerdict::RolledBack,
                "transfer counters reset or the observation window expired".to_owned(),
            )
        } else {
            let required = (base * self.cfg.keep_margin)
                .max(MIN_GAIN_MIBS)
                .max(window.noise_margin());
            let verdict = if gain >= required {
                QbitTrialVerdict::Kept
            } else {
                QbitTrialVerdict::RolledBack
            };
            // Cached, expired, advisory and pressure samples provide no causal
            // evidence for a dial change. Train only on completed live trials.
            if !trial.dry_run {
                for stats in self.arms.values_mut() {
                    stats.discounted_count *= self.cfg.gamma;
                    stats.discounted_reward_sum *= self.cfg.gamma;
                }
                let stats = self.arms.entry(trial.arm_id.clone()).or_default();
                stats.discounted_count += 1.0;
                stats.discounted_reward_sum +=
                    ((gain - window.noise_margin()) / base).clamp(-1.0, 1.0);
            }
            (
                verdict,
                format!(
                    "{} samples, gain {:+.3} MiB/s, required {:.3} MiB/s",
                    window.count, gain, required
                ),
            )
        };
        let rollback = verdict != QbitTrialVerdict::Kept;
        let evaluation = QbitTunerEvaluation {
            verdict,
            arm_id: Some(trial.arm_id.clone()),
            baseline_reward: base,
            observed_reward: window.mean,
            improvement_ratio: if pressure || reset || expired || incomparable {
                0.0
            } else {
                ratio
            },
            rollback_patch: (rollback && !trial.dry_run)
                .then(|| snapshot_to_json(&trial.rollback_snapshot)),
            reason,
        };
        if rollback {
            self.rolled_back_trials = self.rolled_back_trials.saturating_add(1);
        } else {
            self.kept_trials = self.kept_trials.saturating_add(1);
        }
        self.active_trial = None;
        self.window = None;
        self.last_evaluation = Some(evaluation.clone());
        evaluation
    }

    /// Clear `last_rollback` only AFTER the caller confirms the rollback patch was applied.
    pub fn acknowledge_rollback(&mut self) {
        self.last_rollback = None;
        self.recovery_required = false;
    }

    /// Consume a live rollback once. Dry-run proposals never supply writes.
    pub fn force_rollback(&mut self) -> Option<serde_json::Value> {
        self.window = None;
        self.active_trial = None;
        self.recovery_required = false;
        let trial = self.last_rollback.take()?;
        Some(snapshot_to_json(&trial.before))
    }

    /// Refuse to overwrite a later operator edit. If a previous request timed
    /// out after writing the rollback, recognize it without a duplicate write.
    pub fn checked_rollback(
        &mut self,
        prefs: &QbitSafePreferences,
    ) -> Result<Option<serde_json::Value>> {
        let Some(trial) = self.last_rollback.as_ref() else {
            return Ok(None);
        };
        if matches_tuner_patch(prefs, &snapshot_to_json(&trial.before)) {
            self.force_rollback();
            return Ok(None);
        }
        if !matches_tuner_patch(prefs, &trial.patch) {
            return Err(MonarrError::Policy(
                "tuned preferences changed externally, refusing rollback".into(),
            ));
        }
        Ok(self.force_rollback())
    }

    pub fn status(&self) -> QbitTunerStatus {
        QbitTunerStatus {
            enabled: self.cfg.enabled,
            dry_run: self.cfg.dry_run,
            gamma: self.cfg.gamma,
            keep_margin: self.cfg.keep_margin,
            trial_window_secs: self.cfg.trial_window_secs,
            max_rss_bytes: self.cfg.max_rss_bytes,
            active_trial: self.active_trial.clone(),
            trial_samples: self.window.as_ref().map_or(0, |window| window.count),
            rollback_available: self.last_rollback.is_some(),
            recovery_required: self.recovery_required,
            total_trials: self.total_trials,
            kept_trials: self.kept_trials,
            rolled_back_trials: self.rolled_back_trials,
            last_evaluation: self.last_evaluation.clone(),
            last_rss_bytes: self.last_rss_bytes,
            fixed_baseline_reward: self.fixed_baseline_reward,
            ownership_instance_id: self.ownership.as_ref().map(|o| o.instance_id.clone()),
        }
    }
}

fn snapshot_to_json(snap: &BTreeMap<String, i64>) -> serde_json::Value {
    let mut map = serde_json::Map::with_capacity(snap.len());
    for (k, v) in snap {
        map.insert(k.clone(), serde_json::json!(v));
    }
    serde_json::Value::Object(map)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn measure(tuner: &mut QbitTuner, speeds: [u64; 3]) -> QbitTunerEvaluation {
        let start = tuner.window.as_ref().unwrap().started;
        let mut result = None;
        for (i, speed) in speeds.into_iter().enumerate() {
            let observed = QbitTunerTelemetry {
                dl_info_data: (i + 1) as u64 * 640 * 1024 * 1024,
                dl_info_speed: speed * 1024 * 1024,
                ..Default::default()
            };
            let eval =
                tuner.evaluate_at(&observed, start + Duration::from_secs(15 * (i + 1) as u64));
            if i < 2 {
                assert_eq!(eval.verdict, QbitTrialVerdict::Collecting);
                assert!(eval.rollback_patch.is_none());
            }
            result = Some(eval);
        }
        result.unwrap()
    }

    #[test]
    fn tuner_enforces_defaults_keep_margin_rollback_and_coupling() {
        let cfg = QbitTunerConfig::default();
        assert!(!cfg.enabled);
        assert!(cfg.dry_run, "tuner must default to dry_run advisory mode");
        assert!((cfg.gamma - 0.95).abs() < 1e-9);
        assert!((cfg.keep_margin - 0.02).abs() < 1e-9);
        assert!((30..=60).contains(&cfg.trial_window_secs));

        // Window clamping to [30, 60].
        assert_eq!(
            QbitTunerConfig {
                trial_window_secs: 5,
                ..Default::default()
            }
            .normalized()
            .trial_window_secs,
            30
        );
        assert_eq!(
            QbitTunerConfig {
                trial_window_secs: 600,
                ..Default::default()
            }
            .normalized()
            .trial_window_secs,
            60
        );

        // Coupled send_buffer watermark invariant.
        let (low, high) = enforce_send_buffer_coupling(Some(2048), None, 512, 1024);
        assert_eq!(low, Some(2048));
        assert_eq!(high, Some(2048));
        let (low2, high2) = enforce_send_buffer_coupling(None, Some(512), 1024, 2048);
        assert_eq!(low2, Some(512));
        assert_eq!(high2, Some(512));

        // Trial keep (+5% > +2%) vs rollback (+1% < +2%).
        let mut tuner = QbitTuner::new(QbitTunerConfig {
            enabled: true,
            dry_run: false,
            ..Default::default()
        });
        let prefs = QbitSafePreferences {
            async_io_threads: Some(12),
            ..Default::default()
        };
        let base = QbitTunerTelemetry {
            dl_info_speed: 100 * 1024 * 1024,
            ..Default::default()
        };
        let prop = tuner.propose_trial(&prefs, &base).unwrap().unwrap();
        assert!(!prop.dry_run);
        // Only +1% improvement -> rolled back with original snapshot.
        let eval_rb = measure(&mut tuner, [101; 3]);
        assert_eq!(eval_rb.verdict, QbitTrialVerdict::RolledBack);
        assert!(eval_rb.rollback_patch.is_some());
        assert_eq!(tuner.status().rolled_back_trials, 1);

        // Next trial with +5% improvement -> kept!
        let _prop2 = tuner.propose_trial(&prefs, &base).unwrap().unwrap();
        let eval_keep = measure(&mut tuner, [105; 3]);
        assert_eq!(eval_keep.verdict, QbitTrialVerdict::Kept);
        assert!(eval_keep.rollback_patch.is_none());
        assert_eq!(tuner.status().kept_trials, 1);

        // Proc status parser.
        let sample = "Name:\tqbittorrent-nox\nVmPeak:\t512000 kB\nVmRSS:\t131072 kB\n";
        assert_eq!(parse_proc_status_vm_rss_bytes(sample), Some(131_072 * 1024));
    }

    #[test]
    fn tuner_dry_run_omits_rollback_idle_baseline_not_kept_and_dial_defaults_in_bounds() {
        for dial in QBIT_TUNER_DIALS {
            assert!(
                (dial.min..=dial.max).contains(&dial.default_value),
                "dial '{}' default {} outside [{}, {}]",
                dial.key,
                dial.default_value,
                dial.min,
                dial.max
            );
        }

        // Dry-run rollback must NEVER emit a rollback_patch (nothing was applied).
        let mut dry_tuner = QbitTuner::new(QbitTunerConfig {
            enabled: true,
            dry_run: true,
            ..Default::default()
        });
        let prefs = QbitSafePreferences {
            async_io_threads: Some(12),
            ..Default::default()
        };
        let active_base = QbitTunerTelemetry {
            dl_info_speed: 50 * 1024 * 1024,
            ..Default::default()
        };
        let prop = dry_tuner
            .propose_trial(&prefs, &active_base)
            .unwrap()
            .unwrap();
        assert!(prop.dry_run);
        let eval_dry = measure(&mut dry_tuner, [50; 3]);
        assert_eq!(eval_dry.verdict, QbitTrialVerdict::RolledBack);
        assert!(
            eval_dry.rollback_patch.is_none(),
            "dry-run trial must return rollback_patch: None"
        );

        // Idle baseline (reward == 0.0) must NOT keep trial on arbitrary single-sample noise.
        let mut live_tuner = QbitTuner::new(QbitTunerConfig {
            enabled: true,
            dry_run: false,
            ..Default::default()
        });
        let idle_base = QbitTunerTelemetry::default();
        assert!(live_tuner
            .propose_trial(&prefs, &idle_base)
            .unwrap()
            .is_none());
        assert!(dry_tuner.force_rollback().is_none());
        assert!(dry_tuner.arms.is_empty());
    }

    #[test]
    fn noisy_or_repeated_samples_do_not_justify_a_change() {
        let mut tuner = QbitTuner::new(QbitTunerConfig {
            enabled: true,
            dry_run: false,
            ..Default::default()
        });
        let prefs = QbitSafePreferences {
            hashing_threads: Some(4),
            ..Default::default()
        };
        let base = QbitTunerTelemetry {
            dl_info_speed: 100 * 1024 * 1024,
            ..Default::default()
        };
        let stale = QbitTunerTelemetry {
            stale_or_paused: true,
            dl_info_data: 1,
            ..base.clone()
        };
        assert!(tuner.propose_trial(&prefs, &stale).unwrap().is_none());
        tuner.propose_trial(&prefs, &base).unwrap().unwrap();
        let now = tuner.window.as_ref().unwrap().started;
        tuner.evaluate_at(&stale, now + Duration::from_secs(10));
        for elapsed in [15, 30, 45] {
            let eval = tuner.evaluate_at(&base, now + Duration::from_secs(elapsed));
            assert_eq!(eval.verdict, QbitTrialVerdict::Collecting);
        }
        assert_eq!(tuner.status().trial_samples, 0);
        let expired = tuner.evaluate_at(&base, now + Duration::from_secs(90));
        assert_eq!(expired.verdict, QbitTrialVerdict::RolledBack);
        assert_eq!(expired.rollback_patch.unwrap()["hashing_threads"], 4);
        assert!(tuner.arms.is_empty());
        tuner.propose_trial(&prefs, &base).unwrap().unwrap();
        let burst = measure(&mut tuner, [98, 100, 145]);
        assert!(burst.observed_reward > burst.baseline_reward);
        assert_eq!(burst.verdict, QbitTrialVerdict::RolledBack);
    }

    #[test]
    fn only_observed_in_range_preferences_are_reversible_and_rollback_is_single_use() {
        let mut tuner = QbitTuner::new(QbitTunerConfig {
            enabled: true,
            dry_run: false,
            ..Default::default()
        });
        let baseline = QbitTunerTelemetry {
            dl_info_speed: 1024 * 1024,
            ..Default::default()
        };
        let mut prefs = QbitSafePreferences {
            max_concurrent_http_announces: Some(50),
            async_io_threads: Some(1000),
            send_buffer_low_watermark: Some(256),
            ..Default::default()
        };
        assert!(tuner.propose_trial(&prefs, &baseline).unwrap().is_none());
        prefs.hashing_threads = Some(4);
        let trial = tuner.propose_trial(&prefs, &baseline).unwrap().unwrap();
        assert_eq!(trial.dial_key, "hashing_threads");
        prefs.hashing_threads = Some(8);
        assert!(tuner.checked_rollback(&prefs).is_err());
        prefs.hashing_threads = trial.patch["hashing_threads"].as_i64();
        let rollback = tuner.checked_rollback(&prefs).unwrap().unwrap();
        assert_eq!(rollback, serde_json::json!({ "hashing_threads": 4 }));
        assert!(tuner.force_rollback().is_none());
    }

    #[test]
    fn restored_undo_only_allows_a_validated_coupled_rollback() {
        let mut tuner = QbitTuner::new(QbitTunerConfig {
            enabled: true,
            dry_run: false,
            ..Default::default()
        });
        let encoded = serde_json::json!({
            "dial": "send_buffer_low_watermark", "before": 500, "after": 756,
            "other_watermark": 512
        });
        for (key, bad) in [
            ("dial", serde_json::json!("max_concurrent_http_announces")),
            ("after", serde_json::json!(755)),
            ("other_watermark", serde_json::json!(400)),
            ("other_watermark", serde_json::Value::Null),
        ] {
            let mut invalid = encoded.clone();
            invalid[key] = bad;
            assert!(tuner
                .restore_undo(serde_json::from_value(invalid).unwrap())
                .is_err());
            assert!(!tuner.status().rollback_available);
        }
        tuner
            .restore_undo(serde_json::from_value(encoded.clone()).unwrap())
            .unwrap();
        assert_eq!(serde_json::to_value(tuner.undo_record()).unwrap(), encoded);
        assert!(tuner.status().recovery_required);
        let mut prefs = QbitSafePreferences {
            send_buffer_low_watermark: Some(756),
            send_buffer_watermark: Some(900),
            ..Default::default()
        };
        assert!(tuner
            .propose_trial(
                &prefs,
                &QbitTunerTelemetry {
                    dl_info_speed: 1024 * 1024,
                    ..Default::default()
                }
            )
            .unwrap()
            .is_none());
        assert!(tuner.checked_rollback(&prefs).is_err());
        prefs.send_buffer_watermark = Some(756);
        assert_eq!(
            tuner.checked_rollback(&prefs).unwrap().unwrap(),
            serde_json::json!({
                "send_buffer_low_watermark": 500, "send_buffer_watermark": 512
            })
        );
        assert!(!tuner.status().recovery_required);
        assert!(!tuner.status().rollback_available);
    }

    #[test]
    fn replay_burst_cannot_count_cached_demand_or_hide_a_counter_reset() {
        let prefs = QbitSafePreferences {
            hashing_threads: Some(4),
            ..Default::default()
        };
        for dry_run in [true, false] {
            let mut tuner = QbitTuner::new(QbitTunerConfig {
                enabled: true,
                dry_run,
                ..Default::default()
            });
            let mut sample = QbitTunerTelemetry {
                dl_info_speed: 10 << 20,
                ..Default::default()
            };
            tuner.propose_trial(&prefs, &sample).unwrap().unwrap();
            let start = tuner.window.as_ref().unwrap().started;
            sample.dl_info_speed = 12 << 20;
            // A burst just after the second sample is too early to train.
            // Reading that same observation at maturity must not prove a gain.
            for (time, mib) in [(15, 180), (30, 360), (31, 372), (45, 372)] {
                sample.dl_info_data = mib << 20;
                let evaluation = tuner.evaluate_at(&sample, start + Duration::from_secs(time));
                assert_eq!(evaluation.verdict, QbitTrialVerdict::Collecting);
            }
            assert_eq!(tuner.status().trial_samples, 2);
            // The counter now sits between the last accepted sample and
            // the last observed value. A restarted client invalidates both.
            sample.dl_info_data = 365 << 20;
            let evaluation = tuner.evaluate_at(&sample, start + Duration::from_secs(46));
            assert_eq!(evaluation.verdict, QbitTrialVerdict::RolledBack);
            assert_eq!(evaluation.rollback_patch.is_some(), !dry_run);
            assert_eq!(evaluation.improvement_ratio, 0.0);
            assert!(tuner.arms.is_empty());
        }
    }

    #[test]
    fn replay_holds_disk_pressure_and_rolls_back_changed_demand_without_learning() {
        let initial = QbitServerState {
            dl_info_speed: 2 << 20,
            free_space_on_disk: CRITICAL_FREE_BYTES,
            queued_io_jobs: HIGH_IO_QUEUE,
            ..Default::default()
        };
        let prefs = QbitSafePreferences {
            async_io_threads: Some(12),
            ..Default::default()
        };
        for dry_run in [false, true] {
            for (key, value, disk) in [
                ("free_space_on_disk", CRITICAL_FREE_BYTES - 1, true),
                ("queued_io_jobs", HIGH_IO_QUEUE + 1, true),
                ("dl_rate_limit", 16 << 20, false),
                ("up_rate_limit", 8 << 20, false),
                ("use_alt_speed_limits", 1, false),
                ("up_info_speed", 40 << 20, false),
            ] {
                let mut tuner = QbitTuner::new(QbitTunerConfig {
                    enabled: true,
                    dry_run,
                    ..Default::default()
                });
                let mut changed = initial.clone();
                changed.dl_info_speed = 40 << 20;
                changed.dl_info_data = 200 << 20;
                match key {
                    "free_space_on_disk" => changed.free_space_on_disk = value,
                    "queued_io_jobs" => changed.queued_io_jobs = value,
                    "dl_rate_limit" => changed.dl_rate_limit = value,
                    "up_rate_limit" => changed.up_rate_limit = value,
                    "use_alt_speed_limits" => changed.use_alt_speed_limits = true,
                    _ => {
                        changed.dl_info_speed = 0;
                        changed.up_info_speed = value;
                        changed.up_info_data = changed.dl_info_data;
                    }
                }
                let sample = QbitTunerTelemetry::from_server_state(&changed, None);
                if disk {
                    assert!(tuner.propose_trial(&prefs, &sample).unwrap().is_none());
                }
                tuner
                    .propose_trial(
                        &prefs,
                        &QbitTunerTelemetry::from_server_state(&initial, None),
                    )
                    .unwrap()
                    .unwrap();
                let eval = tuner.evaluate_active_trial(&sample);
                assert_eq!(
                    eval.verdict,
                    if disk {
                        QbitTrialVerdict::CancelledPressure
                    } else {
                        QbitTrialVerdict::RolledBack
                    }
                );
                assert_eq!(eval.rollback_patch.is_some(), !dry_run);
                assert_eq!(eval.improvement_ratio, 0.0);
                assert!(tuner.arms.is_empty());
            }
        }
    }

    #[test]
    fn replay_disk_pressure_interrupted_rollback_preserves_manual_changes() {
        let cfg = QbitTunerConfig {
            enabled: true,
            dry_run: false,
            ..Default::default()
        };
        let mut tuner = QbitTuner::new(cfg.clone());
        let prefs = QbitSafePreferences {
            async_io_threads: Some(12),
            max_concurrent_http_announces: Some(50),
            ..Default::default()
        };
        let mut state = QbitServerState {
            up_info_speed: 5 << 20,
            free_space_on_disk: 4 << 30,
            ..Default::default()
        };
        let baseline = QbitTunerTelemetry::from_server_state(&state, None);
        let trial = tuner.propose_trial(&prefs, &baseline).unwrap().unwrap();
        let saved = serde_json::to_vec(tuner.undo_record().unwrap()).unwrap();
        let start = tuner.window.as_ref().unwrap().started;
        // An apparent gain is still unsafe if the disk fills at maturity.
        state.up_info_speed = 6 << 20;
        for time in [15, 30, 45] {
            state.up_info_data = time * state.up_info_speed;
            if time == 45 {
                state.free_space_on_disk = CRITICAL_FREE_BYTES - 1;
            }
            let sample = QbitTunerTelemetry::from_server_state(&state, None);
            tuner.evaluate_at(&sample, start + Duration::from_secs(time));
        }
        let eval = tuner.status().last_evaluation.unwrap();
        assert_eq!(eval.verdict, QbitTrialVerdict::CancelledPressure);
        assert!(tuner.arms.is_empty());
        let original = serde_json::json!({"async_io_threads": 12});
        assert_eq!(eval.rollback_patch.as_ref(), Some(&original));

        // Simulate interruption before confirmation, then an operator edit.
        let restart = || {
            let mut restored = QbitTuner::new(cfg.clone());
            restored
                .restore_undo(serde_json::from_slice(&saved).unwrap())
                .unwrap();
            restored
        };
        let mut recovered = restart();
        let mut current = prefs.clone();
        current.async_io_threads = Some(20);
        current.max_concurrent_http_announces = Some(30);
        assert!(recovered.checked_rollback(&current).is_err());
        assert!(recovered.status().recovery_required);
        assert!(recovered
            .propose_trial(&current, &baseline)
            .unwrap()
            .is_none());
        current.async_io_threads = trial.patch["async_io_threads"].as_i64();
        assert_eq!(
            recovered.checked_rollback(&current).unwrap(),
            Some(original)
        );
        // A lost reply after a successful restore needs no second write.
        current.async_io_threads = prefs.async_io_threads;
        let mut confirmed = restart();
        assert!(confirmed.checked_rollback(&current).unwrap().is_none());
        assert!(!confirmed.status().recovery_required);
        assert!(confirmed.undo_record().is_none());
    }

    #[test]
    fn rss_ceiling_and_missing_measurements_cancel_without_training() {
        let mut tuner = QbitTuner::new(QbitTunerConfig {
            enabled: true,
            dry_run: false,
            max_rss_bytes: Some(100),
            ..Default::default()
        });
        let prefs = QbitSafePreferences {
            hashing_threads: Some(4),
            ..Default::default()
        };
        let mut sample = QbitTunerTelemetry {
            dl_info_speed: 1024 * 1024,
            ..Default::default()
        };
        assert!(tuner.propose_trial(&prefs, &sample).unwrap().is_none());
        sample.rss_bytes = Some(80);
        tuner.propose_trial(&prefs, &sample).unwrap().unwrap();
        sample.rss_bytes = Some(100);
        let eval = tuner.evaluate_active_trial(&sample);
        assert_eq!(eval.verdict, QbitTrialVerdict::CancelledPressure);
        assert!(eval.rollback_patch.is_some());
        assert!(tuner.arms.is_empty());
    }

    #[test]
    fn tuner_preview_mode_stays_locked_across_pressure_and_resets() {
        let default_cfg = QbitTunerConfig::default();
        assert!(!default_cfg.enabled);
        assert!(
            default_cfg.dry_run,
            "default tuner config must remain preview-locked"
        );

        let mut tuner = QbitTuner::new(QbitTunerConfig {
            enabled: true,
            ..default_cfg
        });
        assert!(tuner.status().dry_run);

        let prefs = QbitSafePreferences {
            async_io_threads: Some(12),
            hashing_threads: Some(4),
            ..Default::default()
        };
        let baseline = QbitTunerTelemetry {
            dl_info_speed: 50 * 1024 * 1024,
            dl_info_data: 100 * 1024 * 1024,
            free_space_on_disk: 50 << 30,
            ..Default::default()
        };

        // Proposal in preview mode records no live rollback undo.
        let prop = tuner
            .propose_trial(&prefs, &baseline)
            .unwrap()
            .expect("preview proposal expected");
        assert!(prop.dry_run);
        assert!(tuner.undo_record().is_none());
        assert!(!tuner.status().rollback_available);

        // Disk pressure cancels cleanly with rollback_patch == None and zero arm training.
        let pressured = QbitTunerTelemetry {
            free_space_on_disk: 512 << 20,
            ..baseline.clone()
        };
        let eval_pressure = tuner.evaluate_active_trial(&pressured);
        assert_eq!(eval_pressure.verdict, QbitTrialVerdict::CancelledPressure);
        assert!(eval_pressure.rollback_patch.is_none());
        assert!(tuner.arms.is_empty());

        // Counter reset rolls back advisory trial without emitting a write patch or training.
        let prop2 = tuner.propose_trial(&prefs, &baseline).unwrap().unwrap();
        assert!(prop2.dry_run);
        let reset_sample = QbitTunerTelemetry {
            dl_info_data: 1024,
            ..baseline.clone()
        };
        let eval_reset = tuner.evaluate_active_trial(&reset_sample);
        assert_eq!(eval_reset.verdict, QbitTrialVerdict::RolledBack);
        assert!(eval_reset.rollback_patch.is_none());
        assert!(tuner.arms.is_empty());
        assert!(tuner.force_rollback().is_none());
    }

    #[test]
    fn adaptive_tuner_beats_fixed_baseline_and_rolls_back_on_regression_or_ownership_change() {
        let mut prefs = QbitSafePreferences {
            async_io_threads: Some(4),
            disk_queue_size: Some(64),
            disk_cache: Some(64),
            send_buffer_low_watermark: Some(512),
            send_buffer_watermark: Some(1024),
            ..Default::default()
        };
        let fixed_baseline = QbitTunerTelemetry {
            dl_info_speed: 20 << 20,
            up_info_speed: 10 << 20,
            dl_info_data: 0,
            up_info_data: 0,
            free_space_on_disk: 50 << 30,
            ..Default::default()
        };

        let mut tuner = QbitTuner::new(QbitTunerConfig {
            enabled: true,
            dry_run: false,
            ..Default::default()
        });
        let owner_a = QbitTunerOwnership {
            instance_id: "qbit-a".into(),
            endpoint_url: "http://127.0.0.1:8080".into(),
            profile_dir: Some("/srv/qbit-a".into()),
            credential_epoch: Some("epoch-1".into()),
        };
        tuner.set_ownership(owner_a.clone());

        // Propose & apply first trial -> improves over fixed baseline.
        let prop = tuner
            .propose_trial(&prefs, &fixed_baseline)
            .unwrap()
            .unwrap();
        let val1 = prop
            .patch
            .get(&prop.dial_key)
            .and_then(|v| v.as_i64())
            .unwrap();
        if prop.dial_key == "async_io_threads" {
            prefs.async_io_threads = Some(val1);
        } else if prop.dial_key == "disk_queue_size" {
            prefs.disk_queue_size = Some(val1);
        } else if prop.dial_key == "send_buffer_watermark" {
            prefs.send_buffer_watermark = Some(val1);
        } else if prop.dial_key == "send_buffer_low_watermark" {
            prefs.send_buffer_low_watermark = Some(val1);
        }
        let eval_win = measure(&mut tuner, [32 << 20, 34 << 20, 36 << 20]);
        assert_eq!(eval_win.verdict, QbitTrialVerdict::Kept);

        let cmp_good = tuner.check_fixed_baseline_regression(
            &QbitTunerTelemetry {
                dl_info_speed: 35 << 20,
                up_info_speed: 15 << 20,
                ..fixed_baseline.clone()
            },
            &prefs,
        );
        assert!(cmp_good.beats_fixed);
        assert!(cmp_good.cumulative_gain_ratio > 0.1);
        assert!(cmp_good.rollback_to_fixed_patch.is_none());

        // Sustained regression below fixed baseline -> triggers clean rollback patch back to fixed!
        let regressed = QbitTunerTelemetry {
            dl_info_speed: 8 << 20,
            up_info_speed: 4 << 20,
            ..fixed_baseline.clone()
        };
        let cmp1 = tuner.check_fixed_baseline_regression(&regressed, &prefs);
        assert!(cmp1.rollback_to_fixed_patch.is_none());
        let cmp2 = tuner.check_fixed_baseline_regression(&regressed, &prefs);
        assert!(!cmp2.beats_fixed);
        assert!(cmp2.rollback_to_fixed_patch.is_some());

        // Propose a second live trial on owner_a, then change endpoint ownership -> clean rollback patch!
        let prop2 = tuner
            .propose_trial(&prefs, &fixed_baseline)
            .unwrap()
            .unwrap();
        let val2 = prop2
            .patch
            .get(&prop2.dial_key)
            .and_then(|v| v.as_i64())
            .unwrap();
        if prop2.dial_key == "async_io_threads" {
            prefs.async_io_threads = Some(val2);
        } else if prop2.dial_key == "disk_queue_size" {
            prefs.disk_queue_size = Some(val2);
        } else if prop2.dial_key == "send_buffer_watermark" {
            prefs.send_buffer_watermark = Some(val2);
        } else if prop2.dial_key == "send_buffer_low_watermark" {
            prefs.send_buffer_low_watermark = Some(val2);
        }
        let owner_b = QbitTunerOwnership {
            instance_id: "qbit-b".into(),
            endpoint_url: "http://127.0.0.1:9090".into(),
            profile_dir: Some("/srv/qbit-b".into()),
            credential_epoch: Some("epoch-1".into()),
        };
        let own_res = tuner
            .reconcile_ownership_change(&owner_b, Some(&prefs))
            .unwrap();
        assert!(own_res.changed);
        assert!(own_res.rollback_patch.is_some());
        assert!(tuner.arms.is_empty());
        assert_eq!(
            tuner.status().ownership_instance_id.as_deref(),
            Some("qbit-b")
        );
    }
}
