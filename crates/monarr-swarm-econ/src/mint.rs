//! HnR retention obligations, Cryo-Freeze, `72h` outage-coalescing, 3-strike
//! recovery state machine (zero BP-to-strike buyouts), rank ladder, scarcity BP
//! minting with `/24`/`/48` subnet collapsing, Rescue Mission eligibility, and
//! `ObligationRadarView`.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::{
    EconError, MemberId, Rank, Standing, SubnetPrefix, MBP_PER_BP, SECS_PER_DAY, SECS_PER_HOUR,
};

pub const MIB: u64 = 1024 * 1024;
pub const GIB: u64 = 1024 * MIB;

/// Standard minimum torrent size for BP minting (`50 MiB`).
pub const MIN_MINT_SIZE_BYTES: u64 = 50 * MIB;

/// Audio/ebook minimum torrent size exception (`5 MiB`).
pub const MIN_AUDIO_EBOOK_SIZE_BYTES: u64 = 5 * MIB;

/// Per-user daily BP mint cap (`6,000 BP/day`).
pub const DAILY_USER_CAP_MBP: i64 = 6_000 * MBP_PER_BP;

/// Aggregate per-`/24`/`/48` subnet daily BP mint cap (`9,000 BP/day`).
pub const DAILY_SUBNET_CAP_MBP: i64 = 9_000 * MBP_PER_BP;

/// Bilateral upload bonus rate (`5 BP/GiB`).
pub const UPLOAD_BONUS_MBP_PER_GIB: i64 = 5 * MBP_PER_BP;

/// Outage-coalescing epoch duration (`72h`).
pub const OUTAGE_COALESCE_SECS: i64 = 72 * SECS_PER_HOUR;

/// Cryo-Freeze accrual (`21 d/yr = 1.75 d/mo`, banked cap `28 d`).
pub const FREEZE_DAYS_PER_YEAR: f64 = 21.0;
pub const FREEZE_DAYS_PER_MONTH: f64 = 1.75;
pub const FREEZE_BANK_CAP_DAYS: f64 = 28.0;
pub const FREEZE_EXTRA_MAX_DAYS_PER_YEAR: f64 = 14.0;
pub const FREEZE_EXTRA_PRICE_MBP: i64 = 2_500 * MBP_PER_BP;
pub const FREEZE_UNLOCK_TENURE_SECS: i64 = 14 * SECS_PER_DAY;
pub const FREEZE_COOLDOWN_SECS: i64 = 14 * SECS_PER_DAY;
pub const EMERGENCY_FREEZE_RETRO_SECS: i64 = 48 * SECS_PER_HOUR;
pub const EMERGENCY_FREEZE_MAX_DAYS: f64 = 7.0;
pub const EMERGENCY_FREEZE_COOLDOWN_SECS: i64 = 60 * SECS_PER_DAY;

/// 2-Phase PoS cold-HDD wake ceiling (`15s`) and burst ceiling (`1.2s`).
pub const POS_WAKE_MAX_MS: u64 = 15_000;
pub const POS_BURST_MAX_MS: u64 = 1_200;

/// Consecutive Phase-2 Merkle failures required for `Tier-1C`.
pub const TIER_1C_CONSECUTIVE_FAILS: u32 = 3;

/// Rescue spawn durability window (`48h` at `n_t <= 1`).
pub const RESCUE_MIN_SCARCE_SECS: i64 = 48 * SECS_PER_HOUR;
pub const RESCUE_MIN_AGE_SECS: i64 = 14 * SECS_PER_DAY;
pub const RESCUE_MIN_CROSS_COMPLETIONS: usize = 3;

/// Size-tiered HnR obligation parameters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HnrTerms {
    pub required_seed_secs: i64,
    pub completion_window_secs: i64,
    pub buffer_pass_price_mbp: i64,
}

/// Computes canonical HnR obligation terms for a release of `size_bytes`.
pub fn hnr_terms(size_bytes: u64) -> HnrTerms {
    if size_bytes < 5 * GIB {
        HnrTerms {
            required_seed_secs: 72 * SECS_PER_HOUR,
            completion_window_secs: 14 * SECS_PER_DAY,
            buffer_pass_price_mbp: 750 * MBP_PER_BP,
        }
    } else if size_bytes <= 30 * GIB {
        HnrTerms {
            required_seed_secs: 120 * SECS_PER_HOUR,
            completion_window_secs: 21 * SECS_PER_DAY,
            buffer_pass_price_mbp: 1_500 * MBP_PER_BP,
        }
    } else {
        HnrTerms {
            required_seed_secs: 168 * SECS_PER_HOUR,
            completion_window_secs: 30 * SECS_PER_DAY,
            buffer_pass_price_mbp: 3_000 * MBP_PER_BP,
        }
    }
}

/// Individual HnR obligation record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Obligation {
    pub infohash: String,
    pub size_bytes: u64,
    pub started_at: i64,
    pub deadline_at: i64,
    pub verified_seed_secs: i64,
    pub verified_upload_bytes: u64,
    pub buffer_pass_used: bool,
    pub cleared: bool,
    pub unsettled_debt: bool,
    pub waived_by_tombstone: bool,
}

impl Obligation {
    pub fn new(infohash: String, size_bytes: u64, started_at: i64) -> Self {
        let terms = hnr_terms(size_bytes);
        Self {
            infohash,
            size_bytes,
            started_at,
            deadline_at: started_at.saturating_add(terms.completion_window_secs),
            verified_seed_secs: 0,
            verified_upload_bytes: 0,
            buffer_pass_used: false,
            cleared: false,
            unsettled_debt: false,
            waived_by_tombstone: false,
        }
    }

    pub fn required_seed_secs(&self) -> i64 {
        hnr_terms(self.size_bytes).required_seed_secs
    }

    pub fn is_satisfied(&self) -> bool {
        self.cleared
            || self.waived_by_tombstone
            || self.verified_seed_secs >= self.required_seed_secs()
            || self.verified_upload_bytes >= self.size_bytes
    }

    /// Pre-emptive `+7d` window extension before default (never shrinks `T_req`).
    pub fn apply_buffer_pass(&mut self, now: i64) -> Result<i64, EconError> {
        if self.buffer_pass_used {
            return Err(EconError::NotPermitted(
                "buffer pass already used on torrent",
            ));
        }
        if self.unsettled_debt || now >= self.deadline_at {
            return Err(EconError::NotPermitted(
                "buffer pass only allowed pre-default",
            ));
        }
        if self.is_satisfied() {
            return Err(EconError::NotPermitted("obligation already satisfied"));
        }
        self.buffer_pass_used = true;
        self.deadline_at = self.deadline_at.saturating_add(7 * SECS_PER_DAY);
        Ok(hnr_terms(self.size_bytes).buffer_pass_price_mbp)
    }

    /// Advances verified PoS seed time and bilateral upload; clears early at `1.0x`.
    pub fn credit_progress(&mut self, add_seed_secs: i64, add_upload_bytes: u64) {
        self.verified_seed_secs = self.verified_seed_secs.saturating_add(add_seed_secs.max(0));
        self.verified_upload_bytes = self.verified_upload_bytes.saturating_add(add_upload_bytes);
        if self.is_satisfied() {
            self.cleared = true;
            self.unsettled_debt = false;
        }
    }
}

/// Cryo-Freeze balance and unlock-guard state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CryoFreezeState {
    pub banked_days: f64,
    pub extra_purchased_days_this_year: f64,
    pub active_until: Option<i64>,
    pub last_ended_at: Option<i64>,
    pub last_emergency_at: Option<i64>,
}

impl Default for CryoFreezeState {
    fn default() -> Self {
        Self {
            banked_days: FREEZE_DAYS_PER_MONTH,
            extra_purchased_days_this_year: 0.0,
            active_until: None,
            last_ended_at: None,
            last_emergency_at: None,
        }
    }
}

impl CryoFreezeState {
    pub fn is_active(&self, now: i64) -> bool {
        self.active_until.is_some_and(|until| now < until)
    }

    /// Accrues `1.75 d/mo` capped at `28 d`.
    pub fn accrue_months(&mut self, months: f64) {
        if months > 0.0 {
            self.banked_days =
                (self.banked_days + months * FREEZE_DAYS_PER_MONTH).min(FREEZE_BANK_CAP_DAYS);
        }
    }

    /// Activates standard Cryo-Freeze (enforces `>= 14d` tenure, `>= 1` cleared torrent, `14d` cooldown).
    pub fn activate(
        &mut self,
        days: f64,
        tenure_secs: i64,
        cleared_torrents: u32,
        now: i64,
    ) -> Result<i64, EconError> {
        if tenure_secs < FREEZE_UNLOCK_TENURE_SECS || cleared_torrents < 1 {
            return Err(EconError::CryoFreezeRejected(
                "requires >= 14d tenure and >= 1 cleared torrent",
            ));
        }
        if self
            .last_ended_at
            .is_some_and(|ended| now.saturating_sub(ended) < FREEZE_COOLDOWN_SECS)
        {
            return Err(EconError::CryoFreezeRejected(
                "14d cooldown between freezes",
            ));
        }
        if days <= 0.0 || days > self.banked_days {
            return Err(EconError::CryoFreezeRejected("insufficient freeze balance"));
        }
        let duration = (days * SECS_PER_DAY as f64).round() as i64;
        self.banked_days -= days;
        let until = now.saturating_add(duration);
        self.active_until = Some(until);
        self.last_ended_at = Some(until);
        Ok(until)
    }

    /// Activates `48h` retroactive `EMERGENCY_FREEZE` (`<= 7d`, `1x / 60d`).
    pub fn activate_emergency(
        &mut self,
        outage_started_at: i64,
        days: f64,
        tenure_secs: i64,
        cleared_torrents: u32,
        now: i64,
    ) -> Result<i64, EconError> {
        if tenure_secs < FREEZE_UNLOCK_TENURE_SECS || cleared_torrents < 1 {
            return Err(EconError::CryoFreezeRejected(
                "requires >= 14d tenure and >= 1 cleared torrent",
            ));
        }
        if now.saturating_sub(outage_started_at) > EMERGENCY_FREEZE_RETRO_SECS {
            return Err(EconError::CryoFreezeRejected(
                "emergency freeze retro window (48h) expired",
            ));
        }
        if self
            .last_emergency_at
            .is_some_and(|last| now.saturating_sub(last) < EMERGENCY_FREEZE_COOLDOWN_SECS)
        {
            return Err(EconError::CryoFreezeRejected(
                "emergency freeze limited to 1x per 60d",
            ));
        }
        let clamped_days = days.min(EMERGENCY_FREEZE_MAX_DAYS);
        if clamped_days <= 0.0 || clamped_days > self.banked_days {
            return Err(EconError::CryoFreezeRejected("insufficient freeze balance"));
        }
        let duration = (clamped_days * SECS_PER_DAY as f64).round() as i64;
        self.banked_days -= clamped_days;
        let until = outage_started_at.saturating_add(duration);
        self.active_until = Some(until);
        self.last_ended_at = Some(until);
        self.last_emergency_at = Some(now);
        Ok(until)
    }
}

/// Evaluates overdue obligations under the `72h` outage-coalescing invariant.
/// Simultaneous defaults within one `72h` epoch emit **at most `+1` `Tier1A` Strike**;
/// every defaulted torrent stays flagged `unsettled_debt = true`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OutageCoalescer {
    pub last_strike_epoch_start: Option<i64>,
}

impl OutageCoalescer {
    pub fn evaluate_defaults(
        &mut self,
        obligations: &mut [Obligation],
        now: i64,
        frozen: bool,
    ) -> u8 {
        if frozen {
            return 0;
        }
        let mut any_new_default = false;
        for ob in obligations.iter_mut() {
            if ob.is_satisfied() {
                ob.cleared = true;
                ob.unsettled_debt = false;
                continue;
            }
            if !ob.unsettled_debt && now >= ob.deadline_at {
                ob.unsettled_debt = true;
                any_new_default = true;
            }
        }
        if !any_new_default {
            return 0;
        }
        match self.last_strike_epoch_start {
            Some(start) if now.saturating_sub(start) < OUTAGE_COALESCE_SECS => 0,
            _ => {
                self.last_strike_epoch_start = Some(now);
                1
            }
        }
    }
}

/// Tracks 2-Phase PoS checks and Mystery-Shopper selective-service probes.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PosComplianceTracker {
    pub consecutive_phase2_fails: u32,
    pub storage_fault_pause_until: Option<i64>,
    pub mystery_shopper_fails: Vec<i64>,
}

impl PosComplianceTracker {
    /// Phase-1 wake (`<= 15s`) NEVER causes a Tier-1C strike (cold-HDD safe).
    /// Returns `true` iff a `Tier-1C` strike fires after `>= 3` consecutive Phase-2
    /// Merkle failures post `6h` Storage Fault Pause prompt.
    pub fn record_pos_result(&mut self, wake_ms: u64, phase2_merkle_ok: bool, now: i64) -> bool {
        if wake_ms > POS_WAKE_MAX_MS {
            // Wake timeout pauses accrual without issuing a Tier-1C strike.
            return false;
        }
        if phase2_merkle_ok {
            self.consecutive_phase2_fails = 0;
            self.storage_fault_pause_until = None;
            return false;
        }
        self.consecutive_phase2_fails += 1;
        if self.consecutive_phase2_fails == 1 && self.storage_fault_pause_until.is_none() {
            self.storage_fault_pause_until = Some(now.saturating_add(6 * SECS_PER_HOUR));
            return false;
        }
        let pause_elapsed = self
            .storage_fault_pause_until
            .is_some_and(|until| now >= until);
        self.consecutive_phase2_fails >= TIER_1C_CONSECUTIVE_FAILS && pause_elapsed
    }

    /// Evaluates whether `>= 2` cross-subtree and cross-`/24`/`/48` choke reports
    /// justify launching a Mystery-Shopper probe.
    pub fn should_launch_mystery_shopper(reports: &[(MemberId, SubnetPrefix, u64)]) -> bool {
        let mut subtrees = BTreeSet::new();
        let mut subnets = BTreeSet::new();
        for (subtree, subnet, zero_block_secs) in reports {
            if *zero_block_secs >= 120 {
                subtrees.insert(subtree);
                subnets.insert(subnet);
            }
        }
        subtrees.len() >= 2 && subnets.len() >= 2
    }

    /// Records a Mystery-Shopper failure while the peer is passing PoS.
    /// Failing `>= 2` times in `24h` voids epoch PoS/BP and returns `true` (`Tier-2`).
    pub fn record_mystery_shopper_fail(&mut self, now: i64) -> bool {
        let cutoff = now.saturating_sub(SECS_PER_DAY);
        self.mystery_shopper_fails.retain(|&t| t >= cutoff);
        self.mystery_shopper_fails.push(now);
        self.mystery_shopper_fails.len() >= 2
    }
}

/// 3-strike recovery state machine (explicitly forbids direct BP-to-strike buyouts).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StrikeState {
    pub strikes: u8,
    pub restricted: bool,
    pub clean_since: Option<i64>,
    pub rescues_since_strike: u32,
    pub reauth_timestamps: Vec<i64>,
    pub reauth_cooldown_until: Option<i64>,
}

impl StrikeState {
    pub fn standing(&self) -> Standing {
        Standing::from_strikes(self.strikes, self.restricted)
    }

    pub fn add_strikes(&mut self, delta: u8, now: i64) {
        if delta == 0 {
            return;
        }
        self.strikes = self.strikes.saturating_add(delta).min(3);
        self.clean_since = Some(now);
        self.rescues_since_strike = 0;
    }

    /// Attempts natural decay for `S=1` (`30d` or `14d + 1 Rescue`) and `S=2` (`45d` or `21d + 2 Rescues`).
    /// `S=3` NEVER auto-decays.
    pub fn try_decay(&mut self, unsettled_debt_count: usize, now: i64) -> bool {
        if unsettled_debt_count > 0 || self.strikes == 0 || self.strikes >= 3 {
            return false;
        }
        let clean_secs = self
            .clean_since
            .map(|t| now.saturating_sub(t).max(0))
            .unwrap_or(0);
        let decayed = match self.strikes {
            1 => {
                clean_secs >= 30 * SECS_PER_DAY
                    || (clean_secs >= 14 * SECS_PER_DAY && self.rescues_since_strike >= 1)
            }
            2 => {
                clean_secs >= 45 * SECS_PER_DAY
                    || (clean_secs >= 21 * SECS_PER_DAY && self.rescues_since_strike >= 2)
            }
            _ => false,
        };
        if decayed {
            self.strikes -= 1;
            self.clean_since = Some(now);
            self.rescues_since_strike = 0;
        }
        decayed
    }

    /// Reauthorizes an `S=3` quarantined member back to `S=2` after clearing debt.
    /// `3rd+` reauth in `365d` requires `2-of-N` Supernode quorum (`quorum_approved = true`).
    pub fn reauthorize_s3(
        &mut self,
        debt_cleared: bool,
        quorum_approved: bool,
        now: i64,
    ) -> Result<(), EconError> {
        if self.strikes < 3 {
            return Err(EconError::NotPermitted("member is not at S=3"));
        }
        if !debt_cleared {
            return Err(EconError::NotPermitted(
                "must clear existing debt or complete 14d SEED_ONLY uptime pledge",
            ));
        }
        let cutoff = now.saturating_sub(365 * SECS_PER_DAY);
        let count_365 = self
            .reauth_timestamps
            .iter()
            .filter(|&&t| t >= cutoff)
            .count();
        if count_365 >= 2 && !quorum_approved {
            return Err(EconError::NotPermitted(
                "3rd reauthorization in 365d requires 2-of-N Supernode quorum",
            ));
        }
        self.strikes = 2;
        self.clean_since = Some(now);
        self.rescues_since_strike = 0;
        self.reauth_timestamps.push(now);
        self.reauth_cooldown_until = Some(now.saturating_add(14 * SECS_PER_DAY));
        Ok(())
    }
}

/// Metrics used to evaluate a member's organic rank ladder position.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct RankMetrics {
    pub tenure_secs: i64,
    pub cleared_torrents: u32,
    pub verified_pos_hours: f64,
    pub active_footprint_gib: f64,
    pub rolling_retention: f64,
    pub rescues: u32,
    pub accepted_uploads: u32,
    pub current_strikes: u8,
    pub strikes_in_180d: u8,
}

/// Computes canonical organic rank (`Initiate`..`Vanguard`).
pub fn compute_rank(m: &RankMetrics) -> Rank {
    if m.current_strikes > 0 {
        return Rank::Initiate;
    }
    if m.tenure_secs >= 180 * SECS_PER_DAY
        && m.verified_pos_hours >= 75_000.0
        && m.rescues >= 15
        && m.rolling_retention >= 0.95
        && m.strikes_in_180d == 0
    {
        return Rank::Vanguard;
    }
    if m.tenure_secs >= 90 * SECS_PER_DAY
        && m.verified_pos_hours >= 20_000.0
        && m.rescues >= 5
        && (m.accepted_uploads >= 3 || m.active_footprint_gib >= 1024.0)
    {
        return Rank::Sentinel;
    }
    if m.tenure_secs >= 45 * SECS_PER_DAY
        && m.cleared_torrents >= 25
        && (m.active_footprint_gib >= 250.0 || m.verified_pos_hours >= 5_000.0)
        && m.rolling_retention >= 0.90
    {
        return Rank::Archivist;
    }
    if m.tenure_secs >= 14 * SECS_PER_DAY
        && m.cleared_torrents >= 5
        && m.verified_pos_hours >= 500.0
    {
        return Rank::Seeder;
    }
    Rank::Initiate
}

/// A verified completion witness record used for demand-gated scarcity and Rescue spawn checks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompletionRecord {
    pub subtree_anchor: MemberId,
    pub subnet: SubnetPrefix,
}

/// Parameters for computing one torrent's hourly PoS-verified BP yield.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MintInput {
    pub infohash: String,
    pub size_bytes: u64,
    pub is_audio_or_ebook: bool,
    /// Distinct seeder subnets currently holding the torrent (collapsed to `/24`/`/48`).
    pub seeder_subnets: Vec<SubnetPrefix>,
    /// Distinct completion records for demand-gated scarcity.
    pub completions: Vec<CompletionRecord>,
    /// True if this release satisfied a verified escrowed Request.
    pub fulfilled_verified_request: bool,
    /// Seed age in days for bounded longevity multiplier.
    pub seed_age_days: f64,
    pub is_swarm_original: bool,
    pub is_active_rescue_30d: bool,
    /// Prior seeder within `30d` claiming rescue bonus (capped at `20%` boost).
    pub prior_seeder_30d: bool,
}

/// Counts effective seeders `n_t` after collapsing peers sharing a `/24` or `/48`.
pub fn collapsed_seeder_count(subnets: &[SubnetPrefix]) -> usize {
    let unique: BTreeSet<&SubnetPrefix> = subnets.iter().collect();
    unique.len()
}

/// Returns whether completions satisfy the hardened cross-subtree + cross-subnet demand gate.
pub fn cross_demand_count(completions: &[CompletionRecord], min_distinct: usize) -> bool {
    let subtrees: BTreeSet<&MemberId> = completions.iter().map(|c| &c.subtree_anchor).collect();
    let subnets: BTreeSet<&SubnetPrefix> = completions.iter().map(|c| &c.subnet).collect();
    completions.len() >= min_distinct && subtrees.len() >= 2 && subnets.len() >= 2
}

/// Concave size factor `clamp((size / GiB)^0.65, 0.15, 12.0)`.
pub fn size_factor(size_bytes: u64) -> f64 {
    let gib = size_bytes as f64 / GIB as f64;
    gib.powf(0.65).clamp(0.15, 12.0)
}

/// Hourly rescue supplement for one whole, reviewed edition. The supply
/// count is frozen at acceptance. This excludes ordinary earnings and is
/// independent of upload volume, publisher, rank and legacy multipliers.
pub fn rescue_supplement_mbp_per_hour(
    size_bytes: u64,
    is_audio_or_ebook: bool,
    verified_at_acceptance: u32,
) -> i64 {
    let floor = if is_audio_or_ebook {
        MIN_AUDIO_EBOOK_SIZE_BYTES
    } else {
        MIN_MINT_SIZE_BYTES
    };
    if size_bytes < floor {
        return 0;
    }
    let extra_units = 5u32.saturating_sub(verified_at_acceptance.max(1));
    (250.0 * f64::from(extra_units) * size_factor(size_bytes)).round() as i64
}

/// Split one reviewed edition's hourly supplement by real bytes, in input order.
/// Supply each canonical episode ID once, excluding padding and aliases. Invalid
/// coverage returns `None`. A valid edition can have a zero rate.
pub fn rescue_edition_shares_mbp_per_hour(
    files: &[(&str, u64)],
    audio_or_ebook: bool,
    verified_at_acceptance: u32,
) -> Option<Vec<i64>> {
    let mut ids = BTreeSet::new();
    let mut total = 0u64;
    for &(id, bytes) in files {
        if id.is_empty() || id.trim() != id || bytes == 0 || !ids.insert(id) {
            return None;
        }
        total = total.checked_add(bytes)?;
    }
    if total == 0 || total > 2 * 1024 * GIB {
        return None;
    }
    let rate = rescue_supplement_mbp_per_hour(total, audio_or_ebook, verified_at_acceptance);
    if rate == 0 {
        return Some(vec![0; files.len()]);
    }

    let rate = u128::try_from(rate).ok()?;
    let total = u128::from(total);
    let mut remaining = rate;
    let mut shares = Vec::with_capacity(files.len());
    let mut remainders = Vec::with_capacity(files.len());
    for (index, &(id, bytes)) in files.iter().enumerate() {
        let weighted = rate * u128::from(bytes);
        let whole = weighted / total;
        shares.push(i64::try_from(whole).ok()?);
        remaining -= whole;
        remainders.push((std::cmp::Reverse(weighted % total), id, index));
    }
    // Largest remainder first. The canonical ID breaks ties consistently
    // across alternate pack layouts, regardless of their file ordering.
    remainders.sort_unstable();
    for (_, _, index) in remainders
        .into_iter()
        .take(usize::try_from(remaining).ok()?)
    {
        shares[index] += 1;
    }
    Some(shares)
}

#[test]
fn rescue_edition_shares_preserve_one_season_rate_under_reordering() {
    let mut files = [
        "e01", "e02", "e03", "e04", "e05", "e06", "e07", "e08", "e09", "e10",
    ]
    .map(|id| (id, GIB));
    let shares = rescue_edition_shares_mbp_per_hour(&files, false, 4).unwrap();
    assert_eq!(shares, [112, 112, 112, 112, 112, 112, 112, 111, 111, 111]);
    assert_eq!(shares.iter().sum::<i64>() * 24, 26_808);
    for holders in 0..=5 {
        let mut expected = rescue_edition_shares_mbp_per_hour(&files, false, holders).unwrap();
        assert_eq!(
            expected.iter().sum::<i64>(),
            rescue_supplement_mbp_per_hour(10 * GIB, false, holders)
        );
        files.rotate_left(3);
        expected.rotate_left(3);
        assert_eq!(
            rescue_edition_shares_mbp_per_hour(&files, false, holders),
            Some(expected)
        );
    }
}

#[test]
fn rescue_edition_shares_use_largest_remainder_and_edition_limits() {
    let split = |files: &[(&str, u64)], audio, holders| {
        rescue_edition_shares_mbp_per_hour(files, audio, holders).unwrap()
    };
    // At 250 mBP/h, the 0.75 remainder beats 0.25 despite the ID order.
    let uneven = [("a", GIB / 8), ("c", 3 * GIB / 8), ("b", GIB / 2)];
    assert_eq!(split(&uneven, false, 4), [31, 94, 125]);
    assert_eq!(split(&uneven, false, 5), [0, 0, 0]);
    assert_eq!(
        split(&[("a", 25 * MIB), ("b", 25 * MIB)], false, 4),
        [19, 19]
    );
    let small = [("a", 4 * MIB), ("b", MIB)];
    assert_eq!(split(&small, false, 1), [0, 0]);
    assert_eq!(split(&small, true, 1), [120, 30]);
    assert_eq!(
        split(&[("a", 1536 * GIB), ("b", 512 * GIB)], false, 0),
        [9000, 3000]
    );
}

#[test]
fn rescue_edition_shares_reject_invalid_coverage_even_when_unpaid() {
    for invalid in [
        &[][..],
        &[("", GIB)],
        &[(" ", GIB)],
        &[("a", 0)],
        &[("a", GIB), ("a", 2 * GIB)],
        &[("a", 2 * 1024 * GIB), ("b", 1)],
        &[("a", u64::MAX), ("b", 1)],
    ] {
        assert_eq!(rescue_edition_shares_mbp_per_hour(invalid, false, 5), None);
    }
}

#[test]
fn rescue_supplement_uses_the_locked_tier_and_rounds_once_per_edition() {
    for (h, expected) in [4467, 4467, 3350, 2233, 1117, 0, 0].into_iter().enumerate() {
        assert_eq!(
            rescue_supplement_mbp_per_hour(10 * GIB, false, h as u32),
            expected
        );
    }
    assert_eq!(rescue_supplement_mbp_per_hour(49 * MIB, false, 1), 0);
    assert_eq!(rescue_supplement_mbp_per_hour(5 * MIB, true, 1), 150);
    assert_eq!(rescue_supplement_mbp_per_hour(4 * MIB, true, 1), 0);
    assert_eq!(rescue_supplement_mbp_per_hour(u64::MAX, false, 0), 12_000);
}

/// Demand-gated scarcity factor using `/24`/`/48`-collapsed `n_t` and cross-subtree `c_t`.
pub fn scarcity_factor(input: &MintInput) -> f64 {
    let n_t = collapsed_seeder_count(&input.seeder_subnets).max(1);
    let demand_unlocked =
        input.fulfilled_verified_request || cross_demand_count(&input.completions, 2);
    if !demand_unlocked {
        return if input.completions.is_empty() {
            0.25
        } else {
            0.75
        };
    }
    match n_t {
        1 => 4.00,
        2 => 2.50,
        n => (2.00 / ((n - 1) as f64).sqrt()).max(0.25),
    }
}

/// Bounded longevity factor `min(2.75, 1.0 + 0.5 * ln(1 + days / 14))`.
pub fn longevity_factor(seed_age_days: f64) -> f64 {
    (1.0 + 0.5 * (1.0 + seed_age_days.max(0.0) / 14.0).ln()).min(2.75)
}

/// Anti-whale torrent rank taper (`rank_idx` is 0-indexed descending by base yield).
pub fn whale_taper(rank_idx: usize) -> f64 {
    match rank_idx {
        0..=149 => 1.0,
        150..=399 => 0.5,
        400..=999 => 0.15,
        _ => 0.0,
    }
}

/// Computes raw hourly BP yield in `mBP` before taper and daily caps.
pub fn compute_hourly_base_mbp(input: &MintInput) -> i64 {
    let floor = if input.is_audio_or_ebook {
        MIN_AUDIO_EBOOK_SIZE_BYTES
    } else {
        MIN_MINT_SIZE_BYTES
    };
    if input.size_bytes < floor {
        return 0;
    }
    let f_size = size_factor(input.size_bytes);
    let f_scarcity = scarcity_factor(input);
    let f_long = longevity_factor(input.seed_age_days);
    let f_origin = if input.is_swarm_original { 1.25 } else { 1.0 };
    let f_rescue = if input.is_active_rescue_30d {
        if input.prior_seeder_30d {
            1.10 // 20% of the +0.50 rescue boost.
        } else {
            1.50
        }
    } else {
        1.0
    };
    let bp = 0.25 * f_size * f_scarcity * f_long * f_origin * f_rescue;
    (bp * MBP_PER_BP as f64).round().max(0.0) as i64
}

/// Computes daily minted `mBP` per user and per `/24`/`/48` subnet with taper and hard caps.
pub fn apply_daily_mint_caps(
    user_subnets: &BTreeMap<MemberId, SubnetPrefix>,
    user_torrents: &BTreeMap<MemberId, Vec<i64>>,
) -> (BTreeMap<MemberId, i64>, BTreeMap<SubnetPrefix, i64>) {
    let mut subnet_totals: BTreeMap<SubnetPrefix, i64> = BTreeMap::new();
    let mut user_awarded: BTreeMap<MemberId, i64> = BTreeMap::new();

    for (member, yields) in user_torrents {
        let mut sorted = yields.clone();
        sorted.sort_unstable_by(|a, b| b.cmp(a));
        let mut sum: i64 = 0;
        for (idx, base) in sorted.into_iter().enumerate() {
            let tapered = (base as f64 * whale_taper(idx)).round() as i64;
            sum = sum.saturating_add(tapered);
        }
        let user_capped = sum.min(DAILY_USER_CAP_MBP);
        if let Some(subnet) = user_subnets.get(member) {
            let sub_used = subnet_totals.get(subnet).copied().unwrap_or(0);
            let remaining = (DAILY_SUBNET_CAP_MBP - sub_used).max(0);
            let granted = user_capped.min(remaining);
            subnet_totals.insert(subnet.clone(), sub_used + granted);
            user_awarded.insert(member.clone(), granted);
        } else {
            user_awarded.insert(member.clone(), user_capped);
        }
    }

    (user_awarded, subnet_totals)
}

/// Bilateral upload bonus (`5 BP/GiB`), capped at `1.0x torrent_size_bytes` per `(u, v, infohash)`.
pub fn bilateral_upload_bonus_mbp(
    verified_bytes: u64,
    torrent_size_bytes: u64,
    already_credited_bytes: u64,
) -> (i64, u64) {
    let remaining_cap = torrent_size_bytes.saturating_sub(already_credited_bytes);
    let billable = verified_bytes.min(remaining_cap);
    let mbp = ((billable as f64 / GIB as f64) * UPLOAD_BONUS_MBP_PER_GIB as f64).round() as i64;
    (mbp, billable)
}

/// Candidate torrent metadata for Witness Endangered Queue Rescue eligibility.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RescueCandidate {
    pub infohash: String,
    pub age_secs: i64,
    pub scarce_duration_secs: i64,
    pub seeder_subnets: Vec<SubnetPrefix>,
    pub completions: Vec<CompletionRecord>,
    pub uploader_subtree: MemberId,
    pub uploader_subnet: SubnetPrefix,
    pub recent_seeder_subtrees_60d: Vec<MemberId>,
    pub recent_seeder_subnets_60d: Vec<SubnetPrefix>,
}

/// Checks whether a torrent qualifies to spawn into the Witness Endangered Queue.
pub fn is_rescue_spawn_eligible(c: &RescueCandidate) -> bool {
    collapsed_seeder_count(&c.seeder_subnets) <= 1
        && c.age_secs >= RESCUE_MIN_AGE_SECS
        && c.scarce_duration_secs >= RESCUE_MIN_SCARCE_SECS
        && cross_demand_count(&c.completions, RESCUE_MIN_CROSS_COMPLETIONS)
}

/// Checks whether `member` may credit a Rescue Mission toward `S=1`/`S=2` strike redemption.
pub fn is_rescue_redemption_eligible(
    c: &RescueCandidate,
    member_standing: Standing,
    member_subtree: &MemberId,
    member_subnet: &SubnetPrefix,
    in_witness_endangered_queue: bool,
) -> bool {
    if !in_witness_endangered_queue || !is_rescue_spawn_eligible(c) {
        return false;
    }
    if !member_standing.can_grab_new() {
        return false;
    }
    if &c.uploader_subtree == member_subtree || &c.uploader_subnet == member_subnet {
        return false;
    }
    if c.recent_seeder_subtrees_60d.contains(member_subtree)
        || c.recent_seeder_subnets_60d.contains(member_subnet)
    {
        return false;
    }
    true
}

/// Countdown entry in [`ObligationRadarView`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObligationCountdown {
    pub infohash: String,
    pub remaining_secs: i64,
    pub amber_24h: bool,
    pub amber_12h: bool,
    pub amber_2h: bool,
    pub unsettled_debt: bool,
}

/// Read projection surfacing live HnR countdowns, amber thresholds, and slots.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ObligationRadarView {
    pub member_id: MemberId,
    pub standing: Standing,
    pub active_slots_used: u32,
    pub active_slots_cap: u32,
    pub unsettled_debt_count: usize,
    pub offline_gt_12h_with_debt: bool,
    pub cryo_freeze_active: bool,
    pub cryo_freeze_days_remaining: f64,
    pub obligations: Vec<ObligationCountdown>,
}

/// Builds an [`ObligationRadarView`] from current member obligations.
pub fn obligation_radar_view(
    member_id: MemberId,
    rank: Rank,
    strikes: &StrikeState,
    freeze: &CryoFreezeState,
    obligations: &[Obligation],
    offline_secs: i64,
    now: i64,
) -> ObligationRadarView {
    let standing = strikes.standing();
    let mut countdowns = Vec::new();
    let mut unsettled_debt_count = 0usize;
    let mut active_slots_used = 0u32;

    for ob in obligations {
        if ob.cleared || ob.waived_by_tombstone {
            continue;
        }
        active_slots_used += 1;
        if ob.unsettled_debt {
            unsettled_debt_count += 1;
        }
        let remaining = ob.deadline_at.saturating_sub(now);
        countdowns.push(ObligationCountdown {
            infohash: ob.infohash.clone(),
            remaining_secs: remaining,
            amber_24h: remaining <= 24 * SECS_PER_HOUR,
            amber_12h: remaining <= 12 * SECS_PER_HOUR,
            amber_2h: remaining <= 2 * SECS_PER_HOUR,
            unsettled_debt: ob.unsettled_debt,
        });
    }

    ObligationRadarView {
        member_id,
        standing,
        active_slots_used,
        active_slots_cap: rank.effective_hnr_slots(standing),
        unsettled_debt_count,
        offline_gt_12h_with_debt: offline_secs > 12 * SECS_PER_HOUR && unsettled_debt_count > 0,
        cryo_freeze_active: freeze.is_active(now),
        cryo_freeze_days_remaining: freeze.banked_days,
        obligations: countdowns,
    }
}
