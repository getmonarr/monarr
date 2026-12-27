use crate::dials::{is_rl_tunable, validate_coupled_invariants, BtTuningDials, DIAL_SPECS};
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
const BANDIT_UCB_EXPLORATION_C: f64 = 1.0;
/// Discount factor `gamma` for Discounted-UCB (Garivier & Moulines 2011).
const BANDIT_DISCOUNT_GAMMA: f64 = 0.95;
/// Minimum positive relative gain (+2%) required to keep a trial (eliminates -5% downward ratchet).
const BANDIT_KEEP_RELATIVE_MARGIN: f64 = 0.02;
const BANDIT_KEEP_MIN_ABS_MARGIN: f64 = 0.05;
/// One-sided significance z-score (~99.5% confidence) guarding against stationary goodput noise.
const BANDIT_SIGNIFICANCE_Z: f64 = 2.58;
const BANDIT_EMA_ALPHA: f64 = 0.2;
const BANDIT_BEST_DECAY_ALPHA: f64 = 0.02;
const CONTEXT_HYSTERESIS_TICKS: u32 = 3;
const DEFAULT_RSS_PENALTY_CEILING_BYTES: u64 = 320 * 1024 * 1024;

/// Dials only read once at swarm/peer spawn (not actuated during an in-flight 15s trial).
pub const SPAWN_ONLY_NON_ACTUATED_DIALS: &[&str] = &["start_swarm_init_wait_ms", "pump_tick_ms"];

/// Returns `true` if `dial_key` is actuated at runtime and active in the given engine `regime`.
pub fn is_dial_active_in_regime(dial_key: &str, regime: Option<&str>) -> bool {
    if !is_rl_tunable(dial_key) || SPAWN_ONLY_NON_ACTUATED_DIALS.contains(&dial_key) {
        return false;
    }
    let Some(regime) = regime else {
        return true;
    };
    let Some(spec) = DIAL_SPECS.iter().find(|s| s.key == dial_key) else {
        return false;
    };
    match spec.regime {
        "all" | "storage" => regime != "idle",
        "cold_start" => regime == "cold_start",
        "steady_state" => matches!(regime, "steady_state" | "endgame" | "seeding"),
        "endgame" => regime == "endgame",
        "seeding" => regime == "seeding",
        _ => false,
    }
}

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

/// Map live engine telemetry into the active RL workload context using ONLY exogenous
/// features (downloading vs seeding, torrent/piece size, active peer count) with spatial
/// hysteresis — NEVER raw instantaneous `goodput_bps`.
pub fn classify_context(snap: &BtEngineTelemetry, _goodput_bps: u64) -> Option<WorkloadContext> {
    classify_context_with_hysteresis(snap, None)
}

/// Exogenous workload context classifier with spatial hysteresis around peer-count and
/// torrent-size boundaries so minor swarm fluctuations never cause limit-cycle context thrash.
pub fn classify_context_with_hysteresis(
    snap: &BtEngineTelemetry,
    prev: Option<WorkloadContext>,
) -> Option<WorkloadContext> {
    let mut downloading = 0usize;
    let mut seeding = 0usize;
    let mut dl_bytes_sum = 0u64;
    let mut dl_peers_sum = 0usize;
    let mut dl_piece_bytes_sum = 0u64;

    for t in &snap.torrents {
        match t.state {
            TransferState::Downloading => {
                downloading += 1;
                dl_bytes_sum = dl_bytes_sum.saturating_add(t.total_bytes);
                dl_peers_sum = dl_peers_sum.saturating_add(t.connected_peers);
                let piece_bytes = t.total_bytes / (t.total_pieces.max(1) as u64);
                dl_piece_bytes_sum = dl_piece_bytes_sum.saturating_add(piece_bytes);
            }
            TransferState::Seeding => seeding += 1,
            _ => {}
        }
    }

    // Fallback to summary counts if `snap.torrents` was omitted (e.g. O(1) summary snapshot).
    if downloading == 0 && seeding == 0 {
        downloading = snap.downloading_torrents;
        seeding = snap.seeding_torrents;
        if downloading > 0 {
            dl_peers_sum = snap.connected_peers_total;
            dl_bytes_sum = (downloading as u64).saturating_mul(256 * 1024 * 1024);
            dl_piece_bytes_sum = (downloading as u64).saturating_mul(1024 * 1024);
        }
    }

    if downloading > 0 {
        let avg_bytes = dl_bytes_sum / (downloading as u64);
        let avg_peers = dl_peers_sum / downloading;
        let avg_piece_bytes = dl_piece_bytes_sum / (downloading as u64);

        // Spatial hysteresis around sparse-swarm boundary (enter <= 4 peers, exit >= 7 peers).
        let is_slow_rare = match prev {
            Some(WorkloadContext::SlowRare) => avg_peers < 7,
            _ => avg_peers <= 4,
        };
        if is_slow_rare {
            return Some(WorkloadContext::SlowRare);
        }

        // Spatial hysteresis around LargeFast vs SmallSwarm boundary
        // (enter: >= 256 MiB avg torrent or >= 2 MiB pieces with >= 8 peers;
        //  stay:  >= 192 MiB avg torrent or >= 1 MiB pieces with >= 6 peers).
        let is_large_fast = match prev {
            Some(WorkloadContext::LargeFast) => {
                (avg_bytes >= 192 * 1024 * 1024 || avg_piece_bytes >= 1024 * 1024) && avg_peers >= 6
            }
            _ => {
                (avg_bytes >= 256 * 1024 * 1024 || avg_piece_bytes >= 2 * 1024 * 1024)
                    && avg_peers >= 8
            }
        };
        if is_large_fast {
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

/// Statistics tracked per `(dial, direction)` arm inside a workload context (Discounted-UCB).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BanditArmStats {
    pub pulls: u64,
    #[serde(default)]
    pub discounted_pulls: f64,
    #[serde(default)]
    pub discounted_reward_sum: f64,
    pub q_mean: f64,
    pub last_reward: f64,
}

/// Per-context Discounted-UCB Q-table, reward EMA/variance, and best observed safe dial configuration.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ContextPolicy {
    pub total_pulls: u64,
    #[serde(default)]
    pub discounted_total_pulls: f64,
    pub reward_ema: Option<f64>,
    #[serde(default)]
    pub reward_var_ema: f64,
    #[serde(default)]
    pub baseline_samples: u64,
    pub best_reward: Option<f64>,
    #[serde(default)]
    pub best_dials: BTreeMap<String, u64>,
    #[serde(default)]
    pub arms: BTreeMap<String, BanditArmStats>,
}

/// In-flight single-dial experiment being evaluated against a frozen pre-trial baseline reward.
#[derive(Debug, Clone)]
pub struct ActiveTrial {
    pub context: WorkloadContext,
    pub arm_key: String,
    pub dial_key: String,
    pub prev_val: u64,
    pub trial_val: u64,
    pub baseline_reward: f64,
    pub baseline_std: f64,
    pub started_at: Instant,
    pub reward_sum: f64,
    pub reward_sq_sum: f64,
    pub reward_samples: u32,
}

/// Outcome emitted by `ContextualDialBandit::step` whenever live dials change or a trial settles.
#[derive(Debug, Clone)]
pub struct BanditAction {
    pub source: &'static str,
    pub reason: String,
    pub patch: BTreeMap<String, u64>,
}

/// Persistent Discounted-UCB contextual bandit over non-leashed BT engine dials.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ContextualDialBandit {
    pub total_trials: u64,
    pub kept_trials: u64,
    pub rolled_back_trials: u64,
    pub contexts: BTreeMap<WorkloadContext, ContextPolicy>,
    #[serde(skip)]
    active_context: Option<WorkloadContext>,
    #[serde(skip)]
    pending_context: Option<(WorkloadContext, u32)>,
    #[serde(skip)]
    active_trial: Option<ActiveTrial>,
    #[serde(skip)]
    last_trial_ended_at: Option<Instant>,
}

/// Normalize relative trial reward improvement against baseline into bounded `[-1.0, 1.0]`,
/// ensuring scale-invariant UCB exploration across `SlowRare` and `LargeFast` regimes.
pub fn normalize_relative_reward(trial_reward: f64, baseline_reward: f64) -> f64 {
    let denom = baseline_reward.abs().max(0.25);
    let rel = (trial_reward - baseline_reward) / denom;
    (rel * 4.0).tanh().clamp(-1.0, 1.0)
}

impl ContextualDialBandit {
    /// Score one telemetry window as throughput minus waste, stalls, and excess RAM penalties
    /// using the default 320 MiB RSS ceiling.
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
        Self::compute_reward_with_ceiling(
            ctx,
            goodput_bps,
            upload_goodput_bps,
            wire_overhead_pct,
            stalls_delta,
            rss_bytes,
            corrupt_delta,
            proto_err_delta,
            DEFAULT_RSS_PENALTY_CEILING_BYTES,
        )
    }

    /// Score one telemetry window using the live container/host `rss_hard_ceiling_bytes`.
    /// Remote-peer `corrupt_delta` and `proto_err_delta` are intentionally NOT penalized here
    /// so untrusted external peers cannot poison dial Q-values with `-50.0`.
    #[allow(clippy::too_many_arguments)]
    pub fn compute_reward_with_ceiling(
        ctx: WorkloadContext,
        goodput_bps: u64,
        upload_goodput_bps: u64,
        wire_overhead_pct: f64,
        stalls_delta: u64,
        rss_bytes: Option<u64>,
        _corrupt_delta: u64,
        _proto_err_delta: u64,
        rss_hard_ceiling_bytes: u64,
    ) -> f64 {
        let ceiling_mib = (rss_hard_ceiling_bytes as f64) / (1024.0 * 1024.0);
        let rss_excess_mib =
            ((rss_bytes.unwrap_or(0) as f64) / (1024.0 * 1024.0) - ceiling_mib).max(0.0);
        if ctx == WorkloadContext::Seeding {
            let ul_mibs = (upload_goodput_bps as f64) / (1024.0 * 1024.0);
            return ul_mibs - 0.05 * rss_excess_mib;
        }
        let dl_mibs = (goodput_bps as f64) / (1024.0 * 1024.0);
        // `wire_overhead_pct` is in [0..100]; divide by 100.0 so 6% overhead penalizes by 9%, not 90%.
        let waste_factor = (1.0 - 1.5 * (wire_overhead_pct.max(0.0) / 100.0)).clamp(0.1, 1.0);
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
        self.pending_context = None;
        self.last_trial_ended_at = None;
        self.total_trials = 0;
        self.kept_trials = 0;
        self.rolled_back_trials = 0;
    }

    /// Neutrally cancel any in-flight bandit trial without rolling back live dials or applying
    /// a Q-value penalty (used when host memory pressure, deterministic safety overrides, or
    /// manual canaries take authority over dial values).
    pub fn cancel_active_trial_neutral(&mut self) -> bool {
        self.cancel_active_trial_neutral_at(Instant::now())
    }

    /// Neutrally cancel any in-flight trial at an explicit monotonic timestamp `now`.
    pub fn cancel_active_trial_neutral_at(&mut self, now: Instant) -> bool {
        if self.active_trial.take().is_some() {
            self.last_trial_ended_at = Some(now);
            true
        } else {
            false
        }
    }

    /// Return the currently active trial's metadata, if any.
    pub fn active_trial(&self) -> Option<&ActiveTrial> {
        self.active_trial.as_ref()
    }

    #[cfg(test)]
    pub(crate) fn set_active_trial_for_test(&mut self, trial: ActiveTrial) {
        self.active_context = Some(trial.context);
        self.active_trial = Some(trial);
    }

    /// Classify exogenous workload context with both spatial and temporal hysteresis
    /// (`CONTEXT_HYSTERESIS_TICKS` consecutive windows required to switch downloading contexts).
    pub fn observe_context(&mut self, snap: &BtEngineTelemetry) -> Option<WorkloadContext> {
        let raw = classify_context_with_hysteresis(snap, self.active_context)?;
        match self.active_context {
            None => {
                self.pending_context = None;
                Some(raw)
            }
            Some(cur) if cur == raw => {
                self.pending_context = None;
                Some(cur)
            }
            Some(cur) => {
                // Switching between Downloading <-> Seeding is an unambiguous regime transition.
                if cur == WorkloadContext::Seeding || raw == WorkloadContext::Seeding {
                    self.pending_context = None;
                    return Some(raw);
                }
                let count = match self.pending_context {
                    Some((cand, n)) if cand == raw => n.saturating_add(1),
                    _ => 1,
                };
                if count >= CONTEXT_HYSTERESIS_TICKS {
                    self.pending_context = None;
                    Some(raw)
                } else {
                    self.pending_context = Some((raw, count));
                    Some(cur)
                }
            }
        }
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

    /// Advance the bandit one window without restricting by live engine regime.
    pub fn step(
        &mut self,
        dials: &BtTuningDials,
        ctx: WorkloadContext,
        reward: f64,
        tripwire: bool,
        now: Instant,
    ) -> Option<BanditAction> {
        self.step_inner(dials, ctx, None, reward, tripwire, now)
    }

    /// Advance the bandit one window, filtering candidate RL arms to dials that are actuated
    /// at runtime and active in `regime` (e.g. `"cold_start"`, `"steady_state"`, `"endgame"`, `"seeding"`).
    pub fn step_in_regime(
        &mut self,
        dials: &BtTuningDials,
        ctx: WorkloadContext,
        regime: &str,
        reward: f64,
        tripwire: bool,
        now: Instant,
    ) -> Option<BanditAction> {
        self.step_inner(dials, ctx, Some(regime), reward, tripwire, now)
    }

    fn step_inner(
        &mut self,
        dials: &BtTuningDials,
        ctx: WorkloadContext,
        regime: Option<&str>,
        reward: f64,
        tripwire: bool,
        now: Instant,
    ) -> Option<BanditAction> {
        let switched_context = self.active_context.is_some_and(|prev| prev != ctx);
        self.active_context = Some(ctx);

        // 1. Evaluate or cancel any active trial first. NEVER update `reward_ema` mid-trial!
        if let Some(mut trial) = self.active_trial.take() {
            if tripwire {
                let mut patch = BTreeMap::new();
                patch.insert(trial.dial_key.clone(), trial.prev_val);
                let _ = dials.apply_patch(&patch);
                // Bounded penalty in [-1.0, 1.0] (never -50.0).
                self.record_arm_outcome(trial.context, &trial.arm_key, -1.0);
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
            trial.reward_sq_sum += reward * reward;
            trial.reward_samples = trial.reward_samples.saturating_add(1);
            let elapsed = now.saturating_duration_since(trial.started_at);
            if elapsed < Duration::from_secs(BANDIT_TRIAL_MIN_SECS)
                || trial.reward_samples < BANDIT_TRIAL_MIN_SAMPLES
            {
                // Freeze `reward_ema` while trial is in flight so bad trials cannot drag baseline down.
                self.active_trial = Some(trial);
                return None;
            }

            let n = f64::from(trial.reward_samples);
            let trial_reward = trial.reward_sum / n;
            let delta = trial_reward - trial.baseline_reward;
            let norm_r = normalize_relative_reward(trial_reward, trial.baseline_reward);
            self.record_arm_outcome(ctx, &trial.arm_key, norm_r);
            self.last_trial_ended_at = Some(now);

            // Sample standard deviation (Bessel-corrected for n >= 2) combined with frozen baseline std.
            let trial_var = if trial.reward_samples >= 2 {
                let ss = (trial.reward_sq_sum - n * trial_reward * trial_reward).max(0.0);
                ss / (n - 1.0)
            } else {
                0.0
            };
            let sigma_hat = trial_var.sqrt().max(trial.baseline_std);
            // Var(trial_mean - baseline_ema) = sigma^2 * (1/n + alpha/(2-alpha)).
            let ema_var_factor = BANDIT_EMA_ALPHA / (2.0 - BANDIT_EMA_ALPHA);
            let stderr = sigma_hat * (1.0 / n + ema_var_factor).sqrt();

            let rel_margin = if trial.baseline_reward > 0.0 {
                (trial.baseline_reward * BANDIT_KEEP_RELATIVE_MARGIN)
                    .max(BANDIT_KEEP_MIN_ABS_MARGIN)
            } else {
                BANDIT_KEEP_MIN_ABS_MARGIN
            };
            let required_gain = rel_margin.max(BANDIT_SIGNIFICANCE_Z * stderr);
            let improved = delta > required_gain;

            if improved {
                self.kept_trials += 1;
                // Only update baseline EMA on kept improvements (never on rolled-back trials).
                self.update_reward_ema(ctx, trial_reward);
                let snap = dials.snapshot();
                let pol = self.contexts.entry(ctx).or_default();
                if pol.best_reward.is_none_or(|b| trial_reward >= b) {
                    pol.best_reward = Some(trial_reward);
                    pol.best_dials = snap.into_iter().filter(|(k, _)| is_rl_tunable(k)).collect();
                }
                return Some(BanditAction {
                    source: "rl_keep",
                    reason: format!(
                        "rl keep [{}] {}={} (reward {:.2} vs base {:.2}, +delta {:.2} > req {:.2}, r={:.3})",
                        ctx.as_str(),
                        trial.dial_key,
                        trial.trial_val,
                        trial_reward,
                        trial.baseline_reward,
                        delta,
                        required_gain,
                        norm_r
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
                    "rl rollback [{}] {} {}->{} (reward {:.2} vs base {:.2}, delta {:.2} <= req {:.2}, r={:.3})",
                    ctx.as_str(),
                    trial.dial_key,
                    trial.trial_val,
                    trial.prev_val,
                    trial_reward,
                    trial.baseline_reward,
                    delta,
                    required_gain,
                    norm_r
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
        let (baseline_reward, baseline_std) = self
            .contexts
            .get(&ctx)
            .map(|p| (p.reward_ema.unwrap_or(reward), p.reward_var_ema.sqrt()))
            .unwrap_or((reward, 0.0));
        let candidate = self.select_best_ucb_arm(ctx, regime, &current)?;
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
            baseline_std,
            started_at: now,
            reward_sum: 0.0,
            reward_sq_sum: 0.0,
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
        pol.baseline_samples = pol.baseline_samples.saturating_add(1);
        match pol.reward_ema {
            Some(prev) => {
                let diff = reward - prev;
                let next_ema = prev * (1.0 - BANDIT_EMA_ALPHA) + reward * BANDIT_EMA_ALPHA;
                // Exponentially weighted variance tracking for significance testing.
                pol.reward_var_ema = (1.0 - BANDIT_EMA_ALPHA)
                    * (pol.reward_var_ema + BANDIT_EMA_ALPHA * diff * diff);
                pol.reward_ema = Some(next_ema);
                // Decay `best_reward` smoothly toward live EMA so old 15s spikes never freeze best_dials forever.
                if let Some(best) = pol.best_reward {
                    pol.best_reward = Some(
                        best * (1.0 - BANDIT_BEST_DECAY_ALPHA) + next_ema * BANDIT_BEST_DECAY_ALPHA,
                    );
                }
            }
            None => {
                pol.reward_ema = Some(reward);
                pol.reward_var_ema = 0.0;
            }
        }
    }

    /// Discounted-UCB update (Garivier & Moulines 2011): decay all arms' `N_t` and `S_t` by `gamma`,
    /// then add the new bounded `norm_r in [-1.0, 1.0]` observation to the pulled arm.
    fn record_arm_outcome(&mut self, ctx: WorkloadContext, arm_key: &str, norm_r: f64) {
        let clamped_r = norm_r.clamp(-1.0, 1.0);
        let pol = self.contexts.entry(ctx).or_default();
        pol.total_pulls = pol.total_pulls.saturating_add(1);
        for arm in pol.arms.values_mut() {
            arm.discounted_pulls *= BANDIT_DISCOUNT_GAMMA;
            arm.discounted_reward_sum *= BANDIT_DISCOUNT_GAMMA;
        }
        pol.discounted_total_pulls = pol.discounted_total_pulls * BANDIT_DISCOUNT_GAMMA + 1.0;

        let arm = pol.arms.entry(arm_key.to_string()).or_default();
        arm.pulls = arm.pulls.saturating_add(1);
        arm.discounted_pulls += 1.0;
        arm.discounted_reward_sum += clamped_r;
        arm.q_mean = (arm.discounted_reward_sum / arm.discounted_pulls.max(1e-9)).clamp(-1.0, 1.0);
        arm.last_reward = clamped_r;
    }

    fn select_best_ucb_arm(
        &self,
        ctx: WorkloadContext,
        regime: Option<&str>,
        current: &BTreeMap<String, u64>,
    ) -> Option<(String, String, u64, u64)> {
        let pol = self.contexts.get(&ctx);
        let discounted_total = pol
            .map(|p| {
                if p.discounted_total_pulls > 0.0 {
                    p.discounted_total_pulls
                } else {
                    p.arms.values().map(|a| a.discounted_pulls).sum::<f64>()
                }
            })
            .unwrap_or(0.0);
        let log_n = (discounted_total + 1.0).ln().max(0.0);

        let mut best_score = f64::NEG_INFINITY;
        let mut best: Option<(String, String, u64, u64)> = None;

        for &dial_key in ctx.eligible_dials() {
            if !is_dial_active_in_regime(dial_key, regime) {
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
                let (d_pulls, q_mean) = pol
                    .and_then(|p| p.arms.get(&arm_key))
                    .map(|a| (a.discounted_pulls, a.q_mean.clamp(-1.0, 1.0)))
                    .unwrap_or((0.0, 0.0));
                let score = q_mean + BANDIT_UCB_EXPLORATION_C * (log_n / (d_pulls + 1.0)).sqrt();
                if score > best_score {
                    best_score = score;
                    best = Some((dial_key.to_string(), arm_key, cur_val, next_val));
                }
            }
        }
        best
    }

    fn passes_coupled_bounds(dial_key: &str, val: u64, current: &BTreeMap<String, u64>) -> bool {
        let mut candidate = current.clone();
        candidate.insert(dial_key.to_string(), val);
        validate_coupled_invariants(&candidate).is_ok()
    }

    /// Persist bandit Q-tables and learned context policies atomically to `resume_dir/rl_bandit_state.json` (0600).
    pub fn save(&self, resume_dir: &Path) -> Result<()> {
        crate::resume::create_dir_all_0700(resume_dir)?;
        let raw = serde_json::to_vec_pretty(self)
            .map_err(|e| MonarrError::Internal(format!("serialize rl_bandit_state: {e}")))?;
        let tmp = resume_dir.join("rl_bandit_state.json.tmp");
        let dst = resume_dir.join("rl_bandit_state.json");
        crate::resume::write_file_atomic_0600(&tmp, &dst, &raw)?;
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
            let mut sum_d = 0.0;
            for arm in pol.arms.values_mut() {
                if arm.pulls > 0 && arm.discounted_pulls <= 0.0 {
                    arm.discounted_pulls = (arm.pulls as f64).min(20.0);
                    arm.q_mean = arm.q_mean.clamp(-1.0, 1.0);
                    arm.discounted_reward_sum = arm.discounted_pulls * arm.q_mean;
                }
                sum_d += arm.discounted_pulls;
            }
            if pol.discounted_total_pulls <= 0.0 && sum_d > 0.0 {
                pol.discounted_total_pulls = sum_d;
            }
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

    #[test]
    fn bandit_reward_fixes_100x_waste_scale_rss_ceiling_and_ignores_remote_peer_errors() {
        // 6% wire overhead should reduce 10 MiB/s by 9% (factor 0.91), NOT 90% (factor 0.10).
        let r = ContextualDialBandit::compute_reward_with_ceiling(
            WorkloadContext::LargeFast,
            10 * 1024 * 1024,
            0,
            6.0,
            0,
            Some(180 * 1024 * 1024),
            5, // remote corrupt pieces must NOT return -50.0
            3, // remote proto errors must NOT return -50.0
            200 * 1024 * 1024,
        );
        assert!(
            (r - 9.1).abs() < 1e-6,
            "expected 10.0 * (1 - 1.5*0.06) = 9.1, got {r}"
        );

        // Exceeding 200 MiB container ceiling by 20 MiB penalizes by 0.05 * 20 = 1.0, whereas
        // under a 320 MiB ceiling 220 MiB incurs zero RSS penalty.
        let r_constrained = ContextualDialBandit::compute_reward_with_ceiling(
            WorkloadContext::LargeFast,
            10 * 1024 * 1024,
            0,
            0.0,
            0,
            Some(220 * 1024 * 1024),
            0,
            0,
            200 * 1024 * 1024,
        );
        let r_normal = ContextualDialBandit::compute_reward_with_ceiling(
            WorkloadContext::LargeFast,
            10 * 1024 * 1024,
            0,
            0.0,
            0,
            Some(220 * 1024 * 1024),
            0,
            0,
            320 * 1024 * 1024,
        );
        assert!((r_constrained - 9.0).abs() < 1e-6);
        assert!((r_normal - 10.0).abs() < 1e-6);
    }

    #[test]
    fn bandit_eliminates_downward_ratchet_freezes_ema_mid_trial_and_uses_discounted_ucb() {
        let dials = BtTuningDials::default();
        let mut bandit = ContextualDialBandit::default();
        let t0 = Instant::now();

        // Warm up baseline at 20.0.
        assert!(bandit
            .step(&dials, WorkloadContext::LargeFast, 20.0, false, t0)
            .is_none());
        let start = bandit
            .step(
                &dials,
                WorkloadContext::LargeFast,
                20.0,
                false,
                t0 + Duration::from_secs(5),
            )
            .expect("trial should start");
        assert_eq!(start.source, "rl_explore");
        let trial = bandit.active_trial.clone().unwrap();
        let ema_before = bandit.current_reward_ema().unwrap();

        // Simulate -4% regression (19.2 vs 20.0) — old bandit KEPT this; new bandit MUST rollback
        // AND keep `reward_ema` frozen (uncontaminated by the bad trial).
        for dt in [10, 15, 21] {
            let act = bandit.step(
                &dials,
                WorkloadContext::LargeFast,
                19.2,
                false,
                t0 + Duration::from_secs(dt),
            );
            if dt < 21 {
                assert!(act.is_none());
                assert_eq!(
                    bandit.current_reward_ema().unwrap(),
                    ema_before,
                    "reward_ema must stay frozen mid-trial"
                );
            } else {
                let a = act.expect("must settle");
                assert_eq!(a.source, "rl_rollback", "-4% regression must NEVER be kept");
            }
        }
        assert_eq!(bandit.kept_trials, 0);
        assert_eq!(bandit.rolled_back_trials, 1);
        assert_eq!(
            bandit.current_reward_ema().unwrap(),
            ema_before,
            "rolled-back trial must NOT drag baseline reward_ema down"
        );
        assert_eq!(dials.snapshot()[&trial.dial_key], trial.prev_val);

        // Verify normalized bounded reward in [-1, 1] and D-UCB discounted pull tracking.
        let pol = bandit.contexts.get(&WorkloadContext::LargeFast).unwrap();
        let arm = pol.arms.get(&trial.arm_key).unwrap();
        assert!((-1.0..=1.0).contains(&arm.q_mean));
        assert!(arm.q_mean < 0.0);
        assert!((arm.discounted_pulls - 1.0).abs() < 1e-9);

        // Scale invariance: +10% on 0.5 MiB/s SlowRare equals +10% on 100 MiB/s LargeFast.
        let r_slow = normalize_relative_reward(0.55, 0.50);
        let r_fast = normalize_relative_reward(110.0, 100.0);
        assert!((r_slow - r_fast).abs() < 1e-9);
    }

    #[test]
    fn bandit_filters_out_spawn_only_and_inactive_regime_dials() {
        assert!(!is_dial_active_in_regime(
            "start_swarm_init_wait_ms",
            Some("cold_start")
        ));
        assert!(!is_dial_active_in_regime(
            "pump_tick_ms",
            Some("steady_state")
        ));
        assert!(!is_dial_active_in_regime(
            "endgame_age_gate_ms",
            Some("steady_state")
        ));
        assert!(is_dial_active_in_regime(
            "endgame_age_gate_ms",
            Some("endgame")
        ));
        assert!(!is_dial_active_in_regime(
            "ttfb_rescue_age_ms",
            Some("steady_state")
        ));
        assert!(is_dial_active_in_regime(
            "ttfb_rescue_age_ms",
            Some("cold_start")
        ));
        assert!(is_dial_active_in_regime(
            "max_in_flight_pieces_cap",
            Some("steady_state")
        ));

        let dials = BtTuningDials::default();
        let mut bandit = ContextualDialBandit::default();
        let t0 = Instant::now();
        let _ = bandit.step_in_regime(
            &dials,
            WorkloadContext::LargeFast,
            "steady_state",
            20.0,
            false,
            t0,
        );
        let act = bandit
            .step_in_regime(
                &dials,
                WorkloadContext::LargeFast,
                "steady_state",
                20.0,
                false,
                t0 + Duration::from_secs(5),
            )
            .expect("should launch trial in steady_state");
        let chosen = act.patch.keys().next().unwrap();
        assert!(
            is_dial_active_in_regime(chosen, Some("steady_state")),
            "bandit picked inactive/spawn-only dial '{chosen}' during steady_state"
        );
    }

    #[test]
    fn monte_carlo_1000_stationary_trials_with_15pct_gaussian_noise_has_under_5pct_drift_and_zero_context_thrash(
    ) {
        use crate::storage_io::DiskCacheStats;
        use crate::telemetry::{
            BtComplianceAuditReport, BtGlobalCountersSnapshot, BtTorrentTelemetry,
            HostMemorySnapshot,
        };
        use chrono::Utc;

        // Deterministic xorshift64* PRNG + Box-Muller standard normal generator (zero external flakiness).
        let mut seed: u64 = 0x5EED_C0DE_1234_5678;
        let mut next_u01 = || -> f64 {
            seed ^= seed >> 12;
            seed ^= seed << 25;
            seed ^= seed >> 27;
            let v = seed.wrapping_mul(0x2545_F491_4F6C_DD1D);
            ((v >> 11) as f64 + 0.5) / ((1u64 << 53) as f64)
        };
        let mut next_gaussian = || -> f64 {
            let u1 = next_u01().max(1e-12);
            let u2 = next_u01();
            (-2.0 * u1.ln()).sqrt() * (2.0 * std::f64::consts::PI * u2).cos()
        };

        let make_snap = |goodput_bps: u64| BtEngineTelemetry {
            captured_at: Utc::now(),
            uptime_secs: 100,
            tuning_epoch: 1,
            peer_id_prefix: "-MN0100-".to_string(),
            user_agent: "Monarr/0.1.0".to_string(),
            listen_port: 6881,
            listener_running: true,
            private_tracker_mode: "auto".to_string(),
            strict_private_mode_active: false,
            public_discovery_compiled: crate::PUBLIC_DISCOVERY_COMPILED,
            dht_socket_running: true,
            active_torrents: 1,
            downloading_torrents: 1,
            seeding_torrents: 0,
            connected_peers_total: 16,
            global_active_peers: 16,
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
            counters: BtGlobalCountersSnapshot::default(),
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
                name: "large-stationary".to_string(),
                state: TransferState::Downloading,
                is_private: false,
                dht_enabled: true,
                pex_enabled: true,
                lsd_enabled: false,
                tracker_domain: None,
                total_bytes: 1_000_000_000,
                verified_bytes: 200_000_000,
                downloaded_bytes: 200_000_000,
                uploaded_bytes: 0,
                session_downloaded: 200_000_000,
                session_uploaded: 0,
                download_rate_bps: goodput_bps,
                upload_rate_bps: 0,
                progress: 0.2,
                seed_time_secs: 0,
                pieces_verified: 200,
                total_pieces: 1000,
                in_flight_pieces: 32,
                duplicate_blocks: 0,
                duplicate_block_bytes: 0,
                request_timeouts: 0,
                endgame_cancels: 0,
                connected_peers: 16,
                candidate_peers: 40,
                session_key: "12345678".to_string(),
                session_started: true,
                completed_sent: false,
                completed_fire_count: 0,
                interval_secs: 1800,
                min_interval_secs: 60,
                consecutive_failures: 0,
                recent_announces: Vec::new(),
            }],
            extras: crate::telemetry::BtEngineTelemetryExtras::default(),
        };

        let dials = BtTuningDials::default();
        let initial = dials.snapshot();
        let mut bandit = ContextualDialBandit::default();
        let mut now = Instant::now();

        // Center goodput right at the old 5 MiB/s cliff with +-15% Gaussian noise!
        let mean_bps = 5.0 * 1024.0 * 1024.0;
        let sigma_bps = 0.15 * mean_bps;

        // Warm up baseline variance across 10 stationary windows.
        let mut prev_ctx: Option<WorkloadContext> = None;
        let mut context_switches = 0usize;
        for _ in 0..10 {
            let g_bps = (mean_bps + sigma_bps * next_gaussian()).max(64_000.0) as u64;
            let snap = make_snap(g_bps);
            let ctx = bandit.observe_context(&snap).expect("active context");
            if let Some(p) = prev_ctx {
                if p != ctx {
                    context_switches += 1;
                }
            }
            prev_ctx = Some(ctx);
            let reward = ContextualDialBandit::compute_reward(
                ctx,
                g_bps,
                0,
                0.0,
                0,
                Some(120 * 1024 * 1024),
                0,
                0,
            );
            bandit.update_reward_ema(ctx, reward);
            now += Duration::from_secs(5);
        }

        // Run until 1,000 stationary trials complete.
        while bandit.total_trials < 1000 || bandit.active_trial.is_some() {
            let g_bps = (mean_bps + sigma_bps * next_gaussian()).max(64_000.0) as u64;
            let snap = make_snap(g_bps);
            let ctx = bandit.observe_context(&snap).expect("active context");
            if let Some(p) = prev_ctx {
                if p != ctx {
                    context_switches += 1;
                }
            }
            prev_ctx = Some(ctx);
            let reward = ContextualDialBandit::compute_reward(
                ctx,
                g_bps,
                0,
                0.0,
                0,
                Some(120 * 1024 * 1024),
                0,
                0,
            );
            let _ = bandit.step_in_regime(&dials, ctx, "steady_state", reward, false, now);
            now += Duration::from_secs(5);
        }

        assert_eq!(
            context_switches, 0,
            "exogenous context classification must have 0 oscillations around 5 MiB/s"
        );

        let final_snap = dials.snapshot();
        let mut drift_sum = 0.0;
        let mut rl_count = 0usize;
        for spec in DIAL_SPECS {
            if !is_rl_tunable(spec.key) {
                continue;
            }
            rl_count += 1;
            let init_v = initial[spec.key] as f64;
            let fin_v = final_snap[spec.key] as f64;
            let span = (spec.hard_max.saturating_sub(spec.hard_min)).max(1) as f64;
            drift_sum += (fin_v - init_v).abs() / span;
        }
        let mean_drift = drift_sum / (rl_count as f64);
        assert!(
            mean_drift < 0.05,
            "expected <5% mean parameter drift over 1,000 stationary +-15% noise trials, got {:.2}% (kept={}/{})",
            mean_drift * 100.0,
            bandit.kept_trials,
            bandit.total_trials
        );
    }
}
