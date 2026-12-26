use crate::bandit::ContextualDialBandit;
use crate::dials::{BtTuningDials, DialSpec, LeashEnvelope};
use crate::telemetry::{
    classify_memory_pressure, BtEngineTelemetry, BtEngineTelemetryExtras, BtGlobalCountersSnapshot,
    MemoryPressureLevel,
};
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use monarr_core::{MonarrError, Result, TransferState};
use monarr_kernel::memory::ContainerMemoryBudget;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const MAX_WINDOW_SAMPLES: usize = 60;
const MAX_DECISIONS_HISTORY: usize = 32;
const DEFAULT_CANARY_TTL_SECS: u64 = 120;
const MIN_CANARY_TTL_SECS: u64 = 15;
const MAX_CANARY_TTL_SECS: u64 = 900;
const CANARY_REGRESSION_THRESHOLD_PCT: f64 = 5.0;
const CANARY_WARMUP_SECS: u64 = 30;
const CANARY_MIN_EVAL_SAMPLES: usize = 6;
const CANARY_ROLLING_WINDOW_SECS: f64 = 30.0;
const CANARY_MAX_ROLLING_SAMPLES: usize = 12;
const RSS_HARD_CEILING_BYTES: u64 = 320 * 1024 * 1024;
const CONTROLLER_COOLDOWN_SECS: u64 = 10;
const HOST_PRESSURE_RECOVERY_COOLDOWN_SECS: u64 = 15;
const HOST_PRESSURE_CALM_TICKS_REQUIRED: u32 = 6;
const HOST_PRESSURE_RECOVERY_STEPS: &[(&str, u64)] = &[
    ("in_flight_mem_budget_mib", 32),
    ("max_in_flight_pieces_cap", 64),
    ("write_queue_max_mib", 16),
    ("disk_backpressure_threshold_mib", 8),
];

/// Single windowed causal telemetry sample derived from two counter snapshots.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelemetryWindowSample {
    pub ts_utc: DateTime<Utc>,
    pub window_secs: f64,
    pub tuning_epoch: u64,
    pub regime: String,
    pub goodput_bps: u64,
    #[serde(default)]
    pub upload_goodput_bps: u64,
    pub wire_rx_bps: u64,
    pub wire_overhead_pct: f64,
    pub duplicate_bytes_delta: u64,
    pub in_flight_cap_hits_delta: u64,
    pub owner_quota_cap_hits_delta: u64,
    pub pipeline_empty_stalls_delta: u64,
    pub pipeline_reqq_clamped_delta: u64,
    pub half_open_saturated_delta: u64,
    pub write_budget_wait_us_delta: u64,
    pub corrupt_pieces_delta: u64,
    pub protocol_errors_delta: u64,
    #[serde(default)]
    pub eft_slow_peer_gated_hits_delta: u64,
    #[serde(default)]
    pub eft_straggler_preemptions_delta: u64,
    pub rss_bytes: Option<u64>,
    #[serde(default)]
    pub downloading_torrents: usize,
    pub bottleneck_hints: Vec<String>,
}

/// Recorded dial mutation or canary lifecycle action.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ControllerDecision {
    pub ts_utc: DateTime<Utc>,
    pub tuning_epoch: u64,
    pub source: String,
    pub reason: String,
    pub patch: BTreeMap<String, u64>,
}

/// Serializable state of an active or most recent dial canary experiment.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CanaryState {
    pub active: bool,
    pub started_at_utc: DateTime<Utc>,
    pub expires_at_utc: DateTime<Utc>,
    pub ttl_secs: u64,
    pub reason: String,
    pub rollback_threshold_pct: f64,
    pub baseline_goodput_bps: u64,
    pub baseline_wire_overhead_pct: f64,
    pub baseline_rss_bytes: u64,
    pub previous_dials: BTreeMap<String, u64>,
    pub applied_patch: BTreeMap<String, u64>,
}

#[derive(Debug, Clone)]
struct CanaryEvalSample {
    window_secs: f64,
    goodput_bps: u64,
    wire_overhead_pct: f64,
}

#[derive(Debug, Clone)]
struct ActiveCanary {
    started_at: Instant,
    expires_at: Instant,
    state: CanaryState,
    samples: VecDeque<CanaryEvalSample>,
}

#[derive(Debug, Default)]
struct ControllerState {
    windows: VecDeque<TelemetryWindowSample>,
    decisions: VecDeque<ControllerDecision>,
    prev_counters: Option<(Instant, BtGlobalCountersSnapshot)>,
    last_auto_tune_at: Option<Instant>,
    last_pressure_tune_at: Option<Instant>,
    canary: Option<ActiveCanary>,
    bandit: ContextualDialBandit,
    prev_swap_pages: Option<(Instant, u64)>,
    last_pressure_level: MemoryPressureLevel,
    calm_normal_ticks: u32,
    pressure_baseline: Option<BTreeMap<String, u64>>,
}

/// Deterministic inner tuning controller, causal window ring buffer, and 5% canary watchdog.
#[derive(Debug)]
pub struct BtTuningController {
    dials: Arc<BtTuningDials>,
    auto_tune_enabled: AtomicBool,
    rss_hard_ceiling_bytes: u64,
    state: Mutex<ControllerState>,
}

impl BtTuningController {
    /// Construct a controller bound to the engine's live atomic dial bank.
    pub fn new(dials: Arc<BtTuningDials>) -> Self {
        let budget = ContainerMemoryBudget::detect();
        Self::with_budget(dials, &budget)
    }

    /// Construct a controller with an explicit `ContainerMemoryBudget`.
    pub fn with_budget(dials: Arc<BtTuningDials>, budget: &ContainerMemoryBudget) -> Self {
        let bt_limits = crate::config::BtMemoryLimits::from_budget(budget);
        let ceiling = if budget.constrained_256m {
            (bt_limits.rss_hard_ceiling_mib as u64).saturating_mul(1024 * 1024)
        } else {
            RSS_HARD_CEILING_BYTES
        };
        Self {
            dials,
            auto_tune_enabled: AtomicBool::new(true),
            rss_hard_ceiling_bytes: ceiling,
            state: Mutex::new(ControllerState::default()),
        }
    }

    pub fn rss_hard_ceiling_bytes(&self) -> u64 {
        self.rss_hard_ceiling_bytes
    }

    pub fn is_auto_tune_enabled(&self) -> bool {
        self.auto_tune_enabled.load(Ordering::Relaxed)
    }

    pub fn set_auto_tune_enabled(&self, enabled: bool) -> bool {
        self.auto_tune_enabled.swap(enabled, Ordering::Relaxed)
    }

    pub fn current_pressure_level(&self) -> MemoryPressureLevel {
        self.state
            .lock()
            .map(|g| g.last_pressure_level)
            .unwrap_or_default()
    }

    pub fn load_persisted_state(&self, resume_dir: &Path) -> Result<(usize, bool)> {
        let dials_count = self.dials.load_learned(resume_dir)?;
        let bandit_loaded = if let Ok(mut g) = self.state.lock() {
            g.bandit.load(resume_dir)?
        } else {
            false
        };
        Ok((dials_count, bandit_loaded))
    }

    pub fn save_persisted_state(&self, resume_dir: &Path) -> Result<()> {
        self.dials.save_learned(resume_dir)?;
        if let Ok(g) = self.state.lock() {
            g.bandit.save(resume_dir)?;
        }
        Ok(())
    }

    /// Process a telemetry snapshot, append a causal window, enforce active canary safety,
    /// respond dynamically to host/process memory pressure, and optionally emit one
    /// deterministic safety or contextual-bandit RL dial adjustment.
    pub fn tick(&self, snap: &BtEngineTelemetry, now: Instant) -> Option<ControllerDecision> {
        let mut g = self.state.lock().ok()?;
        let (dt, has_prev, sample) = Self::build_window(snap, g.prev_counters.as_ref(), now);
        g.prev_counters = Some((now, snap.counters.clone()));
        Self::push_window(&mut g.windows, sample.clone());

        let cur_swap_pages = snap
            .host_memory
            .host_pswpin_pages
            .unwrap_or(0)
            .saturating_add(snap.host_memory.host_pswpout_pages.unwrap_or(0));
        let has_swap_counters = snap.host_memory.host_pswpin_pages.is_some()
            || snap.host_memory.host_pswpout_pages.is_some();
        let swap_pages_per_sec = match (has_swap_counters, g.prev_swap_pages) {
            (true, Some((prev_t, prev_pages))) => {
                let dt_swap = now.saturating_duration_since(prev_t).as_secs_f64();
                if dt_swap >= 0.5 {
                    cur_swap_pages.saturating_sub(prev_pages) as f64 / dt_swap
                } else {
                    0.0
                }
            }
            _ => 0.0,
        };
        if has_swap_counters {
            g.prev_swap_pages = Some((now, cur_swap_pages));
        }
        let (pressure_level, _) = classify_memory_pressure(&snap.host_memory, swap_pages_per_sec);
        g.last_pressure_level = pressure_level;

        if !has_prev || dt < 1.0 {
            return None;
        }

        // Canary watchdog strictly takes precedence over autonomous tuning.
        if let Some(active) = g.canary.as_mut() {
            if active.samples.len() >= CANARY_MAX_ROLLING_SAMPLES {
                active.samples.pop_front();
            }
            active.samples.push_back(CanaryEvalSample {
                window_secs: sample.window_secs.max(1.0),
                goodput_bps: sample.goodput_bps,
                wire_overhead_pct: sample.wire_overhead_pct,
            });
            if let Some(reason) =
                check_canary_regression(active, &sample, now, self.rss_hard_ceiling_bytes)
            {
                let prev_dials = active.state.previous_dials.clone();
                g.canary = None;
                let decision = self.apply_rollback_locked(
                    &mut g.decisions,
                    &prev_dials,
                    "canary_rollback",
                    &reason,
                );
                return decision;
            }
            return None;
        }

        if !self.is_auto_tune_enabled() {
            return None;
        }

        // Priority 0: Dynamic Host Memory Pressure Guard (backs off budgets on host/process swap
        // or low MemAvailable even when external workloads like ZFS/Docker pressure the machine).
        if let Some(decision) = self.handle_host_memory_pressure(&mut g, pressure_level, snap, now)
        {
            return Some(decision);
        }
        if pressure_level != MemoryPressureLevel::Normal || g.pressure_baseline.is_some() {
            // Never allow deterministic cap-raises or RL exploration to fight active host pressure
            // or smooth post-pressure recovery hysteresis.
            g.bandit.cancel_active_trial_neutral_at(now);
            return None;
        }

        // 1. Acute deterministic safety guard (backpressure / severe endgame duplicate bursts).
        if matches!(sample.regime.as_str(), "steady_state" | "endgame")
            && g.last_auto_tune_at.is_none_or(|prev_t| {
                now.saturating_duration_since(prev_t)
                    >= Duration::from_secs(CONTROLLER_COOLDOWN_SECS)
            })
        {
            if let Some((patch, reason)) = self.propose_deterministic_patch(&sample) {
                if let Ok(new_epoch) = self.dials.apply_patch(&patch) {
                    // Cancel any in-flight bandit trial neutrally so bandit rollbacks NEVER
                    // overwrite authoritative deterministic safety overrides.
                    g.bandit.cancel_active_trial_neutral_at(now);
                    g.last_auto_tune_at = Some(now);
                    let decision = ControllerDecision {
                        ts_utc: Utc::now(),
                        tuning_epoch: new_epoch,
                        source: "deterministic".to_string(),
                        reason,
                        patch,
                    };
                    Self::push_decision(&mut g.decisions, decision.clone());
                    return Some(decision);
                }
            }
        }

        // 2. Discounted-UCB Contextual Bandit RL over actuated active-regime dials.
        if let Some(ctx) = g.bandit.observe_context(snap) {
            let safe_dt = sample.window_secs.max(1.0);
            let normalized_stalls =
                ((sample.pipeline_empty_stalls_delta as f64 / safe_dt) * 5.0).round() as u64;
            let reward = ContextualDialBandit::compute_reward_with_ceiling(
                ctx,
                sample.goodput_bps,
                sample.upload_goodput_bps,
                sample.wire_overhead_pct,
                normalized_stalls,
                sample.rss_bytes,
                sample.corrupt_pieces_delta,
                sample.protocol_errors_delta,
                self.rss_hard_ceiling_bytes,
            );
            // Only trigger bandit safety tripwire on local memory ceiling breaches (never external
            // peer corrupt pieces or malformed protocol frames).
            let tripwire = sample
                .rss_bytes
                .is_some_and(|rss| rss > self.rss_hard_ceiling_bytes);
            if let Some(act) =
                g.bandit
                    .step_in_regime(&self.dials, ctx, &sample.regime, reward, tripwire, now)
            {
                let decision = ControllerDecision {
                    ts_utc: Utc::now(),
                    tuning_epoch: self.dials.epoch(),
                    source: act.source.to_string(),
                    reason: act.reason,
                    patch: act.patch,
                };
                Self::push_decision(&mut g.decisions, decision.clone());
                return Some(decision);
            }
        }
        None
    }

    /// Apply a dial patch under a time-bounded canary lease with automatic 5% rollback.
    pub fn start_canary_patch(
        &self,
        patch: BTreeMap<String, u64>,
        ttl_secs: Option<u64>,
        reason: Option<String>,
    ) -> Result<Value> {
        self.start_canary_patch_at(patch, ttl_secs, reason, Instant::now())
    }

    pub(crate) fn start_canary_patch_at(
        &self,
        patch: BTreeMap<String, u64>,
        ttl_secs: Option<u64>,
        reason: Option<String>,
        now: Instant,
    ) -> Result<Value> {
        if patch.is_empty() {
            return Err(MonarrError::Config(
                "dial patch must contain at least one dial key/value".into(),
            ));
        }

        let ttl = ttl_secs
            .unwrap_or(DEFAULT_CANARY_TTL_SECS)
            .clamp(MIN_CANARY_TTL_SECS, MAX_CANARY_TTL_SECS);
        let reason_str = reason
            .filter(|r| !r.trim().is_empty())
            .unwrap_or_else(|| "canary dial experiment".to_string());

        let mut g = self
            .state
            .lock()
            .map_err(|_| MonarrError::Internal("controller state mutex poisoned".into()))?;
        if g.canary.is_some() {
            return Err(MonarrError::Config(
                "a dial canary is already active; commit or rollback before starting another"
                    .into(),
            ));
        }

        let previous_dials = self.dials.snapshot();
        let new_epoch = self.dials.apply_patch(&patch)?;
        // Cancel any in-flight bandit trial neutrally so it never interferes with manual canary.
        g.bandit.cancel_active_trial_neutral_at(now);

        // Compute rolling >=30s baseline over recent positive-dt windows to suppress 5s piece-hash jitter.
        let (baseline_goodput_bps, baseline_wire_overhead_pct, baseline_rss_bytes) =
            compute_rolling_canary_baseline(&g.windows);

        let started_utc = Utc::now();
        let expires_utc = started_utc + ChronoDuration::seconds(ttl as i64);
        let canary_state = CanaryState {
            active: true,
            started_at_utc: started_utc,
            expires_at_utc: expires_utc,
            ttl_secs: ttl,
            reason: reason_str.clone(),
            rollback_threshold_pct: CANARY_REGRESSION_THRESHOLD_PCT,
            baseline_goodput_bps,
            baseline_wire_overhead_pct,
            baseline_rss_bytes,
            previous_dials,
            applied_patch: patch.clone(),
        };
        g.canary = Some(ActiveCanary {
            started_at: now,
            expires_at: now + Duration::from_secs(ttl),
            state: canary_state.clone(),
            samples: VecDeque::new(),
        });
        Self::push_decision(
            &mut g.decisions,
            ControllerDecision {
                ts_utc: started_utc,
                tuning_epoch: new_epoch,
                source: "canary_start".to_string(),
                reason: reason_str,
                patch,
            },
        );
        drop(g);
        Ok(self.dials_status_json())
    }

    /// Promote the currently active canary dials as the new permanent baseline.
    pub fn commit_canary(&self) -> Result<Value> {
        let mut g = self
            .state
            .lock()
            .map_err(|_| MonarrError::Internal("controller state mutex poisoned".into()))?;
        let Some(active) = g.canary.take() else {
            return Err(MonarrError::Config(
                "no active dial canary to commit".into(),
            ));
        };
        let decision = ControllerDecision {
            ts_utc: Utc::now(),
            tuning_epoch: self.dials.epoch(),
            source: "manual_commit".to_string(),
            reason: format!("committed canary: {}", active.state.reason),
            patch: active.state.applied_patch,
        };
        Self::push_decision(&mut g.decisions, decision);
        drop(g);
        Ok(self.dials_status_json())
    }

    /// Abort the active canary (or revert last rollback target) and restore pre-canary dials.
    pub fn rollback_canary(&self, reason: &str) -> Result<Value> {
        let mut g = self
            .state
            .lock()
            .map_err(|_| MonarrError::Internal("controller state mutex poisoned".into()))?;
        let Some(active) = g.canary.take() else {
            return Err(MonarrError::Config(
                "no active dial canary to roll back".into(),
            ));
        };
        self.apply_rollback_locked(
            &mut g.decisions,
            &active.state.previous_dials,
            "manual_rollback",
            reason,
        );
        drop(g);
        Ok(self.dials_status_json())
    }

    /// Return current dial values, specs, active leash envelope, canary state, RL state, and recent decisions.
    pub fn dials_status_json(&self) -> Value {
        let leash: LeashEnvelope = self.dials.leash_snapshot();
        let (canary, decisions, reward_ema, rl_bandit, pressure_level, pressure_throttled) =
            if let Ok(g) = self.state.lock() {
                (
                    g.canary.as_ref().map(|c| c.state.clone()),
                    g.decisions.iter().cloned().collect::<Vec<_>>(),
                    g.bandit
                        .current_reward_ema()
                        .map(|v| (v * 1000.0).round() / 1000.0),
                    g.bandit.status_json(),
                    g.last_pressure_level.as_str(),
                    g.pressure_baseline.is_some(),
                )
            } else {
                (None, Vec::new(), None, json!({}), "normal", false)
            };
        json!({
            "tuning_epoch": self.dials.epoch(),
            "auto_tune_enabled": self.is_auto_tune_enabled(),
            "pressure_level": pressure_level,
            "pressure_throttled": pressure_throttled,
            "reward_ema": reward_ema,
            "leash": leash,
            "dials": self.dials.snapshot(),
            "specs": BtTuningDials::describe_all(),
            "canary": canary,
            "rl_bandit": rl_bandit,
            "recent_decisions": decisions,
        })
    }

    /// Return the windowed causal telemetry ring buffer alongside active canary and decisions.
    pub fn windows_snapshot(&self) -> Value {
        let (windows, canary, decisions) = if let Ok(g) = self.state.lock() {
            (
                g.windows.iter().cloned().collect::<Vec<_>>(),
                g.canary.as_ref().map(|c| c.state.clone()),
                g.decisions.iter().cloned().collect::<Vec<_>>(),
            )
        } else {
            (Vec::new(), None, Vec::new())
        };
        json!({
            "tuning_epoch": self.dials.epoch(),
            "auto_tune_enabled": self.is_auto_tune_enabled(),
            "window_count": windows.len(),
            "windows": windows,
            "canary": canary,
            "recent_decisions": decisions,
        })
    }

    /// Analyze live counters, recent causal windows, dials, and RL state into actionable bottlenecks.
    pub fn diagnose_telemetry(&self, snap: &BtEngineTelemetry) -> Value {
        self.diagnose_telemetry_with_extras(snap, Some(&snap.extras))
    }

    /// Analyze live counters, optional subsystem extras (`network_guard`, `port_mapping`,
    /// `utp_stats`, `disk_io_stats`), recent causal windows, dials, and RL state into
    /// actionable root-cause bottlenecks.
    pub fn diagnose_telemetry_with_extras(
        &self,
        snap: &BtEngineTelemetry,
        extras: Option<&BtEngineTelemetryExtras>,
    ) -> Value {
        let dials = self.dials.snapshot();
        let (last_win, rl_status, ctrl_pressure) = if let Ok(g) = self.state.lock() {
            (
                g.windows.back().cloned(),
                g.bandit.status_json(),
                g.last_pressure_level,
            )
        } else {
            (None, json!({}), MemoryPressureLevel::Normal)
        };
        let mut bottlenecks = Vec::new();
        let c = &snap.counters;

        let pressure = if snap.host_memory.pressure_level != MemoryPressureLevel::Normal {
            snap.host_memory.pressure_level
        } else {
            ctrl_pressure
        };
        if pressure != MemoryPressureLevel::Normal {
            bottlenecks.push(json!({
                "id": "host_memory_pressure",
                "severity": match pressure {
                    MemoryPressureLevel::Critical | MemoryPressureLevel::High => "high",
                    MemoryPressureLevel::Elevated | MemoryPressureLevel::Normal => "medium",
                },
                "metric": {
                    "pressure_level": pressure.as_str(),
                    "process_rss_mib": snap.host_memory.process_rss_bytes.map(|b| b / (1024 * 1024)),
                    "process_swap_mib": snap.host_memory.process_swap_bytes.map(|b| b / (1024 * 1024)),
                    "host_mem_available_mib": snap.host_memory.host_mem_available_bytes.map(|b| b / (1024 * 1024)),
                    "host_swap_used_mib": snap.host_memory.host_swap_used_bytes.map(|b| b / (1024 * 1024)),
                    "in_flight_mem_budget_mib": dials.get("in_flight_mem_budget_mib"),
                },
                "summary": "Host/process memory or swap pressure detected; memory budgets dynamically throttled.",
                "suggested_action": "Allow pressure guard to throttle buffering or reduce competing host memory consumers."
            }));
        }

        let half_open_delta = last_win
            .as_ref()
            .map(|w| w.half_open_saturated_delta)
            .unwrap_or(0);
        if half_open_delta > 25
            || (c.half_open_saturated_count > 100 && snap.downloading_torrents > 1)
        {
            bottlenecks.push(json!({
                "id": "half_open_starvation",
                "severity": if half_open_delta > 200 { "high" } else { "medium" },
                "metric": {
                    "half_open_saturated_total": c.half_open_saturated_count,
                    "half_open_saturated_delta": half_open_delta,
                    "dial_connect_timeouts": c.dial_connect_timeouts,
                    "max_half_open_connections": dials.get("max_half_open_connections"),
                    "downloading_torrents": snap.downloading_torrents,
                },
                "summary": "Outbound dialing saturated global half-open connection slots.",
                "suggested_action": "Raise [bt_native].max_half_open_connections if router/OS allows, or check slow cold-start peer backoffs."
            }));
        }

        let write_wait_delta = last_win
            .as_ref()
            .map(|w| w.write_budget_wait_us_delta)
            .unwrap_or(0);
        if write_wait_delta > 100_000 || c.write_budget_wait_count > 50 {
            bottlenecks.push(json!({
                "id": "write_budget_stall",
                "severity": if write_wait_delta > 1_000_000 { "high" } else { "medium" },
                "metric": {
                    "write_budget_wait_count": c.write_budget_wait_count,
                    "write_budget_wait_us_total": c.write_budget_wait_us_total,
                    "write_budget_wait_us_delta": write_wait_delta,
                    "write_queue_pending_bytes": c.write_queue_pending_bytes,
                },
                "summary": "Disk write queue budget or flush workers delayed verified piece commits.",
                "suggested_action": "Check storage array latency or allow higher write queue/worker concurrency."
            }));
        }

        let rss_mib = snap
            .process_rss_bytes
            .map(|b| b / (1024 * 1024))
            .unwrap_or(0);
        let ceiling_mib = self.rss_hard_ceiling_bytes / (1024 * 1024);
        let in_flight_delta = last_win
            .as_ref()
            .map(|w| w.in_flight_cap_hits_delta)
            .unwrap_or(0);
        let cap_val = dials.get("max_in_flight_pieces_cap").copied().unwrap_or(0);
        if rss_mib > ceiling_mib
            || in_flight_delta > 500
            || (c.in_flight_cap_hits > 1000 && cap_val <= 160)
        {
            bottlenecks.push(json!({
                "id": "in_flight_memory_pressure",
                "severity": if rss_mib > ceiling_mib { "high" } else { "medium" },
                "metric": {
                    "rss_mib": rss_mib,
                    "rss_hard_ceiling_mib": ceiling_mib,
                    "in_flight_cap_hits": c.in_flight_cap_hits,
                    "in_flight_cap_hits_delta": in_flight_delta,
                    "max_in_flight_pieces_cap": cap_val,
                },
                "summary": "High concurrent piece buffering or tight max_in_flight_pieces_cap.",
                "suggested_action": "Balance in_flight_mem_budget_mib vs active downloading torrents or check piece pool caps."
            }));
        }

        let scans_per_piece = c.picker_scan_iters_total / c.total_pieces_verified.max(1);
        if scans_per_piece > 2000 && c.total_pieces_verified > 100 {
            bottlenecks.push(json!({
                "id": "picker_scan_overhead",
                "severity": "medium",
                "metric": {
                    "picker_scan_iters_total": c.picker_scan_iters_total,
                    "total_pieces_verified": c.total_pieces_verified,
                    "scans_per_verified_piece": scans_per_piece,
                },
                "summary": "High piece-picker availability scan iterations per verified piece.",
                "suggested_action": "Ensure O(1) availability histogram and bitfield byte-skip are active."
            }));
        }

        let waste_pct = if c.total_wire_rx_bytes > 0 {
            (c.total_duplicate_block_bytes as f64 / c.total_wire_rx_bytes as f64) * 100.0
        } else {
            0.0
        };
        if waste_pct > 1.0 && c.total_wire_rx_bytes > 10 * 1024 * 1024 {
            bottlenecks.push(json!({
                "id": "duplicate_waste_spike",
                "severity": if waste_pct > 2.5 { "high" } else { "medium" },
                "metric": {
                    "duplicate_pct": (waste_pct * 1000.0).round() / 1000.0,
                    "total_duplicate_block_bytes": c.total_duplicate_block_bytes,
                    "eft_straggler_preemptions": c.eft_straggler_preemptions,
                    "eft_convergence_margin_ms": dials.get("eft_convergence_margin_ms"),
                },
                "summary": "Elevated duplicate block waste across wire RX.",
                "suggested_action": "Widen eft_convergence_margin_ms / endgame_age_gate_ms or reduce disk flush stall."
            }));
        }

        if c.protocol_errors > 0 || c.total_corrupt_pieces > 0 {
            bottlenecks.push(json!({
                "id": "corrupt_or_protocol_errors",
                "severity": if c.protocol_errors > 0 { "high" } else { "low" },
                "metric": {
                    "total_corrupt_pieces": c.total_corrupt_pieces,
                    "corrupt_auto_bans": c.corrupt_auto_bans,
                    "protocol_errors": c.protocol_errors,
                },
                "summary": "External peers sent corrupt SHA-1 pieces or malformed protocol frames.",
                "suggested_action": "Verify bad peer IPs are auto-banned cleanly and review recent_security_events."
            }));
        }

        // Expanded root-cause 1: Tracker rejection / dormant / outage.
        let max_torrent_failures = snap
            .torrents
            .iter()
            .map(|t| t.consecutive_failures)
            .max()
            .unwrap_or(0);
        let failing_torrents = snap
            .torrents
            .iter()
            .filter(|t| t.consecutive_failures >= 3)
            .count();
        let total_tracker_outage = c.announces_failed > 0 && c.announces_ok == 0;
        let majority_tracker_failures = c.announces_failed >= 3
            && c.announces_failed.saturating_mul(2) >= c.announces_total.max(1);
        if c.announces_dormant > 0
            || c.announces_suppressed_permanent > 0
            || total_tracker_outage
            || majority_tracker_failures
            || max_torrent_failures >= 3
        {
            let severity = if c.announces_suppressed_permanent > 0
                || c.announces_dormant > 0
                || total_tracker_outage
            {
                "high"
            } else {
                "medium"
            };
            bottlenecks.push(json!({
                "id": "tracker_outage_or_rejection",
                "severity": severity,
                "metric": {
                    "announces_total": c.announces_total,
                    "announces_ok": c.announces_ok,
                    "announces_failed": c.announces_failed,
                    "announces_dormant": c.announces_dormant,
                    "announces_suppressed_permanent": c.announces_suppressed_permanent,
                    "announces_retried_backoff": c.announces_retried_backoff,
                    "failing_torrents": failing_torrents,
                    "max_consecutive_failures": max_torrent_failures,
                },
                "summary": "Tracker announces are failing, permanently rejected, or in dormant backoff.",
                "suggested_action": "Inspect recent_announces error strings for unregistered/passkey/DNS errors or tracker downtime."
            }));
        }

        // Expanded root-cause 2: Choke starvation (peers connected/evicted while choked with 0 goodput).
        let stalled_downloading_with_peers = snap
            .torrents
            .iter()
            .filter(|t| {
                t.state == TransferState::Downloading
                    && t.connected_peers >= 3
                    && t.download_rate_bps == 0
            })
            .count();
        if c.evictions_choked_idle >= 5
            || (stalled_downloading_with_peers > 0 && c.evictions_choked_idle > 0)
            || (snap.downloading_torrents > 0
                && snap.connected_peers_total >= 4
                && stalled_downloading_with_peers == snap.downloading_torrents
                && c.pipeline_empty_stalls > 0)
        {
            bottlenecks.push(json!({
                "id": "choke_starvation",
                "severity": if stalled_downloading_with_peers > 0 { "high" } else { "medium" },
                "metric": {
                    "evictions_choked_idle": c.evictions_choked_idle,
                    "evictions_unchoked_snub": c.evictions_unchoked_snub,
                    "stalled_downloading_with_peers": stalled_downloading_with_peers,
                    "connected_peers_total": snap.connected_peers_total,
                    "dead_choked_idle_evict_ms": dials.get("dead_choked_idle_evict_ms"),
                },
                "summary": "Connected peers are choking downloads or being evicted as choked-idle.",
                "suggested_action": "Verify upload reciprocity/slots, inbound port reachability, and peer turnover cadence."
            }));
        }

        // Expanded root-cause 3: uTP LEDBAT congestion / queueing delay / retransmits.
        let utp_stats = extras.and_then(|e| e.utp_stats.as_ref());
        let utp_delay_ms = utp_stats.map(|u| u.mean_queue_delay_ms).unwrap_or(0.0);
        let utp_buf_pct = utp_stats.map(|u| u.buffer_utilization_pct).unwrap_or(0.0);
        let utp_retransmits = utp_stats
            .map(|u| u.retransmits_total.max(c.utp_retransmits))
            .unwrap_or(c.utp_retransmits);
        let utp_dials_failed = utp_stats
            .map(|u| u.dials_failed.max(c.utp_dials_failed))
            .unwrap_or(c.utp_dials_failed);
        let utp_dials_ok = utp_stats
            .map(|u| u.dials_succeeded.max(c.utp_dials_succeeded))
            .unwrap_or(c.utp_dials_succeeded);
        let utp_dial_failure_spike =
            utp_dials_failed >= 10 && utp_dials_failed > utp_dials_ok.saturating_mul(2);
        if utp_delay_ms >= 80.0
            || utp_buf_pct >= 80.0
            || utp_retransmits >= 50
            || utp_dial_failure_spike
        {
            bottlenecks.push(json!({
                "id": "utp_congestion",
                "severity": if utp_delay_ms >= 100.0 || utp_buf_pct >= 90.0 { "high" } else { "medium" },
                "metric": {
                    "active_connections": utp_stats.map(|u| u.active_connections).unwrap_or(0),
                    "mean_queue_delay_ms": (utp_delay_ms * 100.0).round() / 100.0,
                    "buffer_utilization_pct": (utp_buf_pct * 100.0).round() / 100.0,
                    "utp_retransmits": utp_retransmits,
                    "utp_dials_succeeded": utp_dials_ok,
                    "utp_dials_failed": utp_dials_failed,
                },
                "summary": "uTP (LEDBAT) exhibits elevated queueing delay, retransmits, or UDP dial failures.",
                "suggested_action": "Check upstream bufferbloat, UDP MTU/firewall drops, or uTP buffer budget saturation."
            }));
        }

        // Expanded root-cause 4: net_guard VPN kill-switch blocks / bound interface down.
        let ng_stats = extras.and_then(|e| e.network_guard.as_ref());
        let ks_blocks = ng_stats
            .map(|n| n.kill_switch_blocks.max(c.vpn_kill_switch_blocks))
            .unwrap_or(c.vpn_kill_switch_blocks);
        let ks_tripped = ng_stats.is_some_and(|n| {
            n.kill_switch_tripped || (n.bind_interface.is_some() && !n.interface_up)
        });
        let dns_leak_risk = ng_stats.is_some_and(|n| n.dns_leak_risk);
        if ks_blocks > 0 || ks_tripped || dns_leak_risk {
            bottlenecks.push(json!({
                "id": "vpn_kill_switch_blocked",
                "severity": if ks_tripped || ks_blocks > 0 { "high" } else { "medium" },
                "metric": {
                    "bind_interface": ng_stats.and_then(|n| n.bind_interface.as_deref()),
                    "interface_up": ng_stats.map(|n| n.interface_up),
                    "kill_switch_tripped": ks_tripped,
                    "vpn_kill_switch_blocks": ks_blocks,
                    "dns_leak_risk": dns_leak_risk,
                    "ssrf_blocks": ng_stats.map(|n| n.ssrf_blocks.max(c.ssrf_blocks)).unwrap_or(c.ssrf_blocks),
                },
                "summary": "Network guard VPN kill-switch blocked outbound traffic or bound interface is down.",
                "suggested_action": "Verify VPN tunnel interface health/up state and configured [bt_native].bind_interface."
            }));
        }

        // Expanded root-cause 5: portmap firewalled / unmapped state.
        let pm_stats = extras.and_then(|e| e.port_mapping.as_ref());
        let portmap_unmapped = pm_stats.is_some_and(|pm| !pm.active);
        if portmap_unmapped || !snap.listener_running {
            bottlenecks.push(json!({
                "id": "portmap_firewalled",
                "severity": if !snap.listener_running || pm_stats.and_then(|p| p.last_error.as_ref()).is_some() {
                    "high"
                } else {
                    "medium"
                },
                "metric": {
                    "listener_running": snap.listener_running,
                    "listen_port": snap.listen_port,
                    "protocol": pm_stats.map(|p| p.protocol.as_str()).unwrap_or("none"),
                    "active": pm_stats.map(|p| p.active).unwrap_or(false),
                    "mapped_external_port": pm_stats.and_then(|p| p.mapped_external_port),
                    "last_error": pm_stats.and_then(|p| p.last_error.as_deref()),
                    "inbound_connections_accepted": c.inbound_connections_accepted,
                },
                "summary": "NAT port mapping is inactive/firewalled or inbound listener is not running.",
                "suggested_action": "Enable PCP/NAT-PMP/UPnP on router or configure an explicit port forward on listen_port."
            }));
        }

        // Expanded root-cause 6: Disk read/write/fsync latency & I/O faults.
        let disk_stats = extras.and_then(|e| e.disk_io_stats.as_ref());
        let disk_read_ema = disk_stats.map(|d| d.read_latency_ema_ms).unwrap_or(0.0);
        let disk_read_p95 = disk_stats.map(|d| d.read_latency_p95_ms).unwrap_or(0.0);
        let disk_write_ema = disk_stats.map(|d| d.write_latency_ema_ms).unwrap_or(0.0);
        let disk_write_p95 = disk_stats.map(|d| d.write_latency_p95_ms).unwrap_or(0.0);
        let disk_fsync_ema = disk_stats.map(|d| d.fsync_latency_ema_ms).unwrap_or(0.0);
        let disk_fsync_p95 = disk_stats.map(|d| d.fsync_latency_p95_ms).unwrap_or(0.0);
        let hash_q = disk_stats.map(|d| d.hash_queue_depth).unwrap_or(0);
        let has_disk_errors =
            c.total_disk_read_errors > 0 || c.total_disk_write_errors > 0 || c.disk_fault_stops > 0;
        let has_disk_latency = disk_read_ema >= 25.0
            || disk_read_p95 >= 100.0
            || disk_write_ema >= 50.0
            || disk_write_p95 >= 200.0
            || disk_fsync_ema >= 100.0
            || disk_fsync_p95 >= 300.0
            || hash_q >= 32;
        if has_disk_errors || has_disk_latency {
            let severity = if has_disk_errors
                || disk_read_p95 >= 250.0
                || disk_write_p95 >= 500.0
                || disk_fsync_p95 >= 500.0
            {
                "high"
            } else {
                "medium"
            };
            bottlenecks.push(json!({
                "id": "disk_io_latency",
                "severity": severity,
                "metric": {
                    "read_latency_ema_ms": (disk_read_ema * 100.0).round() / 100.0,
                    "read_latency_p95_ms": (disk_read_p95 * 100.0).round() / 100.0,
                    "write_latency_ema_ms": (disk_write_ema * 100.0).round() / 100.0,
                    "write_latency_p95_ms": (disk_write_p95 * 100.0).round() / 100.0,
                    "fsync_latency_ema_ms": (disk_fsync_ema * 100.0).round() / 100.0,
                    "fsync_latency_p95_ms": (disk_fsync_p95 * 100.0).round() / 100.0,
                    "hash_queue_depth": hash_q,
                    "disk_read_errors": c.total_disk_read_errors,
                    "disk_write_errors": c.total_disk_write_errors,
                    "disk_fault_stops": c.disk_fault_stops,
                },
                "summary": "Elevated disk read/write/fsync latency, SHA-1 hash queue depth, or storage I/O faults.",
                "suggested_action": "Inspect NAS HDD/SSD SMART health, ZFS/NFS sync latency, and competing disk workloads."
            }));
        }

        json!({
            "summary": if bottlenecks.is_empty() {
                "healthy: no active multi-swarm or storage bottlenecks detected".to_string()
            } else {
                format!("detected {} bottleneck(s)", bottlenecks.len())
            },
            "compliance_ok": snap.compliance_audit.overall_compliant,
            "auto_tune_enabled": self.is_auto_tune_enabled(),
            "rl_active_context": rl_status.get("active_context").cloned().unwrap_or(Value::Null),
            "downloading_torrents": snap.downloading_torrents,
            "seeding_torrents": snap.seeding_torrents,
            "connected_peers_total": snap.connected_peers_total,
            "rss_mib": rss_mib,
            "host_memory": snap.host_memory,
            "network_guard": ng_stats,
            "port_mapping": pm_stats,
            "utp_stats": utp_stats,
            "disk_io_stats": disk_stats,
            "bottlenecks": bottlenecks,
            "rl_bandit": rl_status,
        })
    }

    /// Inspect or reset the contextual bandit RL controller.
    pub fn rl_bandit_control(&self, req: &Value) -> Result<Value> {
        let action = req
            .get("action")
            .and_then(|v| v.as_str())
            .unwrap_or("status");
        match action {
            "status" => Ok(self.dials_status_json()),
            "set_enabled" => {
                let enabled = req.get("enabled").and_then(|v| v.as_bool()).ok_or_else(|| {
                    MonarrError::Config(
                        "rl_bandit_control 'set_enabled' requires boolean 'enabled'".into(),
                    )
                })?;
                self.set_auto_tune_enabled(enabled);
                Ok(self.dials_status_json())
            }
            "reset_context" => {
                let ctx_str = req.get("context").and_then(|v| v.as_str()).ok_or_else(|| {
                    MonarrError::Config(
                        "rl_bandit_control 'reset_context' requires 'context'".into(),
                    )
                })?;
                let ctx = crate::bandit::ContextualDialBandit::parse_context(ctx_str).ok_or_else(
                    || {
                        MonarrError::Config(format!(
                            "unknown RL context '{ctx_str}' (expected large_fast, small_swarm, slow_rare, seeding)"
                        ))
                    },
                )?;
                if let Ok(mut g) = self.state.lock() {
                    g.bandit.reset_context(ctx);
                }
                Ok(self.dials_status_json())
            }
            "reset_all" => {
                if let Ok(mut g) = self.state.lock() {
                    g.bandit.reset_all();
                }
                Ok(self.dials_status_json())
            }
            other => Err(MonarrError::Config(format!(
                "unknown rl_bandit_control action '{other}' (expected status, set_enabled, reset_context, reset_all)"
            ))),
        }
    }

    fn apply_rollback_locked(
        &self,
        decisions: &mut VecDeque<ControllerDecision>,
        prev_dials: &BTreeMap<String, u64>,
        source: &str,
        reason: &str,
    ) -> Option<ControllerDecision> {
        let current = self.dials.snapshot();
        let restore: BTreeMap<String, u64> = prev_dials
            .iter()
            .filter(|(k, v)| current.get(*k) != Some(*v))
            .map(|(k, v)| (k.clone(), *v))
            .collect();
        let epoch = if restore.is_empty() {
            self.dials.epoch()
        } else {
            self.dials
                .apply_patch(&restore)
                .unwrap_or_else(|_| self.dials.epoch())
        };
        let decision = ControllerDecision {
            ts_utc: Utc::now(),
            tuning_epoch: epoch,
            source: source.to_string(),
            reason: reason.to_string(),
            patch: restore,
        };
        Self::push_decision(decisions, decision.clone());
        Some(decision)
    }

    fn pressure_target_caps(level: MemoryPressureLevel) -> Option<[(&'static str, u64); 4]> {
        match level {
            MemoryPressureLevel::Normal => None,
            MemoryPressureLevel::Elevated => Some([
                ("in_flight_mem_budget_mib", 64),
                ("max_in_flight_pieces_cap", 192),
                ("write_queue_max_mib", 24),
                ("disk_backpressure_threshold_mib", 16),
            ]),
            MemoryPressureLevel::High => Some([
                ("in_flight_mem_budget_mib", 32),
                ("max_in_flight_pieces_cap", 96),
                ("write_queue_max_mib", 16),
                ("disk_backpressure_threshold_mib", 12),
            ]),
            MemoryPressureLevel::Critical => Some([
                ("in_flight_mem_budget_mib", 16),
                ("max_in_flight_pieces_cap", 48),
                ("write_queue_max_mib", 8),
                ("disk_backpressure_threshold_mib", 8),
            ]),
        }
    }

    fn handle_host_memory_pressure(
        &self,
        g: &mut ControllerState,
        level: MemoryPressureLevel,
        snap: &BtEngineTelemetry,
        now: Instant,
    ) -> Option<ControllerDecision> {
        let current = self.dials.snapshot();
        if let Some(targets) = Self::pressure_target_caps(level) {
            // Cancel any in-flight bandit trial neutrally BEFORE applying safety caps so a
            // stale bandit rollback can NEVER overwrite pressure caps or restore unproven trials.
            let cancelled_trial = g.bandit.active_trial().cloned();
            g.bandit.cancel_active_trial_neutral_at(now);

            g.calm_normal_ticks = 0;
            if g.pressure_baseline.is_none() {
                let mut base = BTreeMap::new();
                for (k, _) in targets {
                    if let Some(&v) = current.get(k) {
                        // If an unproven bandit trial was actively perturbing this memory dial,
                        // record its pre-trial proven value as the recovery target.
                        let safe_v = cancelled_trial
                            .as_ref()
                            .filter(|t| t.dial_key == k)
                            .map(|t| t.prev_val)
                            .unwrap_or(v);
                        base.insert(k.to_string(), safe_v);
                    }
                }
                g.pressure_baseline = Some(base);
            }
            let mut patch = BTreeMap::new();
            for (k, cap_val) in targets {
                if let Some(&cur) = current.get(k) {
                    if cur > cap_val {
                        patch.insert(k.to_string(), cap_val);
                    }
                }
            }
            if patch.is_empty() {
                return None;
            }
            let new_epoch = self.dials.apply_patch(&patch).ok()?;
            g.last_pressure_tune_at = Some(now);
            let reason = format!(
                "host_memory_pressure={}: scaling memory budgets down (proc_rss={}MiB, proc_swap={}MiB, host_avail={}MiB)",
                level.as_str(),
                snap.host_memory.process_rss_bytes.unwrap_or(0) / (1024 * 1024),
                snap.host_memory.process_swap_bytes.unwrap_or(0) / (1024 * 1024),
                snap.host_memory.host_mem_available_bytes.unwrap_or(0) / (1024 * 1024),
            );
            let decision = ControllerDecision {
                ts_utc: Utc::now(),
                tuning_epoch: new_epoch,
                source: "host_memory_pressure".to_string(),
                reason,
                patch,
            };
            Self::push_decision(&mut g.decisions, decision.clone());
            return Some(decision);
        }

        // Level is Normal: recover smoothly back to the saved pre-pressure baseline after sustained headroom.
        g.calm_normal_ticks = g.calm_normal_ticks.saturating_add(1);
        let baseline = g.pressure_baseline.as_ref()?;
        if g.calm_normal_ticks < HOST_PRESSURE_CALM_TICKS_REQUIRED {
            return None;
        }
        if g.last_pressure_tune_at.is_some_and(|t| {
            now.saturating_duration_since(t)
                < Duration::from_secs(HOST_PRESSURE_RECOVERY_COOLDOWN_SECS)
        }) {
            return None;
        }

        let mut patch = BTreeMap::new();
        let mut all_restored = true;
        for &(k, step) in HOST_PRESSURE_RECOVERY_STEPS {
            if let (Some(&cur), Some(&base_val)) = (current.get(k), baseline.get(k)) {
                if cur < base_val {
                    let next = cur.saturating_add(step).min(base_val);
                    if next < base_val {
                        all_restored = false;
                    }
                    if next > cur {
                        patch.insert(k.to_string(), next);
                    }
                }
            }
        }
        if all_restored {
            g.pressure_baseline = None;
            g.calm_normal_ticks = 0;
        }
        if patch.is_empty() {
            return None;
        }
        let new_epoch = self.dials.apply_patch(&patch).ok()?;
        g.bandit.cancel_active_trial_neutral_at(now);
        g.last_pressure_tune_at = Some(now);
        let decision = ControllerDecision {
            ts_utc: Utc::now(),
            tuning_epoch: new_epoch,
            source: "host_memory_recovery".to_string(),
            reason: format!(
                "host memory pressure cleared ({} calm windows): restoring buffers toward baseline",
                g.calm_normal_ticks
            ),
            patch,
        };
        Self::push_decision(&mut g.decisions, decision.clone());
        Some(decision)
    }

    fn propose_deterministic_patch(
        &self,
        sample: &TelemetryWindowSample,
    ) -> Option<(BTreeMap<String, u64>, String)> {
        let current = self.dials.snapshot();
        let spec_by_key = |k: &str| -> Option<&'static DialSpec> {
            BtTuningDials::describe_all().iter().find(|s| s.key == k)
        };
        let mut patch = BTreeMap::new();

        // Normalize all counter deltas by window duration (`dt`) so stalled ticks never misfire.
        let dt = sample.window_secs.max(1.0);
        let dup_bps = (sample.duplicate_bytes_delta as f64) / dt;
        let stalls_per_sec = (sample.pipeline_empty_stalls_delta as f64) / dt;
        let write_wait_us_per_sec = (sample.write_budget_wait_us_delta as f64) / dt;
        let in_flight_hits_per_sec = (sample.in_flight_cap_hits_delta as f64) / dt;

        // Priority 1: Guard duplicate wire waste during endgame only (steady-state has unverified in-flight pieces).
        if sample.regime == "endgame"
            && sample.wire_overhead_pct > 0.50
            && dup_bps >= 51_200.0
            && stalls_per_sec < 20.0
        {
            let mut next_wide = current
                .get("endgame_wide_age_gate_ms")
                .copied()
                .unwrap_or(2800);
            if let (Some(&wide_cur), Some(wide_spec)) = (
                current.get("endgame_wide_age_gate_ms"),
                spec_by_key("endgame_wide_age_gate_ms"),
            ) {
                next_wide = wide_cur.saturating_add(200).min(wide_spec.hard_max);
                if next_wide != wide_cur {
                    patch.insert("endgame_wide_age_gate_ms".to_string(), next_wide);
                }
            }
            let mut next_age = current.get("endgame_age_gate_ms").copied().unwrap_or(1500);
            if let (Some(&age_cur), Some(age_spec)) = (
                current.get("endgame_age_gate_ms"),
                spec_by_key("endgame_age_gate_ms"),
            ) {
                next_age = age_cur
                    .saturating_add(150)
                    .min(age_spec.hard_max)
                    .min(next_wide);
                if next_age != age_cur {
                    patch.insert("endgame_age_gate_ms".to_string(), next_age);
                }
            }
            if let (Some(&tail_cur), Some(tail_spec)) = (
                current.get("endgame_tail_age_gate_ms"),
                spec_by_key("endgame_tail_age_gate_ms"),
            ) {
                let next = tail_cur
                    .saturating_add(150)
                    .min(tail_spec.hard_max)
                    .min(next_age);
                if next != tail_cur {
                    patch.insert("endgame_tail_age_gate_ms".to_string(), next);
                }
            }
            if sample.eft_straggler_preemptions_delta > 0 {
                if let (Some(&pre_cur), Some(pre_spec)) = (
                    current.get("eft_preempt_min_age_ms"),
                    spec_by_key("eft_preempt_min_age_ms"),
                ) {
                    let next = pre_cur.saturating_add(200).min(pre_spec.hard_max);
                    if next != pre_cur {
                        patch.insert("eft_preempt_min_age_ms".to_string(), next);
                    }
                }
                if let (Some(&margin_cur), Some(margin_spec)) = (
                    current.get("eft_convergence_margin_ms"),
                    spec_by_key("eft_convergence_margin_ms"),
                ) {
                    let next = margin_cur.saturating_add(500).min(margin_spec.hard_max);
                    if next != margin_cur {
                        patch.insert("eft_convergence_margin_ms".to_string(), next);
                    }
                }
                if sample.wire_overhead_pct > 1.50 {
                    if let (Some(&ratio_cur), Some(ratio_spec)) = (
                        current.get("eft_preempt_speed_ratio"),
                        spec_by_key("eft_preempt_speed_ratio"),
                    ) {
                        let next = ratio_cur.saturating_add(1).min(ratio_spec.hard_max);
                        if next != ratio_cur {
                            patch.insert("eft_preempt_speed_ratio".to_string(), next);
                        }
                    }
                }
            }
            if !patch.is_empty() {
                return Some((
                    patch,
                    format!(
                        "wire_overhead_pct {:.2}% > 0.50% (dup={:.0}B/s): widening endgame age gates",
                        sample.wire_overhead_pct, dup_bps
                    ),
                ));
            }
        }

        // Priority 1b: Tighten EFT convergence/preempt gates cleanly when peers drain empty in endgame with low waste.
        if sample.regime == "endgame"
            && stalls_per_sec > 5.0
            && sample.wire_overhead_pct < 0.20
            && sample.eft_slow_peer_gated_hits_delta == 0
        {
            if let (Some(&eft_cur), Some(eft_spec)) = (
                current.get("eft_convergence_margin_ms"),
                spec_by_key("eft_convergence_margin_ms"),
            ) {
                let floor = eft_spec.hard_min.max(1000);
                let next = eft_cur.saturating_sub(250).max(floor);
                if next != eft_cur {
                    patch.insert("eft_convergence_margin_ms".to_string(), next);
                }
            }
            if stalls_per_sec > 8.0
                && sample.wire_overhead_pct < 0.15
                && sample.eft_straggler_preemptions_delta == 0
            {
                if let (Some(&pre_cur), Some(pre_spec)) = (
                    current.get("eft_preempt_min_age_ms"),
                    spec_by_key("eft_preempt_min_age_ms"),
                ) {
                    let floor = pre_spec.hard_min.max(1000);
                    let next = pre_cur.saturating_sub(150).max(floor);
                    if next != pre_cur {
                        patch.insert("eft_preempt_min_age_ms".to_string(), next);
                    }
                }
            }
            if !patch.is_empty() {
                return Some((
                    patch,
                    format!(
                        "pipeline_empty_stalls={stalls_per_sec:.1}/s in endgame with low waste: tightening eft convergence/preempt gates"
                    ),
                ));
            }
        }

        // 2. Back off in-flight piece budget if disk writes or RSS exceed `self.rss_hard_ceiling_bytes`.
        let rss = sample.rss_bytes.unwrap_or(0);
        let rss_limit_bytes = self.rss_hard_ceiling_bytes;
        let cap_floor = if self.rss_hard_ceiling_bytes < RSS_HARD_CEILING_BYTES {
            48
        } else {
            128
        };
        if write_wait_us_per_sec >= 20_000.0 || rss > rss_limit_bytes {
            if let Some(&cap_cur) = current.get("max_in_flight_pieces_cap") {
                let next = cap_cur.saturating_sub(32).max(cap_floor);
                if next != cap_cur {
                    patch.insert("max_in_flight_pieces_cap".to_string(), next);
                    return Some((
                        patch,
                        format!(
                            "backpressure detected (write_wait={:.0}us/s, rss={} MiB > ceiling={} MiB, dl={}): reducing max_in_flight_pieces_cap",
                            write_wait_us_per_sec,
                            rss / (1024 * 1024),
                            rss_limit_bytes / (1024 * 1024),
                            sample.downloading_torrents
                        ),
                    ));
                }
            }
        }

        // Priority 3: Open more in-flight pieces if picker hits cap cleanly with spare RAM & I/O.
        if in_flight_hits_per_sec > 200.0
            && write_wait_us_per_sec < 10_000.0
            && rss < rss_limit_bytes.saturating_sub(32 * 1024 * 1024)
        {
            if let (Some(&cap_cur), Some(cap_spec)) = (
                current.get("max_in_flight_pieces_cap"),
                spec_by_key("max_in_flight_pieces_cap"),
            ) {
                let ceiling = cap_spec.hard_max.min(384);
                let next = cap_cur.saturating_add(32).min(ceiling);
                if next != cap_cur {
                    patch.insert("max_in_flight_pieces_cap".to_string(), next);
                    return Some((
                        patch,
                        format!(
                            "in_flight_cap_hits={in_flight_hits_per_sec:.1}/s with clean storage & RAM: raising max_in_flight_pieces_cap"
                        ),
                    ));
                }
            }
        }

        // Priority 4: Raise standard refill watermark if peer pipelines drain empty cleanly.
        if stalls_per_sec > 10.0 && sample.wire_overhead_pct < 0.15 {
            if let Some(&wm_cur) = current.get("refill_watermark_std_pct") {
                let fast_cap = current
                    .get("refill_watermark_fast_pct")
                    .copied()
                    .unwrap_or(87)
                    .min(88);
                let next = wm_cur.saturating_add(2).min(fast_cap);
                if next != wm_cur {
                    patch.insert("refill_watermark_std_pct".to_string(), next);
                    return Some((
                        patch,
                        format!(
                            "pipeline_empty_stalls={stalls_per_sec:.1}/s with low overhead: raising refill_watermark_std_pct"
                        ),
                    ));
                }
            }
        }

        None
    }

    fn build_window(
        snap: &BtEngineTelemetry,
        prev: Option<&(Instant, BtGlobalCountersSnapshot)>,
        now: Instant,
    ) -> (f64, bool, TelemetryWindowSample) {
        let regime = classify_regime(snap);
        let effective_footprint = effective_process_mem_bytes(snap);
        let Some((prev_t, prev_c)) = prev else {
            let rate_sum: u64 = snap.torrents.iter().map(|t| t.download_rate_bps).sum();
            let ul_sum: u64 = snap.torrents.iter().map(|t| t.upload_rate_bps).sum();
            let sample = TelemetryWindowSample {
                ts_utc: Utc::now(),
                window_secs: 0.0,
                tuning_epoch: snap.tuning_epoch,
                regime,
                goodput_bps: rate_sum,
                upload_goodput_bps: ul_sum,
                wire_rx_bps: rate_sum,
                wire_overhead_pct: 0.0,
                duplicate_bytes_delta: 0,
                in_flight_cap_hits_delta: 0,
                owner_quota_cap_hits_delta: 0,
                pipeline_empty_stalls_delta: 0,
                pipeline_reqq_clamped_delta: 0,
                half_open_saturated_delta: 0,
                write_budget_wait_us_delta: 0,
                corrupt_pieces_delta: 0,
                protocol_errors_delta: 0,
                eft_slow_peer_gated_hits_delta: 0,
                eft_straggler_preemptions_delta: 0,
                rss_bytes: effective_footprint,
                downloading_torrents: snap.downloading_torrents,
                bottleneck_hints: Vec::new(),
            };
            return (0.0, false, sample);
        };

        let dt = now.saturating_duration_since(*prev_t).as_secs_f64();
        let safe_dt = dt.max(0.001);
        let cur = &snap.counters;
        let ver_d = cur
            .total_verified_downloaded_bytes
            .saturating_sub(prev_c.total_verified_downloaded_bytes);
        let ul_d = cur
            .total_flushed_uploaded_bytes
            .saturating_sub(prev_c.total_flushed_uploaded_bytes);
        let wire_d = cur
            .total_wire_rx_bytes
            .saturating_sub(prev_c.total_wire_rx_bytes);
        let dup_d = cur
            .total_duplicate_block_bytes
            .saturating_sub(prev_c.total_duplicate_block_bytes);
        let ifc_d = cur
            .in_flight_cap_hits
            .saturating_sub(prev_c.in_flight_cap_hits);
        let oqc_d = cur
            .owner_quota_cap_hits
            .saturating_sub(prev_c.owner_quota_cap_hits);
        let pes_d = cur
            .pipeline_empty_stalls
            .saturating_sub(prev_c.pipeline_empty_stalls);
        let pqc_d = cur
            .pipeline_reqq_clamped_hits
            .saturating_sub(prev_c.pipeline_reqq_clamped_hits);
        let hos_d = cur
            .half_open_saturated_count
            .saturating_sub(prev_c.half_open_saturated_count);
        let wbw_d = cur
            .write_budget_wait_us_total
            .saturating_sub(prev_c.write_budget_wait_us_total);
        let cor_d = cur
            .total_corrupt_pieces
            .saturating_sub(prev_c.total_corrupt_pieces);
        let corrupt_bytes_d = cur
            .total_corrupt_bytes
            .saturating_sub(prev_c.total_corrupt_bytes);
        let per_d = cur.protocol_errors.saturating_sub(prev_c.protocol_errors);
        let eft_gate_d = cur
            .eft_slow_peer_gated_hits
            .saturating_sub(prev_c.eft_slow_peer_gated_hits);
        let eft_preempt_d = cur
            .eft_straggler_preemptions
            .saturating_sub(prev_c.eft_straggler_preemptions);

        let wasted_d = dup_d.saturating_add(corrupt_bytes_d);
        let denom = wire_d.max(ver_d);
        let wire_overhead_pct = if denom > 0 && wasted_d > 0 {
            (wasted_d as f64 / denom as f64) * 100.0
        } else {
            0.0
        };

        let mut hints = Vec::new();
        if (ifc_d as f64) / safe_dt > 200.0 {
            hints.push("in_flight_cap_saturated".to_string());
        }
        if (oqc_d as f64) / safe_dt > 100.0 {
            hints.push("owner_quota_saturated".to_string());
        }
        if wire_overhead_pct > 0.20 || (wire_d > 0 && (dup_d as f64 / wire_d as f64) > 0.002) {
            hints.push("endgame_waste_high".to_string());
        }
        if (pes_d as f64) / safe_dt > 10.0 {
            hints.push("pipeline_empty_stalls".to_string());
        }
        if (wbw_d as f64) / safe_dt > 10_000.0 {
            hints.push("disk_write_backpressure".to_string());
        }
        if (hos_d as f64) / safe_dt > 2.0 {
            hints.push("half_open_saturated".to_string());
        }

        let sample = TelemetryWindowSample {
            ts_utc: Utc::now(),
            window_secs: (dt * 100.0).round() / 100.0,
            tuning_epoch: snap.tuning_epoch,
            regime,
            goodput_bps: ((ver_d as f64) / safe_dt).round() as u64,
            upload_goodput_bps: ((ul_d as f64) / safe_dt).round() as u64,
            wire_rx_bps: ((wire_d as f64) / safe_dt).round() as u64,
            wire_overhead_pct: (wire_overhead_pct * 1000.0).round() / 1000.0,
            duplicate_bytes_delta: dup_d,
            in_flight_cap_hits_delta: ifc_d,
            owner_quota_cap_hits_delta: oqc_d,
            pipeline_empty_stalls_delta: pes_d,
            pipeline_reqq_clamped_delta: pqc_d,
            half_open_saturated_delta: hos_d,
            write_budget_wait_us_delta: wbw_d,
            corrupt_pieces_delta: cor_d,
            protocol_errors_delta: per_d,
            eft_slow_peer_gated_hits_delta: eft_gate_d,
            eft_straggler_preemptions_delta: eft_preempt_d,
            rss_bytes: effective_footprint,
            downloading_torrents: snap.downloading_torrents,
            bottleneck_hints: hints,
        };
        (dt, true, sample)
    }

    fn push_window(windows: &mut VecDeque<TelemetryWindowSample>, w: TelemetryWindowSample) {
        if windows.len() >= MAX_WINDOW_SAMPLES {
            windows.pop_front();
        }
        windows.push_back(w);
    }

    fn push_decision(decisions: &mut VecDeque<ControllerDecision>, d: ControllerDecision) {
        if decisions.len() >= MAX_DECISIONS_HISTORY {
            decisions.pop_front();
        }
        decisions.push_back(d);
    }
}

fn effective_process_mem_bytes(snap: &BtEngineTelemetry) -> Option<u64> {
    match (snap.process_rss_bytes, snap.host_memory.process_swap_bytes) {
        (Some(r), Some(s)) => Some(r.saturating_add(s)),
        (Some(r), None) => Some(r),
        (None, Some(s)) => Some(s),
        (None, None) => None,
    }
}

fn classify_regime(snap: &BtEngineTelemetry) -> String {
    let mut downloading = 0usize;
    let mut seeding = 0usize;
    let mut any_endgame = false;
    let mut any_past_cold = false;
    for t in &snap.torrents {
        match t.state {
            TransferState::Downloading => {
                downloading += 1;
                if t.progress >= 0.90 {
                    any_endgame = true;
                }
                if t.progress >= 0.10 {
                    any_past_cold = true;
                }
            }
            TransferState::Seeding => seeding += 1,
            _ => {}
        }
    }
    if downloading > 0 {
        if any_endgame {
            "endgame".to_string()
        } else if !any_past_cold {
            "cold_start".to_string()
        } else {
            "steady_state".to_string()
        }
    } else if seeding > 0 {
        "seeding".to_string()
    } else {
        "idle".to_string()
    }
}

/// Compute a duration-weighted rolling baseline over the trailing `>= 30s` window
/// (up to `CANARY_MIN_EVAL_SAMPLES` / `CANARY_ROLLING_WINDOW_SECS`) so single-window
/// piece-verification jitter does not bias canary baselines.
fn compute_rolling_canary_baseline(windows: &VecDeque<TelemetryWindowSample>) -> (u64, f64, u64) {
    let mut dur_sum = 0.0;
    let mut gp_weighted = 0.0;
    let mut ovh_weighted = 0.0;
    let mut rss_sum = 0u128;
    let mut rss_cnt = 0u128;
    let mut count = 0usize;

    for w in windows.iter().rev() {
        if w.window_secs <= 0.0 {
            continue;
        }
        let dt = w.window_secs;
        dur_sum += dt;
        gp_weighted += (w.goodput_bps as f64) * dt;
        ovh_weighted += w.wire_overhead_pct * dt;
        if let Some(r) = w.rss_bytes {
            rss_sum = rss_sum.saturating_add(u128::from(r));
            rss_cnt += 1;
        }
        count += 1;
        if dur_sum >= CANARY_ROLLING_WINDOW_SECS && count >= CANARY_MIN_EVAL_SAMPLES {
            break;
        }
    }

    if dur_sum > 0.0 {
        let gp = (gp_weighted / dur_sum).round() as u64;
        let ovh = ((ovh_weighted / dur_sum) * 1000.0).round() / 1000.0;
        let rss = rss_sum.checked_div(rss_cnt).unwrap_or(0) as u64;
        (gp, ovh, rss)
    } else {
        let latest = windows.back();
        (
            latest.map(|w| w.goodput_bps).unwrap_or(0),
            latest.map(|w| w.wire_overhead_pct).unwrap_or(0.0),
            latest.and_then(|w| w.rss_bytes).unwrap_or(0),
        )
    }
}

fn check_canary_regression(
    active: &ActiveCanary,
    sample: &TelemetryWindowSample,
    now: Instant,
    rss_hard_ceiling_bytes: u64,
) -> Option<String> {
    // External peers sending corrupt SHA-1 pieces are NOT caused by dial mutations; do NOT
    // roll back dial canaries on `corrupt_pieces_delta`.
    if sample.protocol_errors_delta > 0 {
        return Some(format!(
            "canary tripwire: protocol_errors_delta={} > 0",
            sample.protocol_errors_delta
        ));
    }
    if let Some(rss) = sample.rss_bytes {
        let base_rss = active.state.baseline_rss_bytes;
        if rss > rss_hard_ceiling_bytes
            && (base_rss == 0 || (rss as f64) > (base_rss as f64) * 1.15)
        {
            return Some(format!(
                "canary tripwire: rss={} MiB exceeded ceiling/baseline",
                rss / (1024 * 1024)
            ));
        }
    }

    // Duration-weighted rolling window metrics across observed canary samples.
    let mut dur_sum = 0.0;
    let mut gp_weighted = 0.0;
    let mut ovh_weighted = 0.0;
    for s in &active.samples {
        dur_sum += s.window_secs;
        gp_weighted += (s.goodput_bps as f64) * s.window_secs;
        ovh_weighted += s.wire_overhead_pct * s.window_secs;
    }
    let rolling_goodput_bps = if dur_sum > 0.0 {
        (gp_weighted / dur_sum).round() as u64
    } else {
        sample.goodput_bps
    };
    let rolling_wire_overhead_pct = if dur_sum > 0.0 {
        ovh_weighted / dur_sum
    } else {
        sample.wire_overhead_pct
    };

    if active.samples.len() >= 2
        && rolling_wire_overhead_pct > active.state.baseline_wire_overhead_pct + 0.25
    {
        return Some(format!(
            "canary tripwire: rolling wire_overhead_pct {:.2}% exceeded baseline {:.2}% + 0.25%",
            rolling_wire_overhead_pct, active.state.baseline_wire_overhead_pct
        ));
    }

    let elapsed = now.saturating_duration_since(active.started_at);
    let base_goodput = active.state.baseline_goodput_bps;
    let min_ratio = (1.0 - active.state.rollback_threshold_pct / 100.0).clamp(0.5, 0.99);
    if elapsed >= Duration::from_secs(CANARY_WARMUP_SECS)
        && active.samples.len() >= CANARY_MIN_EVAL_SAMPLES
        && dur_sum >= CANARY_ROLLING_WINDOW_SECS
        && base_goodput >= 512 * 1024
        && (rolling_goodput_bps as f64) < (base_goodput as f64) * min_ratio
    {
        return Some(format!(
            "canary >{:.1}% rolling goodput regression ({} samples / {:.0}s): current={} B/s < {:.0}% of baseline={} B/s",
            active.state.rollback_threshold_pct,
            active.samples.len(),
            dur_sum,
            rolling_goodput_bps,
            min_ratio * 100.0,
            base_goodput
        ));
    }
    if now >= active.expires_at {
        return Some(format!(
            "canary TTL ({}s) expired without explicit commit",
            active.state.ttl_secs
        ));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage_io::DiskCacheStats;
    use crate::telemetry::{BtComplianceAuditReport, BtTorrentTelemetry, HostMemorySnapshot};

    fn dummy_snap(
        epoch: u64,
        progress: f64,
        verified_bytes: u64,
        wire_rx_bytes: u64,
        dup_bytes: u64,
    ) -> BtEngineTelemetry {
        let counters = BtGlobalCountersSnapshot {
            total_verified_downloaded_bytes: verified_bytes,
            total_wire_rx_bytes: wire_rx_bytes,
            total_duplicate_block_bytes: dup_bytes,
            ..BtGlobalCountersSnapshot::default()
        };
        BtEngineTelemetry {
            captured_at: Utc::now(),
            uptime_secs: 10,
            tuning_epoch: epoch,
            peer_id_prefix: "-MN0100-".to_string(),
            user_agent: "Monarr/0.1.0".to_string(),
            listen_port: 6889,
            listener_running: true,
            private_tracker_mode: "auto".to_string(),
            strict_private_mode_active: false,
            public_discovery_compiled: crate::PUBLIC_DISCOVERY_COMPILED,
            dht_socket_running: true,
            active_torrents: 1,
            downloading_torrents: 1,
            seeding_torrents: 0,
            connected_peers_total: 10,
            global_active_peers: 10,
            banned_ips_count: 0,
            process_rss_bytes: Some(120 * 1024 * 1024),
            host_memory: HostMemorySnapshot::default(),
            disk_cache: DiskCacheStats {
                max_bytes: 16 * 1024 * 1024,
                used_bytes: 0,
                entry_count: 0,
                hits: 0,
                misses: 0,
            },
            counters,
            compliance_audit: BtComplianceAuditReport {
                honest_immutable_identity: true,
                strict_whitelist_interlock_active: true,
                zero_bep27_leaks: true,
                dht_socket_closed_when_strict: true,
                zero_pex_or_dht_on_private: true,
                downloaded_matches_verified_only: true,
                completed_fired_at_most_once: true,
                min_interval_respected: true,
                persistent_session_key_verified: true,
                file_permissions_0600: true,
                zero_utp_dht_crosstalk_when_strict: true,
                partfile_permissions_0600: true,
                zero_bep9_on_private: true,
                overall_compliant: true,
                violations: Vec::new(),
            },
            recent_security_events: Vec::new(),
            torrents: vec![BtTorrentTelemetry {
                info_hash: "aa".repeat(20),
                name: "test".to_string(),
                state: TransferState::Downloading,
                is_private: false,
                dht_enabled: true,
                pex_enabled: true,
                lsd_enabled: false,
                tracker_domain: None,
                total_bytes: 1_000_000_000,
                verified_bytes,
                downloaded_bytes: verified_bytes,
                uploaded_bytes: 0,
                session_downloaded: verified_bytes,
                session_uploaded: 0,
                download_rate_bps: 10 * 1024 * 1024,
                upload_rate_bps: 0,
                progress,
                seed_time_secs: 0,
                pieces_verified: 100,
                total_pieces: 1000,
                in_flight_pieces: 50,
                duplicate_blocks: 0,
                duplicate_block_bytes: dup_bytes,
                request_timeouts: 0,
                endgame_cancels: 0,
                connected_peers: 10,
                candidate_peers: 50,
                session_key: "test".to_string(),
                session_started: true,
                completed_sent: false,
                completed_fire_count: 0,
                interval_secs: 1800,
                min_interval_secs: 60,
                consecutive_failures: 0,
                recent_announces: Vec::new(),
            }],
            extras: BtEngineTelemetryExtras::default(),
        }
    }

    #[test]
    fn window_deltas_and_bottleneck_hints_are_computed_correctly() {
        let dials = Arc::new(BtTuningDials::default());
        let ctrl = BtTuningController::new(Arc::clone(&dials));
        ctrl.set_auto_tune_enabled(false);
        let t0 = Instant::now();
        let s0 = dummy_snap(dials.epoch(), 0.20, 100_000_000, 100_000_000, 0);
        assert!(ctrl.tick(&s0, t0).is_none());

        let mut s1 = dummy_snap(dials.epoch(), 0.40, 200_000_000, 201_000_000, 500_000);
        s1.counters.in_flight_cap_hits = 2500;
        s1.counters.owner_quota_cap_hits = 900;
        s1.counters.pipeline_empty_stalls = 80;
        assert!(ctrl.tick(&s1, t0 + Duration::from_secs(5)).is_none());

        let win = ctrl.windows_snapshot();
        let arr = win["windows"].as_array().unwrap();
        let last = arr.last().unwrap();
        assert_eq!(last["regime"], "steady_state");
        assert_eq!(last["goodput_bps"], 20_000_000);
        assert_eq!(last["wire_overhead_pct"], 0.495);
        let hints = last["bottleneck_hints"].as_array().unwrap();
        assert!(hints.iter().any(|h| h == "in_flight_cap_saturated"));
        assert!(hints.iter().any(|h| h == "owner_quota_saturated"));
        assert!(hints.iter().any(|h| h == "endgame_waste_high"));
        assert!(hints.iter().any(|h| h == "pipeline_empty_stalls"));
    }

    #[test]
    fn deterministic_controller_widens_endgame_gates_and_backs_off_on_pressure() {
        let dials = Arc::new(BtTuningDials::default());
        dials
            .set_leash(LeashEnvelope {
                max_connection_speed_per_sec: Some(30),
                ..LeashEnvelope::default()
            })
            .unwrap();
        let ctrl = BtTuningController::new(Arc::clone(&dials));
        let t0 = Instant::now();

        let s0 = dummy_snap(dials.epoch(), 0.92, 100_000_000, 100_000_000, 0);
        ctrl.tick(&s0, t0);

        // High wire overhead in endgame -> widen endgame_wide_age_gate_ms and endgame_age_gate_ms.
        let s1 = dummy_snap(dials.epoch(), 0.96, 150_000_000, 150_500_000, 500_000);
        let d1 = ctrl
            .tick(&s1, t0 + Duration::from_secs(5))
            .expect("should widen gates on 0.99% overhead");
        assert_eq!(d1.source, "deterministic");
        assert_eq!(dials.endgame_wide_age_gate_ms.load(Ordering::Relaxed), 3000);
        assert_eq!(dials.endgame_age_gate_ms.load(Ordering::Relaxed), 1650);

        // Cooldown respected, then disk write pressure triggers max_in_flight_pieces_cap backoff.
        let mut s2 = dummy_snap(dials.epoch(), 0.97, 200_000_000, 200_050_000, 500_000);
        s2.counters.write_budget_wait_us_total = 250_000;
        let d2 = ctrl
            .tick(&s2, t0 + Duration::from_secs(16))
            .expect("should step down in_flight cap on disk pressure");
        assert_eq!(d2.patch.get("max_in_flight_pieces_cap"), Some(&352));
        assert_eq!(dials.max_in_flight_pieces_cap.load(Ordering::Relaxed), 352);
    }

    #[test]
    fn canary_watchdog_reverts_on_5pct_regression_tripwire_and_ttl_and_commits_cleanly() {
        let dials = Arc::new(BtTuningDials::default());
        let ctrl = BtTuningController::new(Arc::clone(&dials));
        let t0 = Instant::now();

        // Build a 30s rolling baseline at 20 MB/s (6 windows x 5s).
        let mut ver = 0u64;
        let mut wire = 0u64;
        let mut t = t0;
        let s0 = dummy_snap(dials.epoch(), 0.25, ver, wire, 0);
        ctrl.tick(&s0, t);
        for _ in 0..6 {
            t += Duration::from_secs(5);
            ver += 100_000_000;
            wire += 100_050_000;
            let s = dummy_snap(dials.epoch(), 0.35, ver, wire, 0);
            ctrl.tick(&s, t);
        }

        // 1. > 5% goodput regression evaluated over >=30s (>=6 samples) rolling window triggers rollback.
        let mut patch = BTreeMap::new();
        patch.insert("max_in_flight_pieces_cap".to_string(), 320);
        ctrl.start_canary_patch_at(patch.clone(), Some(120), Some("test reg".into()), t)
            .unwrap();
        assert_eq!(dials.max_in_flight_pieces_cap.load(Ordering::Relaxed), 320);

        // First 5 samples at low rate (10 MB/s) should NOT abort early before 6 samples / 30s.
        for i in 1..=6 {
            t += Duration::from_secs(5);
            ver += 50_000_000; // 10 MB/s (< 95% of 20 MB/s)
            wire += 50_020_000;
            let s = dummy_snap(dials.epoch(), 0.50, ver, wire, 0);
            let res = ctrl.tick(&s, t);
            if i < 6 {
                assert!(
                    res.is_none(),
                    "canary must wait for >=6 samples / >=30s rolling window (sample {i})"
                );
            } else {
                let rb = res.expect("5% rolling regression after 30s/6 samples must auto-rollback");
                assert_eq!(rb.source, "canary_rollback");
            }
        }
        assert_eq!(dials.max_in_flight_pieces_cap.load(Ordering::Relaxed), 384);

        // 2. External-peer corrupt_pieces_delta must NOT abort dial canary, whereas protocol_errors does.
        ctrl.start_canary_patch_at(patch.clone(), Some(120), Some("test trip".into()), t)
            .unwrap();
        t += Duration::from_secs(5);
        ver += 100_000_000;
        wire += 100_050_000;
        let mut s_corrupt = dummy_snap(dials.epoch(), 0.55, ver, wire, 0);
        s_corrupt.counters.total_corrupt_pieces = 2;
        assert!(
            ctrl.tick(&s_corrupt, t).is_none(),
            "external-peer corrupt_pieces_delta must not abort dial canary"
        );
        assert_eq!(dials.max_in_flight_pieces_cap.load(Ordering::Relaxed), 320);

        t += Duration::from_secs(5);
        ver += 100_000_000;
        wire += 100_050_000;
        let mut s_proto = dummy_snap(dials.epoch(), 0.58, ver, wire, 0);
        s_proto.counters.total_corrupt_pieces = 2;
        s_proto.counters.protocol_errors = 1;
        let rb2 = ctrl
            .tick(&s_proto, t)
            .expect("protocol_errors must trigger immediate canary rollback");
        assert_eq!(rb2.source, "canary_rollback");
        assert_eq!(dials.max_in_flight_pieces_cap.load(Ordering::Relaxed), 384);

        // 3. TTL expiry reverts if not explicitly committed.
        ctrl.start_canary_patch_at(patch.clone(), Some(20), Some("test ttl".into()), t)
            .unwrap();
        t += Duration::from_secs(20);
        ver += 400_000_000; // 20 MB/s
        wire += 400_080_000;
        let mut s4 = dummy_snap(dials.epoch(), 0.70, ver, wire, 0);
        s4.counters.total_corrupt_pieces = 2;
        s4.counters.protocol_errors = 1;
        let rb3 = ctrl.tick(&s4, t).expect("expired TTL must revert canary");
        assert_eq!(rb3.source, "canary_rollback");
        assert_eq!(dials.max_in_flight_pieces_cap.load(Ordering::Relaxed), 384);

        // 4. Manual commit promotes canary permanently.
        ctrl.start_canary_patch_at(patch, Some(120), Some("commit test".into()), t)
            .unwrap();
        let res = ctrl.commit_canary().unwrap();
        assert!(res["canary"].is_null());
        assert_eq!(dials.max_in_flight_pieces_cap.load(Ordering::Relaxed), 320);
    }

    #[test]
    fn in_flight_ramp_up_with_zero_duplicates_reports_zero_overhead_and_does_not_mutate_dials() {
        let dials = Arc::new(BtTuningDials::default());
        let ctrl = BtTuningController::new(Arc::clone(&dials));
        let t0 = Instant::now();

        let s0 = dummy_snap(dials.epoch(), 0.10, 0, 0, 0);
        assert!(ctrl.tick(&s0, t0).is_none());

        // 80 MiB wire_rx received while only 50 MiB verified (30 MiB buffered in in_flight) with 0 duplicates.
        let s1 = dummy_snap(dials.epoch(), 0.20, 50_000_000, 80_000_000, 0);
        let d = ctrl.tick(&s1, t0 + Duration::from_secs(5));
        assert!(
            d.is_none(),
            "zero duplicate bytes must not trigger overhead dial mutation"
        );
        assert_eq!(dials.epoch(), 1);
        let win = ctrl.windows_snapshot();
        let last = win["windows"].as_array().unwrap().last().unwrap();
        assert_eq!(last["wire_overhead_pct"], 0.0);
    }

    #[test]
    fn host_memory_pressure_backs_off_immediately_and_recovers_after_sustained_calm() {
        let dials = Arc::new(BtTuningDials::default());
        let ctrl = BtTuningController::new(Arc::clone(&dials));
        let t0 = Instant::now();

        let s0 = dummy_snap(dials.epoch(), 0.20, 0, 0, 0);
        assert!(ctrl.tick(&s0, t0).is_none());

        // Host enters Critical memory pressure (tiny 14 MiB RSS, 105 MiB VmSwap, low host avail).
        let mut s1 = dummy_snap(dials.epoch(), 0.30, 50_000_000, 50_000_000, 0);
        s1.process_rss_bytes = Some(14 * 1024 * 1024);
        s1.host_memory = HostMemorySnapshot {
            process_rss_bytes: Some(14 * 1024 * 1024),
            process_swap_bytes: Some(105 * 1024 * 1024),
            host_mem_total_bytes: Some(16 * 1024 * 1024 * 1024),
            host_mem_available_bytes: Some(1_100 * 1024 * 1024),
            host_swap_used_bytes: Some(4_200 * 1024 * 1024),
            ..HostMemorySnapshot::default()
        };
        let dec = ctrl
            .tick(&s1, t0 + Duration::from_secs(5))
            .expect("critical host pressure must immediately scale down memory budgets");
        assert_eq!(dec.source, "host_memory_pressure");
        assert_eq!(ctrl.current_pressure_level(), MemoryPressureLevel::Critical);
        assert_eq!(dials.in_flight_mem_budget_mib.load(Ordering::Relaxed), 16);
        assert_eq!(dials.max_in_flight_pieces_cap.load(Ordering::Relaxed), 48);
        assert_eq!(dials.write_queue_max_mib.load(Ordering::Relaxed), 8);
        assert_eq!(
            dials
                .disk_backpressure_threshold_mib
                .load(Ordering::Relaxed),
            8
        );

        // High in-flight cap hits must NOT cause cap-raise while pressure persists.
        let mut s2 = dummy_snap(dials.epoch(), 0.40, 100_000_000, 100_000_000, 5_000);
        s2.host_memory = s1.host_memory;
        assert!(ctrl.tick(&s2, t0 + Duration::from_secs(20)).is_none());
        assert_eq!(dials.in_flight_mem_budget_mib.load(Ordering::Relaxed), 16);

        // Host recovers to Normal with plenty of free memory: stays throttled through hysteresis,
        // then smoothly restores toward the original baseline (128 / 384 / 48 / 32).
        let mut t = t0 + Duration::from_secs(25);
        for step in 1..=30 {
            t += Duration::from_secs(5);
            let mut sn = dummy_snap(
                dials.epoch(),
                0.50,
                100_000_000 + (step as u64) * 50_000_000,
                100_000_000 + (step as u64) * 50_000_000,
                0,
            );
            sn.host_memory = HostMemorySnapshot {
                process_rss_bytes: Some(64 * 1024 * 1024),
                process_swap_bytes: Some(0),
                host_mem_total_bytes: Some(16 * 1024 * 1024 * 1024),
                host_mem_available_bytes: Some(10 * 1024 * 1024 * 1024),
                host_swap_used_bytes: Some(0),
                ..HostMemorySnapshot::default()
            };
            ctrl.tick(&sn, t);
        }
        assert_eq!(ctrl.current_pressure_level(), MemoryPressureLevel::Normal);
        assert_eq!(dials.in_flight_mem_budget_mib.load(Ordering::Relaxed), 128);
        assert_eq!(dials.max_in_flight_pieces_cap.load(Ordering::Relaxed), 384);
        assert_eq!(dials.write_queue_max_mib.load(Ordering::Relaxed), 48);
        assert_eq!(
            dials
                .disk_backpressure_threshold_mib
                .load(Ordering::Relaxed),
            32
        );
    }

    #[test]
    fn bandit_trial_on_in_flight_cap_cancelled_neutrally_on_critical_pressure_and_never_restores_pre_pressure_cap(
    ) {
        use crate::bandit::{ActiveTrial, WorkloadContext};

        let dials = Arc::new(BtTuningDials::default());
        let ctrl = BtTuningController::new(Arc::clone(&dials));
        let t0 = Instant::now();

        // Warm up prev_counters.
        let s0 = dummy_snap(dials.epoch(), 0.25, 0, 0, 0);
        ctrl.tick(&s0, t0);

        // Start an active bandit trial specifically perturbing `max_in_flight_pieces_cap` 384 -> 416.
        let mut trial_patch = BTreeMap::new();
        trial_patch.insert("max_in_flight_pieces_cap".to_string(), 416);
        dials.apply_patch(&trial_patch).unwrap();
        {
            let mut g = ctrl.state.lock().unwrap();
            g.bandit.total_trials = 1;
            g.bandit.set_active_trial_for_test(ActiveTrial {
                context: WorkloadContext::LargeFast,
                arm_key: "max_in_flight_pieces_cap+".to_string(),
                dial_key: "max_in_flight_pieces_cap".to_string(),
                prev_val: 384,
                trial_val: 416,
                baseline_reward: 20.0,
                baseline_std: 0.0,
                started_at: t0,
                reward_sum: 0.0,
                reward_sq_sum: 0.0,
                reward_samples: 0,
            });
        }
        assert_eq!(
            ctrl.state
                .lock()
                .unwrap()
                .bandit
                .active_trial()
                .map(|tr| tr.dial_key.as_str()),
            Some("max_in_flight_pieces_cap")
        );
        let rollbacks_before = ctrl.state.lock().unwrap().bandit.rolled_back_trials;

        // Now fire MemoryPressureLevel::Critical!
        let mut t = t0 + Duration::from_secs(5);
        let mut ver = 50_000_000u64;
        let mut s_crit = dummy_snap(dials.epoch(), 0.45, ver, ver, 0);
        s_crit.host_memory = HostMemorySnapshot {
            process_rss_bytes: Some(150 * 1024 * 1024),
            process_swap_bytes: Some(64 * 1024 * 1024), // >= 32 MiB -> Critical
            host_mem_total_bytes: Some(4 * 1024 * 1024 * 1024),
            host_mem_available_bytes: Some(200 * 1024 * 1024),
            host_swap_used_bytes: Some(512 * 1024 * 1024),
            ..HostMemorySnapshot::default()
        };
        let dec = ctrl
            .tick(&s_crit, t)
            .expect("Critical pressure must fire immediately");
        assert_eq!(dec.source, "host_memory_pressure");
        assert_eq!(dials.max_in_flight_pieces_cap.load(Ordering::Relaxed), 48);
        {
            let g = ctrl.state.lock().unwrap();
            assert!(
                g.bandit.active_trial().is_none(),
                "active bandit trial must be neutrally cancelled when Critical pressure fires"
            );
            assert_eq!(
                g.bandit.rolled_back_trials, rollbacks_before,
                "neutral cancellation must NOT increment rolled_back_trials or penalize arm"
            );
            assert!(
                g.bandit
                    .contexts
                    .get(&WorkloadContext::LargeFast)
                    .and_then(|p| p.arms.get("max_in_flight_pieces_cap+"))
                    .is_none(),
                "neutral cancellation must NOT write a negative Q penalty"
            );
        }

        // Next ticks under initial Normal recovery hysteresis MUST keep cap at 48
        // (bandit must NEVER roll back to pre-pressure 384/416!).
        for _ in 0..4 {
            t += Duration::from_secs(5);
            ver += 20_000_000; // sharp goodput drop that WOULD have triggered a bandit rollback
            let mut s_norm = dummy_snap(dials.epoch(), 0.50, ver, ver, 0);
            s_norm.host_memory = HostMemorySnapshot {
                process_rss_bytes: Some(80 * 1024 * 1024),
                process_swap_bytes: Some(0),
                host_mem_total_bytes: Some(4 * 1024 * 1024 * 1024),
                host_mem_available_bytes: Some(2 * 1024 * 1024 * 1024),
                host_swap_used_bytes: Some(0),
                ..HostMemorySnapshot::default()
            };
            let _ = ctrl.tick(&s_norm, t);
            assert_eq!(
                dials.max_in_flight_pieces_cap.load(Ordering::Relaxed),
                48,
                "bandit must NEVER restore pre-pressure cap during pressure or recovery hysteresis"
            );
        }

        // After full calm recovery, cap restores smoothly to the proven pre-trial value (384),
        // NEVER to the unproven 416 trial value.
        for _ in 0..30 {
            t += Duration::from_secs(5);
            ver += 100_000_000;
            let mut s_norm = dummy_snap(dials.epoch(), 0.60, ver, ver, 0);
            s_norm.host_memory = HostMemorySnapshot {
                process_rss_bytes: Some(80 * 1024 * 1024),
                process_swap_bytes: Some(0),
                host_mem_total_bytes: Some(4 * 1024 * 1024 * 1024),
                host_mem_available_bytes: Some(2 * 1024 * 1024 * 1024),
                host_swap_used_bytes: Some(0),
                ..HostMemorySnapshot::default()
            };
            let _ = ctrl.tick(&s_norm, t);
            if ctrl.state.lock().unwrap().pressure_baseline.is_none() {
                break;
            }
        }
        assert_eq!(dials.max_in_flight_pieces_cap.load(Ordering::Relaxed), 384);
    }

    #[test]
    fn rate_normalized_thresholds_prevent_misfire_on_stalled_windows() {
        let dials = Arc::new(BtTuningDials::default());
        let ctrl = BtTuningController::new(Arc::clone(&dials));
        let t0 = Instant::now();
        let s0 = dummy_snap(dials.epoch(), 0.40, 0, 0, 0);
        ctrl.tick(&s0, t0);

        // Over a stalled 60s window, 300_000 us write wait is only 5_000 us/s (< 20_000 us/s),
        // and 150 pipeline stalls is only 2.5/s (< 10/s) — must NOT trigger deterministic backoff!
        let mut s1 = dummy_snap(dials.epoch(), 0.50, 600_000_000, 600_000_000, 0);
        s1.counters.write_budget_wait_us_total = 300_000;
        s1.counters.pipeline_empty_stalls = 150;
        let dec = ctrl.tick(&s1, t0 + Duration::from_secs(60));
        assert!(
            dec.as_ref().is_none_or(|d| d.source != "deterministic"),
            "stalled 60s window with low rates must not misfire deterministic guard: {dec:?}"
        );
        assert_eq!(dials.max_in_flight_pieces_cap.load(Ordering::Relaxed), 384);
        assert_eq!(dials.refill_watermark_std_pct.load(Ordering::Relaxed), 75);
    }

    #[test]
    fn constrained_256m_container_budget_backs_off_at_rss_hard_ceiling_not_320mib() {
        let dials = Arc::new(BtTuningDials::default());
        let budget = ContainerMemoryBudget::from_cgroup_limit(Some(256 * 1024 * 1024));
        assert!(budget.constrained_256m);
        assert_eq!(
            crate::config::BtMemoryLimits::from_budget(&budget).rss_hard_ceiling_mib,
            200
        );

        let ctrl = BtTuningController::with_budget(Arc::clone(&dials), &budget);
        assert_eq!(ctrl.rss_hard_ceiling_bytes(), 200 * 1024 * 1024);

        let t0 = Instant::now();
        let s0 = dummy_snap(dials.epoch(), 0.30, 0, 0, 0);
        ctrl.tick(&s0, t0);

        // RSS = 210 MiB (> 200 MiB container ceiling, but << old hardcoded 320 MiB floor!).
        let mut s1 = dummy_snap(dials.epoch(), 0.40, 100_000_000, 100_000_000, 0);
        s1.process_rss_bytes = Some(210 * 1024 * 1024);
        let dec = ctrl
            .tick(&s1, t0 + Duration::from_secs(5))
            .expect("256 MiB container must back off at 200 MiB rss_hard_ceiling_bytes");
        assert_eq!(dec.source, "deterministic");
        assert_eq!(dec.patch.get("max_in_flight_pieces_cap"), Some(&352));
        assert_eq!(dials.max_in_flight_pieces_cap.load(Ordering::Relaxed), 352);
    }

    #[test]
    fn expanded_diagnose_telemetry_catches_tracker_vpn_portmap_utp_choke_and_disk_latency() {
        use crate::telemetry::{
            BtDiskIoTelemetry, BtNetGuardTelemetry, BtPortMapTelemetry, BtUtpTelemetry,
        };

        let dials = Arc::new(BtTuningDials::default());
        let ctrl = BtTuningController::new(Arc::clone(&dials));

        let mut snap = dummy_snap(dials.epoch(), 0.30, 0, 0, 0);
        snap.torrents[0].download_rate_bps = 0;
        snap.torrents[0].connected_peers = 8;
        snap.torrents[0].consecutive_failures = 5;
        snap.counters.announces_total = 5;
        snap.counters.announces_ok = 0;
        snap.counters.announces_failed = 5;
        snap.counters.announces_dormant = 1;
        snap.counters.evictions_choked_idle = 6;
        snap.counters.vpn_kill_switch_blocks = 4;
        snap.counters.utp_retransmits = 75;

        let extras = BtEngineTelemetryExtras {
            network_guard: Some(BtNetGuardTelemetry {
                bind_interface: Some("wg0".to_string()),
                interface_index: None,
                interface_up: false,
                kill_switch_tripped: true,
                kill_switch_blocks: 4,
                ..BtNetGuardTelemetry::default()
            }),
            port_mapping: Some(BtPortMapTelemetry {
                protocol: "none".to_string(),
                active: false,
                last_error: Some("NAT-PMP timeout".to_string()),
                ..BtPortMapTelemetry::default()
            }),
            utp_stats: Some(BtUtpTelemetry {
                active_connections: 6,
                mean_queue_delay_ms: 112.0,
                retransmits_total: 75,
                buffer_used_bytes: 7_500_000,
                buffer_cap_bytes: 8 * 1024 * 1024,
                buffer_utilization_pct: 89.4,
                ..BtUtpTelemetry::default()
            }),
            disk_io_stats: Some(BtDiskIoTelemetry {
                read_latency_ema_ms: 35.0,
                read_latency_p95_ms: 140.0,
                write_latency_ema_ms: 65.0,
                write_latency_p95_ms: 250.0,
                fsync_latency_ema_ms: 120.0,
                fsync_latency_p95_ms: 410.0,
                hash_queue_depth: 40,
                write_queue_pending_bytes: 32 * 1024 * 1024,
            }),
        };

        let diag = ctrl.diagnose_telemetry_with_extras(&snap, Some(&extras));
        let ids: Vec<&str> = diag["bottlenecks"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|b| b["id"].as_str())
            .collect();

        for expected in [
            "tracker_outage_or_rejection",
            "choke_starvation",
            "utp_congestion",
            "vpn_kill_switch_blocked",
            "portmap_firewalled",
            "disk_io_latency",
        ] {
            assert!(
                ids.contains(&expected),
                "expected diagnose_telemetry_with_extras to detect '{expected}', got {ids:?}"
            );
        }
    }
}
