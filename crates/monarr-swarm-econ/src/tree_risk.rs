//! Recursive cluster tree risk propagation (`depth = 0..=4`), local collapse,
//! invites-only `SubtreeFreezeOrder`, adoption anti-padding, and dynasty /
//! Shepherd dividend rules.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::{
    EconError, MemberId, Rank, Standing, SubnetPrefix, SubtreeFreezeState, ViolationKind,
    MAX_TREE_DEPTH, MBP_PER_BP, SECS_PER_DAY, SECS_PER_HOUR,
};

/// Rolling risk evaluation window (`180d`).
pub const RISK_WINDOW_SECS: i64 = 180 * SECS_PER_DAY;

/// Damping factor applied to child subtree emission `E_c`.
pub const DAMPING_GAMMA: f64 = 0.5;

/// Single-node cap for non-leak strikes.
pub const C_NODE_NON_LEAK: f64 = 1.5;

/// Single-node cap when the node has a probation Tier-3 breach in window.
pub const C_NODE_PROBATION_T3: f64 = 3.0;

/// Single-branch emission cap for non-leak (or `< 2` probation T3) subtrees.
pub const C_BRANCH_NON_LEAK: f64 = 2.0;

/// Single-branch emission cap when `>= 2` probation Tier-3 breaches occur inside the subtree.
pub const C_BRANCH_MULTI_T3: f64 = 3.0;

/// Amber circuit-breaker threshold (`E_u >= 0.70 * B_u`).
pub const AMBER_PAUSE_RATIO: f64 = 0.70;

/// Hysteresis resume threshold (`E_u < 0.60 * B_u`).
pub const AMBER_RESUME_RATIO: f64 = 0.60;

/// Healthy invite drip threshold (`E_u < 0.50 * B_u`).
pub const DRIP_HEALTHY_RATIO: f64 = 0.50;

/// Initial `SubtreeFreezeOrder` hold (`72h`).
pub const FREEZE_INITIAL_SECS: i64 = 72 * SECS_PER_HOUR;

/// Maximum total duration after single Witness Quorum renewal (`14d`).
pub const FREEZE_RENEWED_TOTAL_SECS: i64 = 14 * SECS_PER_DAY;

/// Max `SubtreeFreezeOrder`s per Cluster Supernode in a rolling `30d` window.
pub const FREEZE_MAX_PER_30D: usize = 2;

/// Rolling window for freeze issuance rate limit (`30d`).
pub const FREEZE_RATE_WINDOW_SECS: i64 = 30 * SECS_PER_DAY;

/// Collateral `RESTRICTED_ACCESS` adoption window (`60d`).
pub const ADOPTION_WINDOW_SECS: i64 = 60 * SECS_PER_DAY;

/// Maturity window before adopted members count toward `N_u^eff` (`90d`).
pub const ADOPTION_MATURITY_SECS: i64 = 90 * SECS_PER_DAY;

/// Minimum clean tenure to qualify as a `0.25` risk-weight adopted veteran (`180d`).
pub const CLEAN_VETERAN_MIN_AGE_SECS: i64 = 180 * SECS_PER_DAY;

/// Maximum clean-veteran adoptions per Supernode per rolling `30d`.
pub const MAX_VETERAN_ADOPTIONS_PER_30D: usize = 10;

/// Recruiter invite-capability cooldown after collapse/demotion (`180d`).
pub const COLLAPSE_COOLDOWN_SECS: i64 = 180 * SECS_PER_DAY;

/// Grab probation after collapse/demotion (`30d`).
pub const GRAB_PROBATION_SECS: i64 = 30 * SECS_PER_DAY;

/// Dynasty / Mentor BP dividend per clean `90d` direct `Seeder` graduation (`+1,000 BP`).
pub const DYNASTY_DIVIDEND_MBP: i64 = 1_000 * MBP_PER_BP;

/// Number of clean graduations per bonus invite slot.
pub const DYNASTY_GRADS_PER_SLOT: u32 = 3;

/// Maximum Dynasty BP dividends per recruiter per rolling `180d`.
pub const DYNASTY_MAX_BP_DIVIDENDS_180D: usize = 6;

/// Maximum Dynasty bonus invite slots per recruiter per rolling `180d`.
pub const DYNASTY_MAX_SLOTS_180D: usize = 2;

/// Minimum verified PoS hours required for `Seeder` graduation dividend.
pub const SEEDER_MIN_POS_HOURS: f64 = 500.0;

/// Minimum cleared HnR torrents required for `Seeder` graduation dividend.
pub const SEEDER_MIN_CLEARED_TORRENTS: u32 = 5;

/// Shepherd bonus per adopted clean veteran completing `30` clean days (`+1,500 BP`).
pub const SHEPHERD_BONUS_MBP: i64 = 1_500 * MBP_PER_BP;

/// Clean days required post-adoption before Shepherd bonus pays out.
pub const SHEPHERD_CLEAN_DAYS_SECS: i64 = 30 * SECS_PER_DAY;

/// Max Shepherd bonuses per Cluster Supernode per rolling `180d`.
pub const SHEPHERD_MAX_PER_SN_180D: usize = 5;

/// Per-member Shepherd bonus cooldown (`365d`).
pub const SHEPHERD_MEMBER_COOLDOWN_SECS: i64 = 365 * SECS_PER_DAY;

/// Invite quota configuration for a given role/rank.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct InviteQuota {
    pub start_slots: u32,
    pub drip_cadence_days: Option<u32>,
    pub bank_cap: u32,
    pub active_direct_cap: Option<u32>,
}

/// Returns the canonical invite quota for a member's depth, rank, tenure, and role.
pub fn invite_quota(depth: u8, is_supernode: bool, rank: Rank, tenure_secs: i64) -> InviteQuota {
    if depth >= MAX_TREE_DEPTH {
        return InviteQuota {
            start_slots: 0,
            drip_cadence_days: None,
            bank_cap: 0,
            active_direct_cap: Some(0),
        };
    }
    if is_supernode && depth == 0 {
        return InviteQuota {
            start_slots: 3,
            drip_cadence_days: Some(30),
            bank_cap: 5,
            active_direct_cap: None,
        };
    }
    match rank {
        Rank::Vanguard => InviteQuota {
            start_slots: 1,
            drip_cadence_days: Some(30),
            bank_cap: 4,
            active_direct_cap: Some(25),
        },
        Rank::Sentinel => InviteQuota {
            start_slots: 1,
            drip_cadence_days: Some(45),
            bank_cap: 3,
            active_direct_cap: Some(15),
        },
        Rank::Archivist if tenure_secs >= 45 * SECS_PER_DAY => InviteQuota {
            start_slots: 1,
            drip_cadence_days: Some(60),
            bank_cap: 2,
            active_direct_cap: Some(5),
        },
        _ => InviteQuota {
            start_slots: 0,
            drip_cadence_days: None,
            bank_cap: 0,
            active_direct_cap: Some(0),
        },
    }
}

/// Recorded strike or violation within a member's history.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StrikeRecord {
    pub id: String,
    pub kind: ViolationKind,
    pub occurred_at: i64,
    /// Member's tenure in whole days at the time the strike occurred.
    pub member_age_days_at_strike: i64,
    /// True if the parent proactively revoked the nominee *before* `S = 1` finalized.
    pub proactive_pre_s1: bool,
    /// Timestamp if parent revoked this nominee early after `S = 1` (eligible for 1x/180d 50% discount).
    pub early_pruned_at: Option<i64>,
}

impl StrikeRecord {
    pub fn severity(&self) -> f64 {
        self.kind.severity()
    }

    pub fn is_probation_t3(&self) -> bool {
        self.kind.is_tier3() && self.member_age_days_at_strike <= 90
    }
}

/// Reason a recruiter collapsed locally or a Cluster Supernode was demoted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CollapseTrigger {
    /// `T-A`: `K_u >= 3` affected direct children AND `E_u > B_u`.
    TriggerA,
    /// `T-B`: `>= 2` distinct probation descendants (across `>= 2` direct children) hit Tier-3 in `180d`.
    TriggerB,
    /// `T-C`: Personal `S = 3` or personal Tier-3 breach in `180d`.
    TriggerC,
}

/// Node record stored inside [`ClusterTree`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TreeNode {
    pub id: MemberId,
    pub depth: u8,
    pub cluster_anchor: MemberId,
    pub parent: Option<MemberId>,
    /// Exact lineage path from Cluster Supernode (`lineage_path.len() == depth`).
    pub lineage_path: Vec<MemberId>,
    pub children: Vec<MemberId>,
    pub is_supernode: bool,
    pub rank: Rank,
    pub subnet: SubnetPrefix,
    pub joined_at: i64,
    pub current_strikes: u8,
    pub restricted_access: bool,
    pub adoption_window_expires_at: Option<i64>,
    pub adopted_at: Option<i64>,
    pub adopted_as_clean_veteran: bool,
    pub previous_supernode: Option<MemberId>,
    pub invite_slots: u32,
    pub amber_paused: bool,
    pub collapse_cooldown_until: Option<i64>,
    pub grab_probation_until: Option<i64>,
    pub pending_witness_audit: bool,
    pub cleared_torrents: u32,
    pub verified_pos_hours: f64,
    /// Snapshot of damped emission retained for `180d` after local collapse so
    /// severing descendants never erases a parent Supernode's rolling risk debt.
    pub collapsed_emission_snapshot: Option<(i64, f64, usize)>,
    pub strikes: Vec<StrikeRecord>,
}

impl TreeNode {
    pub fn standing(&self) -> Standing {
        Standing::from_strikes(self.current_strikes, self.restricted_access)
    }

    pub fn tenure_secs(&self, now: i64) -> i64 {
        now.saturating_sub(self.joined_at).max(0)
    }

    pub fn tenure_days(&self, now: i64) -> i64 {
        self.tenure_secs(now) / SECS_PER_DAY
    }

    /// Computes age-decay risk weight `w_age(x)` at timestamp `now`.
    pub fn w_age(&self, now: i64) -> f64 {
        let tenure_d = self.tenure_days(now);
        if let Some(adopted_at) = self.adopted_at {
            let days_since_adopt = now.saturating_sub(adopted_at).max(0) / SECS_PER_DAY;
            if self.adopted_as_clean_veteran {
                if tenure_d > 365 {
                    return 0.15;
                }
                return 0.25;
            }
            if days_since_adopt <= 90 {
                return 1.00;
            }
        }
        if tenure_d <= 90 {
            1.00
        } else if tenure_d <= 365 {
            0.50
        } else {
            0.15
        }
    }

    /// Returns whether this node counts as an adopted member mature for `N_u^eff` (`>= 90d`).
    pub fn is_mature_adopted(&self, now: i64) -> bool {
        self.adopted_at
            .is_some_and(|at| now.saturating_sub(at) >= ADOPTION_MATURITY_SECS)
    }
}

/// Evaluation metrics for a single node at a point in time.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NodeRiskEval {
    pub member_id: MemberId,
    pub depth: u8,
    pub self_nominated_count: usize,
    pub adopted_mature_count: usize,
    pub effective_cohort: usize,
    pub r_self: f64,
    pub c_self: f64,
    pub exposure_e: f64,
    pub budget_b: f64,
    pub phi: f64,
    pub affected_children_k: usize,
    pub probation_t3_in_subtree: usize,
    pub distinct_children_with_probation_t3: usize,
    pub amber_paused: bool,
    pub collapse_trigger: Option<CollapseTrigger>,
    pub used_post_s1_early_prune_discount: bool,
}

/// Zero-content read projection for UI/CLI/CAPMail branch health monitoring.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BranchHealthView {
    pub member_id: MemberId,
    pub depth: u8,
    pub effective_cohort: usize,
    pub self_nominated_count: usize,
    pub adopted_mature_count: usize,
    pub exposure_e: f64,
    pub budget_b: f64,
    pub utilization_ratio: f64,
    pub amber_threshold_ratio: f64,
    pub amber_paused: bool,
    pub invite_frozen: bool,
    pub affected_children_k: usize,
    pub probation_t3_count: usize,
    pub can_invite: bool,
    pub invite_slots_available: u32,
    pub collapse_trigger: Option<CollapseTrigger>,
}

/// Result of evaluating a node's Dynasty / Mentor graduation dividend.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DynastyAward {
    pub bp_awarded_mbp: i64,
    pub bonus_slot_awarded: bool,
}

/// Record of an adoption event used to detect mutual/cyclic swaps and cap rates.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdoptionEvent {
    pub adopter: MemberId,
    pub member: MemberId,
    pub previous_supernode: Option<MemberId>,
    pub adopted_at: i64,
    pub clean_veteran: bool,
    pub shepherd_paid_at: Option<i64>,
}

/// Record of a paid Dynasty graduation event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DynastyEvent {
    pub parent: MemberId,
    pub child: MemberId,
    pub paid_at: i64,
    pub awarded_bp: bool,
    pub awarded_slot: bool,
}

/// Outcome of a full bottom-up risk evaluation pass.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvaluationReport {
    pub evals: BTreeMap<MemberId, NodeRiskEval>,
    pub collapses: Vec<(MemberId, CollapseTrigger)>,
}

/// Deterministic cluster tree engine enforcing `depth 0..=4` invariants.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ClusterTree {
    pub nodes: BTreeMap<MemberId, TreeNode>,
    pub freezes: Vec<SubtreeFreezeState>,
    pub freeze_issuance_log: BTreeMap<MemberId, Vec<i64>>,
    pub adoptions: Vec<AdoptionEvent>,
    pub dynasty_events: Vec<DynastyEvent>,
    pub graduated_pairs: BTreeSet<(MemberId, MemberId)>,
}

impl ClusterTree {
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a genesis Cluster Supernode at `depth = 0`.
    pub fn add_supernode(
        &mut self,
        id: MemberId,
        subnet: SubnetPrefix,
        joined_at: i64,
        rank: Rank,
    ) -> Result<(), EconError> {
        if self.nodes.contains_key(&id) {
            return Err(EconError::DuplicateMember(id));
        }
        let quota = invite_quota(0, true, rank, 0);
        let node = TreeNode {
            cluster_anchor: id.clone(),
            id: id.clone(),
            depth: 0,
            parent: None,
            lineage_path: Vec::new(),
            children: Vec::new(),
            is_supernode: true,
            rank,
            subnet,
            joined_at,
            current_strikes: 0,
            restricted_access: false,
            adoption_window_expires_at: None,
            adopted_at: None,
            adopted_as_clean_veteran: false,
            previous_supernode: None,
            invite_slots: quota.start_slots,
            amber_paused: false,
            collapse_cooldown_until: None,
            grab_probation_until: None,
            pending_witness_audit: false,
            cleared_torrents: 0,
            verified_pos_hours: 0.0,
            collapsed_emission_snapshot: None,
            strikes: Vec::new(),
        };
        self.nodes.insert(id, node);
        Ok(())
    }

    /// Invites a new member under `parent_id`, enforcing `MAX_TREE_DEPTH = 4`,
    /// lineage consistency, standing, amber pause, cooldown, slot budget, and
    /// active invites-only `SubtreeFreezeOrder`s.
    pub fn invite_member(
        &mut self,
        parent_id: &MemberId,
        child_id: MemberId,
        subnet: SubnetPrefix,
        now: i64,
    ) -> Result<(), EconError> {
        if self.nodes.contains_key(&child_id) {
            return Err(EconError::DuplicateMember(child_id));
        }
        if self.is_invite_frozen(parent_id, now) {
            return Err(EconError::NotPermitted("active subtree invite freeze"));
        }
        let parent = self
            .nodes
            .get(parent_id)
            .ok_or_else(|| EconError::MemberNotFound(parent_id.clone()))?;

        if parent.depth >= MAX_TREE_DEPTH {
            return Err(EconError::MaxTreeDepthInviteForbidden);
        }
        if parent.lineage_path.len() != parent.depth as usize {
            return Err(EconError::LineageViolation(
                "parent lineage_path length mismatch",
            ));
        }
        if !parent.standing().can_invite() {
            return Err(EconError::NotPermitted("parent standing forbids invites"));
        }
        if parent.amber_paused {
            return Err(EconError::NotPermitted(
                "parent paused by amber circuit-breaker",
            ));
        }
        if parent
            .collapse_cooldown_until
            .is_some_and(|until| now < until)
        {
            return Err(EconError::NotPermitted("parent in 180d collapse cooldown"));
        }
        let quota = invite_quota(
            parent.depth,
            parent.is_supernode,
            parent.rank,
            parent.tenure_secs(now),
        );
        if let Some(cap) = quota.active_direct_cap {
            if parent.children.len() >= cap as usize {
                return Err(EconError::NotPermitted("active direct invite cap reached"));
            }
        }
        if parent.invite_slots == 0 {
            return Err(EconError::NotPermitted("no invite slots available"));
        }

        let child_depth = parent.depth + 1;
        let mut lineage_path = parent.lineage_path.clone();
        lineage_path.push(parent.id.clone());
        debug_assert_eq!(lineage_path.len(), child_depth as usize);
        debug_assert_eq!(lineage_path[0], parent.cluster_anchor);

        let cluster_anchor = parent.cluster_anchor.clone();
        let parent_mut = self
            .nodes
            .get_mut(parent_id)
            .ok_or_else(|| EconError::MemberNotFound(parent_id.clone()))?;
        parent_mut.invite_slots = parent_mut
            .invite_slots
            .checked_sub(1)
            .ok_or(EconError::ArithmeticOverflow("invite_slots"))?;
        parent_mut.children.push(child_id.clone());

        let child = TreeNode {
            id: child_id.clone(),
            depth: child_depth,
            cluster_anchor,
            parent: Some(parent_id.clone()),
            lineage_path,
            children: Vec::new(),
            is_supernode: false,
            rank: Rank::Initiate,
            subnet,
            joined_at: now,
            current_strikes: 0,
            restricted_access: false,
            adoption_window_expires_at: None,
            adopted_at: None,
            adopted_as_clean_veteran: false,
            previous_supernode: None,
            invite_slots: 0,
            amber_paused: false,
            collapse_cooldown_until: None,
            grab_probation_until: None,
            pending_witness_audit: false,
            cleared_torrents: 0,
            verified_pos_hours: 0.0,
            collapsed_emission_snapshot: None,
            strikes: Vec::new(),
        };
        self.nodes.insert(child_id, child);
        Ok(())
    }

    /// Returns whether `node_id` can currently mint invites at timestamp `now`.
    pub fn can_invite(&self, node_id: &MemberId, now: i64) -> bool {
        let Some(node) = self.nodes.get(node_id) else {
            return false;
        };
        if node.depth >= MAX_TREE_DEPTH {
            return false;
        }
        if !node.standing().can_invite()
            || node.amber_paused
            || node
                .collapse_cooldown_until
                .is_some_and(|until| now < until)
            || node.invite_slots == 0
            || self.is_invite_frozen(node_id, now)
        {
            return false;
        }
        let quota = invite_quota(
            node.depth,
            node.is_supernode,
            node.rank,
            node.tenure_secs(now),
        );
        if let Some(cap) = quota.active_direct_cap {
            if node.children.len() >= cap as usize {
                return false;
            }
        }
        true
    }

    /// Returns whether `node_id` can grab new torrents.
    ///
    /// Invariant: an active `SubtreeFreezeOrder` NEVER blocks `S == 0` grabs!
    pub fn can_grab_new(&self, node_id: &MemberId, _now: i64) -> bool {
        self.nodes
            .get(node_id)
            .is_some_and(|node| node.standing().can_grab_new())
    }

    /// Returns whether `node_id` can seed (always `true` for existing members).
    pub fn can_seed(&self, node_id: &MemberId) -> bool {
        self.nodes
            .get(node_id)
            .is_some_and(|node| node.standing().can_seed())
    }

    /// Records a strike on `member_id` (capped at `3` standing strikes; all records kept for `180d` risk).
    pub fn record_strike(
        &mut self,
        member_id: &MemberId,
        record: StrikeRecord,
    ) -> Result<(), EconError> {
        let node = self
            .nodes
            .get_mut(member_id)
            .ok_or_else(|| EconError::MemberNotFound(member_id.clone()))?;
        let delta = record.kind.tier().strike_delta();
        node.current_strikes = node.current_strikes.saturating_add(delta).min(3);
        node.strikes.push(record);
        Ok(())
    }

    /// Evaluates recursive risk bottom-up from `depth = 4` to `depth = 0` over `[now - 180d, now]`.
    pub fn evaluate_all(&self, now: i64) -> EvaluationReport {
        let cutoff = now.saturating_sub(RISK_WINDOW_SECS);
        let mut by_depth: Vec<Vec<MemberId>> = vec![Vec::new(); (MAX_TREE_DEPTH + 1) as usize];
        for node in self.nodes.values() {
            let idx = (node.depth as usize).min(MAX_TREE_DEPTH as usize);
            by_depth[idx].push(node.id.clone());
        }
        for bucket in &mut by_depth {
            bucket.sort();
        }

        // Precompute which child gets each parent's 1x/180d post-S=1 early-prune 50% discount.
        let mut discounted_child_for_parent: BTreeMap<MemberId, MemberId> = BTreeMap::new();
        for parent in self.nodes.values() {
            let mut candidates: Vec<(i64, MemberId)> = Vec::new();
            for cid in &parent.children {
                let Some(child) = self.nodes.get(cid) else {
                    continue;
                };
                if let Some(earliest_prune) = child
                    .strikes
                    .iter()
                    .filter(|s| !s.proactive_pre_s1)
                    .filter_map(|s| s.early_pruned_at)
                    .filter(|&at| at >= cutoff && at <= now)
                    .min()
                {
                    candidates.push((earliest_prune, cid.clone()));
                }
            }
            candidates.sort();
            if let Some((_, chosen)) = candidates.into_iter().next() {
                discounted_child_for_parent.insert(parent.id.clone(), chosen);
            }
        }

        let mut evals: BTreeMap<MemberId, NodeRiskEval> = BTreeMap::new();
        let mut collapses: Vec<(MemberId, CollapseTrigger)> = Vec::new();

        for depth in (0..=MAX_TREE_DEPTH as usize).rev() {
            for nid in &by_depth[depth] {
                let node = &self.nodes[nid];
                let discount_for_self = node
                    .parent
                    .as_ref()
                    .and_then(|p| discounted_child_for_parent.get(p))
                    .is_some_and(|chosen| chosen == nid);

                let active_strikes: Vec<&StrikeRecord> = node
                    .strikes
                    .iter()
                    .filter(|s| s.occurred_at >= cutoff && s.occurred_at <= now)
                    .collect();

                let w_age = node.w_age(now);
                let mut r_self = 0.0;
                let mut self_has_probation_t3 = false;
                let mut self_has_any_t3 = false;
                for s in &active_strikes {
                    if s.kind.is_tier3() {
                        self_has_any_t3 = true;
                    }
                    if s.is_probation_t3() {
                        self_has_probation_t3 = true;
                    }
                    if s.proactive_pre_s1 {
                        continue;
                    }
                    let prune_mult = if discount_for_self && s.early_pruned_at.is_some() {
                        0.5
                    } else {
                        1.0
                    };
                    r_self += w_age * s.severity() * prune_mult;
                }

                let c_node = if self_has_probation_t3 {
                    C_NODE_PROBATION_T3
                } else {
                    C_NODE_NON_LEAK
                };
                let c_self = r_self.min(c_node);

                let mut self_nominated_count = 0usize;
                let mut adopted_mature_count = 0usize;
                let mut exposure_e = 0.0;
                let mut affected_children_k = 0usize;
                let mut probation_t3_in_children = 0usize;
                let mut distinct_children_with_probation_t3 = 0usize;

                for cid in &node.children {
                    let Some(child) = self.nodes.get(cid) else {
                        continue;
                    };
                    if child.adopted_at.is_some() {
                        if child.is_mature_adopted(now) {
                            adopted_mature_count += 1;
                        }
                    } else {
                        self_nominated_count += 1;
                    }
                    if let Some(ce) = evals.get(cid) {
                        exposure_e += ce.phi;
                        if ce.phi > 0.0 {
                            affected_children_k += 1;
                        }
                        if ce.probation_t3_in_subtree > 0 {
                            probation_t3_in_children += ce.probation_t3_in_subtree;
                            distinct_children_with_probation_t3 += 1;
                        }
                    }
                }

                let effective_cohort =
                    self_nominated_count + adopted_mature_count.min(self_nominated_count / 2);

                let budget_b = if node.depth == 0 || node.is_supernode {
                    (1.5 + 0.18 * effective_cohort as f64).max(3.5)
                } else {
                    (1.2 + 0.18 * effective_cohort as f64).max(3.1)
                };

                let mut probation_t3_in_subtree =
                    probation_t3_in_children + usize::from(self_has_probation_t3);
                let mut c_branch = if probation_t3_in_subtree >= 2 {
                    C_BRANCH_MULTI_T3
                } else {
                    C_BRANCH_NON_LEAK
                };
                let mut phi = (c_self + DAMPING_GAMMA * exposure_e).min(c_branch);
                if let Some((snap_at, snap_phi, snap_t3)) = node.collapsed_emission_snapshot {
                    if snap_at >= cutoff && snap_at <= now {
                        probation_t3_in_subtree = probation_t3_in_subtree.max(snap_t3);
                        c_branch = if probation_t3_in_subtree >= 2 {
                            C_BRANCH_MULTI_T3
                        } else {
                            C_BRANCH_NON_LEAK
                        };
                        phi = phi.max(snap_phi).min(c_branch);
                    }
                }

                let ratio = if budget_b > 0.0 {
                    exposure_e / budget_b
                } else {
                    0.0
                };
                let amber_paused = if ratio >= AMBER_PAUSE_RATIO {
                    true
                } else if ratio < AMBER_RESUME_RATIO {
                    false
                } else {
                    node.amber_paused
                };

                let collapse_trigger = if node.current_strikes >= 3 || self_has_any_t3 {
                    Some(CollapseTrigger::TriggerC)
                } else if distinct_children_with_probation_t3 >= 2 {
                    Some(CollapseTrigger::TriggerB)
                } else if affected_children_k >= 3 && exposure_e > budget_b {
                    Some(CollapseTrigger::TriggerA)
                } else {
                    None
                };

                if let Some(trigger) = collapse_trigger {
                    collapses.push((nid.clone(), trigger));
                }

                evals.insert(
                    nid.clone(),
                    NodeRiskEval {
                        member_id: nid.clone(),
                        depth: node.depth,
                        self_nominated_count,
                        adopted_mature_count,
                        effective_cohort,
                        r_self,
                        c_self,
                        exposure_e,
                        budget_b,
                        phi,
                        affected_children_k,
                        probation_t3_in_subtree,
                        distinct_children_with_probation_t3,
                        amber_paused,
                        collapse_trigger,
                        used_post_s1_early_prune_discount: discount_for_self,
                    },
                );
            }
        }

        EvaluationReport { evals, collapses }
    }

    /// Evaluates risk, updates amber hysteresis flags, and applies local collapse /
    /// demotion strictly to nodes whose trigger fires (`T-A`, `T-B`, or `T-C`).
    ///
    /// Returns the list of newly collapsed/demoted `(MemberId, CollapseTrigger)`.
    pub fn evaluate_and_apply_collapses(&mut self, now: i64) -> Vec<(MemberId, CollapseTrigger)> {
        let report = self.evaluate_all(now);
        for (nid, ev) in &report.evals {
            if let Some(node) = self.nodes.get_mut(nid) {
                node.amber_paused = ev.amber_paused;
            }
        }

        // Apply collapses only to nodes that currently have invite authority or active children.
        let mut applied = Vec::new();
        for (nid, trigger) in &report.collapses {
            let should_collapse = self
                .nodes
                .get(nid)
                .is_some_and(|n| !n.children.is_empty() || n.is_supernode || n.invite_slots > 0);
            if should_collapse {
                let (snap_phi, snap_t3) = report
                    .evals
                    .get(nid)
                    .map(|e| (e.phi, e.probation_t3_in_subtree))
                    .unwrap_or((0.0, 0));
                self.collapse_node(nid, *trigger, snap_phi, snap_t3, now);
                applied.push((nid.clone(), *trigger));
            }
        }
        applied
    }

    /// Collapses a single recruiter/Supernode locally:
    /// - Revokes invite authority (`180d` cooldown, `30d` grab probation on T-A/T-B).
    /// - Retains a `180d` emission snapshot so severing descendants never erases parent risk debt.
    /// - Places all descendants into `RESTRICTED_ACCESS` (`SEED_ONLY`, `0` collateral strikes, `60d` window).
    /// - Severs internal edges under the collapsed node so adoption is strictly individual leaf-level.
    fn collapse_node(
        &mut self,
        target_id: &MemberId,
        trigger: CollapseTrigger,
        snap_phi: f64,
        snap_t3: usize,
        now: i64,
    ) {
        let Some(target) = self.nodes.get(target_id).cloned() else {
            return;
        };

        // Collect every descendant reachable from target before severing edges.
        let mut descendants = Vec::new();
        let mut stack = target.children.clone();
        while let Some(cid) = stack.pop() {
            if let Some(cnode) = self.nodes.get(&cid) {
                descendants.push(cid.clone());
                stack.extend(cnode.children.iter().cloned());
            }
        }

        if let Some(node) = self.nodes.get_mut(target_id) {
            if node.is_supernode {
                node.is_supernode = false;
                node.rank = node.rank.min(Rank::Seeder);
            }
            node.invite_slots = 0;
            node.amber_paused = true;
            node.collapse_cooldown_until = Some(now.saturating_add(COLLAPSE_COOLDOWN_SECS));
            if matches!(
                trigger,
                CollapseTrigger::TriggerA | CollapseTrigger::TriggerB
            ) {
                node.grab_probation_until = Some(now.saturating_add(GRAB_PROBATION_SECS));
            }
            if snap_phi > 0.0 || snap_t3 > 0 {
                node.collapsed_emission_snapshot = Some((now, snap_phi, snap_t3));
            }
            node.children.clear();
        }

        let prev_sn = target.cluster_anchor;
        for did in descendants {
            if let Some(dnode) = self.nodes.get_mut(&did) {
                dnode.restricted_access = true;
                dnode.adoption_window_expires_at = Some(now.saturating_add(ADOPTION_WINDOW_SECS));
                dnode.invite_slots = 0;
                dnode.previous_supernode = Some(prev_sn.clone());
                // Sever subtree edges so adoption is strictly individual leaf-level.
                dnode.parent = None;
                dnode.children.clear();
                dnode.lineage_path.clear();
            }
        }
    }

    /// Individual leaf-level adoption into a healthy `depth = 0` Cluster Supernode.
    /// Resets the adopted member to `depth = 1` with zero descendant smuggling.
    pub fn adopt_member(
        &mut self,
        adopter_sn: &MemberId,
        member_id: &MemberId,
        now: i64,
    ) -> Result<u32, EconError> {
        if adopter_sn == member_id {
            return Err(EconError::AdoptionRejected("cannot adopt self"));
        }
        let adopter = self
            .nodes
            .get(adopter_sn)
            .ok_or_else(|| EconError::MemberNotFound(adopter_sn.clone()))?
            .clone();
        if adopter.depth != 0 || !adopter.is_supernode {
            return Err(EconError::AdoptionRejected(
                "adopter must be depth 0 Cluster Supernode",
            ));
        }
        if !adopter.standing().can_invite() || adopter.amber_paused {
            return Err(EconError::AdoptionRejected(
                "adopter is not in healthy standing",
            ));
        }
        if self.is_invite_frozen(adopter_sn, now) {
            return Err(EconError::AdoptionRejected(
                "adopter is under subtree freeze",
            ));
        }

        let member = self
            .nodes
            .get(member_id)
            .ok_or_else(|| EconError::MemberNotFound(member_id.clone()))?
            .clone();
        if !member.restricted_access {
            return Err(EconError::AdoptionRejected(
                "member is not in RESTRICTED_ACCESS",
            ));
        }
        if !member.children.is_empty() {
            return Err(EconError::AdoptionRejected(
                "adoption is strictly leaf-level",
            ));
        }
        if member.current_strikes >= 2 {
            return Err(EconError::AdoptionRejected(
                "S>=2 requires reauth flow, not adoption",
            ));
        }
        if member
            .adoption_window_expires_at
            .is_some_and(|exp| now > exp)
        {
            return Err(EconError::AdoptionRejected("60d adoption window expired"));
        }

        let tenure = member.tenure_secs(now);
        let is_clean_veteran = member.current_strikes == 0 && tenure >= 90 * SECS_PER_DAY;
        let is_025_veteran = member.current_strikes == 0 && tenure >= CLEAN_VETERAN_MIN_AGE_SECS;

        let slot_cost: u32 = if is_clean_veteran {
            let cutoff = now.saturating_sub(30 * SECS_PER_DAY);
            let recent_vet = self
                .adoptions
                .iter()
                .filter(|a| a.adopter == *adopter_sn && a.clean_veteran && a.adopted_at >= cutoff)
                .count();
            if recent_vet >= MAX_VETERAN_ADOPTIONS_PER_30D {
                return Err(EconError::AdoptionRejected(
                    "clean-veteran 10/30d adoption cap reached",
                ));
            }
            0
        } else {
            if adopter.invite_slots < 1 {
                return Err(EconError::AdoptionRejected(
                    "need 1 integer invite slot for non-veteran",
                ));
            }
            1
        };

        let prev_sn = member.previous_supernode.clone();

        if let Some(adopter_mut) = self.nodes.get_mut(adopter_sn) {
            adopter_mut.invite_slots -= slot_cost;
            adopter_mut.children.push(member_id.clone());
        }
        if let Some(member_mut) = self.nodes.get_mut(member_id) {
            member_mut.restricted_access = false;
            member_mut.adoption_window_expires_at = None;
            member_mut.adopted_at = Some(now);
            member_mut.adopted_as_clean_veteran = is_025_veteran;
            member_mut.cluster_anchor = adopter_sn.clone();
            member_mut.parent = Some(adopter_sn.clone());
            member_mut.depth = 1;
            member_mut.lineage_path = vec![adopter_sn.clone()];
        }

        self.adoptions.push(AdoptionEvent {
            adopter: adopter_sn.clone(),
            member: member_id.clone(),
            previous_supernode: prev_sn,
            adopted_at: now,
            clean_veteran: is_clean_veteran,
            shepherd_paid_at: None,
        });

        Ok(slot_cost)
    }

    /// Evaluates Shepherd bonus (`+1,500 BP`) after `30` clean days post-adoption.
    /// Enforces `1x/member/365d`, `<= 5/SN/180d`, and `0 BP` on any mutual or cyclic swap.
    pub fn evaluate_shepherd_bonus(
        &mut self,
        adopter_sn: &MemberId,
        member_id: &MemberId,
        now: i64,
    ) -> Result<i64, EconError> {
        let member = self
            .nodes
            .get(member_id)
            .ok_or_else(|| EconError::MemberNotFound(member_id.clone()))?;
        if member.current_strikes > 0 || member.restricted_access {
            return Ok(0);
        }

        let Some(idx) = self.adoptions.iter().position(|a| {
            a.adopter == *adopter_sn && a.member == *member_id && a.shepherd_paid_at.is_none()
        }) else {
            return Ok(0);
        };

        let event = self.adoptions[idx].clone();
        if now.saturating_sub(event.adopted_at) < SHEPHERD_CLEAN_DAYS_SECS {
            return Ok(0);
        }

        let cutoff_365 = now.saturating_sub(SHEPHERD_MEMBER_COOLDOWN_SECS);
        let member_paid_recently = self
            .adoptions
            .iter()
            .any(|a| a.member == *member_id && a.shepherd_paid_at.is_some_and(|t| t >= cutoff_365));
        if member_paid_recently {
            return Ok(0);
        }

        let cutoff_180 = now.saturating_sub(RISK_WINDOW_SECS);
        let sn_paid_180 = self
            .adoptions
            .iter()
            .filter(|a| {
                a.adopter == *adopter_sn && a.shepherd_paid_at.is_some_and(|t| t >= cutoff_180)
            })
            .count();
        if sn_paid_180 >= SHEPHERD_MAX_PER_SN_180D {
            return Ok(0);
        }

        // Detect any mutual or cyclic sponsor swap within rolling 365d.
        if let Some(prev) = &event.previous_supernode {
            if self.has_swap_cycle(adopter_sn, prev, cutoff_365) {
                return Ok(0);
            }
        }

        self.adoptions[idx].shepherd_paid_at = Some(now);
        Ok(SHEPHERD_BONUS_MBP)
    }

    fn has_swap_cycle(&self, adopter: &MemberId, prev_sn: &MemberId, cutoff_365: i64) -> bool {
        // Directed edge u -> v means "Supernode u adopted a refugee previously under Supernode v".
        // Adding adopter -> prev_sn forms a cycle iff prev_sn can already reach adopter.
        if adopter == prev_sn {
            return true;
        }
        let mut adj: BTreeMap<&MemberId, Vec<&MemberId>> = BTreeMap::new();
        for ev in &self.adoptions {
            if ev.adopted_at < cutoff_365 {
                continue;
            }
            if let Some(p) = &ev.previous_supernode {
                adj.entry(&ev.adopter).or_default().push(p);
            }
        }
        let mut visited = BTreeSet::new();
        let mut stack = vec![prev_sn];
        while let Some(cur) = stack.pop() {
            if cur == adopter {
                return true;
            }
            if visited.insert(cur) {
                if let Some(nexts) = adj.get(cur) {
                    stack.extend(nexts.iter().copied());
                }
            }
        }
        false
    }

    /// Evaluates Dynasty / Mentor graduation dividend for a direct parent -> child pair.
    ///
    /// Requires `>= 90d` tenure, `S == 0`, `Seeder` rank (`>= 5` cleared + `>= 500h` PoS),
    /// and distinct `/24` IPv4 / `/48` IPv6 subnet. Capped at `<= 6` BP dividends and
    /// `<= 2` bonus slots per recruiter per rolling `180d`.
    pub fn evaluate_dynasty_graduation(
        &mut self,
        parent_id: &MemberId,
        child_id: &MemberId,
        now: i64,
    ) -> Result<DynastyAward, EconError> {
        let pair = (parent_id.clone(), child_id.clone());
        if self.graduated_pairs.contains(&pair) {
            return Ok(DynastyAward {
                bp_awarded_mbp: 0,
                bonus_slot_awarded: false,
            });
        }
        let parent = self
            .nodes
            .get(parent_id)
            .ok_or_else(|| EconError::MemberNotFound(parent_id.clone()))?
            .clone();
        let child = self
            .nodes
            .get(child_id)
            .ok_or_else(|| EconError::MemberNotFound(child_id.clone()))?
            .clone();

        if child.parent.as_ref() != Some(parent_id) || child.adopted_at.is_some() {
            return Ok(DynastyAward {
                bp_awarded_mbp: 0,
                bonus_slot_awarded: false,
            });
        }
        if child.tenure_secs(now) < 90 * SECS_PER_DAY
            || child.current_strikes > 0
            || child.cleared_torrents < SEEDER_MIN_CLEARED_TORRENTS
            || child.verified_pos_hours < SEEDER_MIN_POS_HOURS
            || child.subnet == parent.subnet
        {
            return Ok(DynastyAward {
                bp_awarded_mbp: 0,
                bonus_slot_awarded: false,
            });
        }

        let cutoff = now.saturating_sub(RISK_WINDOW_SECS);
        let bp_count_180 = self
            .dynasty_events
            .iter()
            .filter(|e| e.parent == *parent_id && e.awarded_bp && e.paid_at >= cutoff)
            .count();
        let slot_count_180 = self
            .dynasty_events
            .iter()
            .filter(|e| e.parent == *parent_id && e.awarded_slot && e.paid_at >= cutoff)
            .count();
        let total_clean_grads = self
            .dynasty_events
            .iter()
            .filter(|e| e.parent == *parent_id)
            .count() as u32
            + 1;

        let awarded_bp = bp_count_180 < DYNASTY_MAX_BP_DIVIDENDS_180D;
        let awarded_slot = total_clean_grads.is_multiple_of(DYNASTY_GRADS_PER_SLOT)
            && slot_count_180 < DYNASTY_MAX_SLOTS_180D;

        self.graduated_pairs.insert(pair);
        self.dynasty_events.push(DynastyEvent {
            parent: parent_id.clone(),
            child: child_id.clone(),
            paid_at: now,
            awarded_bp,
            awarded_slot,
        });

        if awarded_slot {
            if let Some(p) = self.nodes.get_mut(parent_id) {
                p.invite_slots = p.invite_slots.saturating_add(1);
            }
        }

        Ok(DynastyAward {
            bp_awarded_mbp: if awarded_bp { DYNASTY_DIVIDEND_MBP } else { 0 },
            bonus_slot_awarded: awarded_slot,
        })
    }

    /// Issues an invites-only `72h` `SubtreeFreezeOrder` from a `depth = 0` Cluster Supernode.
    pub fn issue_subtree_freeze(
        &mut self,
        order_id: String,
        issuer_sn: &MemberId,
        target_id: &MemberId,
        webauthn_verified: bool,
        now: i64,
    ) -> Result<SubtreeFreezeState, EconError> {
        if !webauthn_verified {
            return Err(EconError::FreezeRejected("webauthn verification required"));
        }
        let issuer = self
            .nodes
            .get(issuer_sn)
            .ok_or_else(|| EconError::MemberNotFound(issuer_sn.clone()))?;
        if issuer.depth != 0 || !issuer.is_supernode {
            return Err(EconError::FreezeRejected(
                "only depth 0 Cluster Supernode may freeze",
            ));
        }
        let target = self
            .nodes
            .get(target_id)
            .ok_or_else(|| EconError::MemberNotFound(target_id.clone()))?;
        if target.cluster_anchor != *issuer_sn {
            return Err(EconError::FreezeRejected("target outside issuer cluster"));
        }

        let cutoff = now.saturating_sub(FREEZE_RATE_WINDOW_SECS);
        let recent_count = self
            .freeze_issuance_log
            .get(issuer_sn)
            .map(|ts| ts.iter().filter(|&&t| t >= cutoff && t <= now).count())
            .unwrap_or(0);
        if recent_count >= FREEZE_MAX_PER_30D {
            return Err(EconError::FreezeRejected(
                "max 2 subtree freeze orders per 30d",
            ));
        }

        let eval = self.evaluate_all(now);
        let target_eval = eval
            .evals
            .get(target_id)
            .ok_or_else(|| EconError::MemberNotFound(target_id.clone()))?;
        let justified = target_eval.exposure_e >= AMBER_PAUSE_RATIO * target_eval.budget_b
            || target.pending_witness_audit;
        if !justified {
            return Err(EconError::FreezeRejected(
                "requires E_u >= 0.70 B_u or pending Witness audit",
            ));
        }

        let state = SubtreeFreezeState::Active {
            order_id,
            target: target_id.clone(),
            cluster_supernode: issuer_sn.clone(),
            started_at: now,
            expires_at: now.saturating_add(FREEZE_INITIAL_SECS),
            witness_renewed: false,
            webauthn_verified: true,
            amber_or_audit_justified: true,
        };
        self.freezes.push(state.clone());
        self.freeze_issuance_log
            .entry(issuer_sn.clone())
            .or_default()
            .push(now);
        Ok(state)
    }

    /// Renews an active `SubtreeFreezeOrder` once up to `14d` total upon Witness Quorum approval.
    pub fn renew_subtree_freeze(
        &mut self,
        order_id: &str,
        witness_quorum_approved: bool,
        now: i64,
    ) -> Result<SubtreeFreezeState, EconError> {
        if !witness_quorum_approved {
            return Err(EconError::FreezeRejected(
                "Witness Quorum approval required to renew",
            ));
        }
        let Some(entry) = self.freezes.iter_mut().find(|f| match f {
            SubtreeFreezeState::Active { order_id: id, .. } => id == order_id,
            _ => false,
        }) else {
            return Err(EconError::FreezeRejected("active freeze order not found"));
        };
        if let SubtreeFreezeState::Active {
            started_at,
            expires_at,
            witness_renewed,
            ..
        } = entry
        {
            if now >= *expires_at {
                return Err(EconError::FreezeRejected("freeze order already expired"));
            }
            if *witness_renewed {
                return Err(EconError::FreezeRejected(
                    "freeze order already renewed once",
                ));
            }
            *witness_renewed = true;
            *expires_at = started_at.saturating_add(FREEZE_RENEWED_TOTAL_SECS);
            return Ok(entry.clone());
        }
        Err(EconError::FreezeRejected("freeze order not active"))
    }

    /// Transitions expired active freezes to `Expired`.
    pub fn expire_freezes(&mut self, now: i64) -> usize {
        let mut count = 0;
        for f in &mut self.freezes {
            if let SubtreeFreezeState::Active {
                order_id,
                target,
                expires_at,
                ..
            } = f
            {
                if now >= *expires_at {
                    *f = SubtreeFreezeState::Expired {
                        order_id: order_id.clone(),
                        target: target.clone(),
                        expired_at: now,
                    };
                    count += 1;
                }
            }
        }
        count
    }

    /// Returns whether `node_id` or any ancestor is currently under an active invites-only freeze.
    pub fn is_invite_frozen(&self, node_id: &MemberId, now: i64) -> bool {
        let Some(node) = self.nodes.get(node_id) else {
            return false;
        };
        self.freezes.iter().any(|f| {
            if let SubtreeFreezeState::Active {
                target, expires_at, ..
            } = f
            {
                if now >= *expires_at {
                    return false;
                }
                target == node_id || node.lineage_path.contains(target)
            } else {
                false
            }
        })
    }

    /// Projects a zero-content [`BranchHealthView`] for UI/CLI/CAPMail display.
    pub fn branch_health_view(
        &self,
        member_id: &MemberId,
        now: i64,
    ) -> Result<BranchHealthView, EconError> {
        let report = self.evaluate_all(now);
        let ev = report
            .evals
            .get(member_id)
            .ok_or_else(|| EconError::MemberNotFound(member_id.clone()))?;
        let node = &self.nodes[member_id];
        let utilization_ratio = if ev.budget_b > 0.0 {
            ev.exposure_e / ev.budget_b
        } else {
            0.0
        };
        Ok(BranchHealthView {
            member_id: member_id.clone(),
            depth: ev.depth,
            effective_cohort: ev.effective_cohort,
            self_nominated_count: ev.self_nominated_count,
            adopted_mature_count: ev.adopted_mature_count,
            exposure_e: ev.exposure_e,
            budget_b: ev.budget_b,
            utilization_ratio,
            amber_threshold_ratio: AMBER_PAUSE_RATIO,
            amber_paused: ev.amber_paused,
            invite_frozen: self.is_invite_frozen(member_id, now),
            affected_children_k: ev.affected_children_k,
            probation_t3_count: ev.probation_t3_in_subtree,
            can_invite: self.can_invite(member_id, now),
            invite_slots_available: node.invite_slots,
            collapse_trigger: ev.collapse_trigger,
        })
    }
}
