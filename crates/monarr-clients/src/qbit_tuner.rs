//! Optional external Discounted-UCB (`γ = 0.95`, `+2%` keep margin, `30–60s` window)
//! adaptive tuner driving safe qBittorrent `app/setPreferences` keys.
//!
//! Defaults to `dry_run = true` (advisory recommendations only), retains an exact rollback
//! snapshot before every trial, enforces the coupled libtorrent invariant
//! `send_buffer_low_watermark <= send_buffer_watermark`, validates every emitted patch through
//! `validate_safe_qbit_preferences_json`, and optionally reads `/proc/{pid}/status` `VmRSS`.

use chrono::{DateTime, Utc};
use monarr_core::{
    validate_safe_qbit_preferences_json, QbitSafePreferences, QbitServerState, Result,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;

pub const DEFAULT_TUNER_GAMMA: f64 = 0.95;
pub const DEFAULT_TUNER_KEEP_MARGIN: f64 = 0.02;
pub const DEFAULT_TUNER_WINDOW_SECS: u64 = 45;
pub const MIN_TUNER_WINDOW_SECS: u64 = 30;
pub const MAX_TUNER_WINDOW_SECS: u64 = 60;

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
        key: "max_concurrent_http_announces",
        min: 20,
        max: 150,
        step: 10,
        default_value: 50,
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
    pub dl_info_speed: u64,
    pub up_info_speed: u64,
    pub total_wasted_session: u64,
    pub queued_io_jobs: u64,
    pub average_time_queue: u64,
    pub read_cache_overload_pct: f64,
    pub write_cache_overload_pct: f64,
    pub total_buffers_size: u64,
    pub total_queued_size: u64,
    pub rss_bytes: Option<u64>,
}

impl QbitTunerTelemetry {
    pub fn from_server_state(srv: &QbitServerState, rss_bytes: Option<u64>) -> Self {
        Self {
            dl_info_speed: srv.dl_info_speed,
            up_info_speed: srv.up_info_speed,
            total_wasted_session: srv.total_wasted_session,
            queued_io_jobs: srv.queued_io_jobs,
            average_time_queue: srv.average_time_queue,
            read_cache_overload_pct: srv.read_cache_overload.trim().parse::<f64>().unwrap_or(0.0),
            write_cache_overload_pct: srv
                .write_cache_overload
                .trim()
                .parse::<f64>()
                .unwrap_or(0.0),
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
    pub rollback_available: bool,
    pub total_trials: u64,
    pub kept_trials: u64,
    pub rolled_back_trials: u64,
    pub last_evaluation: Option<QbitTunerEvaluation>,
    pub last_rss_bytes: Option<u64>,
}

fn read_dial_from_prefs(prefs: &QbitSafePreferences, spec: QbitDialSpec) -> i64 {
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
        "max_concurrent_http_announces" => prefs.max_concurrent_http_announces,
        "socket_backlog_size" => prefs.socket_backlog_size,
        _ => None,
    };
    val.unwrap_or(spec.default_value).clamp(spec.min, spec.max)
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

/// Stateful Discounted-UCB external tuner for a single qBittorrent instance.
#[derive(Debug, Clone)]
pub struct QbitTuner {
    cfg: QbitTunerConfig,
    arms: BTreeMap<String, ArmStats>,
    active_trial: Option<QbitTunerProposal>,
    last_rollback: Option<BTreeMap<String, i64>>,
    total_trials: u64,
    kept_trials: u64,
    rolled_back_trials: u64,
    last_evaluation: Option<QbitTunerEvaluation>,
    last_rss_bytes: Option<u64>,
}

impl QbitTuner {
    pub fn new(cfg: QbitTunerConfig) -> Self {
        Self {
            cfg: cfg.normalized(),
            arms: BTreeMap::new(),
            active_trial: None,
            last_rollback: None,
            total_trials: 0,
            kept_trials: 0,
            rolled_back_trials: 0,
            last_evaluation: None,
            last_rss_bytes: None,
        }
    }

    pub fn config(&self) -> &QbitTunerConfig {
        &self.cfg
    }

    pub fn update_config(&mut self, next: QbitTunerConfig) {
        self.cfg = next.normalized();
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
        matches!(
            (sample.rss_bytes, self.cfg.max_rss_bytes),
            (Some(rss), Some(cap)) if cap > 0 && rss > cap
        )
    }

    /// Select the highest Discounted-UCB (`γ = 0.95`) candidate dial adjustment, validate it
    /// against `validate_safe_qbit_preferences_json`, and record the rollback snapshot.
    pub fn propose_trial(
        &mut self,
        prefs: &QbitSafePreferences,
        baseline: &QbitTunerTelemetry,
    ) -> Result<Option<QbitTunerProposal>> {
        self.last_rss_bytes = baseline.rss_bytes;
        if !self.cfg.enabled || self.active_trial.is_some() || self.under_rss_pressure(baseline) {
            return Ok(None);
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
        let cur_low = read_dial_from_prefs(prefs, low_spec);
        let cur_high = read_dial_from_prefs(prefs, high_spec);

        let mut best: Option<(f64, QbitDialSpec, i64, String, i64)> = None;
        for &spec in QBIT_TUNER_DIALS {
            let cur = read_dial_from_prefs(prefs, spec);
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

        let mut patch_map = serde_json::Map::new();
        let mut rollback = BTreeMap::new();
        let cur = read_dial_from_prefs(prefs, spec);

        if spec.key == "send_buffer_low_watermark" {
            let (low, high) = enforce_send_buffer_coupling(Some(target), None, cur_low, cur_high);
            if let Some(l) = low {
                patch_map.insert("send_buffer_low_watermark".into(), serde_json::json!(l));
                rollback.insert("send_buffer_low_watermark".into(), cur_low);
            }
            if let Some(h) = high {
                patch_map.insert("send_buffer_watermark".into(), serde_json::json!(h));
                rollback.insert("send_buffer_watermark".into(), cur_high);
            }
        } else if spec.key == "send_buffer_watermark" {
            let (low, high) = enforce_send_buffer_coupling(None, Some(target), cur_low, cur_high);
            if let Some(h) = high {
                patch_map.insert("send_buffer_watermark".into(), serde_json::json!(h));
                rollback.insert("send_buffer_watermark".into(), cur_high);
            }
            if let Some(l) = low {
                patch_map.insert("send_buffer_low_watermark".into(), serde_json::json!(l));
                rollback.insert("send_buffer_low_watermark".into(), cur_low);
            }
        } else {
            patch_map.insert(spec.key.into(), serde_json::json!(target));
            rollback.insert(spec.key.into(), cur);
        }

        let patch = serde_json::Value::Object(patch_map);
        // Fail-closed validation through core safe preferences allowlist + watermark coupling.
        let _ = validate_safe_qbit_preferences_json(&patch)?;

        let proposal = QbitTunerProposal {
            arm_id,
            dial_key: spec.key.to_string(),
            delta,
            dry_run: self.cfg.dry_run,
            patch,
            rollback_snapshot: rollback.clone(),
            baseline_reward: Self::compute_reward(baseline, self.cfg.max_rss_bytes),
            proposed_at: Utc::now(),
        };
        self.last_rollback = Some(rollback);
        self.active_trial = Some(proposal.clone());
        self.total_trials = self.total_trials.saturating_add(1);
        Ok(Some(proposal))
    }

    /// Evaluate the active trial after the `30–60s` convergence window.
    /// Keeps the dial change strictly when `observed >= baseline * (1 + keep_margin)` (`+2%`)
    /// and RSS is within bounds; otherwise returns an exact rollback patch.
    pub fn evaluate_active_trial(&mut self, observed: &QbitTunerTelemetry) -> QbitTunerEvaluation {
        self.last_rss_bytes = observed.rss_bytes;
        let Some(trial) = self.active_trial.take() else {
            return QbitTunerEvaluation {
                verdict: QbitTrialVerdict::NoActiveTrial,
                arm_id: None,
                baseline_reward: 0.0,
                observed_reward: Self::compute_reward(observed, self.cfg.max_rss_bytes),
                improvement_ratio: 0.0,
                rollback_patch: None,
                reason: "no active tuner trial to evaluate".into(),
            };
        };

        let obs_reward = Self::compute_reward(observed, self.cfg.max_rss_bytes);
        let base = trial.baseline_reward;
        let baseline_idle = base <= 1e-6;
        let improvement_ratio = if !baseline_idle {
            (obs_reward - base) / base
        } else {
            0.0
        };

        // Discount all existing arms by gamma (0.95).
        let gamma = self.cfg.gamma;
        for st in self.arms.values_mut() {
            st.discounted_count *= gamma;
            st.discounted_reward_sum *= gamma;
        }

        let rollback_json = snapshot_to_json(&trial.rollback_snapshot);
        let eval = if self.under_rss_pressure(observed) {
            // Neutral cancellation under RSS pressure: roll back without rewarding arm.
            self.rolled_back_trials = self.rolled_back_trials.saturating_add(1);
            let entry = self.arms.entry(trial.arm_id.clone()).or_default();
            entry.discounted_count += 1.0;
            entry.discounted_reward_sum -= 0.05;
            QbitTunerEvaluation {
                verdict: QbitTrialVerdict::CancelledPressure,
                arm_id: Some(trial.arm_id),
                baseline_reward: base,
                observed_reward: obs_reward,
                improvement_ratio,
                rollback_patch: (!trial.dry_run).then_some(rollback_json),
                reason: "cancelled and rolled back due to RSS memory ceiling".into(),
            }
        } else if !baseline_idle
            && obs_reward >= base * (1.0 + self.cfg.keep_margin)
            && obs_reward > base
        {
            self.kept_trials = self.kept_trials.saturating_add(1);
            let entry = self.arms.entry(trial.arm_id.clone()).or_default();
            entry.discounted_count += 1.0;
            entry.discounted_reward_sum += improvement_ratio.clamp(-1.0, 1.0);
            QbitTunerEvaluation {
                verdict: QbitTrialVerdict::Kept,
                arm_id: Some(trial.arm_id),
                baseline_reward: base,
                observed_reward: obs_reward,
                improvement_ratio,
                rollback_patch: None,
                reason: format!(
                    "kept dial change (+{:.2}% >= +{:.2}% margin)",
                    improvement_ratio * 100.0,
                    self.cfg.keep_margin * 100.0
                ),
            }
        } else {
            self.rolled_back_trials = self.rolled_back_trials.saturating_add(1);
            let entry = self.arms.entry(trial.arm_id.clone()).or_default();
            entry.discounted_count += 1.0;
            entry.discounted_reward_sum += improvement_ratio.clamp(-1.0, 1.0);
            QbitTunerEvaluation {
                verdict: QbitTrialVerdict::RolledBack,
                arm_id: Some(trial.arm_id),
                baseline_reward: base,
                observed_reward: obs_reward,
                improvement_ratio,
                rollback_patch: (!trial.dry_run).then_some(rollback_json),
                reason: if baseline_idle {
                    "rolled back (idle baseline reward == 0.0; refusing to keep trial on single-sample noise)"
                        .into()
                } else {
                    format!(
                        "rolled back ({:+.2}% below +{:.2}% keep margin)",
                        improvement_ratio * 100.0,
                        self.cfg.keep_margin * 100.0
                    )
                },
            }
        };
        self.last_evaluation = Some(eval.clone());
        eval
    }

    /// Immediately return the last saved rollback patch and cancel any active trial.
    pub fn force_rollback(&mut self) -> Option<serde_json::Value> {
        let snap = self
            .active_trial
            .take()
            .map(|t| t.rollback_snapshot)
            .or_else(|| self.last_rollback.take())?;
        Some(snapshot_to_json(&snap))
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
            rollback_available: self.active_trial.is_some() || self.last_rollback.is_some(),
            total_trials: self.total_trials,
            kept_trials: self.kept_trials,
            rolled_back_trials: self.rolled_back_trials,
            last_evaluation: self.last_evaluation.clone(),
            last_rss_bytes: self.last_rss_bytes,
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
        let flat = QbitTunerTelemetry {
            dl_info_speed: 101 * 1024 * 1024,
            ..Default::default()
        };
        let eval_rb = tuner.evaluate_active_trial(&flat);
        assert_eq!(eval_rb.verdict, QbitTrialVerdict::RolledBack);
        assert!(eval_rb.rollback_patch.is_some());
        assert_eq!(tuner.status().rolled_back_trials, 1);

        // Next trial with +5% improvement -> kept!
        let _prop2 = tuner.propose_trial(&prefs, &base).unwrap().unwrap();
        let faster = QbitTunerTelemetry {
            dl_info_speed: 105 * 1024 * 1024,
            ..Default::default()
        };
        let eval_keep = tuner.evaluate_active_trial(&faster);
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
        let prefs = QbitSafePreferences::default();
        let active_base = QbitTunerTelemetry {
            dl_info_speed: 50 * 1024 * 1024,
            ..Default::default()
        };
        let prop = dry_tuner
            .propose_trial(&prefs, &active_base)
            .unwrap()
            .unwrap();
        assert!(prop.dry_run);
        let flat = QbitTunerTelemetry {
            dl_info_speed: 50 * 1024 * 1024,
            ..Default::default()
        };
        let eval_dry = dry_tuner.evaluate_active_trial(&flat);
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
        let _prop_idle = live_tuner
            .propose_trial(&prefs, &idle_base)
            .unwrap()
            .unwrap();
        let noise_sample = QbitTunerTelemetry {
            dl_info_speed: 512 * 1024,
            ..Default::default()
        };
        let eval_idle = live_tuner.evaluate_active_trial(&noise_sample);
        assert_eq!(eval_idle.verdict, QbitTrialVerdict::RolledBack);
        assert!((eval_idle.improvement_ratio - 0.0).abs() < 1e-9);
        assert!(eval_idle.rollback_patch.is_some());
    }
}
