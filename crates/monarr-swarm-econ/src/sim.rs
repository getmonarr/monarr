//! Deterministic discrete-event simulation & invariant verification suite
//! covering all 6 falsifiable gates for `monarr-swarm-econ`.

use std::collections::BTreeMap;

use rand::rngs::StdRng;
use rand::{RngExt, SeedableRng};

use crate::flagging::{
    FlagEvidence, FlagVerdict, FlaggingEngine, ReleaseFlagState, PATROL_CAP_30D_MBP,
};
use crate::ledger::{
    AccountId, CommitOutcome, Ledger, LedgerLeg, LedgerTx, TxKind, DEFECT_FEE_MBP,
    DISPUTE_BOND_MBP, FLAG_BOND_MBP, PATROL_REWARD_MBP, VOUCHER_BURN_MBP,
};
use crate::mint::{
    apply_daily_mint_caps, bilateral_upload_bonus_mbp, collapsed_seeder_count,
    compute_hourly_base_mbp, compute_rank, is_rescue_redemption_eligible, is_rescue_spawn_eligible,
    obligation_radar_view, CompletionRecord, CryoFreezeState, MintInput, Obligation,
    OutageCoalescer, PosComplianceTracker, RankMetrics, RescueCandidate, StrikeState, GIB, MIB,
};
use crate::requests::{ArbitratorCandidate, RequestState, SwarmRequest};
use crate::tree_risk::{
    ClusterTree, CollapseTrigger, StrikeRecord, DYNASTY_DIVIDEND_MBP, FREEZE_INITIAL_SECS,
    FREEZE_RENEWED_TOTAL_SECS, SHEPHERD_BONUS_MBP,
};
use crate::vouchers::{
    coarse_ignition_bucket, cohort_price_usd, compute_unit_economics, evaluate_activation_status,
    ignition_meter_view, select_seasonal_top_5pct, ActivationStatus, EconomicsParams,
    FreeYearMetrics, VoucherEngine, VoucherKind,
};
use crate::{
    EconError, MemberId, Rank, Standing, SubnetPrefix, SubtreeFreezeState, ViolationKind,
    MBP_PER_BP, SECS_PER_DAY, SECS_PER_HOUR,
};

fn v4(c: u8) -> SubnetPrefix {
    SubnetPrefix::v4(10, 0, c)
}

fn mid(s: &str) -> MemberId {
    MemberId::new(s)
}

#[test]
fn sim_recursive_tree_containment_and_escalation() {
    let t0 = 1_700_000_000_i64;
    let mut tree = ClusterTree::new();

    // Supernode S (depth 0) + 5 direct children (depth 1): B, C, D, E, F.
    tree.add_supernode(mid("S"), v4(1), t0, Rank::Vanguard)
        .unwrap();
    tree.nodes.get_mut(&mid("S")).unwrap().invite_slots = 10;

    for (idx, name) in ["B", "C", "D", "E", "F"].iter().enumerate() {
        tree.invite_member(&mid("S"), mid(name), v4(10 + idx as u8), t0)
            .unwrap();
    }
    // Promote B to Vanguard with 20 invite slots so it spawns 20 depth-2 children.
    {
        let b = tree.nodes.get_mut(&mid("B")).unwrap();
        b.rank = Rank::Vanguard;
        b.invite_slots = 25;
        b.joined_at = t0 - 200 * SECS_PER_DAY;
    }
    for i in 0..20 {
        let cid = mid(&format!("b_{i:02}"));
        tree.invite_member(&mid("B"), cid.clone(), v4(50 + i as u8), t0)
            .unwrap();
        if i < 18 {
            tree.record_strike(
                &cid,
                StrikeRecord {
                    id: format!("st-b-{i}"),
                    kind: ViolationKind::HnrDefault,
                    occurred_at: t0 + SECS_PER_DAY,
                    member_age_days_at_strike: 1,
                    proactive_pre_s1: false,
                    early_pruned_at: None,
                },
            )
            .unwrap();
        } else {
            // 2 good clean veterans (>= 180d, S=0).
            tree.nodes.get_mut(&cid).unwrap().joined_at = t0 - 200 * SECS_PER_DAY;
        }
    }

    // Build a 4-level chain under F: F (1) -> f2 (2) -> f3 (3) -> f4 (4), verify depth 4 blocked.
    for (p, c, sub) in [("F", "f2", 90), ("f2", "f3", 91), ("f3", "f4", 92)] {
        let pn = tree.nodes.get_mut(&mid(p)).unwrap();
        pn.rank = Rank::Vanguard;
        pn.invite_slots = 3;
        pn.joined_at = t0 - 100 * SECS_PER_DAY;
        tree.invite_member(&mid(p), mid(c), v4(sub), t0).unwrap();
    }
    {
        let f4 = tree.nodes.get_mut(&mid("f4")).unwrap();
        f4.rank = Rank::Vanguard;
        f4.invite_slots = 5;
    }
    assert_eq!(tree.nodes[&mid("f4")].depth, 4);
    assert!(!tree.can_invite(&mid("f4"), t0 + 10));
    assert_eq!(
        tree.invite_member(&mid("f4"), mid("f5"), v4(93), t0 + 10),
        Err(EconError::MaxTreeDepthInviteForbidden)
    );

    // Evaluate at t0 + 2d: B must collapse locally, S must survive!
    let now = t0 + 2 * SECS_PER_DAY;
    let pre = tree.evaluate_all(now);
    assert!((pre.evals[&mid("B")].exposure_e - 18.0).abs() < 1e-9);
    assert!((pre.evals[&mid("B")].budget_b - 4.8).abs() < 1e-9);
    assert!((pre.evals[&mid("B")].phi - 2.0).abs() < 1e-9);
    assert_eq!(
        pre.evals[&mid("B")].collapse_trigger,
        Some(CollapseTrigger::TriggerA)
    );
    assert!((pre.evals[&mid("S")].exposure_e - 2.0).abs() < 1e-9);
    assert!((pre.evals[&mid("S")].budget_b - 3.5).abs() < 1e-9);
    assert_eq!(pre.evals[&mid("S")].affected_children_k, 1);
    assert_eq!(pre.evals[&mid("S")].collapse_trigger, None);

    let collapses = tree.evaluate_and_apply_collapses(now);
    assert_eq!(collapses, vec![(mid("B"), CollapseTrigger::TriggerA)]);
    assert!(tree.nodes[&mid("S")].is_supernode);
    assert!(tree.nodes[&mid("B")].collapse_cooldown_until.is_some());

    // All 20 descendants of B are RESTRICTED_ACCESS, SEED_ONLY, 0 collateral strikes added.
    for i in 0..20 {
        let cid = mid(&format!("b_{i:02}"));
        let n = &tree.nodes[&cid];
        assert!(n.restricted_access);
        assert!(n.standing().can_seed());
        assert!(!n.standing().can_grab_new());
        if i >= 18 {
            assert_eq!(n.current_strikes, 0);
        } else {
            assert_eq!(n.current_strikes, 1);
        }
        assert!(n.parent.is_none());
    }

    // 2 good veterans adopt individually into S at depth=1 for 0 invite slots and w_age=0.25.
    let slots_before = tree.nodes[&mid("S")].invite_slots;
    for i in 18..20 {
        let cid = mid(&format!("b_{i:02}"));
        let cost = tree.adopt_member(&mid("S"), &cid, now).unwrap();
        assert_eq!(cost, 0);
        assert_eq!(tree.nodes[&cid].depth, 1);
        assert_eq!(tree.nodes[&cid].lineage_path, vec![mid("S")]);
        assert!((tree.nodes[&cid].w_age(now) - 0.25).abs() < 1e-9);
        assert!(!tree.nodes[&cid].restricted_access);
    }
    assert_eq!(tree.nodes[&mid("S")].invite_slots, slots_before);

    // 1 or 2 non-leak moles (even S=2!) under a fresh Supernode S2 -> 0 collapses!
    let mut t2 = ClusterTree::new();
    t2.add_supernode(mid("S2"), v4(100), t0, Rank::Vanguard)
        .unwrap();
    for i in 0..2 {
        let m = mid(&format!("m{i}"));
        t2.invite_member(&mid("S2"), m.clone(), v4(101 + i as u8), t0)
            .unwrap();
        t2.record_strike(
            &m,
            StrikeRecord {
                id: format!("mole-{i}"),
                kind: ViolationKind::WashOrPosCollusion,
                occurred_at: t0 + SECS_PER_DAY,
                member_age_days_at_strike: 1,
                proactive_pre_s1: false,
                early_pruned_at: None,
            },
        )
        .unwrap();
    }
    let mole_collapses = t2.evaluate_and_apply_collapses(now);
    assert!(mole_collapses.is_empty());
    assert!(t2.nodes[&mid("S2")].is_supernode);
    assert!(t2.evaluate_all(now).evals[&mid("S2")].exposure_e <= 3.0 + 1e-9);

    // SubtreeFreezeOrder test on F: justify via pending witness audit; invites-only, 72h expiry!
    tree.nodes.get_mut(&mid("F")).unwrap().pending_witness_audit = true;
    assert!(tree
        .issue_subtree_freeze("frz-bad".into(), &mid("S"), &mid("F"), false, now)
        .is_err());
    assert!(tree
        .issue_subtree_freeze("frz-non-sn".into(), &mid("F"), &mid("f2"), true, now)
        .is_err());
    let frz = tree
        .issue_subtree_freeze("frz-1".into(), &mid("S"), &mid("F"), true, now)
        .unwrap();
    match frz {
        SubtreeFreezeState::Active { expires_at, .. } => {
            assert_eq!(expires_at, now + FREEZE_INITIAL_SECS);
        }
        _ => panic!("expected active freeze"),
    }
    // Freeze blocks invites for F and descendant f2, NEVER grabs or seeding!
    assert!(!tree.can_invite(&mid("F"), now + 10));
    assert!(!tree.can_invite(&mid("f2"), now + 10));
    assert!(tree.can_grab_new(&mid("F"), now + 10));
    assert!(tree.can_grab_new(&mid("f2"), now + 10));
    assert!(tree.can_seed(&mid("f2")));
    assert_eq!(tree.nodes[&mid("f2")].standing(), Standing::Clean);

    // Expires cleanly at 72h without Witness renewal.
    assert_eq!(tree.expire_freezes(now + FREEZE_INITIAL_SECS - 1), 0);
    assert_eq!(tree.expire_freezes(now + FREEZE_INITIAL_SECS), 1);
    assert!(tree.can_invite(&mid("F"), now + FREEZE_INITIAL_SECS + 1));

    // 2nd freeze allowed (<= 2/30d), renewable once to 14d by Witness Quorum; 3rd in 30d rejected!
    let t_f2 = now + FREEZE_INITIAL_SECS + 10;
    tree.issue_subtree_freeze("frz-2".into(), &mid("S"), &mid("F"), true, t_f2)
        .unwrap();
    assert!(tree
        .renew_subtree_freeze("frz-2", false, t_f2 + 100)
        .is_err());
    let renewed = tree
        .renew_subtree_freeze("frz-2", true, t_f2 + 100)
        .unwrap();
    match renewed {
        SubtreeFreezeState::Active {
            started_at,
            expires_at,
            witness_renewed,
            ..
        } => {
            assert!(witness_renewed);
            assert_eq!(expires_at, started_at + FREEZE_RENEWED_TOTAL_SECS);
        }
        _ => panic!("expected renewed active freeze"),
    }
    assert!(tree
        .renew_subtree_freeze("frz-2", true, t_f2 + 200)
        .is_err());
    assert!(tree
        .issue_subtree_freeze("frz-3".into(), &mid("S"), &mid("F"), true, t_f2 + 300)
        .is_err());

    // Now strike 2 more direct children (C, D) under S -> E_S = 2.0 (B snap) + 1.0 + 1.0 = 4.0 > 3.50, K_S = 3 -> S demoted!
    for name in ["C", "D"] {
        tree.record_strike(
            &mid(name),
            StrikeRecord {
                id: format!("st-{name}"),
                kind: ViolationKind::HnrDefault,
                occurred_at: now + SECS_PER_DAY,
                member_age_days_at_strike: 3,
                proactive_pre_s1: false,
                early_pruned_at: None,
            },
        )
        .unwrap();
    }
    let esc = tree.evaluate_and_apply_collapses(now + 2 * SECS_PER_DAY);
    assert!(esc.contains(&(mid("S"), CollapseTrigger::TriggerA)));
    assert!(!tree.nodes[&mid("S")].is_supernode);

    // Trigger-B test: 2 distinct direct probation nominees committing Tier-3 leaks.
    let mut tb = ClusterTree::new();
    tb.add_supernode(mid("SB"), v4(200), t0, Rank::Vanguard)
        .unwrap();
    for i in 0..2 {
        let m = mid(&format!("leak{i}"));
        tb.invite_member(&mid("SB"), m.clone(), v4(201 + i as u8), t0)
            .unwrap();
        tb.record_strike(
            &m,
            StrikeRecord {
                id: format!("lk-{i}"),
                kind: ViolationKind::CredentialOrTokenLeak,
                occurred_at: t0 + SECS_PER_DAY,
                member_age_days_at_strike: 1,
                proactive_pre_s1: false,
                early_pruned_at: None,
            },
        )
        .unwrap();
    }
    let tb_col = tb.evaluate_and_apply_collapses(now);
    assert!(tb_col.contains(&(mid("SB"), CollapseTrigger::TriggerB)));

    // Trigger-C test: personal Tier-3 breach.
    let mut tc = ClusterTree::new();
    tc.add_supernode(mid("SC"), v4(210), t0, Rank::Vanguard)
        .unwrap();
    tc.record_strike(
        &mid("SC"),
        StrikeRecord {
            id: "self-t3".into(),
            kind: ViolationKind::PublicSwarmBridge,
            occurred_at: t0 + SECS_PER_DAY,
            member_age_days_at_strike: 10,
            proactive_pre_s1: false,
            early_pruned_at: None,
        },
    )
    .unwrap();
    let tc_col = tc.evaluate_and_apply_collapses(now);
    assert_eq!(tc_col, vec![(mid("SC"), CollapseTrigger::TriggerC)]);

    // Depth-2 collapse propagation check: depth-2 emits 2.0 to depth-1 and 1.0 to depth-0.
    let mut t3 = ClusterTree::new();
    t3.add_supernode(mid("R"), v4(220), t0, Rank::Vanguard)
        .unwrap();
    t3.invite_member(&mid("R"), mid("A"), v4(221), t0).unwrap();
    {
        let a = t3.nodes.get_mut(&mid("A")).unwrap();
        a.rank = Rank::Vanguard;
        a.invite_slots = 5;
        a.joined_at = t0 - 100 * SECS_PER_DAY;
    }
    t3.invite_member(&mid("A"), mid("B2"), v4(222), t0).unwrap();
    {
        let b2 = t3.nodes.get_mut(&mid("B2")).unwrap();
        b2.rank = Rank::Vanguard;
        b2.invite_slots = 10;
        b2.joined_at = t0 - 100 * SECS_PER_DAY;
    }
    for i in 0..6 {
        let g = mid(&format!("g{i}"));
        t3.invite_member(&mid("B2"), g.clone(), v4(230 + i as u8), t0)
            .unwrap();
        t3.record_strike(
            &g,
            StrikeRecord {
                id: format!("gs-{i}"),
                kind: ViolationKind::HnrDefault,
                occurred_at: t0 + SECS_PER_DAY,
                member_age_days_at_strike: 1,
                proactive_pre_s1: false,
                early_pruned_at: None,
            },
        )
        .unwrap();
    }
    let ev3 = t3.evaluate_all(now);
    assert!((ev3.evals[&mid("B2")].phi - 2.0).abs() < 1e-9);
    assert!((ev3.evals[&mid("A")].exposure_e - 2.0).abs() < 1e-9);
    assert!((ev3.evals[&mid("A")].phi - 1.0).abs() < 1e-9);
    assert!((ev3.evals[&mid("R")].exposure_e - 1.0).abs() < 1e-9);
    assert_eq!(ev3.evals[&mid("R")].collapse_trigger, None);
}

#[test]
fn sim_dynasty_and_adoption_anti_farming() {
    let t0 = 1_700_000_000_i64;
    let mut tree = ClusterTree::new();
    tree.add_supernode(mid("P"), v4(1), t0, Rank::Vanguard)
        .unwrap();
    tree.nodes.get_mut(&mid("P")).unwrap().invite_slots = 20;

    // Same-/24 alt graduation -> 0 BP, 0 slot.
    tree.invite_member(&mid("P"), mid("same_sub"), v4(1), t0)
        .unwrap();
    {
        let n = tree.nodes.get_mut(&mid("same_sub")).unwrap();
        n.cleared_torrents = 10;
        n.verified_pos_hours = 600.0;
    }
    let same_aw = tree
        .evaluate_dynasty_graduation(&mid("P"), &mid("same_sub"), t0 + 95 * SECS_PER_DAY)
        .unwrap();
    assert_eq!(same_aw.bp_awarded_mbp, 0);
    assert!(!same_aw.bonus_slot_awarded);

    // Idle < 500h graduation -> 0 BP, 0 slot.
    tree.invite_member(&mid("P"), mid("idle"), v4(2), t0)
        .unwrap();
    {
        let n = tree.nodes.get_mut(&mid("idle")).unwrap();
        n.cleared_torrents = 10;
        n.verified_pos_hours = 499.0;
    }
    let idle_aw = tree
        .evaluate_dynasty_graduation(&mid("P"), &mid("idle"), t0 + 95 * SECS_PER_DAY)
        .unwrap();
    assert_eq!(idle_aw.bp_awarded_mbp, 0);
    assert!(!idle_aw.bonus_slot_awarded);

    // 9 clean distinct-/24 graduates: capped at 6 BP dividends and 2 bonus slots / 180d.
    let mut total_bp = 0i64;
    let mut total_slots = 0u32;
    for i in 0..9 {
        let cid = mid(&format!("grad{i}"));
        tree.invite_member(&mid("P"), cid.clone(), v4(10 + i as u8), t0)
            .unwrap();
        let n = tree.nodes.get_mut(&cid).unwrap();
        n.cleared_torrents = 6;
        n.verified_pos_hours = 520.0;
        let aw = tree
            .evaluate_dynasty_graduation(&mid("P"), &cid, t0 + 95 * SECS_PER_DAY)
            .unwrap();
        total_bp += aw.bp_awarded_mbp;
        if aw.bonus_slot_awarded {
            total_slots += 1;
        }
    }
    assert_eq!(total_bp, 6 * DYNASTY_DIVIDEND_MBP);
    assert_eq!(total_slots, 2);

    // Adoption budget-padding cap: 10 clean veterans -> 0 immediate B_u gain, 11th rejected,
    // after 90d effective cohort <= N_self + floor(0.5 * N_self).
    let mut pad = ClusterTree::new();
    pad.add_supernode(mid("SN1"), v4(1), t0, Rank::Vanguard)
        .unwrap();
    pad.add_supernode(mid("FALL"), v4(2), t0, Rank::Vanguard)
        .unwrap();
    pad.add_supernode(mid("SN2"), v4(3), t0, Rank::Vanguard)
        .unwrap();
    pad.nodes.get_mut(&mid("SN1")).unwrap().invite_slots = 4;
    pad.nodes.get_mut(&mid("FALL")).unwrap().invite_slots = 15;
    pad.nodes.get_mut(&mid("SN2")).unwrap().invite_slots = 5;

    for i in 0..4 {
        pad.invite_member(&mid("SN1"), mid(&format!("self{i}")), v4(10 + i), t0)
            .unwrap();
    }
    for i in 0..11 {
        let rid = mid(&format!("ref{i}"));
        pad.invite_member(
            &mid("FALL"),
            rid.clone(),
            v4(30 + i),
            t0 - 200 * SECS_PER_DAY,
        )
        .unwrap();
        let n = pad.nodes.get_mut(&rid).unwrap();
        n.restricted_access = true;
        n.adoption_window_expires_at = Some(t0 + 60 * SECS_PER_DAY);
        n.previous_supernode = Some(mid("FALL"));
        n.parent = None;
        n.lineage_path.clear();
    }
    let before_b = pad.evaluate_all(t0).evals[&mid("SN1")].budget_b;
    for i in 0..10 {
        assert_eq!(
            pad.adopt_member(&mid("SN1"), &mid(&format!("ref{i}")), t0)
                .unwrap(),
            0
        );
    }
    // 11th in 30d rejected!
    assert!(pad.adopt_member(&mid("SN1"), &mid("ref10"), t0).is_err());
    // Immediate (<90d) effective cohort gain is 0!
    let immediate_ev = &pad.evaluate_all(t0 + 30 * SECS_PER_DAY).evals[&mid("SN1")];
    assert_eq!(immediate_ev.adopted_mature_count, 0);
    assert!((immediate_ev.budget_b - before_b).abs() < 1e-9);
    // After 90d, 10 adopted veterans capped at floor(0.5 * 4) = 2 -> effective cohort = 6.
    let mature_ev = &pad.evaluate_all(t0 + 95 * SECS_PER_DAY).evals[&mid("SN1")];
    assert_eq!(mature_ev.self_nominated_count, 4);
    assert_eq!(mature_ev.adopted_mature_count, 10);
    assert_eq!(mature_ev.effective_cohort, 6);

    // Shepherd bonus capped at <= 5 per SN / 180d.
    let mut shepherd_paid = 0i64;
    for i in 0..10 {
        shepherd_paid += pad
            .evaluate_shepherd_bonus(
                &mid("SN1"),
                &mid(&format!("ref{i}")),
                t0 + 31 * SECS_PER_DAY,
            )
            .unwrap();
    }
    assert_eq!(shepherd_paid, 5 * SHEPHERD_BONUS_MBP);

    // Mutual swap Shepherd loop -> 0 BP!
    let mut cyc = ClusterTree::new();
    cyc.add_supernode(mid("A"), v4(1), t0, Rank::Vanguard)
        .unwrap();
    cyc.add_supernode(mid("B"), v4(2), t0, Rank::Vanguard)
        .unwrap();
    for (prev, adopter, member, sub) in [("A", "B", "x_ab", 10), ("B", "A", "x_ba", 11)] {
        cyc.nodes.get_mut(&mid(prev)).unwrap().invite_slots = 5;
        cyc.invite_member(&mid(prev), mid(member), v4(sub), t0 - 200 * SECS_PER_DAY)
            .unwrap();
        let n = cyc.nodes.get_mut(&mid(member)).unwrap();
        n.restricted_access = true;
        n.adoption_window_expires_at = Some(t0 + 60 * SECS_PER_DAY);
        n.previous_supernode = Some(mid(prev));
        n.parent = None;
        n.lineage_path.clear();
        cyc.adopt_member(&mid(adopter), &mid(member), t0).unwrap();
    }
    assert_eq!(
        cyc.evaluate_shepherd_bonus(&mid("B"), &mid("x_ab"), t0 + 35 * SECS_PER_DAY)
            .unwrap(),
        0
    );
    assert_eq!(
        cyc.evaluate_shepherd_bonus(&mid("A"), &mid("x_ba"), t0 + 35 * SECS_PER_DAY)
            .unwrap(),
        0
    );

    // Early-prune moral hazard cap: pre-S=1 = 0, 1st post-S=1 = 50%, 2nd post-S=1 = 100%!
    let mut ep = ClusterTree::new();
    ep.add_supernode(mid("P"), v4(1), t0, Rank::Vanguard)
        .unwrap();
    ep.nodes.get_mut(&mid("P")).unwrap().invite_slots = 5;
    for (name, sub, pre_s1, pruned_at) in [
        ("pre", 10, true, Some(t0 + SECS_PER_DAY)),
        ("post1", 11, false, Some(t0 + 2 * SECS_PER_DAY)),
        ("post2", 12, false, Some(t0 + 3 * SECS_PER_DAY)),
    ] {
        ep.invite_member(&mid("P"), mid(name), v4(sub), t0).unwrap();
        ep.record_strike(
            &mid(name),
            StrikeRecord {
                id: format!("ep-{name}"),
                kind: ViolationKind::HnrDefault,
                occurred_at: t0 + SECS_PER_DAY,
                member_age_days_at_strike: 1,
                proactive_pre_s1: pre_s1,
                early_pruned_at: pruned_at,
            },
        )
        .unwrap();
    }
    let ep_ev = ep.evaluate_all(t0 + 5 * SECS_PER_DAY);
    assert!((ep_ev.evals[&mid("pre")].c_self - 0.0).abs() < 1e-9);
    assert!((ep_ev.evals[&mid("post1")].c_self - 0.5).abs() < 1e-9);
    assert!((ep_ev.evals[&mid("post2")].c_self - 1.0).abs() < 1e-9);
    assert!((ep_ev.evals[&mid("P")].exposure_e - 1.5).abs() < 1e-9);
}

#[test]
fn prop_double_entry_ledger_conservation() {
    let mut rng = StdRng::seed_from_u64(0x5A17_EC0E_2026);
    let mut ledger = Ledger::new();
    let users: Vec<MemberId> = (0..16).map(|i| mid(&format!("u{i:02}"))).collect();
    let mut open_reqs: Vec<(String, MemberId, i64)> = Vec::new();
    let mut open_disps: Vec<(String, MemberId, MemberId)> = Vec::new();
    let mut open_flags: Vec<(String, MemberId, MemberId, i64)> = Vec::new();
    let mut recent_idems: Vec<LedgerTx> = Vec::new();
    let mut duplicates_seen = 0usize;
    let mut applied_ops = 0usize;
    let mut debt_garnished_total = 0i64;
    let mut ts = 1_700_000_000_i64;

    // Seed initial balances across all users.
    for (i, u) in users.iter().enumerate() {
        ledger
            .commit_reward_mint("seed", &format!("init-{i}"), u, 500_000 * MBP_PER_BP, ts)
            .unwrap();
    }

    for step in 0..50_000usize {
        ts += 1;
        let op = rng.random_range(0..18u8);
        let u_idx = rng.random_range(0..users.len());
        let v_idx = (u_idx + 1 + rng.random_range(0..(users.len() - 1))) % users.len();
        let u = &users[u_idx];
        let v = &users[v_idx];

        let before_bal = ledger.user_balance(u);
        match op {
            0 => {
                // EpochMint (with automatic 50% garnishment if in debt)
                let amt = rng.random_range(100..=10_000) * MBP_PER_BP;
                let (out, garn) = ledger
                    .commit_epoch_mint(&format!("ep{step}"), u, &format!("ih{step}"), amt, ts)
                    .unwrap();
                assert_eq!(out, CommitOutcome::Applied);
                debt_garnished_total += garn;
                applied_ops += 1;
            }
            1 => {
                let amt = rng.random_range(50..=5_000) * MBP_PER_BP;
                assert_eq!(
                    ledger
                        .commit_reward_mint("r", &format!("{step}"), u, amt, ts)
                        .unwrap(),
                    CommitOutcome::Applied
                );
                applied_ops += 1;
            }
            2 => {
                let amt = rng.random_range(1_000..=5_000) * MBP_PER_BP;
                let rid = format!("rq{step}");
                if before_bal >= amt {
                    ledger.commit_req_lock(&rid, u, 0, amt, ts).unwrap();
                    open_reqs.push((rid, u.clone(), amt));
                    applied_ops += 1;
                }
            }
            3 => {
                if let Some((rid, contrib, amt)) = open_reqs.pop() {
                    let is_vanguard = step % 2 == 0;
                    ledger
                        .commit_req_settle(&rid, v, &[(contrib, amt, is_vanguard)], ts)
                        .unwrap();
                    applied_ops += 1;
                }
            }
            4 => {
                if let Some((rid, contrib, amt)) = open_reqs.pop() {
                    ledger
                        .commit_req_expire_90d(&rid, &[(contrib, amt)], ts)
                        .unwrap();
                    applied_ops += 1;
                }
            }
            5 => {
                if let Some((rid, contrib, amt)) = open_reqs.pop() {
                    ledger
                        .commit_req_cancel(&rid, &[(contrib, amt)], ts)
                        .unwrap();
                    applied_ops += 1;
                }
            }
            6 => {
                if before_bal >= DISPUTE_BOND_MBP {
                    let did = format!("dp{step}");
                    ledger.commit_dispute_lock(&did, u, ts).unwrap();
                    open_disps.push((did, u.clone(), v.clone()));
                    applied_ops += 1;
                }
            }
            7 => {
                if let Some((did, disp, _)) = open_disps.pop() {
                    ledger.commit_dispute_upheld(&did, &disp, ts).unwrap();
                    applied_ops += 1;
                }
            }
            8 => {
                if let Some((did, _, fill)) = open_disps.pop() {
                    ledger.commit_dispute_rejected(&did, &fill, ts).unwrap();
                    applied_ops += 1;
                }
            }
            9 => {
                if before_bal >= FLAG_BOND_MBP {
                    let fid = format!("fl{step}");
                    ledger.commit_flag_lock(&fid, u, FLAG_BOND_MBP, ts).unwrap();
                    open_flags.push((fid, u.clone(), v.clone(), FLAG_BOND_MBP));
                    applied_ops += 1;
                }
            }
            10 => {
                if let Some((fid, flagger, uploader, bond)) = open_flags.pop() {
                    ledger
                        .commit_flag_upheld_defect(
                            &fid,
                            &flagger,
                            &uploader,
                            bond,
                            PATROL_REWARD_MBP,
                            ts,
                        )
                        .unwrap();
                    applied_ops += 1;
                }
            }
            11 => {
                if let Some((fid, flagger, uploader, bond)) = open_flags.pop() {
                    ledger
                        .commit_flag_upheld_fraud(
                            &fid,
                            &flagger,
                            &uploader,
                            bond,
                            500 * MBP_PER_BP,
                            PATROL_REWARD_MBP,
                            ts,
                        )
                        .unwrap();
                    applied_ops += 1;
                }
            }
            12 => {
                if let Some((fid, flagger, _, bond)) = open_flags.pop() {
                    ledger
                        .commit_flag_upheld_malware(&fid, &flagger, bond, ts)
                        .unwrap();
                    applied_ops += 1;
                }
            }
            13 => {
                if let Some((fid, flagger, _, bond)) = open_flags.pop() {
                    ledger
                        .commit_flag_self_retract(&fid, &flagger, bond, ts)
                        .unwrap();
                    applied_ops += 1;
                }
            }
            14 => {
                if let Some((fid, _, uploader, bond)) = open_flags.pop() {
                    ledger
                        .commit_flag_rejected(&fid, &uploader, bond, ts)
                        .unwrap();
                    applied_ops += 1;
                }
            }
            15 => {
                let amt = rng.random_range(100..=2_500) * MBP_PER_BP;
                if before_bal >= amt {
                    ledger
                        .commit_sink_burn("buf", &format!("{step}"), u, amt, ts)
                        .unwrap();
                    applied_ops += 1;
                }
            }
            16 => {
                if before_bal >= VOUCHER_BURN_MBP {
                    ledger
                        .commit_voucher_burn(u, &format!("y{step}"), ts)
                        .unwrap();
                    applied_ops += 1;
                }
            }
            _ => {
                // Clawback intentionally allowed to exceed balance to test debt spill!
                let amt = rng.random_range(10_000..=1_000_000) * MBP_PER_BP;
                let (out, collected, shortfall) = ledger
                    .commit_fraud_clawback(&format!("cl{step}"), u, amt, ts)
                    .unwrap();
                assert_eq!(out, CommitOutcome::Applied);
                assert_eq!(collected + shortfall, amt);
                applied_ops += 1;
            }
        }

        // Capture sample committed tx for replay fuzzing.
        if step % 17 == 0 {
            if let Some(last) = ledger.journal().last() {
                if recent_idems.len() < 128 {
                    recent_idems.push(last.clone());
                } else {
                    let idx = step % recent_idems.len();
                    recent_idems[idx] = last.clone();
                }
            }
        }
        // Replay a previously applied transaction -> MUST return Duplicate with 0 delta!
        if step % 4 == 0 && !recent_idems.is_empty() {
            let replay = recent_idems[rng.random_range(0..recent_idems.len())].clone();
            let before_sum: i64 = ledger.balances().values().copied().sum();
            let before_len = ledger.tx_count();
            assert_eq!(ledger.commit(replay).unwrap(), CommitOutcome::Duplicate);
            assert_eq!(ledger.tx_count(), before_len);
            assert_eq!(ledger.balances().values().copied().sum::<i64>(), before_sum);
            duplicates_seen += 1;
        }

        if step % 1_000 == 0 {
            ledger.verify_global_conservation().unwrap();
        }
    }

    // Reject unbalanced tx and insufficient user balance.
    assert_eq!(
        ledger.commit(LedgerTx {
            idem_key: "bad-unbal".into(),
            kind: TxKind::RewardMint,
            ts_secs: ts,
            legs: vec![
                LedgerLeg {
                    account: AccountId::TreasuryMint,
                    delta_mbp: -100,
                },
                LedgerLeg {
                    account: AccountId::user("u00"),
                    delta_mbp: 99,
                },
            ],
        }),
        Err(EconError::UnbalancedTransaction(-1))
    );

    // Explicit exact 50% garnishment proof.
    let mut g = Ledger::new();
    let debtor = mid("debtor");
    let (_, collected, shortfall) = g
        .commit_fraud_clawback("case-1", &debtor, 1_000 * MBP_PER_BP, ts)
        .unwrap();
    assert_eq!(collected, 0);
    assert_eq!(shortfall, 1_000 * MBP_PER_BP);
    assert_eq!(g.unpaid_debt(&debtor), 1_000 * MBP_PER_BP);
    let (_, garn) = g
        .commit_epoch_mint("e1", &debtor, "ih1", 600 * MBP_PER_BP, ts + 1)
        .unwrap();
    assert_eq!(garn, 300 * MBP_PER_BP);
    assert_eq!(g.user_balance(&debtor), 300 * MBP_PER_BP);
    assert_eq!(g.unpaid_debt(&debtor), 700 * MBP_PER_BP);
    g.verify_global_conservation().unwrap();

    ledger.verify_global_conservation().unwrap();
    assert!(applied_ops > 20_000);
    assert!(duplicates_seen > 10_000);
    assert!(debt_garnished_total > 0);
}

#[test]
fn sim_requests_and_flag_brigading() {
    let t0 = 1_700_000_000_i64;
    let mut ledger = Ledger::new();
    let accounts = [
        ("vanguard", 50_000),
        ("normie", 50_000),
        ("uploader", 1_000),
        ("zero_up", 200),
        ("snatch1", 10_000),
        ("snatch2", 10_000),
        ("disputer", 5_000),
        ("arb1", 5_000),
        ("arb2", 5_000),
        ("arb3", 5_000),
    ];
    for (name, bp) in accounts {
        ledger
            .commit_reward_mint("init", name, &mid(name), bp * MBP_PER_BP, t0)
            .unwrap();
    }

    // (a) Vanguard co-funding strictly exempts Vanguard's share only; non-Vanguard pays 5%.
    let mut req = SwarmRequest::create(
        &mut ledger,
        "req1".into(),
        mid("vanguard"),
        mid("st_v"),
        v4(1),
        1_000 * MBP_PER_BP,
        true,
        t0,
    )
    .unwrap();
    req.co_fund(&mut ledger, mid("normie"), 9_000 * MBP_PER_BP, false, t0)
        .unwrap();
    req.submit_fulfillment(mid("vanguard"), true, t0 + 10)
        .unwrap();
    for i in 0..20 {
        req.record_pos_sample(i != 0).unwrap(); // 19/20 == 95% exact!
    }
    let settled = req
        .try_settle(&mut ledger, t0 + 10 + 72 * SECS_PER_HOUR)
        .unwrap();
    // 5% of normie's 9,000 BP = 450 BP; Vanguard's 1,000 BP = 0 BP burn.
    assert_eq!(settled.burn_mbp, 450 * MBP_PER_BP);
    assert_eq!(settled.payout_mbp, 9_550 * MBP_PER_BP);
    // (b) Vanguard self-fill strips Pioneer Bonus and leaderboard points!
    assert!(settled.self_filled);
    assert!(!settled.pioneer_bonus_eligible);
    assert!(!settled.leaderboard_eligible);

    // Direct ledger proof of exact 100 BP Vanguard + 9,900 BP non-Vanguard -> 495 BP burn.
    ledger
        .commit_req_lock("req2", &mid("vanguard"), 0, 100 * MBP_PER_BP, t0)
        .unwrap();
    ledger
        .commit_req_lock("req2", &mid("normie"), 1, 9_900 * MBP_PER_BP, t0)
        .unwrap();
    let (_, pay2, burn2) = ledger
        .commit_req_settle(
            "req2",
            &mid("arb1"),
            &[
                (mid("vanguard"), 100 * MBP_PER_BP, true),
                (mid("normie"), 9_900 * MBP_PER_BP, false),
            ],
            t0 + 100,
        )
        .unwrap();
    assert_eq!(burn2, 495 * MBP_PER_BP);
    assert_eq!(pay2, 9_505 * MBP_PER_BP);

    // Request dispute with 2-of-3 cross-subtree/cross-subnet arbitrators.
    let pool = vec![
        ArbitratorCandidate {
            member_id: mid("disputer"),
            rank: Rank::Sentinel,
            is_supernode: false,
            subtree_anchor: mid("st_d"),
            subnet: v4(3),
        },
        ArbitratorCandidate {
            member_id: mid("vanguard"),
            rank: Rank::Vanguard,
            is_supernode: true,
            subtree_anchor: mid("st_v"),
            subnet: v4(1),
        },
        ArbitratorCandidate {
            member_id: mid("arb1"),
            rank: Rank::Sentinel,
            is_supernode: false,
            subtree_anchor: mid("st_1"),
            subnet: v4(21),
        },
        ArbitratorCandidate {
            member_id: mid("arb2"),
            rank: Rank::Sentinel,
            is_supernode: false,
            subtree_anchor: mid("st_2"),
            subnet: v4(22),
        },
        ArbitratorCandidate {
            member_id: mid("arb3"),
            rank: Rank::Sentinel,
            is_supernode: false,
            subtree_anchor: mid("st_3"),
            subnet: v4(23),
        },
    ];
    let mut rd = SwarmRequest::create(
        &mut ledger,
        "req-disp".into(),
        mid("normie"),
        mid("st_v"),
        v4(1),
        2_000 * MBP_PER_BP,
        false,
        t0,
    )
    .unwrap();
    rd.submit_fulfillment(mid("uploader"), true, t0 + 5)
        .unwrap();
    let chosen = rd
        .open_dispute(
            &mut ledger,
            "disp1".into(),
            mid("disputer"),
            &mid("st_u"),
            &v4(2),
            &pool,
            t0 + 10,
        )
        .unwrap();
    assert!(!chosen.contains(&mid("vanguard")));
    let mut stipends = BTreeMap::new();
    assert!(rd
        .vote_dispute(&mut ledger, &chosen[0], true, &mut stipends, t0 + 20)
        .unwrap()
        .is_none());
    assert!(rd
        .vote_dispute(&mut ledger, &chosen[1], true, &mut stipends, t0 + 21)
        .unwrap()
        .is_none());
    assert_eq!(rd.state, RequestState::Reopened);
    assert_eq!(stipends[&chosen[0]], 50 * MBP_PER_BP);

    // Flagging anti-brigading & C4 anti-collusion tests.
    let mut fe = FlaggingEngine::new();
    // Upload preflight < 200 BP rejected.
    assert!(fe
        .register_release(&ledger, "ih_poor".into(), mid("arb1"), t0)
        .is_ok());
    let poor = mid("poor_up");
    ledger
        .commit_reward_mint("tiny", "p", &poor, 199 * MBP_PER_BP, t0)
        .unwrap();
    assert!(fe
        .register_release(&ledger, "ih_fail".into(), poor, t0)
        .is_err());

    fe.register_release(&ledger, "ih_brig".into(), mid("uploader"), t0)
        .unwrap();
    // 9% (900 bps) SwapReceipt rejected; 10% (1,000 bps) accepted.
    assert_eq!(
        fe.submit_flag(
            &mut ledger,
            "f_9pct".into(),
            "ih_brig",
            mid("snatch1"),
            mid("st_a"),
            v4(40),
            Rank::Seeder,
            false,
            900,
            FlagEvidence::Subjective,
            t0 + 10,
        ),
        Err(EconError::InsufficientSwapReceipt {
            actual_pct_bps: 900
        })
    );

    // (c) 5 subjective flags from 1 sponsor subtree -> NO SoftQuarantine!
    for i in 0..5 {
        let out = fe
            .submit_flag(
                &mut ledger,
                format!("same_{i}"),
                "ih_brig",
                mid("snatch1"),
                mid("st_same"),
                v4(50 + i as u8),
                Rank::Seeder,
                false,
                1_000,
                FlagEvidence::Subjective,
                t0 + 10 + i,
            )
            .unwrap();
        assert_eq!(out.release_state, ReleaseFlagState::Active);
    }

    // (d) Cross-subtree + cross-subnet flag triggers SoftQuarantine!
    let cross = fe
        .submit_flag(
            &mut ledger,
            "cross_1".into(),
            "ih_brig",
            mid("snatch2"),
            mid("st_other"),
            v4(80),
            Rank::Seeder,
            false,
            1_000,
            FlagEvidence::Subjective,
            t0 + 20,
        )
        .unwrap();
    assert!(matches!(
        cross.release_state,
        ReleaseFlagState::SoftQuarantined { .. }
    ));

    // (e) Cross-subtree HonestDefect self-flagging net pair EV == -50 BP (0 BP minted)!
    let u_before = ledger.user_balance(&mid("uploader"));
    let f_before = ledger.user_balance(&mid("snatch2"));
    let mint_before = ledger.balance(&AccountId::TreasuryMint);
    let res = fe
        .resolve_flag(
            &mut ledger,
            "ih_brig",
            "cross_1",
            FlagVerdict::HonestDefect,
            t0 + 50,
        )
        .unwrap();
    assert!(res.hnr_waived);
    assert_eq!(res.patrol_paid_mbp, 150 * MBP_PER_BP);
    assert_eq!(ledger.balance(&AccountId::TreasuryMint), mint_before);
    let u_delta = ledger.user_balance(&mid("uploader")) - u_before;
    let f_delta = ledger.user_balance(&mid("snatch2")) - f_before;
    // Flag bond (+100 BP) was locked earlier; relative to post-lock: f_delta = +250 BP (+100 bond refund +150 patrol).
    assert_eq!(u_delta, -200 * MBP_PER_BP);
    assert_eq!(f_delta, 250 * MBP_PER_BP);
    // Net pair EV including the 100 BP bond lock = -200 + 150 = -50 BP!
    assert_eq!(u_delta + (f_delta - FLAG_BOND_MBP), -50 * MBP_PER_BP);

    // Zero-wallet uploader HonestDefect -> net pair EV == 0 BP (<= 0) + 200 BP debt!
    fe.register_release(&ledger, "ih_zero".into(), mid("zero_up"), t0)
        .unwrap();
    ledger
        .commit_sink_burn("drain", "z", &mid("zero_up"), 200 * MBP_PER_BP, t0 + 5)
        .unwrap();
    fe.submit_flag(
        &mut ledger,
        "fz".into(),
        "ih_zero",
        mid("snatch1"),
        mid("st_z"),
        v4(90),
        Rank::Seeder,
        false,
        1_000,
        FlagEvidence::ManifestMismatchProof,
        t0 + 10,
    )
    .unwrap();
    let fz_post_lock = ledger.user_balance(&mid("snatch1"));
    let r_zero = fe
        .resolve_flag(
            &mut ledger,
            "ih_zero",
            "fz",
            FlagVerdict::HonestDefect,
            t0 + 20,
        )
        .unwrap();
    assert_eq!(r_zero.patrol_paid_mbp, 0);
    assert_eq!(r_zero.uploader_shortfall_debt_mbp, DEFECT_FEE_MBP);
    assert_eq!(
        ledger.user_balance(&mid("snatch1")) - fz_post_lock,
        FLAG_BOND_MBP
    );

    // (f) Self-retract blocked on MalwareProof; 3rd self-retract in 90d -> +1 Tier-1B Strike!
    fe.register_release(&ledger, "ih_mal".into(), mid("uploader"), t0)
        .unwrap();
    fe.submit_flag(
        &mut ledger,
        "fmal".into(),
        "ih_mal",
        mid("snatch1"),
        mid("st_m"),
        v4(91),
        Rank::Seeder,
        false,
        1_000,
        FlagEvidence::MalwareProof,
        t0 + 10,
    )
    .unwrap();
    assert_eq!(
        fe.self_retract(&mut ledger, "ih_mal", &mid("uploader"), t0 + 20),
        Err(EconError::SelfRetractBlockedByMalware)
    );
    for idx in 0..3 {
        let ih = format!("ih_ret_{idx}");
        fe.register_release(&ledger, ih.clone(), mid("uploader"), t0)
            .unwrap();
        let ret = fe
            .self_retract(&mut ledger, &ih, &mid("uploader"), t0 + 60 + idx)
            .unwrap();
        assert!(ret.hnr_waived);
        if idx < 2 {
            assert_eq!(ret.strike_added, None);
        } else {
            assert_eq!(ret.strike_added, Some(ViolationKind::SpamOrBadUpload));
        }
    }

    // (g) 2 rejected flags in 30d -> +2 FlagBrigading Strikes & 50/50 bond forfeiture!
    fe.register_release(&ledger, "ih_ok".into(), mid("uploader"), t0)
        .unwrap();
    let up_b0 = ledger.user_balance(&mid("uploader"));
    for i in 0..2 {
        fe.submit_flag(
            &mut ledger,
            format!("rej_{i}"),
            "ih_ok",
            mid("snatch1"),
            mid("st_b"),
            v4(95),
            Rank::Seeder,
            false,
            1_000,
            FlagEvidence::Subjective,
            t0 + 100 + i,
        )
        .unwrap();
        let rr = fe
            .resolve_flag(
                &mut ledger,
                "ih_ok",
                &format!("rej_{i}"),
                FlagVerdict::Rejected,
                t0 + 120 + i,
            )
            .unwrap();
        if i == 1 {
            assert_eq!(rr.flagger_strikes_added, Some(ViolationKind::FlagBrigading));
        }
    }
    assert_eq!(
        ledger.user_balance(&mid("uploader")) - up_b0,
        2 * (FLAG_BOND_MBP / 2)
    );

    // Regression 1: Tombstoned is terminal — rejecting a later open flag must NOT revive it.
    fe.register_release(&ledger, "ih_tomb".into(), mid("uploader"), t0)
        .unwrap();
    fe.submit_flag(
        &mut ledger,
        "tomb_f1".into(),
        "ih_tomb",
        mid("snatch1"),
        mid("st_t1"),
        v4(96),
        Rank::Seeder,
        false,
        1_000,
        FlagEvidence::ManifestMismatchProof,
        t0 + 200,
    )
    .unwrap();
    fe.submit_flag(
        &mut ledger,
        "tomb_f2".into(),
        "ih_tomb",
        mid("snatch2"),
        mid("st_t2"),
        v4(97),
        Rank::Seeder,
        false,
        1_000,
        FlagEvidence::Subjective,
        t0 + 201,
    )
    .unwrap();
    let r_tomb = fe
        .resolve_flag(
            &mut ledger,
            "ih_tomb",
            "tomb_f1",
            FlagVerdict::HonestDefect,
            t0 + 210,
        )
        .unwrap();
    assert!(matches!(
        r_tomb.release_state,
        ReleaseFlagState::Tombstoned { .. }
    ));
    let r_later_rej = fe
        .resolve_flag(
            &mut ledger,
            "ih_tomb",
            "tomb_f2",
            FlagVerdict::Rejected,
            t0 + 220,
        )
        .unwrap();
    assert!(matches!(
        r_later_rej.release_state,
        ReleaseFlagState::Tombstoned { .. }
    ));
    assert!(matches!(
        fe.releases["ih_tomb"].state,
        ReleaseFlagState::Tombstoned { .. }
    ));

    // Regression 2: 30d Patrol cap clamps payout exactly to 1,500 BP and burns excess.
    let cap_flagger = mid("patrol_cap_user");
    ledger
        .commit_reward_mint("init", "pcap", &cap_flagger, 1_000 * MBP_PER_BP, t0)
        .unwrap();
    fe.member_history
        .entry(cap_flagger.clone())
        .or_default()
        .patrol_earned_30d
        .push((t0 + 100, 1_400 * MBP_PER_BP));
    fe.register_release(&ledger, "ih_pcap1".into(), mid("uploader"), t0)
        .unwrap();
    fe.submit_flag(
        &mut ledger,
        "pcap_f1".into(),
        "ih_pcap1",
        cap_flagger.clone(),
        mid("st_pc"),
        v4(98),
        Rank::Seeder,
        false,
        1_000,
        FlagEvidence::ManifestMismatchProof,
        t0 + 230,
    )
    .unwrap();
    let burn_before = ledger.balance(&AccountId::BurnSink);
    let r_cap1 = fe
        .resolve_flag(
            &mut ledger,
            "ih_pcap1",
            "pcap_f1",
            FlagVerdict::HonestDefect,
            t0 + 240,
        )
        .unwrap();
    assert_eq!(r_cap1.patrol_paid_mbp, 100 * MBP_PER_BP);
    assert_eq!(
        fe.member_history[&cap_flagger].patrol_used_30d(t0 + 240),
        PATROL_CAP_30D_MBP
    );
    // Remaining 100 BP of the 200 BP defect fee goes to SYS:BURN_SINK (no minting, cap exact).
    assert_eq!(
        ledger.balance(&AccountId::BurnSink) - burn_before,
        100 * MBP_PER_BP
    );
    fe.register_release(&ledger, "ih_pcap2".into(), mid("uploader"), t0)
        .unwrap();
    fe.submit_flag(
        &mut ledger,
        "pcap_f2".into(),
        "ih_pcap2",
        cap_flagger.clone(),
        mid("st_pc"),
        v4(98),
        Rank::Seeder,
        false,
        1_000,
        FlagEvidence::ManifestMismatchProof,
        t0 + 250,
    )
    .unwrap();
    let claw_before = ledger.balance(&AccountId::ClawbackSink);
    let r_cap2 = fe
        .resolve_flag(
            &mut ledger,
            "ih_pcap2",
            "pcap_f2",
            FlagVerdict::DeceptiveFraud,
            t0 + 260,
        )
        .unwrap();
    assert_eq!(r_cap2.patrol_paid_mbp, 0);
    assert_eq!(
        fe.member_history[&cap_flagger].patrol_used_30d(t0 + 260),
        PATROL_CAP_30D_MBP
    );
    assert_eq!(
        ledger.balance(&AccountId::ClawbackSink) - claw_before,
        DEFECT_FEE_MBP
    );

    ledger.verify_global_conservation().unwrap();
}

#[test]
fn sim_cohort_vouchers_and_economics_bounds() {
    let t0 = 1_700_000_000_i64;
    let mut rng = StdRng::seed_from_u64(0x00C0_4020_0024);

    // Pricing curve verification.
    assert_eq!(cohort_price_usd(1, false, false), 0);
    assert_eq!(cohort_price_usd(500, false, false), 0);
    assert_eq!(cohort_price_usd(501, false, false), 5);
    assert_eq!(cohort_price_usd(1000, false, false), 5);
    assert_eq!(cohort_price_usd(1001, false, false), 10);
    assert_eq!(cohort_price_usd(1501, false, false), 20);
    assert_eq!(cohort_price_usd(10, true, false), 20);
    assert_eq!(cohort_price_usd(10, false, true), 0);

    // Coarse Ignition buckets + 180d safety valve.
    assert_eq!(coarse_ignition_bucket(449), 425);
    assert_eq!(coarse_ignition_bucket(450), 450);
    assert_eq!(coarse_ignition_bucket(499), 495);
    assert_eq!(coarse_ignition_bucket(500), 500);
    let valve = ignition_meter_view(120, t0, None, t0 + 180 * SECS_PER_DAY);
    assert!(valve.ignited);
    assert_eq!(valve.display_bucket, 500);

    // Anti-squatting Day-31 reclamation & 1-time activation_proof_claimed.
    assert_eq!(
        evaluate_activation_status(29 * SECS_PER_DAY, 0, 10.0),
        ActivationStatus::Pending
    );
    assert_eq!(
        evaluate_activation_status(31 * SECS_PER_DAY, 0, 10.0),
        ActivationStatus::ReclaimDue
    );
    assert_eq!(
        evaluate_activation_status(5 * SECS_PER_DAY, 1, 0.0),
        ActivationStatus::Activated
    );
    assert_eq!(
        evaluate_activation_status(5 * SECS_PER_DAY, 0, 72.0),
        ActivationStatus::Activated
    );

    let mut ve = VoucherEngine::new();
    let mut ledger = Ledger::new();
    ve.claim_activation_proof(&mid("m_0001")).unwrap();
    assert_eq!(
        ve.claim_activation_proof(&mid("m_0001")),
        Err(EconError::ActivationProofAlreadyClaimed)
    );

    // 2,000-user 24-month lifecycle sim (1,600 hosted seats).
    let active_hosted_seats = 1_600usize;
    let total_users = 2_000usize;
    let mut quarterly_medians = Vec::new();
    for i in 0..total_users {
        let m = mid(&format!("u_{i:04}"));
        ledger
            .commit_reward_mint("sim", &format!("init_{i}"), &m, 400_000 * MBP_PER_BP, t0)
            .unwrap();
    }

    let mut max_self_per_365 = 0usize;
    let mut max_gift_per_365 = 0usize;
    for quarter in 0..8usize {
        let q_now = t0 + (quarter as i64 + 1) * 90 * SECS_PER_DAY;
        let mut q_velocities = Vec::with_capacity(total_users);

        // Steady-state calibrated quarterly minting + Mastery burn sinks.
        for i in 0..total_users {
            let yield_bp = rng.random_range(900..=1_300); // median ~1,100 BP/day
            q_velocities.push(yield_bp);
            let m = mid(&format!("u_{i:04}"));
            let metrics = FreeYearMetrics {
                weeks_at_98pct: if i % 4 == 0 { 48 } else { 40 },
                strikes_365d: 0,
                rescues: 10 + (i % 5) as u32,
                pioneer_uploads: 5,
                request_fills: 3,
                retention_score: 0.99,
                is_supernode: i < 20,
                witness_weeks_at_98pct: 48,
                exposure_e: 0.5,
                budget_b: 3.5,
            };
            if i < 20 && quarter % 4 == 3 {
                let _ = ve.issue_supernode_witness(&m, &metrics, active_hosted_seats, q_now);
            } else if i % 4 == 0 && quarter == 3 {
                if let Ok(kind) = ve.issue_mastery(
                    &mut ledger,
                    &m,
                    &metrics,
                    &format!("y{}", quarter / 4),
                    active_hosted_seats,
                    q_now,
                ) {
                    assert!(matches!(
                        kind,
                        VoucherKind::EarnedFreeYear | VoucherKind::GiftASeat
                    ));
                }
            }
            if let Some(st) = ve.members.get(&m) {
                max_self_per_365 = max_self_per_365.max(st.self_used_365d(q_now));
                max_gift_per_365 = max_gift_per_365.max(st.gift_used_365d(q_now));
            }
        }

        // Seasonal Top 5% awards.
        let cands: Vec<(MemberId, FreeYearMetrics)> = (0..100)
            .map(|i| {
                (
                    mid(&format!("u_{i:04}")),
                    FreeYearMetrics {
                        weeks_at_98pct: 48,
                        strikes_365d: 0,
                        rescues: 20 + (i % 10) as u32,
                        pioneer_uploads: 6,
                        request_fills: 4,
                        retention_score: 0.99,
                        is_supernode: false,
                        witness_weeks_at_98pct: 0,
                        exposure_e: 0.0,
                        budget_b: 3.5,
                    },
                )
            })
            .collect();
        for w in select_seasonal_top_5pct(&cands) {
            let _ = ve.issue_seasonal(&w, active_hosted_seats, q_now);
            if let Some(st) = ve.members.get(&w) {
                max_self_per_365 = max_self_per_365.max(st.self_used_365d(q_now));
                max_gift_per_365 = max_gift_per_365.max(st.gift_used_365d(q_now));
            }
        }

        // Global dilution ceiling MUST never exceed 30%.
        assert!(
            ve.non_sn_issued_365d(q_now) <= (active_hosted_seats as f64 * 0.25).floor() as usize
        );
        assert!(ve.sn_issued_365d(q_now) <= (active_hosted_seats as f64 * 0.05).floor() as usize);
        assert!(ve.dilution_fraction(active_hosted_seats, q_now) <= 0.30 + 1e-9);

        q_velocities.sort_unstable();
        quarterly_medians.push(q_velocities[q_velocities.len() / 2] as f64);
    }

    assert!(max_self_per_365 <= 1);
    assert!(max_gift_per_365 <= 1);

    let min_med = quarterly_medians
        .iter()
        .copied()
        .fold(f64::INFINITY, f64::min);
    let max_med = quarterly_medians.iter().copied().fold(0.0, f64::max);
    assert!((max_med - min_med) / min_med <= 0.20);

    // Zero sequential seat IDs / zero privileged-role strings / zero schema diffs across peer SNs.
    let ign_json = serde_json::to_string(&ignition_meter_view(473, t0, None, t0 + 10)).unwrap();
    let sample_metrics = FreeYearMetrics {
        weeks_at_98pct: 48,
        strikes_365d: 0,
        rescues: 10,
        pioneer_uploads: 5,
        request_fills: 3,
        retention_score: 0.98,
        is_supernode: true,
        witness_weeks_at_98pct: 48,
        exposure_e: 0.5,
        budget_b: 3.5,
    };
    let sn_a_json =
        serde_json::to_value(ve.progress_view(&ledger, &mid("u_0000"), &sample_metrics, t0))
            .unwrap();
    let sn_b_json =
        serde_json::to_value(ve.progress_view(&ledger, &mid("u_0001"), &sample_metrics, t0))
            .unwrap();
    let mut keys_a: Vec<&String> = sn_a_json.as_object().unwrap().keys().collect();
    let mut keys_b: Vec<&String> = sn_b_json.as_object().unwrap().keys().collect();
    keys_a.sort();
    keys_b.sort();
    assert_eq!(keys_a, keys_b);
    let combined = format!("{ign_json}{sn_a_json}").to_ascii_lowercase();
    assert!(!combined.contains("seat_id"));
    assert!(!combined.contains("seat_number"));
    assert!(!combined.contains("473"));
    assert!(!combined.contains("is_founder"));

    // Unit economics sensitivity bounds.
    let rep_500 = compute_unit_economics(&EconomicsParams {
        total_swarm_seats: 500,
        ..Default::default()
    });
    assert_eq!(rep_500.fixed_cost_breakeven_hosted_seats, 60);
    assert!((rep_500.y2_net_usd - 2_935.2).abs() < 2.0);
    assert!(rep_500.y2_net_margin >= 0.69);
    assert!(rep_500.y2_contribution_margin >= 0.85);

    // Every swarm size with > 100 hosted seats achieves Y2 contribution margin >= 65%.
    for seats in [150u64, 500, 1_000, 1_500, 2_500, 5_000] {
        let rep = compute_unit_economics(&EconomicsParams {
            total_swarm_seats: seats,
            ..Default::default()
        });
        assert!(rep.y2_contribution_margin >= 0.65);
        assert!(rep.y2_net_usd > 0.0);
    }

    // Verify 150k BP burn occurred cleanly in ledger.
    assert!(ledger.balance(&AccountId::BurnSink) >= VOUCHER_BURN_MBP);
    ledger.verify_global_conservation().unwrap();
}

#[test]
fn sim_180d_liquidity_pos_and_sybil() {
    let t0 = 1_700_000_000_i64;
    let mut rng = StdRng::seed_from_u64(0x180D_51B1_2026);

    // 100-node 180d sim: 10% fast seedbox, 90% 50Mbps honest home NAS.
    let mut hnr_lockouts = 0usize;
    let mut naive_ratio_lockouts = 0usize;
    for i in 0..100usize {
        let is_seedbox = i < 10;
        let mut obs = Vec::new();
        let mut downloaded = 0f64;
        let mut uploaded = 0f64;
        for d in 0..180i64 {
            if d % 10 == 0 {
                let sz = rng.random_range(1..=15) * GIB;
                downloaded += sz as f64;
                let mut ob = Obligation::new(format!("ih_{i}_{d}"), sz, t0 + d * SECS_PER_DAY);
                // Honest 24/7 home NAS clears by seed time even with low upload ratio (0.15–0.35).
                let ratio = if is_seedbox {
                    rng.random_range(1.2..=3.0)
                } else {
                    rng.random_range(0.10..=0.35)
                };
                uploaded += sz as f64 * ratio;
                ob.credit_progress(170 * SECS_PER_HOUR, (sz as f64 * ratio) as u64);
                obs.push(ob);
            }
        }
        let mut coal = OutageCoalescer::default();
        if coal.evaluate_defaults(&mut obs, t0 + 180 * SECS_PER_DAY, false) > 0 {
            hnr_lockouts += 1;
        }
        if !is_seedbox && (uploaded / downloaded.max(1.0)) < 0.8 {
            naive_ratio_lockouts += 1;
        }
    }
    assert_eq!(hnr_lockouts, 0);
    assert!(naive_ratio_lockouts > 55);

    // 72h Outage-Coalescing: 5 simultaneous overdue defaults emit AT MOST +1 Tier-1A strike.
    let mut coal = OutageCoalescer::default();
    let mut simultaneous: Vec<Obligation> = (0..5)
        .map(|i| Obligation::new(format!("sim_{i}"), 2 * GIB, t0))
        .collect();
    let s_fired = coal.evaluate_defaults(&mut simultaneous, t0 + 15 * SECS_PER_DAY, false);
    assert_eq!(s_fired, 1);
    assert!(simultaneous.iter().all(|o| o.unsettled_debt));

    // 10s cold HDD wake -> 0 Tier-1C strikes; 3 consecutive Phase-2 fails post-6h -> Tier-1C!
    let mut pos = PosComplianceTracker::default();
    assert!(!pos.record_pos_result(10_000, true, t0));
    assert!(!pos.record_pos_result(16_000, false, t0 + 60)); // wake timeout != Tier-1C
    assert!(!pos.record_pos_result(500, false, t0 + 120));
    assert!(!pos.record_pos_result(500, false, t0 + 180));
    assert!(pos.record_pos_result(500, false, t0 + 7 * SECS_PER_HOUR));

    // Selective-Service: >= 2 cross-subtree/cross-subnet choke reports -> Mystery-Shopper -> Tier-2.
    assert!(!PosComplianceTracker::should_launch_mystery_shopper(&[
        (mid("st_a"), v4(1), 130),
        (mid("st_a"), v4(2), 130),
    ]));
    assert!(PosComplianceTracker::should_launch_mystery_shopper(&[
        (mid("st_a"), v4(1), 130),
        (mid("st_b"), v4(2), 130),
    ]));
    assert!(!pos.record_mystery_shopper_fail(t0 + 10));
    assert!(pos.record_mystery_shopper_fail(t0 + 600)); // 2nd in 24h -> Tier-2!

    // /24 Sybil collapse: 5 accounts on one /24 -> n_t == 1, daily cap 9,000 BP/d,
    // 0 scarcity unlock without cross-subtree & cross-subnet c_t >= 2.
    let same_subnet_peers = vec![v4(7), v4(7), v4(7), v4(7), v4(7)];
    assert_eq!(collapsed_seeder_count(&same_subnet_peers), 1);
    let sybil_unproven = MintInput {
        infohash: "ih_syb".into(),
        size_bytes: 10 * GIB,
        is_audio_or_ebook: false,
        seeder_subnets: same_subnet_peers.clone(),
        completions: vec![
            CompletionRecord {
                subtree_anchor: mid("st_a"),
                subnet: v4(7),
            },
            CompletionRecord {
                subtree_anchor: mid("st_a"),
                subnet: v4(7),
            },
        ],
        fulfilled_verified_request: false,
        seed_age_days: 10.0,
        is_swarm_original: false,
        is_active_rescue_30d: false,
        prior_seeder_30d: false,
    };
    let sybil_proven = MintInput {
        completions: vec![
            CompletionRecord {
                subtree_anchor: mid("st_a"),
                subnet: v4(7),
            },
            CompletionRecord {
                subtree_anchor: mid("st_b"),
                subnet: v4(8),
            },
        ],
        ..sybil_unproven.clone()
    };
    assert!(compute_hourly_base_mbp(&sybil_unproven) < compute_hourly_base_mbp(&sybil_proven));

    // Size floor: < 50 MiB non-audio yields 0 mBP; 10 MiB audio yields > 0 mBP.
    let tiny = MintInput {
        size_bytes: 20 * MIB,
        ..sybil_proven.clone()
    };
    assert_eq!(compute_hourly_base_mbp(&tiny), 0);
    let audio = MintInput {
        size_bytes: 10 * MIB,
        is_audio_or_ebook: true,
        ..sybil_proven
    };
    assert!(compute_hourly_base_mbp(&audio) > 0);

    // 5 accounts on 10.0.7.0/24 capped at 9,000 BP/day aggregate!
    let mut user_subnets = BTreeMap::new();
    let mut user_torrents = BTreeMap::new();
    for i in 0..5 {
        let m = mid(&format!("syb_{i}"));
        user_subnets.insert(m.clone(), v4(7));
        user_torrents.insert(m, vec![6_000 * MBP_PER_BP]);
    }
    let (_, subnet_totals) = apply_daily_mint_caps(&user_subnets, &user_torrents);
    assert_eq!(subnet_totals[&v4(7)], 9_000 * MBP_PER_BP);

    // Bilateral upload bonus capped at 1.0x torrent size.
    let (mbp1, cred1) = bilateral_upload_bonus_mbp(8 * GIB, 10 * GIB, 0);
    assert_eq!(mbp1, 40 * MBP_PER_BP);
    let (mbp2, cred2) = bilateral_upload_bonus_mbp(8 * GIB, 10 * GIB, cred1);
    assert_eq!(cred2, 2 * GIB);
    assert_eq!(mbp2, 10 * MBP_PER_BP);
    let (mbp3, cred3) = bilateral_upload_bonus_mbp(8 * GIB, 10 * GIB, cred1 + cred2);
    assert_eq!((mbp3, cred3), (0, 0));

    // Same-subtree Rescue laundering rejected + 48h durability gate enforced.
    let cand = RescueCandidate {
        infohash: "ih_resc".into(),
        age_secs: 20 * SECS_PER_DAY,
        scarce_duration_secs: 48 * SECS_PER_HOUR,
        seeder_subnets: vec![v4(50)],
        completions: vec![
            CompletionRecord {
                subtree_anchor: mid("st_a"),
                subnet: v4(51),
            },
            CompletionRecord {
                subtree_anchor: mid("st_b"),
                subnet: v4(52),
            },
            CompletionRecord {
                subtree_anchor: mid("st_c"),
                subnet: v4(53),
            },
        ],
        uploader_subtree: mid("st_x"),
        uploader_subnet: v4(60),
        recent_seeder_subtrees_60d: vec![mid("st_friend")],
        recent_seeder_subnets_60d: vec![v4(61)],
    };
    assert!(is_rescue_spawn_eligible(&cand));
    assert!(!is_rescue_redemption_eligible(
        &cand,
        Standing::Cautioned,
        &mid("st_friend"),
        &v4(99),
        true
    ));
    assert!(is_rescue_redemption_eligible(
        &cand,
        Standing::Cautioned,
        &mid("st_clean"),
        &v4(99),
        true
    ));
    let too_short = RescueCandidate {
        scarce_duration_secs: 24 * SECS_PER_HOUR,
        ..cand
    };
    assert!(!is_rescue_spawn_eligible(&too_short));

    // Day-1 Initiate Cryo-Freeze rejected (standard + emergency).
    let mut freeze = CryoFreezeState::default();
    assert!(freeze.activate(1.0, SECS_PER_DAY, 0, t0).is_err());
    assert!(freeze
        .activate_emergency(t0, 1.0, SECS_PER_DAY, 0, t0 + 10)
        .is_err());
    assert!(freeze.activate(1.0, 15 * SECS_PER_DAY, 1, t0).is_ok());

    // 3-strike reauth & SEED_ONLY preservation + ObligationRadarView + rank ladder.
    let mut st = StrikeState::default();
    st.add_strikes(3, t0);
    assert_eq!(st.standing(), Standing::Quarantined);
    assert!(st.standing().can_seed());
    assert!(!st.standing().can_grab_new());
    assert!(st.reauthorize_s3(false, false, t0 + SECS_PER_DAY).is_err());
    assert!(st.reauthorize_s3(true, false, t0 + SECS_PER_DAY).is_ok());
    assert_eq!(st.strikes, 2);
    st.add_strikes(1, t0 + 2 * SECS_PER_DAY);
    assert!(st
        .reauthorize_s3(true, false, t0 + 3 * SECS_PER_DAY)
        .is_ok());
    st.add_strikes(1, t0 + 4 * SECS_PER_DAY);
    assert!(st
        .reauthorize_s3(true, false, t0 + 5 * SECS_PER_DAY)
        .is_err());
    assert!(st.reauthorize_s3(true, true, t0 + 5 * SECS_PER_DAY).is_ok());

    let radar = obligation_radar_view(
        mid("u1"),
        Rank::Archivist,
        &st,
        &freeze,
        &simultaneous,
        13 * SECS_PER_HOUR,
        t0 + 15 * SECS_PER_DAY,
    );
    assert_eq!(radar.unsettled_debt_count, 5);
    assert!(radar.offline_gt_12h_with_debt);

    let r = compute_rank(&RankMetrics {
        tenure_secs: 200 * SECS_PER_DAY,
        cleared_torrents: 50,
        verified_pos_hours: 80_000.0,
        active_footprint_gib: 2_000.0,
        rolling_retention: 0.97,
        rescues: 20,
        accepted_uploads: 5,
        current_strikes: 0,
        strikes_in_180d: 0,
    });
    assert_eq!(r, Rank::Vanguard);
}
