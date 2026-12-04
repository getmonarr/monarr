use crate::dials::{is_rl_tunable, BtTuningDials, DIAL_SPECS};
use crate::telemetry::BtEngineTelemetry;
use monarr_core::{MonarrError, Result, TransferState};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::time::{Duration, Instant};

const BANDIT_TRIAL_MIN_SECS: u64 = 15;
const BANDIT_TRIAL_MIN_SAMPLES: u32 = 3;
const BANDIT_COOLDOWN_SECS: u64 = 20;
const BANDIT_UCB_EXPLORATION_C: f64 = 1.4;

/// Coarse workload context under which the bandit learns an independent policy and Q-table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkloadContext {
    LargeFast,
    SmallSwarm,
    SlowRare,
    Seeding,
}

impl WorkloadContext {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LargeFast => "large_fast",
            Self::SmallSwarm => "small_swarm",
            Self::SlowRare => "slow_rare",
            Self::Seeding => "seeding",
        }
    }

    pub fn eligible_dials(self) -> &'static [&'static str] {
        match self {
            Self::LargeFast => &[
                // Pipeline & BDP (11)
                "min_pipeline_depth",
                "default_peer_reqq",
                "max_pipeline_depth",
                "bdp_rtt_multiplier",
                "bdp_window_min_ms",
                "bdp_window_max_ms",
                "refill_watermark_fast_pct",
                "refill_watermark_std_pct",
                "msg_burst_drain_limit",
                "pump_tick_ms",
                "rate_meter_mid_window_ms",
                // Picker, Quotas, EFT, & Endgame (19)
                "max_in_flight_pieces_cap",
                "in_flight_mem_budget_mib",
                "owner_quota_fast_8m",
                "owner_quota_med_3m",
                "owner_quota_std_1m",
                "owner_quota_slow",
                "ttfb_rescue_age_ms",
                "ttfb_rescue_max_blocks",
                "endgame_piece_threshold",
                "endgame_age_gate_ms",
                "endgame_tail_age_gate_ms",
                "endgame_max_fanout",
                "endgame_budget_tail",
                "endgame_in_flight_expiry_ms",
                "endgame_wide_age_gate_ms",
                "eft_convergence_margin_ms",
                "eft_preempt_min_age_ms",
                "eft_preempt_speed_ratio",
                "eft_min_swarm_rate_kib",
                // Hygiene (6)
                "dead_uninterested_evict_ms",
                "dead_choked_idle_evict_ms",
                "dead_unchoked_snub_evict_ms",
                "dead_sweep_cooldown_ms",
                "dead_sweep_batch_cap",
                "peer_turnover_pct",
                // Discovery timeouts (6)
                "cold_start_connect_timeout_ms",
                "steady_connect_timeout_ms",
                "cold_start_handshake_timeout_ms",
                "steady_handshake_timeout_ms",
                "dht_interleave_front_k",
                "start_swarm_init_wait_ms",
                // Storage (3)
                "write_queue_max_mib",
                "write_workers_target",
                "disk_backpressure_threshold_mib",
            ],
            Self::SmallSwarm => &[
                // EFT & Endgame & TTFB (13)
                "eft_convergence_margin_ms",
                "eft_preempt_min_age_ms",
                "eft_preempt_speed_ratio",
                "eft_min_swarm_rate_kib",
                "endgame_piece_threshold",
                "endgame_age_gate_ms",
                "endgame_tail_age_gate_ms",
                "endgame_max_fanout",
                "endgame_budget_tail",
                "endgame_in_flight_expiry_ms",
                "endgame_wide_age_gate_ms",
                "ttfb_rescue_age_ms",
                "ttfb_rescue_max_blocks",
                // Pipeline & Quotas (15)
                "min_pipeline_depth",
                "default_peer_reqq",
                "max_pipeline_depth",
                "bdp_rtt_multiplier",
                "bdp_window_min_ms",
                "bdp_window_max_ms",
                "refill_watermark_fast_pct",
                "refill_watermark_std_pct",
                "msg_burst_drain_limit",
                "pump_tick_ms",
                "rate_meter_mid_window_ms",
                "owner_quota_fast_8m",
                "owner_quota_med_3m",
                "owner_quota_std_1m",
                "owner_quota_slow",
                // Discovery timeouts & Hygiene & Storage (15)
                "cold_start_connect_timeout_ms",
                "steady_connect_timeout_ms",
                "cold_start_handshake_timeout_ms",
                "steady_handshake_timeout_ms",
                "dht_interleave_front_k",
                "start_swarm_init_wait_ms",
                "dead_uninterested_evict_ms",
                "dead_choked_idle_evict_ms",
                "dead_unchoked_snub_evict_ms",
                "dead_sweep_cooldown_ms",
                "dead_sweep_batch_cap",
                "peer_turnover_pct",
                "write_queue_max_mib",
                "write_workers_target",
                "disk_backpressure_threshold_mib",
            ],
            Self::SlowRare => &[
                // Discovery & Hygiene (12)
                "cold_start_connect_timeout_ms",
                "steady_connect_timeout_ms",
                "cold_start_handshake_timeout_ms",
                "steady_handshake_timeout_ms",
                "dht_interleave_front_k",
                "start_swarm_init_wait_ms",
                "dead_uninterested_evict_ms",
                "dead_choked_idle_evict_ms",
                "dead_unchoked_snub_evict_ms",
                "dead_sweep_cooldown_ms",
                "dead_sweep_batch_cap",
                "peer_turnover_pct",
                // Pipeline (7)
                "min_pipeline_depth",
                "bdp_rtt_multiplier",
                "bdp_window_min_ms",
                "bdp_window_max_ms",
                "refill_watermark_std_pct",
                "msg_burst_drain_limit",
                "pump_tick_ms",
                // Picker / EFT / Endgame / Quotas / Storage (14)
                "eft_convergence_margin_ms",
                "eft_preempt_min_age_ms",
                "eft_preempt_speed_ratio",
                "eft_min_swarm_rate_kib",
                "endgame_age_gate_ms",
                "endgame_tail_age_gate_ms",
                "endgame_in_flight_expiry_ms",
                "endgame_wide_age_gate_ms",
                "owner_quota_std_1m",
                "owner_quota_slow",
                "ttfb_rescue_age_ms",
                "write_queue_max_mib",
                "write_workers_target",
                "disk_backpressure_threshold_mib",
            ],
            Self::Seeding => &[
                // Seedbox Upload Slots & Choking (3)
                "max_unchoked_peers",
                "max_pending_uploads_per_peer",
                "choke_rotation_secs",
                // Hygiene (6)
                "dead_uninterested_evict_ms",
                "dead_choked_idle_evict_ms",
                "dead_unchoked_snub_evict_ms",
                "dead_sweep_cooldown_ms",
                "dead_sweep_batch_cap",
                "peer_turnover_pct",
                // Storage & Low-Latency Upload Pump (6)
                "write_queue_max_mib",
                "write_workers_target",
                "disk_backpressure_threshold_mib",
                "msg_burst_drain_limit",
                "pump_tick_ms",
                "rate_meter_mid_window_ms",
            ],
        }
    }
}

/// Map live engine telemetry and goodput into the active RL workload context.
pub fn classify_context(snap: &BtEngineTelemetry, goodput_bps: u64) -> Option<WorkloadContext> {
    let mut downloading = 0usize;
    let mut seeding = 0usize;
    let mut dl_bytes_sum = 0u64;
    for t in &snap.torrents {
        match t.state {
            TransferState::Downloading => {
                downloading += 1;
                dl_bytes_sum = dl_bytes_sum.saturating_add(t.total_bytes);
            }
            TransferState::Seeding => seeding += 1,
            _ => {}
        }
    }
    if downloading > 0 {
        let avg_bytes = dl_bytes_sum / downloading as u64;
        if (goodput_bps < 5 * 1024 * 1024 && avg_bytes >= 64 * 1024 * 1024)
            || (goodput_bps < 2 * 1024 * 1024 && downloading <= 4)
        {
            Some(WorkloadContext::SlowRare)
        } else if avg_bytes >= 256 * 1024 * 1024 {
            Some(WorkloadContext::LargeFast)
        } else {
            Some(WorkloadContext::SmallSwarm)
        }
    } else if seeding > 0 {
        Some(WorkloadContext::Seeding)
    } else {
        None
    }
}

/// Perturbation step size for each RL-tunable dial.
pub fn dial_step(key: &str) -> u64 {
    match key {
        "cold_start_connect_timeout_ms"
        | "cold_start_handshake_timeout_ms"
        | "bdp_window_min_ms"
        | "bdp_window_max_ms"
        | "eft_preempt_min_age_ms"
        | "endgame_wide_age_gate_ms" => 200,
        "steady_connect_timeout_ms" | "steady_handshake_timeout_ms" | "dead_sweep_cooldown_ms" => {
            250
        }
        "dead_uninterested_evict_ms"
        | "dead_choked_idle_evict_ms"
        | "dead_unchoked_snub_evict_ms" => 1000,
        "endgame_in_flight_expiry_ms" | "eft_convergence_margin_ms" => 500,
        "endgame_age_gate_ms" | "endgame_tail_age_gate_ms" => 150,
        "eft_min_swarm_rate_kib" => 128,
        "max_in_flight_pieces_cap" => 32,
        "in_flight_mem_budget_mib" | "max_pending_uploads_per_peer" => 16,
        "write_queue_max_mib" | "disk_backpressure_threshold_mib" | "min_pipeline_depth" => 8,
        "default_peer_reqq" => 32,
        "max_pipeline_depth" => 64,
        "owner_quota_fast_8m" | "owner_quota_med_3m" | "msg_burst_drain_limit" => 4,
        "owner_quota_std_1m"
        | "refill_watermark_fast_pct"
        | "refill_watermark_std_pct"
        | "ttfb_rescue_max_blocks"
        | "endgame_piece_threshold"
        | "max_unchoked_peers"
        | "choke_rotation_secs" => 2,
        "start_swarm_init_wait_ms"
        | "pump_tick_ms"
        | "rate_meter_mid_window_ms"
        | "ttfb_rescue_age_ms" => 50,
        _ => 1,
    }
}

/// Statistics tracked per `(dial, direction)` arm inside a workload context.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BanditArmStats {
    pub pulls: u64,
    pub q_mean: f64,
    pub last_reward: f64,
}

/// Per-context Q-table, reward EMA, and best observed safe dial configuration.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ContextPolicy {
    pub total_pulls: u64,
    pub reward_ema: Option<f64>,
    pub best_reward: Option<f64>,
    #[serde(default)]
    pub best_dials: BTreeMap<String, u64>,
    #[serde(default)]
    pub arms: BTreeMap<String, BanditArmStats>,
}

/// In-flight single-dial experiment being evaluated against a recent baseline reward.
#[derive(Debug, Clone)]
pub struct ActiveTrial {
    pub context: WorkloadContext,
    pub arm_key: String,
    pub dial_key: String,
    pub prev_val: u64,
    pub trial_val: u64,
    pub baseline_reward: f64,
    pub started_at: Instant,
    pub reward_sum: f64,
    pub reward_samples: u32,
}

/// Outcome emitted by `ContextualDialBandit::step` whenever live dials change or a trial settles.
#[derive(Debug, Clone)]
pub struct BanditAction {
    pub source: &'static str,
    pub reason: String,
    pub patch: BTreeMap<String, u64>,
}

/// Persistent discounted UCB1 contextual bandit over the 48 non-leashed BT engine dials.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ContextualDialBandit {
    pub total_trials: u64,
    pub kept_trials: u64,
    pub rolled_back_trials: u64,
    pub contexts: BTreeMap<WorkloadContext, ContextPolicy>,
    #[serde(skip)]
    active_context: Option<WorkloadContext>,
    #[serde(skip)]
    active_trial: Option<ActiveTrial>,
    #[serde(skip)]
    last_trial_ended_at: Option<Instant>,
}

impl ContextualDialBandit {
    /// Score one telemetry window as throughput minus waste, stalls, and excess RAM penalties.
    #[allow(clippy::too_many_arguments)]
    pub fn compute_reward(
        ctx: WorkloadContext,
        goodput_bps: u64,
        upload_goodput_bps: u64,
        wire_overhead_pct: f64,
        stalls_delta: u64,
        rss_bytes: Option<u64>,
        corrupt_delta: u64,
        proto_err_delta: u64,
    ) -> f64 {
        if corrupt_delta >= 3 || proto_err_delta > 0 {
            return -50.0;
        }
        let rss_excess_mib = ((rss_bytes.unwrap_or(0) as f64) / (1024.0 * 1024.0) - 220.0).max(0.0);
        if ctx == WorkloadContext::Seeding {
            let ul_mibs = (upload_goodput_bps as f64) / (1024.0 * 1024.0);
            return ul_mibs - 0.05 * rss_excess_mib;
        }
        let dl_mibs = (goodput_bps as f64) / (1024.0 * 1024.0);
        let waste_factor = (1.0 - 0.15 * wire_overhead_pct).clamp(0.1, 1.0);
        let stall_pen = 0.02 * (stalls_delta.min(200) as f64);
        dl_mibs * waste_factor - stall_pen - 0.05 * rss_excess_mib
    }

    pub fn parse_context(name: &str) -> Option<WorkloadContext> {
        match name.trim().to_ascii_lowercase().as_str() {
            "large_fast" | "largefast" => Some(WorkloadContext::LargeFast),
            "small_swarm" | "smallswarm" => Some(WorkloadContext::SmallSwarm),
            "slow_rare" | "slowrare" => Some(WorkloadContext::SlowRare),
            "seeding" => Some(WorkloadContext::Seeding),
            _ => None,
        }
    }

    pub fn reset_context(&mut self, ctx: WorkloadContext) {
        self.contexts.remove(&ctx);
        if self.active_trial.as_ref().is_some_and(|t| t.context == ctx) {
            self.active_trial = None;
            self.last_trial_ended_at = None;
        }
    }

    pub fn reset_all(&mut self) {
        self.contexts.clear();
        self.active_trial = None;
        self.last_trial_ended_at = None;
        self.total_trials = 0;
        self.kept_trials = 0;
        self.rolled_back_trials = 0;
    }

    pub fn active_context(&self) -> Option<WorkloadContext> {
        self.active_context
    }

    /// Return the current reward EMA for `ctx` (or the active context).
    pub fn current_reward_ema(&self) -> Option<f64> {
        self.active_context
            .and_then(|c| self.contexts.get(&c))
            .and_then(|p| p.reward_ema)
    }

    /// Advance the bandit one window: evaluate any active trial, or launch the highest-UCB safe arm.
    pub fn step(
        &mut self,
        dials: &BtTuningDials,
        ctx: WorkloadContext,
        reward: f64,
        tripwire: bool,
        now: Instant,
    ) -> Option<BanditAction> {
        let switched_context = self.active_context.is_some_and(|prev| prev != ctx);
        self.active_context = Some(ctx);

        // 1. Evaluate or cancel any active trial first.
        if let Some(mut trial) = self.active_trial.take() {
            if tripwire {
                let mut patch = BTreeMap::new();
                patch.insert(trial.dial_key.clone(), trial.prev_val);
                let _ = dials.apply_patch(&patch);
                self.record_arm_outcome(trial.context, &trial.arm_key, -50.0);
                self.rolled_back_trials += 1;
                self.last_trial_ended_at = Some(now);
                return Some(BanditAction {
                    source: "rl_rollback",
                    reason: format!(
                        "rl tripwire ({}) reverted {} {} -> {}",
                        trial.context.as_str(),
                        trial.dial_key,
                        trial.trial_val,
                        trial.prev_val
                    ),
                    patch,
                });
            }

            if ctx != trial.context {
                let mut patch = BTreeMap::new();
                patch.insert(trial.dial_key.clone(), trial.prev_val);
                let _ = dials.apply_patch(&patch);
                self.last_trial_ended_at = Some(now);
                return Some(BanditAction {
                    source: "rl_context_switch",
                    reason: format!(
                        "context switched {} -> {}, neutrally restored {}",
                        trial.context.as_str(),
                        ctx.as_str(),
                        trial.dial_key
                    ),
                    patch,
                });
            }

            trial.reward_sum += reward;
            trial.reward_samples = trial.reward_samples.saturating_add(1);
            let elapsed = now.saturating_duration_since(trial.started_at);
            if elapsed < Duration::from_secs(BANDIT_TRIAL_MIN_SECS)
                || trial.reward_samples < BANDIT_TRIAL_MIN_SAMPLES
            {
                self.update_reward_ema(ctx, reward);
                self.active_trial = Some(trial);
                return None;
            }

            let trial_reward = trial.reward_sum / f64::from(trial.reward_samples);
            let delta = trial_reward - trial.baseline_reward;
            self.record_arm_outcome(ctx, &trial.arm_key, delta);
            self.update_reward_ema(ctx, trial_reward);
            self.last_trial_ended_at = Some(now);

            let regressed = if trial.baseline_reward > 0.0 {
                trial_reward < trial.baseline_reward * 0.95
            } else {
                trial_reward < trial.baseline_reward - 0.10
            };

            if !regressed {
                self.kept_trials += 1;
                let snap = dials.snapshot();
                let pol = self.contexts.entry(ctx).or_default();
                if pol.best_reward.is_none_or(|b| trial_reward >= b) {
                    pol.best_reward = Some(trial_reward);
                    pol.best_dials = snap.into_iter().filter(|(k, _)| is_rl_tunable(k)).collect();
                }
                return Some(BanditAction {
                    source: "rl_keep",
                    reason: format!(
                        "rl keep [{}] {}={} (reward {:.2} vs base {:.2})",
                        ctx.as_str(),
                        trial.dial_key,
                        trial.trial_val,
                        trial_reward,
                        trial.baseline_reward
                    ),
                    patch: BTreeMap::new(),
                });
            }

            let mut patch = BTreeMap::new();
            patch.insert(trial.dial_key.clone(), trial.prev_val);
            let _ = dials.apply_patch(&patch);
            self.rolled_back_trials += 1;
            return Some(BanditAction {
                source: "rl_rollback",
                reason: format!(
                    "rl rollback [{}] {} {}->{} (reward {:.2} < base {:.2})",
                    ctx.as_str(),
                    trial.dial_key,
                    trial.trial_val,
                    trial.prev_val,
                    trial_reward,
                    trial.baseline_reward
                ),
                patch,
            });
        }

        let had_baseline = self.contexts.get(&ctx).and_then(|p| p.reward_ema).is_some();
        self.update_reward_ema(ctx, reward);

        if !had_baseline {
            return None;
        }

        // 2. If switching context cleanly onto one that already learned better dials, apply its best_dials.
        if switched_context {
            if let Some(best) = self
                .contexts
                .get(&ctx)
                .map(|p| &p.best_dials)
                .filter(|m| !m.is_empty())
            {
                let cur = dials.snapshot();
                let mut diff = BTreeMap::new();
                for (k, &v) in best {
                    if is_rl_tunable(k) && cur.get(k) != Some(&v) {
                        diff.insert(k.clone(), v);
                    }
                }
                if !diff.is_empty() && dials.apply_patch(&diff).is_ok() {
                    self.last_trial_ended_at = Some(now);
                    return Some(BanditAction {
                        source: "rl_context_apply",
                        reason: format!(
                            "applied learned [{}] policy ({} dials)",
                            ctx.as_str(),
                            diff.len()
                        ),
                        patch: diff,
                    });
                }
            }
        }

        // 3. Enforce cooldown before launching the next exploration trial.
        if self.last_trial_ended_at.is_some_and(|prev| {
            now.saturating_duration_since(prev) < Duration::from_secs(BANDIT_COOLDOWN_SECS)
        }) {
            return None;
        }
        if tripwire {
            return None;
        }

        let current = dials.snapshot();
        let baseline_reward = self
            .contexts
            .get(&ctx)
            .and_then(|p| p.reward_ema)
            .unwrap_or(reward);
        let candidate = self.select_best_ucb_arm(ctx, &current)?;
        let (dial_key, arm_key, prev_val, next_val) = candidate;

        let mut patch = BTreeMap::new();
        patch.insert(dial_key.clone(), next_val);
        if dials.apply_patch(&patch).is_err() {
            return None;
        }

        self.total_trials += 1;
        self.active_trial = Some(ActiveTrial {
            context: ctx,
            arm_key: arm_key.clone(),
            dial_key: dial_key.clone(),
            prev_val,
            trial_val: next_val,
            baseline_reward,
            started_at: now,
            reward_sum: 0.0,
            reward_samples: 0,
        });
        Some(BanditAction {
            source: "rl_explore",
            reason: format!(
                "rl explore [{}] {}: {} -> {} (arm {}, base_r={:.2})",
                ctx.as_str(),
                dial_key,
                prev_val,
                next_val,
                arm_key,
                baseline_reward
            ),
            patch,
        })
    }

    fn update_reward_ema(&mut self, ctx: WorkloadContext, reward: f64) {
        let pol = self.contexts.entry(ctx).or_default();
        pol.reward_ema = Some(match pol.reward_ema {
            Some(prev) => prev * 0.8 + reward * 0.2,
            None => reward,
        });
    }

    fn record_arm_outcome(&mut self, ctx: WorkloadContext, arm_key: &str, delta: f64) {
        let pol = self.contexts.entry(ctx).or_default();
        pol.total_pulls = pol.total_pulls.saturating_add(1);
        let arm = pol.arms.entry(arm_key.to_string()).or_default();
        arm.pulls = arm.pulls.saturating_add(1);
        let alpha = if arm.pulls <= 4 {
            1.0 / (arm.pulls as f64)
        } else {
            0.25
        };
        arm.q_mean += alpha * (delta - arm.q_mean);
        arm.last_reward = delta;
    }

    fn select_best_ucb_arm(
        &self,
        ctx: WorkloadContext,
        current: &BTreeMap<String, u64>,
    ) -> Option<(String, String, u64, u64)> {
        let pol = self.contexts.get(&ctx);
        let total_pulls = pol.map(|p| p.total_pulls).unwrap_or(0) as f64;
        let log_n = (total_pulls + 1.0).ln().max(0.0);

        let mut best_score = f64::NEG_INFINITY;
        let mut best: Option<(String, String, u64, u64)> = None;

        for &dial_key in ctx.eligible_dials() {
            if !is_rl_tunable(dial_key) {
                continue;
            }
            let Some(spec) = DIAL_SPECS.iter().find(|s| s.key == dial_key) else {
                continue;
            };
            let Some(&cur_val) = current.get(dial_key) else {
                continue;
            };
            let step = dial_step(dial_key);
            for (dir_tag, next_val) in [
                ("+", cur_val.saturating_add(step).min(spec.hard_max)),
                ("-", cur_val.saturating_sub(step).max(spec.hard_min)),
            ] {
                if next_val == cur_val || !Self::passes_coupled_bounds(dial_key, next_val, current)
                {
                    continue;
                }
                let arm_key = format!("{dial_key}{dir_tag}");
                let (pulls, q_mean) = pol
                    .and_then(|p| p.arms.get(&arm_key))
                    .map(|a| (a.pulls as f64, a.q_mean))
                    .unwrap_or((0.0, 0.0));
                let score = q_mean + BANDIT_UCB_EXPLORATION_C * (log_n / (pulls + 1.0)).sqrt();
                if score > best_score {
                    best_score = score;
                    best = Some((dial_key.to_string(), arm_key, cur_val, next_val));
                }
            }
        }
        best
    }

    fn passes_coupled_bounds(dial_key: &str, val: u64, current: &BTreeMap<String, u64>) -> bool {
        match dial_key {
            "min_pipeline_depth" => current.get("max_pipeline_depth").is_none_or(|&m| val <= m),
            "max_pipeline_depth" => current.get("min_pipeline_depth").is_none_or(|&m| val >= m),
            "bdp_window_min_ms" => current.get("bdp_window_max_ms").is_none_or(|&m| val <= m),
            "bdp_window_max_ms" => current.get("bdp_window_min_ms").is_none_or(|&m| val >= m),
            _ => true,
        }
    }

    /// Persist bandit Q-tables and learned context policies atomically to `resume_dir/rl_bandit_state.json` (0600).
    pub fn save(&self, resume_dir: &Path) -> Result<()> {
        std::fs::create_dir_all(resume_dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(resume_dir, std::fs::Permissions::from_mode(0o700));
        }
        let raw = serde_json::to_vec_pretty(self)
            .map_err(|e| MonarrError::Internal(format!("serialize rl_bandit_state: {e}")))?;
        let tmp = resume_dir.join("rl_bandit_state.json.tmp");
        let dst = resume_dir.join("rl_bandit_state.json");
        std::fs::write(&tmp, &raw)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
        }
        std::fs::rename(&tmp, &dst)?;
        Ok(())
    }

    /// Restore bandit Q-tables and context policies from `resume_dir/rl_bandit_state.json`.
    pub fn load(&mut self, resume_dir: &Path) -> Result<bool> {
        let path = resume_dir.join("rl_bandit_state.json");
        if !path.exists() {
            return Ok(false);
        }
        let Ok(raw) = std::fs::read(&path) else {
            return Ok(false);
        };
        let Ok(mut loaded) = serde_json::from_slice::<Self>(&raw) else {
            return Ok(false);
        };
        for pol in loaded.contexts.values_mut() {
            pol.best_dials.retain(|k, _| is_rl_tunable(k));
        }
        *self = loaded;
        Ok(true)
    }

    pub fn status_json(&self) -> Value {
        let mut ctx_json = BTreeMap::new();
        for (ctx, pol) in &self.contexts {
            let mut arms_vec: Vec<(&String, &BanditArmStats)> = pol.arms.iter().collect();
            arms_vec.sort_by(|a, b| {
                b.1.q_mean
                    .partial_cmp(&a.1.q_mean)
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
            let top_arms: Vec<Value> = arms_vec
                .into_iter()
                .take(8)
                .map(|(k, a)| {
                    json!({
                        "arm": k,
                        "pulls": a.pulls,
                        "q_mean": (a.q_mean * 1000.0).round() / 1000.0,
                        "last_reward": (a.last_reward * 1000.0).round() / 1000.0,
                    })
                })
                .collect();
            ctx_json.insert(
                ctx.as_str(),
                json!({
                    "total_pulls": pol.total_pulls,
                    "reward_ema": pol.reward_ema.map(|v| (v * 1000.0).round() / 1000.0),
                    "best_reward": pol.best_reward.map(|v| (v * 1000.0).round() / 1000.0),
                    "best_dials_count": pol.best_dials.len(),
                    "arms_tried": pol.arms.len(),
                    "top_arms": top_arms,
                }),
            );
        }
        let active_trial = self.active_trial.as_ref().map(|t| {
            json!({
                "context": t.context.as_str(),
                "arm": t.arm_key,
                "dial": t.dial_key,
                "prev_val": t.prev_val,
                "trial_val": t.trial_val,
                "baseline_reward": (t.baseline_reward * 1000.0).round() / 1000.0,
                "samples": t.reward_samples,
            })
        });
        json!({
            "active_context": self.active_context.map(|c| c.as_str()),
            "total_trials": self.total_trials,
            "kept_trials": self.kept_trials,
            "rolled_back_trials": self.rolled_back_trials,
            "rl_tunable_dials_count": DIAL_SPECS.iter().filter(|s| is_rl_tunable(s.key)).count(),
            "active_trial": active_trial,
            "contexts": ctx_json,
        })
    }

    pub fn coverage_count() -> usize {
        let mut seen = HashSet::new();
        for ctx in [
            WorkloadContext::LargeFast,
            WorkloadContext::SmallSwarm,
            WorkloadContext::SlowRare,
            WorkloadContext::Seeding,
        ] {
            for &k in ctx.eligible_dials() {
                if is_rl_tunable(k) {
                    seen.insert(k);
                }
            }
        }
        seen.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dials::CONFIG_LEASHED_DIAL_KEYS;

    #[test]
    fn bandit_covers_all_48_safe_dials_and_excludes_all_6_leashed_dials() {
        let safe_all: HashSet<&'static str> = DIAL_SPECS
            .iter()
            .filter(|s| is_rl_tunable(s.key))
            .map(|s| s.key)
            .collect();
        assert_eq!(DIAL_SPECS.len(), 54);
        assert_eq!(safe_all.len(), 48);

        let mut covered = HashSet::new();
        for ctx in [
            WorkloadContext::LargeFast,
            WorkloadContext::SmallSwarm,
            WorkloadContext::SlowRare,
            WorkloadContext::Seeding,
        ] {
            for &k in ctx.eligible_dials() {
                assert!(
                    !CONFIG_LEASHED_DIAL_KEYS.contains(&k),
                    "leashed dial {k} leaked into RL context {}",
                    ctx.as_str()
                );
                assert!(is_rl_tunable(k), "unknown/non-RL key {k}");
                covered.insert(k);
            }
        }
        assert_eq!(covered, safe_all);
        assert_eq!(ContextualDialBandit::coverage_count(), 48);
    }

    #[test]
    fn bandit_keeps_improving_trial_and_rolls_back_regressing_trial() {
        let dials = BtTuningDials::default();
        let mut bandit = ContextualDialBandit::default();
        let t0 = Instant::now();

        // Warm up context baseline reward = 40.0, then launch first exploration on window 2.
        assert!(bandit
            .step(&dials, WorkloadContext::SmallSwarm, 40.0, false, t0)
            .is_none());
        assert!(bandit
            .step(
                &dials,
                WorkloadContext::SmallSwarm,
                40.0,
                false,
                t0 + Duration::from_secs(5),
            )
            .is_some());
        let first_trial = bandit.active_trial.clone().expect("trial started");
        assert_eq!(bandit.total_trials, 1);

        // 3 improving samples over >=15s -> keep!
        for dt in [10, 15, 21] {
            let act = bandit.step(
                &dials,
                WorkloadContext::SmallSwarm,
                46.0,
                false,
                t0 + Duration::from_secs(dt),
            );
            if dt < 21 {
                assert!(act.is_none());
            } else {
                let a = act.expect("trial should settle at 16s/3 samples");
                assert_eq!(a.source, "rl_keep");
            }
        }
        assert_eq!(bandit.kept_trials, 1);
        assert_eq!(
            dials.snapshot()[&first_trial.dial_key],
            first_trial.trial_val
        );

        // Next trial after 21s cooldown: simulate sharp regression -> rollback!
        let t1 = t0 + Duration::from_secs(43);
        let start2 = bandit
            .step(&dials, WorkloadContext::SmallSwarm, 46.0, false, t1)
            .expect("second trial should start after cooldown");
        assert_eq!(start2.source, "rl_explore");
        let trial2 = bandit.active_trial.clone().unwrap();

        for dt in [5, 10, 16] {
            let act = bandit.step(
                &dials,
                WorkloadContext::SmallSwarm,
                25.0,
                false,
                t1 + Duration::from_secs(dt),
            );
            if dt == 16 {
                let a = act.expect("regressing trial must rollback");
                assert_eq!(a.source, "rl_rollback");
                assert_eq!(a.patch.get(&trial2.dial_key), Some(&trial2.prev_val));
            }
        }
        assert_eq!(bandit.rolled_back_trials, 1);
        assert_eq!(dials.snapshot()[&trial2.dial_key], trial2.prev_val);
    }

    #[test]
    fn bandit_tripwire_immediately_rolls_back_on_corrupt_or_proto_error() {
        let dials = BtTuningDials::default();
        let mut bandit = ContextualDialBandit::default();
        let t0 = Instant::now();

        assert!(bandit
            .step(&dials, WorkloadContext::LargeFast, 50.0, false, t0)
            .is_none());
        let _ = bandit
            .step(
                &dials,
                WorkloadContext::LargeFast,
                50.0,
                false,
                t0 + Duration::from_secs(5),
            )
            .unwrap();
        let active = bandit.active_trial.clone().unwrap();

        let rb = bandit
            .step(
                &dials,
                WorkloadContext::LargeFast,
                -50.0,
                true,
                t0 + Duration::from_secs(10),
            )
            .expect("tripwire must rollback immediately");
        assert_eq!(rb.source, "rl_rollback");
        assert_eq!(dials.snapshot()[&active.dial_key], active.prev_val);
        assert_eq!(bandit.rolled_back_trials, 1);
    }

    #[test]
    fn bandit_persists_0600_state_and_restores_q_table_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let dials = BtTuningDials::default();
        let mut bandit = ContextualDialBandit::default();
        let t0 = Instant::now();

        let _ = bandit.step(&dials, WorkloadContext::Seeding, 12.0, false, t0);
        let _ = bandit.step(
            &dials,
            WorkloadContext::Seeding,
            12.0,
            false,
            t0 + Duration::from_secs(5),
        );
        for dt in [10, 15, 21] {
            let _ = bandit.step(
                &dials,
                WorkloadContext::Seeding,
                16.0,
                false,
                t0 + Duration::from_secs(dt),
            );
        }
        bandit.save(dir.path()).unwrap();
        let p = dir.path().join("rl_bandit_state.json");
        assert!(p.exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let mut restored = ContextualDialBandit::default();
        assert!(restored.load(dir.path()).unwrap());
        assert_eq!(restored.kept_trials, 1);
        assert_eq!(
            restored
                .contexts
                .get(&WorkloadContext::Seeding)
                .unwrap()
                .total_pulls,
            1
        );
    }
}
