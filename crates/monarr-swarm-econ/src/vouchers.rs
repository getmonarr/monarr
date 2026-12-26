//! Cohort 1–4 launch pricing curve, anti-squatting activation bar, atomic
//! 1-time `activation_proof_claimed` guard, coarse Ignition Meter buckets,
//! Earned Free Year / Gift-a-Seat voucher dilution bounds, and unit-economics
//! sensitivity calculator.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::ledger::{Ledger, VOUCHER_BURN_MBP};
use crate::{EconError, MemberId, SECS_PER_DAY};

/// Cohort 1–3 activation deadline (`30d`, reclaimed on Day 31).
pub const ACTIVATION_WINDOW_SECS: i64 = 30 * SECS_PER_DAY;

/// Minimum verified PoS hours to activate a Cohort 1–3 seat (alternative to `>= 1` cleared HnR).
pub const ACTIVATION_MIN_POS_HOURS: f64 = 72.0;

/// Cohort 1 ignition target (`500` activated hosted seats).
pub const COHORT1_IGNITION_SEATS: u64 = 500;

/// Safety valve unlocking Cohort 1 clock at `T_start + 180d`.
pub const IGNITION_SAFETY_VALVE_SECS: i64 = 180 * SECS_PER_DAY;

/// Rolling year window for Earned Free Year and Gift-a-Seat caps.
pub const ROLLING_YEAR_SECS: i64 = 365 * SECS_PER_DAY;

/// Global dilution ceiling (`25%` non-Supernode + `5%` Supernode = `30%`).
pub const MAX_NON_SN_DILUTION_FRAC: f64 = 0.25;
pub const MAX_SN_DILUTION_FRAC: f64 = 0.05;
pub const MAX_TOTAL_DILUTION_FRAC: f64 = 0.30;

/// Cohort 1–4 hosted Year-1 / Year-2+ pricing curve in USD.
/// Open self-hosted CAPMail servers are always `$0`.
pub fn cohort_price_usd(
    activated_seat_index_1based: u64,
    is_year_2_plus: bool,
    self_hosted: bool,
) -> u32 {
    if self_hosted {
        return 0;
    }
    if is_year_2_plus {
        return 20;
    }
    match activated_seat_index_1based {
        0..=500 => 0,
        501..=1000 => 5,
        1001..=1500 => 10,
        _ => 20,
    }
}

/// Computes the coarse rounded Ignition Meter bucket (`25`-seat `< 450`, `5`-seat `450..=499`).
/// Never exposes exact unrounded counts below `500` or sequential seat IDs.
pub fn coarse_ignition_bucket(activated_cohort1: u64) -> u64 {
    if activated_cohort1 >= COHORT1_IGNITION_SEATS {
        COHORT1_IGNITION_SEATS
    } else if activated_cohort1 >= 450 {
        (activated_cohort1 / 5) * 5
    } else {
        (activated_cohort1 / 25) * 25
    }
}

/// Public swarm-safe Ignition Meter view (zero exact counts, zero seat IDs).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IgnitionMeterView {
    pub display_bucket: u64,
    pub target_seats: u64,
    pub ignited: bool,
    pub safety_valve_at: i64,
    pub ignition_festival_active: bool,
}

/// Builds a coarse [`IgnitionMeterView`] enforcing the `T_start + 180d` safety valve.
pub fn ignition_meter_view(
    activated_cohort1: u64,
    t_start: i64,
    ignited_at: Option<i64>,
    now: i64,
) -> IgnitionMeterView {
    let safety_valve_at = t_start.saturating_add(IGNITION_SAFETY_VALVE_SECS);
    let ignited = activated_cohort1 >= COHORT1_IGNITION_SEATS || now >= safety_valve_at;
    let display_bucket = if ignited {
        COHORT1_IGNITION_SEATS
    } else {
        coarse_ignition_bucket(activated_cohort1)
    };
    let festival = ignited_at.is_some_and(|t| now >= t && now < t.saturating_add(3 * SECS_PER_DAY));
    IgnitionMeterView {
        display_bucket,
        target_seats: COHORT1_IGNITION_SEATS,
        ignited,
        safety_valve_at,
        ignition_festival_active: festival,
    }
}

/// Anti-squatting activation status for a Cohort 1–3 seat.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ActivationStatus {
    Pending,
    Activated,
    ReclaimDue,
}

/// Evaluates Cohort 1–3 `30d` activation bar (`>= 1` cleared HnR OR `>= 72h` verified PoS).
pub fn evaluate_activation_status(
    elapsed_secs: i64,
    cleared_torrents: u32,
    verified_pos_hours: f64,
) -> ActivationStatus {
    if cleared_torrents >= 1 || verified_pos_hours >= ACTIVATION_MIN_POS_HOURS {
        ActivationStatus::Activated
    } else if elapsed_secs >= ACTIVATION_WINDOW_SECS {
        ActivationStatus::ReclaimDue
    } else {
        ActivationStatus::Pending
    }
}

/// Member-side voucher/activation state stored in `swarm_member_state`.
/// Intentionally stores ZERO `ticket_id`, email, or sequential seat numbers.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemberVoucherState {
    pub activation_proof_claimed: bool,
    pub self_free_years_claimed_at: Vec<i64>,
    pub gift_seats_issued_at: Vec<i64>,
}

impl MemberVoucherState {
    /// Atomically flips `activation_proof_claimed` `false -> true` (lifetime cap `1`).
    pub fn claim_activation_proof(&mut self) -> Result<(), EconError> {
        if self.activation_proof_claimed {
            return Err(EconError::ActivationProofAlreadyClaimed);
        }
        self.activation_proof_claimed = true;
        Ok(())
    }

    pub fn self_used_365d(&self, now: i64) -> usize {
        let cutoff = now.saturating_sub(ROLLING_YEAR_SECS);
        self.self_free_years_claimed_at
            .iter()
            .filter(|&&t| t >= cutoff)
            .count()
    }

    pub fn gift_used_365d(&self, now: i64) -> usize {
        let cutoff = now.saturating_sub(ROLLING_YEAR_SECS);
        self.gift_seats_issued_at
            .iter()
            .filter(|&&t| t >= cutoff)
            .count()
    }
}

/// Qualification metrics for Earned Free Year paths.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FreeYearMetrics {
    pub weeks_at_98pct: u32,
    pub strikes_365d: u8,
    pub rescues: u32,
    pub pioneer_uploads: u32,
    pub request_fills: u32,
    pub retention_score: f64,
    pub is_supernode: bool,
    pub witness_weeks_at_98pct: u32,
    pub exposure_e: f64,
    pub budget_b: f64,
}

/// Composite Health Index used for 90-day Seasonal Top `5%` awards.
pub fn composite_health_index(m: &FreeYearMetrics) -> f64 {
    0.40 * m.rescues as f64
        + 0.30 * m.pioneer_uploads as f64
        + 0.20 * m.request_fills as f64
        + 0.10 * m.retention_score
}

/// Selects Seasonal Top `5%` winners (minimum `5` winners if `N >= 50`).
pub fn select_seasonal_top_5pct(candidates: &[(MemberId, FreeYearMetrics)]) -> Vec<MemberId> {
    if candidates.is_empty() {
        return Vec::new();
    }
    let mut ranked: Vec<(&MemberId, f64)> = candidates
        .iter()
        .filter(|(_, m)| m.strikes_365d == 0)
        .map(|(id, m)| (id, composite_health_index(m)))
        .collect();
    ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(b.0)));

    let mut count = (candidates.len() as f64 * 0.05).ceil() as usize;
    if candidates.len() >= 50 {
        count = count.max(5);
    }
    count = count.min(ranked.len());
    ranked
        .into_iter()
        .take(count)
        .map(|(id, _)| id.clone())
        .collect()
}

/// Kind of unlinkable voucher emitted on qualification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum VoucherKind {
    EarnedFreeYear,
    GiftASeat,
}

/// Voucher issuance engine enforcing per-member (`<= 1 self + 1 gift / 365d`)
/// and global (`<= 25%` non-SN + `<= 5%` SN = `<= 30%`) dilution ceilings.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct VoucherEngine {
    pub members: BTreeMap<MemberId, MemberVoucherState>,
    pub non_sn_issued_at: Vec<i64>,
    pub sn_issued_at: Vec<i64>,
}

impl VoucherEngine {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn claim_activation_proof(&mut self, member: &MemberId) -> Result<(), EconError> {
        self.members
            .entry(member.clone())
            .or_default()
            .claim_activation_proof()
    }

    pub fn non_sn_issued_365d(&self, now: i64) -> usize {
        let cutoff = now.saturating_sub(ROLLING_YEAR_SECS);
        self.non_sn_issued_at
            .iter()
            .filter(|&&t| t >= cutoff)
            .count()
    }

    pub fn sn_issued_365d(&self, now: i64) -> usize {
        let cutoff = now.saturating_sub(ROLLING_YEAR_SECS);
        self.sn_issued_at.iter().filter(|&&t| t >= cutoff).count()
    }

    /// Global dilution ceiling check (`<= 25%` non-SN + `<= 5%` SN).
    pub fn dilution_fraction(&self, active_hosted_seats: usize, now: i64) -> f64 {
        if active_hosted_seats == 0 {
            return 0.0;
        }
        (self.non_sn_issued_365d(now) + self.sn_issued_365d(now)) as f64
            / active_hosted_seats as f64
    }

    /// Attempts to issue an Annual Mastery Free-Year voucher (burns `150,000 BP`).
    pub fn issue_mastery(
        &mut self,
        ledger: &mut Ledger,
        member: &MemberId,
        metrics: &FreeYearMetrics,
        year_epoch: &str,
        active_hosted_seats: usize,
        now: i64,
    ) -> Result<VoucherKind, EconError> {
        if metrics.weeks_at_98pct < 48
            || metrics.strikes_365d > 0
            || (metrics.rescues < 10 && metrics.pioneer_uploads < 5)
        {
            return Err(EconError::VoucherIneligible("mastery threshold not met"));
        }
        let kind = self.reserve_slot(member, false, active_hosted_seats, now)?;
        if let Err(err) = ledger.commit_voucher_burn(member, year_epoch, now) {
            self.rollback_slot(member, false, kind, now);
            return Err(err);
        }
        Ok(kind)
    }

    /// Attempts to issue a `0 BP` voucher for Seasonal Top `5%`.
    pub fn issue_seasonal(
        &mut self,
        member: &MemberId,
        active_hosted_seats: usize,
        now: i64,
    ) -> Result<VoucherKind, EconError> {
        self.reserve_slot(member, false, active_hosted_seats, now)
    }

    /// Attempts to issue a `0 BP` voucher for healthy Supernode Witness duty.
    pub fn issue_supernode_witness(
        &mut self,
        member: &MemberId,
        metrics: &FreeYearMetrics,
        active_hosted_seats: usize,
        now: i64,
    ) -> Result<VoucherKind, EconError> {
        if !metrics.is_supernode
            || metrics.witness_weeks_at_98pct < 48
            || metrics.strikes_365d > 0
            || metrics.exposure_e >= 0.50 * metrics.budget_b
        {
            return Err(EconError::VoucherIneligible(
                "supernode witness criteria not met",
            ));
        }
        self.reserve_slot(member, true, active_hosted_seats, now)
    }

    fn reserve_slot(
        &mut self,
        member: &MemberId,
        is_supernode_bucket: bool,
        active_hosted_seats: usize,
        now: i64,
    ) -> Result<VoucherKind, EconError> {
        let non_sn_cap = (active_hosted_seats as f64 * MAX_NON_SN_DILUTION_FRAC).floor() as usize;
        let sn_cap = (active_hosted_seats as f64 * MAX_SN_DILUTION_FRAC).floor() as usize;
        if is_supernode_bucket {
            if self.sn_issued_365d(now) >= sn_cap {
                return Err(EconError::VoucherIneligible(
                    "5% supernode dilution cap reached",
                ));
            }
        } else if self.non_sn_issued_365d(now) >= non_sn_cap {
            return Err(EconError::VoucherIneligible(
                "25% non-supernode dilution cap reached",
            ));
        }

        let state = self.members.entry(member.clone()).or_default();
        let kind = if state.self_used_365d(now) == 0 {
            state.self_free_years_claimed_at.push(now);
            VoucherKind::EarnedFreeYear
        } else if state.gift_used_365d(now) == 0 {
            state.gift_seats_issued_at.push(now);
            VoucherKind::GiftASeat
        } else {
            return Err(EconError::VoucherIneligible(
                "member reached 1 self + 1 gift voucher cap in 365d",
            ));
        };

        if is_supernode_bucket {
            self.sn_issued_at.push(now);
        } else {
            self.non_sn_issued_at.push(now);
        }
        Ok(kind)
    }

    fn rollback_slot(
        &mut self,
        member: &MemberId,
        is_supernode_bucket: bool,
        kind: VoucherKind,
        _now: i64,
    ) {
        if let Some(state) = self.members.get_mut(member) {
            match kind {
                VoucherKind::EarnedFreeYear => {
                    state.self_free_years_claimed_at.pop();
                }
                VoucherKind::GiftASeat => {
                    state.gift_seats_issued_at.pop();
                }
            }
        }
        if is_supernode_bucket {
            self.sn_issued_at.pop();
        } else {
            self.non_sn_issued_at.pop();
        }
    }

    /// Projects a [`FreeYearProgressView`] for UI/CLI checklists.
    pub fn progress_view(
        &self,
        ledger: &Ledger,
        member: &MemberId,
        metrics: &FreeYearMetrics,
        now: i64,
    ) -> FreeYearProgressView {
        let bp_balance_mbp = ledger.user_balance(member);
        let (self_used, gift_used) = self
            .members
            .get(member)
            .map(|s| (s.self_used_365d(now), s.gift_used_365d(now)))
            .unwrap_or((0, 0));
        let eligible_mastery = metrics.weeks_at_98pct >= 48
            && metrics.strikes_365d == 0
            && (metrics.rescues >= 10 || metrics.pioneer_uploads >= 5)
            && bp_balance_mbp >= VOUCHER_BURN_MBP;
        let eligible_supernode_witness = metrics.is_supernode
            && metrics.witness_weeks_at_98pct >= 48
            && metrics.strikes_365d == 0
            && metrics.exposure_e < 0.50 * metrics.budget_b;

        FreeYearProgressView {
            member_id: member.clone(),
            weeks_at_98pct: metrics.weeks_at_98pct,
            weeks_required: 48,
            bp_balance_mbp,
            bp_required_mbp: VOUCHER_BURN_MBP,
            rescues: metrics.rescues,
            rescues_required: 10,
            pioneer_uploads: metrics.pioneer_uploads,
            pioneer_required: 5,
            strikes_365d: metrics.strikes_365d,
            self_voucher_used_365d: self_used,
            gift_voucher_used_365d: gift_used,
            eligible_mastery,
            eligible_supernode_witness,
        }
    }
}

/// Read projection for UI/CLI Earned Free Year checklist.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FreeYearProgressView {
    pub member_id: MemberId,
    pub weeks_at_98pct: u32,
    pub weeks_required: u32,
    pub bp_balance_mbp: i64,
    pub bp_required_mbp: i64,
    pub rescues: u32,
    pub rescues_required: u32,
    pub pioneer_uploads: u32,
    pub pioneer_required: u32,
    pub strikes_365d: u8,
    pub self_voucher_used_365d: usize,
    pub gift_voucher_used_365d: usize,
    pub eligible_mastery: bool,
    pub eligible_supernode_witness: bool,
}

/// Parameters for the conservative hosted unit-economics model.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct EconomicsParams {
    pub total_swarm_seats: u64,
    pub hosted_share: f64,
    pub y2_retention: f64,
    pub free_dilution_frac: f64,
    pub fixed_infra_usd_per_yr: f64,
    pub variable_infra_usd_per_hosted_yr: f64,
    pub stripe_pct: f64,
    pub stripe_fixed_usd: f64,
}

impl Default for EconomicsParams {
    fn default() -> Self {
        Self {
            total_swarm_seats: 500,
            hosted_share: 0.80,
            y2_retention: 0.75,
            free_dilution_frac: MAX_TOTAL_DILUTION_FRAC,
            fixed_infra_usd_per_yr: 720.0,
            variable_infra_usd_per_hosted_yr: 1.20,
            stripe_pct: 0.029,
            stripe_fixed_usd: 0.30,
        }
    }
}

/// Computed unit-economics sensitivity snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct EconomicsReport {
    pub hosted_y1: u64,
    pub y1_gross_usd: f64,
    pub y1_net_usd: f64,
    pub hosted_y2_retained: u64,
    pub y2_gross_usd: f64,
    pub y2_net_usd: f64,
    /// Contribution margin before fixed annual infrastructure overhead.
    pub y2_contribution_margin: f64,
    /// Net margin after fixed annual infrastructure overhead (`$720/yr`).
    pub y2_net_margin: f64,
    pub blended_contribution_per_hosted_usd: f64,
    pub fixed_cost_breakeven_hosted_seats: u64,
}

/// Evaluates Year-1 / Year-2 net revenue, worst-case contribution margin, and breakeven seats.
pub fn compute_unit_economics(p: &EconomicsParams) -> EconomicsReport {
    let hosted_y1 = (p.total_swarm_seats as f64 * p.hosted_share).round() as u64;
    let mut y1_gross = 0.0;
    let mut y1_stripe = 0.0;
    for seat in 1..=hosted_y1 {
        let price = cohort_price_usd(seat, false, false) as f64;
        if price > 0.0 {
            y1_gross += price;
            y1_stripe += price * p.stripe_pct + p.stripe_fixed_usd;
        }
    }
    let y1_net = y1_gross
        - y1_stripe
        - p.fixed_infra_usd_per_yr
        - hosted_y1 as f64 * p.variable_infra_usd_per_hosted_yr;

    let hosted_y2 = (hosted_y1 as f64 * p.y2_retention).round() as u64;
    let paid_frac = (1.0 - p.free_dilution_frac.clamp(0.0, 1.0)).max(0.0);
    let stripe_per_20 = 20.0 * p.stripe_pct + p.stripe_fixed_usd;
    let net_per_paid_20 = 20.0 - stripe_per_20;
    let blended_contrib = paid_frac * net_per_paid_20 - p.variable_infra_usd_per_hosted_yr;

    let y2_gross = hosted_y2 as f64 * paid_frac * 20.0;
    let y2_stripe = hosted_y2 as f64 * paid_frac * stripe_per_20;
    let y2_var = hosted_y2 as f64 * p.variable_infra_usd_per_hosted_yr;
    let y2_net = y2_gross - y2_stripe - y2_var - p.fixed_infra_usd_per_yr;
    let y2_contribution_margin = if paid_frac * 20.0 > 0.0 {
        blended_contrib / (paid_frac * 20.0)
    } else {
        0.0
    };
    let y2_net_margin = if y2_gross > 0.0 {
        y2_net / y2_gross
    } else {
        0.0
    };
    let breakeven = if blended_contrib > 0.0 {
        (p.fixed_infra_usd_per_yr / blended_contrib).ceil() as u64
    } else {
        u64::MAX
    };

    EconomicsReport {
        hosted_y1,
        y1_gross_usd: y1_gross,
        y1_net_usd: y1_net,
        hosted_y2_retained: hosted_y2,
        y2_gross_usd: y2_gross,
        y2_net_usd: y2_net,
        y2_contribution_margin,
        y2_net_margin,
        blended_contribution_per_hosted_usd: blended_contrib,
        fixed_cost_breakeven_hosted_seats: breakeven,
    }
}
