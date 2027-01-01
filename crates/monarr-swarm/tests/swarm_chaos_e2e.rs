#![forbid(unsafe_code)]
//! Phase 6A deterministic loopback chaos E2E suite (5 Supernodes + 20 Members +
//! 1 keyless Mirror + 1 loopback airgapped billing simulator).
//!
//! Covers all 8 drills using real crate APIs, real temp directories, real SQLite
//! `swarm.db` & `swarm_catalog.db`, real loopback HTTP servers, and a real
//! subprocess `SIGKILL` crash/recovery drill — zero external network access.

use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, Duration, TimeZone, Utc};
use monarr_bt::swarm_noise::MyceliumMessage;
use monarr_capmail::{mint_knock_pow, verify_knock_pow, CAPMAIL_PROTOCOL_EPOCH};
use monarr_core::MediaKind;
use monarr_metainfo::merkle::{compute_file_merkle_root, compute_piece_merkle_root};
use monarr_metainfo::metainfo::{TorrentMetainfo, TorrentVersion};
use monarr_swarm::catalog::{
    CatalogDeltaPage, CatalogQuery, ManifestFileEntry, ManifestMediaInfo, ReleaseManifest,
    ReleaseManifestPayload, SwarmCatalogEngine,
};
use monarr_swarm::db::{
    CatalogFileInput, CatalogReleaseInput, LedgerCommitOutcome, LedgerLegInput, LedgerTxInput,
    SwarmCatalogDb, SwarmDb,
};
use monarr_swarm::flagging::{SubmitFlagInput, SwarmFlaggingService};
use monarr_swarm::ingest::{
    rewrite_seed_piece_cow, IngestCandidate, IngestDisposition, SwarmIngestPolicy,
    SwarmIngestService, DECISION_BLOCKED_EXCLUSIVE_SOURCE,
};
use monarr_swarm::mirror::{
    mirror_router, InMemoryMirrorStore, MirrorClient, MirrorConfig, MirrorState,
};
use monarr_swarm::pos::{
    build_bep52_block_proof, PosCoordinator, PosFileManifest, PosOutcome, POS_BURST_BLOCK_COUNT,
};
use monarr_swarm::quorum::{
    HnrObligationSnapshot, PskRolloverOrchestrator, SupernodeSigner, WarningAttemptOutcome,
    WarningAttemptRecord, WarningStage, WitnessQuorumCoordinator,
};
use monarr_swarm::{SwarmConfig, SwarmPaths};
use monarr_swarm_crypto::certs::{
    LeaseValidity, PskEpochSession, StandingState, SwarmStandingLease, SwarmSupernodeCert,
    PARTITION_SEED_ONLY_FALLBACK_SECS,
};
use monarr_swarm_crypto::genesis::{GenesisSupernode, SwarmGenesis};
use monarr_swarm_crypto::governance::{
    succession_quorum, EquivocationSlashingProof, GovernanceEpochCheckpoint, RootState,
    SuccessionFinal, SuccessionIntent, SuccessionVote, CONTEST_WINDOW_SECS, DEAD_MAN_SILENCE_SECS,
    DOMAIN_GOV_CHECKPOINT,
};
use monarr_swarm_crypto::voucher::{
    ActivationProofToken, InMemoryActivationClaimStore, SwarmVoucher, VoucherKind,
};
use monarr_swarm_crypto::{
    compute_capmail_commitment, generate_x25519_pubkey_b64, SigEnvelope, SwarmCryptoError,
    SwarmSigningKey,
};
use monarr_swarm_econ::flagging::{FlagEvidence, FlagVerdict};
use monarr_swarm_econ::tree_risk::{
    ClusterTree, CollapseTrigger, StrikeRecord, ADOPTION_MATURITY_SECS, DAMPING_GAMMA,
    MAX_VETERAN_ADOPTIONS_PER_30D,
};
use monarr_swarm_econ::vouchers::{
    coarse_ignition_bucket, cohort_price_usd, evaluate_activation_status, ignition_meter_view,
    ActivationStatus, FreeYearMetrics, VoucherEngine, COHORT1_IGNITION_SEATS,
    IGNITION_SAFETY_VALVE_SECS,
};
use monarr_swarm_econ::{
    AccessMode, EconError, MemberId, Rank, Standing, SubnetPrefix, ViolationKind, MBP_PER_BP,
    SECS_PER_DAY,
};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use sha2::{Digest as Sha2Digest, Sha256};
use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use tempfile::TempDir;
use tokio::net::{TcpListener, TcpStream};
use uuid::Uuid;

fn base_time() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 26, 12, 0, 0)
        .single()
        .expect("valid timestamp")
}

fn make_genesis_and_supernodes(
    count: usize,
    not_before_utc: DateTime<Utc>,
) -> (
    SwarmSigningKey,
    SwarmSigningKey,
    SwarmGenesis,
    String,
    Vec<SupernodeSigner>,
) {
    let root_sk = SwarmSigningKey::generate().unwrap();
    let recovery_sk = SwarmSigningKey::generate().unwrap();
    let mut entries = Vec::with_capacity(count);
    let mut signers = Vec::with_capacity(count);
    let dummy_swarm = hex::encode([0x10u8; 32]);

    for i in 0..count {
        let sk = SwarmSigningKey::generate().unwrap();
        let x_pk = generate_x25519_pubkey_b64().unwrap();
        let commit =
            compute_capmail_commitment(&dummy_swarm, &format!("sn{i}@capmail.example")).unwrap();
        let cert_id = Uuid::new_v4();
        let cert = SwarmSupernodeCert::new_uniform(
            cert_id,
            sk.public_key_b64(),
            x_pk.clone(),
            commit.clone(),
            10,
            not_before_utc,
        );
        entries.push(GenesisSupernode {
            cert_id,
            ed25519_pubkey_b64: sk.public_key_b64(),
            x25519_pubkey_b64: x_pk,
            capmail_commitment: commit,
            invite_quota: 10,
        });
        signers.push(SupernodeSigner { cert, key: sk });
    }
    signers.sort_by_key(|s| s.cert.cert_id);

    let rec_hash = SwarmGenesis::recovery_root_pk_hash_of(&recovery_sk.public_key_bytes());
    let genesis = SwarmGenesis::new(
        root_sk.public_key_b64(),
        rec_hash,
        not_before_utc,
        entries,
        vec!["capmail.example".to_string()],
    )
    .unwrap();
    let env = genesis.sign_genesis(&root_sk).unwrap();
    let swarm_id = SwarmGenesis::verify_genesis_envelope(&env).unwrap();
    let swarm_id_hex = hex::encode(swarm_id);
    (root_sk, recovery_sk, genesis, swarm_id_hex, signers)
}

fn assert_no_shm_files(dir: &Path) {
    let mut shm = Vec::new();
    for entry in fs::read_dir(dir).expect("read dir") {
        let name = entry
            .expect("dir entry")
            .file_name()
            .to_string_lossy()
            .into_owned();
        if name.ends_with("-shm") {
            shm.push(name);
        }
    }
    assert!(shm.is_empty(), "found forbidden SQLite -shm files: {shm:?}");
}

fn make_8piece_file_and_manifest() -> (Vec<u8>, PosFileManifest) {
    let piece_len = 32 * 1024usize;
    let pieces_count = 8usize;
    let mut file = Vec::with_capacity(piece_len * pieces_count);
    let mut piece_roots = Vec::with_capacity(pieces_count);
    for p in 0..pieces_count {
        let mut piece = vec![0u8; piece_len];
        for (i, b) in piece.iter_mut().enumerate() {
            *b = ((p * 41 + i * 17) & 0xFF) as u8;
        }
        piece_roots.push(compute_piece_merkle_root(&piece, piece_len));
        file.extend_from_slice(&piece);
    }
    let pieces_root = compute_file_merkle_root(&piece_roots, piece_len);
    let manifest = PosFileManifest {
        info_hash: [0x51; 32],
        file_index: 0,
        file_length: file.len() as u64,
        piece_length: piece_len as u32,
        pieces_root,
    };
    (file, manifest)
}

// ---------------------------------------------------------------------------
// Drill 1: m=5 Genesis Quorum & PSK Rotation / Eviction PCS
// ---------------------------------------------------------------------------

#[tokio::test]
async fn drill_1_m5_genesis_quorum_and_psk_rotation_pcs() {
    let now = base_time();
    let (_root_sk, _rec_sk, _genesis, swarm_id_hex, sns) = make_genesis_and_supernodes(5, now);
    let active_certs: Vec<SwarmSupernodeCert> = sns.iter().map(|s| s.cert.clone()).collect();

    // Verify 5-Supernode adaptive quorum (3-of-5, 6h leases, strikes enabled).
    let mut quorum = WitnessQuorumCoordinator::new(&swarm_id_hex, active_certs.clone()).unwrap();
    assert!(!quorum.strikes_and_slashing_paused(now));

    let member_id = Uuid::new_v4();
    let witness_refs: Vec<&SupernodeSigner> = sns[1..].iter().collect();
    let issued = quorum
        .issue_lease(
            member_id,
            sns[0].cert.cert_id,
            None,
            StandingState::Active,
            20_813,
            0,
            None,
            None,
            &witness_refs,
            now,
        )
        .unwrap();
    assert_eq!(issued.policy.threshold, 3);
    assert_eq!(issued.policy.panel_size, 5);
    assert!(issued.token.starts_with("scap1."));
    let access = quorum.evaluate_lease_token(&issued.token, now).unwrap();
    assert_eq!(access.validity, LeaseValidity::Active);
    assert!(access.allow_new_grabs);

    // Derive SwarmEpochPSK_e across all 5 Genesis Supernodes.
    let mut orch = PskRolloverOrchestrator::new(&swarm_id_hex).unwrap();
    let out_e0 = orch
        .execute_rollover(20_813, 0, &active_certs, &sns, &BTreeSet::new(), now)
        .unwrap();
    assert_eq!(out_e0.derived_by.len(), 5);
    assert_eq!(out_e0.summary.revealed_cert_ids.len(), 5);
    let psk_e0 = *out_e0.psk;

    // Daily advance with 1 Supernode crashing after Round 1 still converges over 4 canonical revealed_cert_ids.
    let mut dropped = BTreeSet::new();
    dropped.insert(sns[4].cert.cert_id);
    let out_next_day = orch
        .execute_rollover(
            20_814,
            0,
            &active_certs,
            &sns,
            &dropped,
            now + Duration::days(1),
        )
        .unwrap();
    assert_eq!(out_next_day.summary.committed_cert_ids.len(), 5);
    assert_eq!(out_next_day.summary.revealed_cert_ids.len(), 4);
    assert!(!out_next_day
        .summary
        .revealed_cert_ids
        .contains(&sns[4].cert.cert_id));
    assert_ne!(*out_next_day.psk, psk_e0);

    // Same-day eviction PCS rollover (rev + 1) evicting sns[0]: prev_day_psk MUST be purged!
    let evicted = &sns[0];
    let out_evict = orch
        .trigger_eviction_pcs_rollover(
            &mut quorum,
            evicted.cert.cert_id,
            &sns,
            now + Duration::days(1) + Duration::minutes(5),
        )
        .unwrap();
    assert_eq!((out_evict.day, out_evict.rev), (20_814, 1));
    assert_eq!(out_evict.derived_by.len(), 4);
    assert_ne!(*out_evict.psk, *out_next_day.psk);
    assert_eq!(out_evict.schedule.current_psk(), &*out_evict.psk);
    assert_ne!(out_evict.schedule.current_psk(), &*out_next_day.psk);
    let midnight_20814 = Utc.timestamp_opt(20_814 * 86_400, 0).single().unwrap();
    assert_eq!(
        out_next_day.schedule.acceptable_prev_psk(midnight_20814),
        Some(&psk_e0),
        "normal daily rotation retains ±1h midnight overlap PSK"
    );
    assert_eq!(
        out_evict.schedule.acceptable_prev_psk(midnight_20814),
        None,
        "eviction PCS rollover must drop previous-day overlap PSK immediately"
    );

    // Direct PCS proof: evicted member cannot finalize SwarmEpochPSK_{e+1} even attempting Round 1/2.
    let remaining_certs = quorum.active_supernodes(now + Duration::days(1) + Duration::minutes(5));
    let remaining_signers: Vec<SupernodeSigner> = sns[1..].to_vec();
    let mut rem_sessions = Vec::new();
    for s in &remaining_signers {
        rem_sessions.push(
            PskEpochSession::start_round1(
                &swarm_id_hex,
                20_814,
                2,
                s.cert.clone(),
                s.key.clone(),
                &remaining_certs,
            )
            .unwrap(),
        );
    }
    let evicted_session = PskEpochSession::start_round1(
        &swarm_id_hex,
        20_814,
        2,
        evicted.cert.clone(),
        evicted.key.clone(),
        &active_certs,
    )
    .unwrap();
    let commits: Vec<_> = rem_sessions
        .iter()
        .map(|s| s.round1_commit().clone())
        .collect();
    let mut seals = Vec::new();
    let mut revealed = Vec::new();
    for s in &rem_sessions {
        let seal = s.produce_round2_seal(&commits, &remaining_certs).unwrap();
        assert!(
            !seal.sealed_shares.contains_key(&evicted.cert.cert_id),
            "remaining supernodes must never seal PSK share to evicted member"
        );
        revealed.push(s.cert_id());
        seals.push(seal);
    }
    let signer_pairs: Vec<(SwarmSigningKey, SwarmSupernodeCert)> = remaining_signers
        .iter()
        .map(|s| (s.key.clone(), s.cert.clone()))
        .collect();
    let summary = monarr_swarm_crypto::certs::SwarmOperationalEpochSummary::sign_quorum(
        &swarm_id_hex,
        20_814,
        2,
        revealed.clone(),
        revealed,
        &commits,
        &signer_pairs,
        now + Duration::days(1) + Duration::minutes(10),
    )
    .unwrap();
    let err = evicted_session
        .finalize_psk(&commits, &seals, &summary, &remaining_certs)
        .expect_err("evicted supernode must not derive post-eviction PSK");
    assert!(matches!(err, SwarmCryptoError::ScopeDenied(_)));
}

// ---------------------------------------------------------------------------
// Drill 2: Recursive Cluster Tree depth 0..=4 & Damped Risk Propagation
// ---------------------------------------------------------------------------

#[test]
fn drill_2_recursive_cluster_tree_depth_0_to_4_and_damped_risk() {
    let t0 = 1_750_000_000_i64;
    let mut tree = ClusterTree::new();
    let sn0 = MemberId::new("sn0");
    let m1 = MemberId::new("m1");
    let m2 = MemberId::new("m2");
    let m3 = MemberId::new("m3");
    let m4 = MemberId::new("m4");

    tree.add_supernode(sn0.clone(), SubnetPrefix::v4(10, 0, 1), t0, Rank::Vanguard)
        .unwrap();
    tree.invite_member(&sn0, m1.clone(), SubnetPrefix::v4(10, 1, 1), t0 + 10)
        .unwrap();

    for (parent, child, oct) in [(&m1, &m2, 2u8), (&m2, &m3, 3u8), (&m3, &m4, 4u8)] {
        if let Some(p) = tree.nodes.get_mut(parent) {
            p.rank = Rank::Sentinel;
            p.invite_slots = 2;
        }
        tree.invite_member(parent, child.clone(), SubnetPrefix::v4(10, oct, 1), t0 + 20)
            .unwrap();
    }

    assert_eq!(tree.nodes[&sn0].depth, 0);
    assert_eq!(tree.nodes[&m1].depth, 1);
    assert_eq!(tree.nodes[&m2].depth, 2);
    assert_eq!(tree.nodes[&m3].depth, 3);
    assert_eq!(tree.nodes[&m4].depth, 4);
    assert_eq!(
        tree.nodes[&m4].lineage_path,
        vec![sn0.clone(), m1.clone(), m2.clone(), m3.clone()]
    );

    // Force invite_slots > 0 on depth=4 to prove hard depth cap still forbids inviting.
    tree.nodes.get_mut(&m4).unwrap().rank = Rank::Vanguard;
    tree.nodes.get_mut(&m4).unwrap().invite_slots = 5;
    assert!(!tree.can_invite(&m4, t0 + 30));
    let err = tree
        .invite_member(
            &m4,
            MemberId::new("m5"),
            SubnetPrefix::v4(10, 5, 1),
            t0 + 30,
        )
        .expect_err("depth 4 must reject invite");
    assert_eq!(err, EconError::MaxTreeDepthInviteForbidden);

    // Record a 1.0-severity strike on m4 (tenure < 90d -> w_age = 1.0) and verify gamma = 0.5 damping.
    let eval_now = t0 + 5 * SECS_PER_DAY;
    tree.record_strike(
        &m4,
        StrikeRecord {
            id: "s-depth4".into(),
            kind: ViolationKind::HnrDefault,
            occurred_at: eval_now,
            member_age_days_at_strike: 5,
            proactive_pre_s1: false,
            early_pruned_at: None,
        },
    )
    .unwrap();

    let report = tree.evaluate_all(eval_now);
    let e4 = &report.evals[&m4];
    let e3 = &report.evals[&m3];
    let e2 = &report.evals[&m2];
    let e1 = &report.evals[&m1];
    let e0 = &report.evals[&sn0];

    assert!((DAMPING_GAMMA - 0.5).abs() < 1e-12);
    assert!((e4.c_self - 1.0).abs() < 1e-12);
    assert!((e4.phi - 1.0).abs() < 1e-12);
    assert!((e3.exposure_e - 1.0).abs() < 1e-12);
    assert!((e3.phi - 0.5).abs() < 1e-12);
    assert!((e2.exposure_e - 0.5).abs() < 1e-12);
    assert!((e2.phi - 0.25).abs() < 1e-12);
    assert!((e1.exposure_e - 0.25).abs() < 1e-12);
    assert!((e1.phi - 0.125).abs() < 1e-12);
    assert!((e0.exposure_e - 0.125).abs() < 1e-12);
    assert!((e0.phi - 0.0625).abs() < 1e-12);
}

// ---------------------------------------------------------------------------
// Drill 3: B -> 20 Subtree Collapse & Cross-Cluster Adoption
// ---------------------------------------------------------------------------

#[test]
fn drill_3_b_to_20_subtree_collapse_and_cross_cluster_adoption() {
    let t0 = 1_750_000_000_i64;
    let collapse_at = t0 + 120 * SECS_PER_DAY;
    let mut tree = ClusterTree::new();
    let sn_a = MemberId::new("sn_a");
    let sn_b = MemberId::new("sn_b");

    tree.add_supernode(
        sn_a.clone(),
        SubnetPrefix::v4(10, 10, 1),
        t0,
        Rank::Vanguard,
    )
    .unwrap();
    tree.add_supernode(
        sn_b.clone(),
        SubnetPrefix::v4(10, 20, 1),
        t0,
        Rank::Vanguard,
    )
    .unwrap();
    tree.nodes.get_mut(&sn_b).unwrap().invite_slots = 25;

    // Attach 20 members under Supernode B:
    // - b_0..b_11: 12 clean veterans (>= 90d, S=0)
    // - b_12..b_17: 6 healthy newer members (< 90d, S=0)
    // - b_18: veteran (>= 90d) with S=1
    // - b_19: clean veteran (>= 90d, S=0)
    let mut leaves = Vec::new();
    for i in 0..20usize {
        let mid = MemberId::new(format!("b_{i}"));
        let joined = if (12..=17).contains(&i) {
            collapse_at - 30 * SECS_PER_DAY
        } else {
            t0
        };
        tree.invite_member(
            &sn_b,
            mid.clone(),
            SubnetPrefix::v4(10, 50 + i as u8, 1),
            joined,
        )
        .unwrap();
        leaves.push(mid);
    }
    tree.record_strike(
        &leaves[18],
        StrikeRecord {
            id: "s-b18".into(),
            kind: ViolationKind::HnrDefault,
            occurred_at: collapse_at - 10 * SECS_PER_DAY,
            member_age_days_at_strike: 110,
            proactive_pre_s1: false,
            early_pruned_at: None,
        },
    )
    .unwrap();

    // Collapse Supernode B via personal TriggerC breach (leaves healthy children with 0 collateral strikes).
    tree.record_strike(
        &sn_b,
        StrikeRecord {
            id: "s-snb-t3".into(),
            kind: ViolationKind::CredentialOrTokenLeak,
            occurred_at: collapse_at,
            member_age_days_at_strike: 120,
            proactive_pre_s1: false,
            early_pruned_at: None,
        },
    )
    .unwrap();
    let collapsed = tree.evaluate_and_apply_collapses(collapse_at);
    assert!(collapsed.contains(&(sn_b.clone(), CollapseTrigger::TriggerC)));
    assert!(!tree.nodes[&sn_b].is_supernode);
    assert!(tree.nodes[&sn_b].children.is_empty());

    // All 20 leaves MUST be RESTRICTED_ACCESS (strict SEED_ONLY) with 0 collateral strikes on healthy leaves.
    for (i, leaf) in leaves.iter().enumerate() {
        let node = &tree.nodes[leaf];
        assert!(
            node.restricted_access,
            "{leaf} must enter RESTRICTED_ACCESS"
        );
        assert_eq!(node.standing().access_mode(), AccessMode::SeedOnly);
        assert!(node.standing().can_seed());
        assert!(!node.standing().can_grab_new());
        if i == 18 {
            assert_eq!(node.current_strikes, 1);
            assert_eq!(node.standing(), Standing::RestrictedAccess);
        } else {
            assert_eq!(
                node.current_strikes, 0,
                "healthy leaf {leaf} suffered collateral strike"
            );
        }
    }

    // Adopt 10 clean veterans (>=90d, S=0) into sn_a at 0 slots and depth=1.
    tree.nodes.get_mut(&sn_a).unwrap().invite_slots = 0;
    for leaf in &leaves[..MAX_VETERAN_ADOPTIONS_PER_30D] {
        let cost = tree.adopt_member(&sn_a, leaf, collapse_at).unwrap();
        assert_eq!(cost, 0);
        let n = &tree.nodes[leaf];
        assert_eq!(n.depth, 1);
        assert_eq!(n.cluster_anchor, sn_a);
        assert_eq!(n.previous_supernode.as_ref(), Some(&sn_b));
        assert!(!n.restricted_access);
    }

    // 11th clean veteran hits <= 10/30d adoption cap!
    let cap_err = tree
        .adopt_member(&sn_a, &leaves[10], collapse_at)
        .expect_err("11th clean veteran in 30d must hit cap");
    assert_eq!(
        cap_err,
        EconError::AdoptionRejected("clean-veteran 10/30d adoption cap reached")
    );

    // 90d B_v exclusion: adopted veterans do NOT inflate effective_cohort until +90d.
    assert_eq!(
        tree.evaluate_all(collapse_at).evals[&sn_a].adopted_mature_count,
        0
    );
    assert_eq!(
        tree.evaluate_all(collapse_at + ADOPTION_MATURITY_SECS - 1)
            .evals[&sn_a]
            .adopted_mature_count,
        0
    );
    assert_eq!(
        tree.evaluate_all(collapse_at + ADOPTION_MATURITY_SECS)
            .evals[&sn_a]
            .adopted_mature_count,
        10
    );

    // <90d leaf (b_12) and S=1 veteran (b_18) each cost 1 integer invite slot.
    assert!(tree.adopt_member(&sn_a, &leaves[12], collapse_at).is_err());
    tree.nodes.get_mut(&sn_a).unwrap().invite_slots = 2;
    assert_eq!(
        tree.adopt_member(&sn_a, &leaves[12], collapse_at).unwrap(),
        1
    );
    assert_eq!(
        tree.adopt_member(&sn_a, &leaves[18], collapse_at).unwrap(),
        1
    );
    assert_eq!(tree.nodes[&sn_a].invite_slots, 0);
    assert!(tree.adopt_member(&sn_a, &leaves[13], collapse_at).is_err());
}

// ---------------------------------------------------------------------------
// Drill 4: 90d Dead-Man's Switch, Founder Veto, Equivocation & Succession
// ---------------------------------------------------------------------------

#[test]
fn drill_4_90d_dead_mans_switch_veto_equivocation_and_succession() {
    let t0 = base_time();
    let (old_root_sk, _rec_sk, genesis, swarm_id_hex, sns) = make_genesis_and_supernodes(5, t0);
    let active_certs: Vec<SwarmSupernodeCert> = sns.iter().map(|s| s.cert.clone()).collect();
    let mut state = RootState::from_genesis(&genesis, &swarm_id_hex, "1.0.0".into(), t0).unwrap();

    let q_succ = succession_quorum(active_certs.len()).unwrap();
    assert_eq!(q_succ, 4);

    let new_root_sk = SwarmSigningKey::generate().unwrap();
    let pairs_4: Vec<(SwarmSigningKey, SwarmSupernodeCert)> = sns[..4]
        .iter()
        .map(|s| (s.key.clone(), s.cert.clone()))
        .collect();
    let pairs_3 = pairs_4[..3].to_vec();

    // < 90d silence MUST reject succession.
    let too_early = t0 + Duration::seconds(DEAD_MAN_SILENCE_SECS - 1);
    let early_intent = SuccessionIntent::sign_quorum(
        Uuid::new_v4(),
        1,
        new_root_sk.public_key_b64(),
        t0,
        too_early,
        &swarm_id_hex,
        &pairs_4,
    )
    .unwrap();
    assert!(matches!(
        state.open_succession_intent(&early_intent, &active_certs, too_early),
        Err(SwarmCryptoError::DeadManGateClosed(_))
    ));

    // At >= 90d silence, Q=3 (< 4) fails closed; Q=4 opens 14d contest window.
    let t_90d = t0 + Duration::seconds(DEAD_MAN_SILENCE_SECS);
    let under_quorum = SuccessionIntent::sign_quorum(
        Uuid::new_v4(),
        1,
        new_root_sk.public_key_b64(),
        t0,
        t_90d,
        &swarm_id_hex,
        &pairs_3,
    )
    .unwrap();
    assert!(matches!(
        state.open_succession_intent(&under_quorum, &active_certs, t_90d),
        Err(SwarmCryptoError::InsufficientQuorum { got: 3, need: 4 })
    ));

    let intent_vetoed = SuccessionIntent::sign_quorum(
        Uuid::new_v4(),
        1,
        new_root_sk.public_key_b64(),
        t0,
        t_90d,
        &swarm_id_hex,
        &pairs_4,
    )
    .unwrap();
    state
        .open_succession_intent(&intent_vetoed, &active_certs, t_90d)
        .unwrap();
    assert!(state.pending_contest.is_some());

    // Single-packet Founder veto cancels the active 14d contest immediately.
    let t_veto = t_90d + Duration::days(5);
    let veto_ckpt = GovernanceEpochCheckpoint {
        generation: 0,
        epoch_month: "2027-03".into(),
        issued_at: t_veto,
        active_root_pubkey_b64: old_root_sk.public_key_b64(),
        active_supernode_cert_ids: active_certs.iter().map(|c| c.cert_id).collect(),
        min_alg: monarr_swarm_crypto::AlgId::Ed25519V1,
        min_protocol_version: "1.0.0".into(),
        previous_min_protocol_version: None,
        announced_utc: None,
        sunset_utc: None,
        urgent_cve: false,
        urgent_cve_cosigs: vec![],
        trusted_zk_relay_domains: vec!["capmail.example".into()],
    };
    let veto_env = SigEnvelope::sign(
        &old_root_sk,
        DOMAIN_GOV_CHECKPOINT,
        &swarm_id_hex,
        veto_ckpt,
    )
    .unwrap();
    assert!(state
        .apply_checkpoint(&veto_env, &active_certs, t_veto)
        .unwrap());
    assert!(state.pending_contest.is_none());

    // Equivocation slashing proof demotes Supernode 4 permanently.
    let t_90d_2 = t_veto + Duration::seconds(DEAD_MAN_SILENCE_SECS);
    let evil_root_sk = SwarmSigningKey::generate().unwrap();
    let vote_a = SuccessionVote::sign(
        sns[4].cert.cert_id,
        &sns[4].key,
        1,
        new_root_sk.public_key_b64(),
        t_90d_2,
        &swarm_id_hex,
    )
    .unwrap();
    let vote_b = SuccessionVote::sign(
        sns[4].cert.cert_id,
        &sns[4].key,
        1,
        evil_root_sk.public_key_b64(),
        t_90d_2,
        &swarm_id_hex,
    )
    .unwrap();
    let slash_proof = EquivocationSlashingProof {
        offender_cert_id: sns[4].cert.cert_id,
        target_generation: 1,
        vote_a,
        vote_b,
    };
    let demoted = state
        .apply_equivocation_slash(&slash_proof, &active_certs)
        .unwrap();
    assert_eq!(demoted, sns[4].cert.cert_id);
    assert!(state.demoted_supernodes.contains(&sns[4].cert.cert_id));

    // Open unvetoed contest with honest 4 Supernodes (sns[0..4]).
    let intent_id = Uuid::new_v4();
    let intent_final = SuccessionIntent::sign_quorum(
        intent_id,
        1,
        new_root_sk.public_key_b64(),
        t_veto,
        t_90d_2,
        &swarm_id_hex,
        &pairs_4,
    )
    .unwrap();
    state
        .open_succession_intent(&intent_final, &active_certs, t_90d_2)
        .unwrap();

    // Finalizing before 14d fails closed.
    let t_before_end = t_90d_2 + Duration::seconds(CONTEST_WINDOW_SECS - 1);
    let fin_bad = SuccessionFinal::sign_quorum(
        intent_id,
        old_root_sk.public_key_b64(),
        new_root_sk.public_key_b64(),
        1,
        t_before_end,
        &swarm_id_hex,
        &pairs_4,
    )
    .unwrap();
    assert!(matches!(
        state.finalize_succession(&fin_bad, &active_certs, t_before_end),
        Err(SwarmCryptoError::DeadManGateClosed(_))
    ));

    // Demoted Supernode 4 cannot count toward quorum (3 honest + 1 demoted = 3 < 4).
    let t_after_14d = t_90d_2 + Duration::seconds(CONTEST_WINDOW_SECS);
    let mixed_demoted: Vec<(SwarmSigningKey, SwarmSupernodeCert)> = [0, 1, 2, 4]
        .into_iter()
        .map(|i| (sns[i].key.clone(), sns[i].cert.clone()))
        .collect();
    let fin_demoted = SuccessionFinal::sign_quorum(
        intent_id,
        old_root_sk.public_key_b64(),
        new_root_sk.public_key_b64(),
        1,
        t_after_14d,
        &swarm_id_hex,
        &mixed_demoted,
    )
    .unwrap();
    assert!(matches!(
        state.finalize_succession(&fin_demoted, &active_certs, t_after_14d),
        Err(SwarmCryptoError::InsufficientQuorum { got: 3, need: 4 })
    ));

    // Unvetoed succession with 4 honest Supernodes succeeds and permanently tombstones old root PK.
    let fin_ok = SuccessionFinal::sign_quorum(
        intent_id,
        old_root_sk.public_key_b64(),
        new_root_sk.public_key_b64(),
        1,
        t_after_14d,
        &swarm_id_hex,
        &pairs_4,
    )
    .unwrap();
    state
        .finalize_succession(&fin_ok, &active_certs, t_after_14d)
        .unwrap();
    assert_eq!(state.generation, 1);
    assert_eq!(state.current_root_pubkey_b64, new_root_sk.public_key_b64());
    assert!(state
        .revoked_root_pks
        .contains(&old_root_sk.public_key_b64()));

    let stale_old = GovernanceEpochCheckpoint {
        generation: 1,
        epoch_month: "2027-07".into(),
        issued_at: t_after_14d + Duration::days(1),
        active_root_pubkey_b64: old_root_sk.public_key_b64(),
        active_supernode_cert_ids: active_certs.iter().map(|c| c.cert_id).collect(),
        min_alg: monarr_swarm_crypto::AlgId::Ed25519V1,
        min_protocol_version: "1.0.0".into(),
        previous_min_protocol_version: None,
        announced_utc: None,
        sunset_utc: None,
        urgent_cve: false,
        urgent_cve_cosigs: vec![],
        trusted_zk_relay_domains: vec!["capmail.example".into()],
    };
    let stale_env = SigEnvelope::sign(
        &old_root_sk,
        DOMAIN_GOV_CHECKPOINT,
        &swarm_id_hex,
        stale_old,
    )
    .unwrap();
    assert!(matches!(
        state.apply_checkpoint(&stale_env, &active_certs, t_after_14d + Duration::days(1)),
        Err(SwarmCryptoError::RootRevoked(_))
    ));
}

// ---------------------------------------------------------------------------
// Drill 5: 500-Seat Ignition Curve & Unlinkable Voucher Simulator
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct BillingSimState {
    db_path: std::path::PathBuf,
    swarm_id_hex: String,
    active_supernodes: Vec<SwarmSupernodeCert>,
    lock: Arc<Mutex<()>>,
}

#[derive(Serialize, Deserialize)]
struct SimRedeemReq {
    voucher_token: String,
    mailbox_hash: String,
    seat_id: String,
}

#[derive(Serialize, Deserialize)]
struct SimIgnitionResp {
    display_bucket: u64,
    target_seats: u64,
    ignited: bool,
    safety_valve_at: i64,
}

fn init_airgapped_billing_db(db_path: &Path, t_start_ts: i64) {
    let conn = Connection::open(db_path).unwrap();
    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS billing_cohort_counter (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            active_cohort1_seats INTEGER NOT NULL DEFAULT 0 CHECK (active_cohort1_seats >= 0),
            paid_seats_allocated INTEGER NOT NULL DEFAULT 0 CHECK (paid_seats_allocated >= 0),
            paid_seats_total INTEGER NOT NULL DEFAULT 0 CHECK (paid_seats_total >= 0),
            free_year_vouchers_total INTEGER NOT NULL DEFAULT 0 CHECK (free_year_vouchers_total >= 0),
            reclaimed_cohort1_total INTEGER NOT NULL DEFAULT 0 CHECK (reclaimed_cohort1_total >= 0),
            t_start_ts INTEGER NOT NULL,
            ignited_at_ts INTEGER,
            updated_at_ts INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS billing_seats (
            seat_id TEXT PRIMARY KEY,
            mailbox_hash TEXT NOT NULL,
            cohort INTEGER NOT NULL CHECK (cohort IN (0, 1, 2, 3, 4)),
            price_tier TEXT NOT NULL CHECK (price_tier IN ('$0', '$5', '$10', '$20')),
            hosting_mode TEXT NOT NULL CHECK (hosting_mode IN ('hosted', 'self_hosted')),
            status TEXT NOT NULL CHECK (status IN ('active', 'reclaimed', 'lapsed')),
            invite_token_hash TEXT NOT NULL UNIQUE,
            allocated_at_ts INTEGER NOT NULL,
            anchor_at_ts INTEGER,
            expires_at_ts INTEGER,
            activation_proof_claimed INTEGER NOT NULL DEFAULT 0 CHECK (activation_proof_claimed IN (0, 1)),
            activation_proof_hash TEXT UNIQUE,
            activated_at_ts INTEGER,
            reclaimed_at_ts INTEGER,
            free_years_applied INTEGER NOT NULL DEFAULT 0 CHECK (free_years_applied >= 0),
            created_at_ts INTEGER NOT NULL,
            updated_at_ts INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS billing_redeemed_vouchers (
            voucher_nullifier TEXT PRIMARY KEY,
            mailbox_hash TEXT NOT NULL,
            seat_id TEXT NOT NULL,
            voucher_kind TEXT NOT NULL CHECK (voucher_kind IN ('earned_free_year', 'gift_a_seat')),
            issuer_pubkey_hex TEXT NOT NULL,
            issued_at_ts INTEGER NOT NULL,
            expires_at_ts INTEGER NOT NULL,
            redeemed_at_ts INTEGER NOT NULL
        );
        "#,
    )
    .unwrap();
    conn.execute(
        "INSERT OR IGNORE INTO billing_cohort_counter (
            id, active_cohort1_seats, paid_seats_allocated, paid_seats_total,
            free_year_vouchers_total, reclaimed_cohort1_total, t_start_ts,
            ignited_at_ts, updated_at_ts
         ) VALUES (1, 0, 0, 0, 0, 0, ?1, NULL, ?1)",
        params![t_start_ts],
    )
    .unwrap();
}

async fn sim_ignition_handler(State(st): State<BillingSimState>) -> Json<SimIgnitionResp> {
    let _g = st.lock.lock().unwrap();
    let conn = Connection::open(&st.db_path).unwrap();
    let (active_c1, t_start, ignited_at): (i64, i64, Option<i64>) = conn
        .query_row(
            "SELECT active_cohort1_seats, t_start_ts, ignited_at_ts FROM billing_cohort_counter WHERE id = 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    let view = ignition_meter_view(
        active_c1 as u64,
        t_start,
        ignited_at,
        base_time().timestamp(),
    );
    Json(SimIgnitionResp {
        display_bucket: view.display_bucket,
        target_seats: view.target_seats,
        ignited: view.ignited,
        safety_valve_at: view.safety_valve_at,
    })
}

async fn sim_redeem_voucher_handler(
    State(st): State<BillingSimState>,
    Json(req): Json<SimRedeemReq>,
) -> StatusCode {
    let Ok(voucher) = SwarmVoucher::decode(&req.voucher_token) else {
        return StatusCode::BAD_REQUEST;
    };
    if voucher
        .verify(&st.swarm_id_hex, &st.active_supernodes, base_time())
        .is_err()
    {
        return StatusCode::FORBIDDEN;
    }
    let nullifier = hex::encode(Sha256::digest(voucher.voucher_id.as_bytes()));
    let kind_str = match voucher.kind {
        VoucherKind::EarnedFreeYear => "earned_free_year",
        VoucherKind::GiftASeat => "gift_a_seat",
    };

    let _g = st.lock.lock().unwrap();
    let mut conn = Connection::open(&st.db_path).unwrap();
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .unwrap();

    let already: Option<i64> = tx
        .query_row(
            "SELECT 1 FROM billing_redeemed_vouchers WHERE voucher_nullifier = ?1",
            params![nullifier],
            |r| r.get(0),
        )
        .optional()
        .unwrap();
    if already.is_some() {
        return StatusCode::CONFLICT;
    }
    let (paid_total, free_total): (i64, i64) = tx
        .query_row(
            "SELECT paid_seats_total, free_year_vouchers_total FROM billing_cohort_counter WHERE id = 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    // Strict integer <= 30% global dilution cap.
    if (free_total + 1) * 100 > paid_total * 30 {
        return StatusCode::CONFLICT;
    }
    let now_ts = base_time().timestamp();
    tx.execute(
        "INSERT INTO billing_redeemed_vouchers (
            voucher_nullifier, mailbox_hash, seat_id, voucher_kind,
            issuer_pubkey_hex, issued_at_ts, expires_at_ts, redeemed_at_ts
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            nullifier,
            req.mailbox_hash,
            req.seat_id,
            kind_str,
            "witness-multisig-v1",
            now_ts,
            voucher.expires_at.timestamp(),
            now_ts,
        ],
    )
    .unwrap();
    tx.execute(
        "UPDATE billing_cohort_counter SET free_year_vouchers_total = free_year_vouchers_total + 1, updated_at_ts = ?1 WHERE id = 1",
        params![now_ts],
    )
    .unwrap();
    tx.commit().unwrap();
    StatusCode::OK
}

#[tokio::test]
async fn drill_5_500_seat_ignition_curve_and_unlinkable_voucher_simulator() {
    let dir = TempDir::new().unwrap();
    let billing_db = dir.path().join("billing_sim.db");
    let now = base_time();
    let t_start = now.timestamp();
    init_airgapped_billing_db(&billing_db, t_start);

    // Schema airgap assertion via sqlite_master + PRAGMA table_info.
    {
        let conn = Connection::open(&billing_db).unwrap();
        let schema_sql: Vec<String> = conn
            .prepare("SELECT sql FROM sqlite_master WHERE sql IS NOT NULL")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        let joined = schema_sql.join("\n").to_ascii_lowercase();
        for forbidden in [
            "member_id",
            "node_pk",
            "swarm_id",
            "seat_number",
            "sequential_seat",
            "references ",
        ] {
            assert!(
                !joined.contains(forbidden),
                "airgap violation: found '{forbidden}' in billing schema"
            );
        }
        let tables: BTreeSet<String> = conn
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(
            tables,
            [
                "billing_cohort_counter",
                "billing_redeemed_vouchers",
                "billing_seats"
            ]
            .into_iter()
            .map(String::from)
            .collect()
        );
    }

    // Pricing curve + coarse Ignition buckets.
    assert_eq!(cohort_price_usd(1, false, false), 0);
    assert_eq!(cohort_price_usd(500, false, false), 0);
    assert_eq!(cohort_price_usd(501, false, false), 5);
    assert_eq!(cohort_price_usd(1001, false, false), 10);
    assert_eq!(cohort_price_usd(1501, false, false), 20);
    assert_eq!(cohort_price_usd(1, false, true), 0);
    assert_eq!(coarse_ignition_bucket(437), 425);
    assert_eq!(coarse_ignition_bucket(453), 450);
    assert_eq!(coarse_ignition_bucket(499), 495);
    assert_eq!(coarse_ignition_bucket(500), 500);

    // T_start + 180d safety valve on un-ignited pool.
    let pre_valve =
        ignition_meter_view(120, t_start, None, t_start + IGNITION_SAFETY_VALVE_SECS - 1);
    assert!(!pre_valve.ignited);
    assert_eq!(pre_valve.display_bucket, 100);
    let post_valve = ignition_meter_view(120, t_start, None, t_start + IGNITION_SAFETY_VALVE_SECS);
    assert!(post_valve.ignited);
    assert_eq!(post_valve.display_bucket, COHORT1_IGNITION_SEATS);

    // Allocate 500 Cohort-1 seats + trigger T_500 ignition + reclaim 1 stale unactivated Cohort-1 seat.
    {
        let mut conn = Connection::open(&billing_db).unwrap();
        let tx = conn.transaction().unwrap();
        for i in 1..=500i64 {
            let sid = format!("seat_{:032x}", i);
            let mbx = hex::encode(Sha256::digest(format!("mbx-{i}")));
            let inv = hex::encode(Sha256::digest(format!("inv-{i}")));
            tx.execute(
                "INSERT INTO billing_seats (
                    seat_id, mailbox_hash, cohort, price_tier, hosting_mode, status,
                    invite_token_hash, allocated_at_ts, created_at_ts, updated_at_ts
                 ) VALUES (?1, ?2, 1, '$0', 'hosted', 'active', ?3, ?4, ?4, ?4)",
                params![sid, mbx, inv, t_start],
            )
            .unwrap();
        }
        tx.execute(
            "UPDATE billing_cohort_counter
             SET active_cohort1_seats = 500, paid_seats_total = 10, ignited_at_ts = ?1, updated_at_ts = ?1
             WHERE id = 1",
            params![t_start],
        )
        .unwrap();
        tx.commit().unwrap();
    }
    assert_eq!(
        evaluate_activation_status(30 * SECS_PER_DAY, 0, 12.0),
        ActivationStatus::ReclaimDue
    );
    assert_eq!(
        evaluate_activation_status(10 * SECS_PER_DAY, 1, 0.0),
        ActivationStatus::Activated
    );
    {
        let conn = Connection::open(&billing_db).unwrap();
        let changed = conn
            .execute(
                "UPDATE billing_seats SET status = 'reclaimed', reclaimed_at_ts = ?1
                 WHERE seat_id = ?2 AND activation_proof_claimed = 0",
                params![t_start + 31 * SECS_PER_DAY, format!("seat_{:032x}", 1i64)],
            )
            .unwrap();
        assert_eq!(changed, 1);
        conn.execute(
            "UPDATE billing_cohort_counter SET active_cohort1_seats = active_cohort1_seats - 1 WHERE id = 1",
            [],
        )
        .unwrap();
        let ignited_at: Option<i64> = conn
            .query_row(
                "SELECT ignited_at_ts FROM billing_cohort_counter WHERE id = 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            ignited_at,
            Some(t_start),
            "reclamation must not lose ignited_at_ts"
        );
    }

    // Atomic 1x activation_proof_claimed on real SwarmDb + ActivationProofToken::mint_once.
    let swarm_db = SwarmDb::open(&dir.path().join("swarm.db")).unwrap();
    assert!(swarm_db
        .claim_activation_proof_once("member-once".into())
        .await
        .unwrap());
    assert!(!swarm_db
        .claim_activation_proof_once("member-once".into())
        .await
        .unwrap());

    let (_root_sk, _rec_sk, _gen, swarm_id_hex, sns) = make_genesis_and_supernodes(5, now);
    let active_certs: Vec<SwarmSupernodeCert> = sns.iter().map(|s| s.cert.clone()).collect();
    let signer_pairs: Vec<(SwarmSigningKey, SwarmSupernodeCert)> = sns[..3]
        .iter()
        .map(|s| (s.key.clone(), s.cert.clone()))
        .collect();
    let mut claim_store = InMemoryActivationClaimStore::default();
    let m_uuid = Uuid::new_v4();
    let proof_tok = ActivationProofToken::mint_once(
        &mut claim_store,
        m_uuid,
        swarm_id_hex.clone(),
        "2026-12".into(),
        now + Duration::days(30),
        &signer_pairs,
    )
    .unwrap();
    assert!(proof_tok.encode().unwrap().starts_with("svch1."));
    assert!(ActivationProofToken::mint_once(
        &mut claim_store,
        m_uuid,
        swarm_id_hex.clone(),
        "2026-12".into(),
        now + Duration::days(30),
        &signer_pairs,
    )
    .is_err());

    // Loopback HTTP voucher redemption: valid OK, replay 409, >30% global dilution 409.
    let sim_state = BillingSimState {
        db_path: billing_db.clone(),
        swarm_id_hex: swarm_id_hex.clone(),
        active_supernodes: active_certs,
        lock: Arc::new(Mutex::new(())),
    };
    let app = Router::new()
        .route("/api/v1/billing/ignition-status", get(sim_ignition_handler))
        .route(
            "/api/v1/billing/redeem-voucher",
            post(sim_redeem_voucher_handler),
        )
        .with_state(sim_state);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let http = reqwest::Client::new();
    let ig: SimIgnitionResp = http
        .get(format!("http://{addr}/api/v1/billing/ignition-status"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        ig.display_bucket, 495,
        "499 seats must emit coarse bucket 495, not 499"
    );
    assert_eq!(ig.target_seats, 500);

    // paid_seats_total == 10 -> max 30% free vouchers == 3.
    let mut first_tok = String::new();
    for i in 0..4usize {
        let mut v = SwarmVoucher::new(
            swarm_id_hex.clone(),
            if i == 3 {
                VoucherKind::GiftASeat
            } else {
                VoucherKind::EarnedFreeYear
            },
            "2026-12".into(),
            now + Duration::days(90),
        )
        .unwrap();
        v.sign_witnesses(&signer_pairs).unwrap();
        let encoded = v.encode().unwrap();
        assert!(encoded.starts_with("svch1."));
        if i == 0 {
            first_tok = encoded.clone();
        }
        let resp = http
            .post(format!("http://{addr}/api/v1/billing/redeem-voucher"))
            .json(&SimRedeemReq {
                voucher_token: encoded,
                mailbox_hash: hex::encode(Sha256::digest(format!("redeem-{i}"))),
                seat_id: format!("seat_{:032x}", i + 2),
            })
            .send()
            .await
            .unwrap();
        if i < 3 {
            assert_eq!(resp.status(), StatusCode::OK, "voucher {i} should succeed");
        } else {
            assert_eq!(
                resp.status(),
                StatusCode::CONFLICT,
                "4th voucher on 10 paid seats exceeds 30% global dilution cap"
            );
        }
    }
    // Replay of first redeemed voucher returns 409 Conflict.
    let replay = http
        .post(format!("http://{addr}/api/v1/billing/redeem-voucher"))
        .json(&SimRedeemReq {
            voucher_token: first_tok,
            mailbox_hash: hex::encode(Sha256::digest("redeem-replay")),
            seat_id: format!("seat_{:032x}", 10),
        })
        .send()
        .await
        .unwrap();
    assert_eq!(replay.status(), StatusCode::CONFLICT);

    // Cross-check econ VoucherEngine enforces <= 30% (25% non-SN + 5% SN) across 100 seats.
    let mut ve = VoucherEngine::new();
    let metrics = FreeYearMetrics {
        weeks_at_98pct: 50,
        strikes_365d: 0,
        rescues: 12,
        pioneer_uploads: 6,
        request_fills: 4,
        retention_score: 0.99,
        is_supernode: true,
        witness_weeks_at_98pct: 50,
        exposure_e: 0.1,
        budget_b: 3.5,
    };
    for i in 0..25 {
        ve.issue_seasonal(&MemberId::new(format!("m_{i}")), 100, t_start)
            .unwrap();
    }
    assert!(ve
        .issue_seasonal(&MemberId::new("m_over"), 100, t_start)
        .is_err());
    for i in 0..5 {
        ve.issue_supernode_witness(&MemberId::new(format!("sn_{i}")), &metrics, 100, t_start)
            .unwrap();
    }
    assert!(ve
        .issue_supernode_witness(&MemberId::new("sn_over"), &metrics, 100, t_start)
        .is_err());
    assert!((ve.dilution_fraction(100, t_start) - 0.30).abs() < 1e-12);

    srv.abort();
}

// ---------------------------------------------------------------------------
// Drill 6: Ingest-to-Swarm 4-Wall BTN/PTP Zero-Leak & Circuit Breaker
// ---------------------------------------------------------------------------

#[tokio::test]
async fn drill_6_ingest_to_swarm_4wall_zero_leak_and_circuit_breaker() {
    let dir = TempDir::new().unwrap();
    let swarm_root = dir.path().join("swarm-data");
    let lib_dir = dir.path().join("library");
    fs::create_dir_all(&lib_dir).unwrap();
    let paths = SwarmPaths::new(swarm_root.clone());
    paths.ensure_dirs_0700().unwrap();

    let cfg = SwarmConfig {
        enabled: true,
        data_dir: swarm_root,
        auto_ingest: true,
        ..SwarmConfig::default()
    };
    let swarm_db = SwarmDb::open(&paths.swarm_db_path()).unwrap();
    let catalog_db = SwarmCatalogDb::open(&paths.catalog_db_path()).unwrap();
    let swarm_id_hex = hex::encode([0x6Au8; 32]);
    let swarm_short = "chaos-01";
    let uploader_sk = SwarmSigningKey::generate().unwrap();

    let ingest = SwarmIngestService::new(
        paths.clone(),
        &cfg,
        swarm_db.clone(),
        catalog_db.clone(),
        swarm_id_hex.clone(),
        swarm_short.into(),
        "uploader-1".into(),
    )
    .unwrap();
    let policy = SwarmIngestPolicy {
        auto_publish_enabled: true,
        auto_cross_seed_enabled: true,
        ..SwarmIngestPolicy::default()
    };

    let file1 = lib_dir.join("Clean.Film.2026.1080p.mkv");
    let file2 = lib_dir.join("Second.Film.2026.1080p.mkv");
    let file3 = lib_dir.join("Third.Film.2026.1080p.mkv");
    let orig_bytes: Vec<u8> = (0..(48 * 1024))
        .map(|i| ((i * 29 + 7) & 0xFF) as u8)
        .collect();
    fs::write(&file1, &orig_bytes).unwrap();
    fs::write(&file2, vec![0x22u8; 48 * 1024]).unwrap();
    fs::write(&file3, vec![0x33u8; 48 * 1024]).unwrap();

    let now = base_time();
    let base_cand = |id: &str, path: &Path| IngestCandidate {
        media_file_id: id.into(),
        catalog_item_id: format!("cat-{id}"),
        title: format!("Release.{id}"),
        media_kind: MediaKind::Movie,
        source_backend: "usenet".into(),
        source_tracker_domain: None,
        source_announce_urls: vec![],
        exclusive: false,
        tags: vec![],
        library_path: path.to_path_buf(),
        season_files: Vec::new(),
        length_bytes: 48 * 1024,
        piece_length: Some(16 * 1024),
        probe_passed: Some(true),
        probe_height_px: Some(1080),
        probe_mediainfo: ManifestMediaInfo::default(),
        verify_container_magic: false,
        external_info_hash_v1: None,
        external_info_hash_v2: None,
        precomputed_pieces_root_hex: None,
        matched_catalog_info_hash: None,
        category: Some(2040),
        imdb_id: None,
        tmdb_id: None,
        tvdb_id: None,
        season: None,
        episode: None,
        year: Some(2026),
        fulfills_request_id: None,
        supersedes: None,
    };

    // Exclusive / BTN / obfuscated BTN / PTP MUST all fail with blocked_exclusive_source.
    let mut btn = base_cand("btn", &file1);
    btn.source_tracker_domain = Some("tracker.landof.tv".into());
    let mut btn_obf = base_cand("btn-obf", &file1);
    btn_obf.source_announce_urls = vec!["https://tracker%2ebroadcasthe.net/announce".into()];
    let mut ptp = base_cand("ptp", &file1);
    ptp.source_tracker_domain = Some("passthepopcorn.me".into());
    let mut excl = base_cand("excl", &file1);
    excl.exclusive = true;
    let mut noswarm = base_cand("noswarm", &file1);
    noswarm.tags = vec!["no-swarm".into()];

    for bad in [btn, btn_obf, ptp, excl] {
        let out = ingest
            .ingest_candidate(&policy, &bad, &uploader_sk, 1, now)
            .await
            .unwrap();
        assert_eq!(out.disposition, IngestDisposition::BlockedExclusiveSource);
        assert_eq!(out.decision, DECISION_BLOCKED_EXCLUSIVE_SOURCE);
        assert!(out.torrent_path.is_none());
        assert!(out.manifest.is_none());
    }
    let ns_out = ingest
        .ingest_candidate(&policy, &noswarm, &uploader_sk, 1, now)
        .await
        .unwrap();
    assert_eq!(ns_out.disposition, IngestDisposition::BlockedNoSwarm);
    assert_eq!(fs::read_dir(paths.torrents_dir()).unwrap().count(), 0);

    // Eligible clean media publishes BEP-52 Hybrid private=1 with MONARR-SWARM: source and empty announces.
    let out_ok = ingest
        .ingest_candidate(&policy, &base_cand("clean-1", &file1), &uploader_sk, 1, now)
        .await
        .unwrap();
    assert_eq!(out_ok.disposition, IngestDisposition::Publish);
    let torrent_bytes = fs::read(out_ok.torrent_path.as_ref().unwrap()).unwrap();
    let meta = TorrentMetainfo::from_bytes(&torrent_bytes).unwrap();
    assert_eq!(meta.protocol_version, TorrentVersion::Hybrid);
    assert!(meta.is_private);
    assert_eq!(meta.source.as_deref(), Some("MONARR-SWARM:chaos-01"));
    assert!(meta.all_announce_urls().is_empty());

    // Shared inodes cannot be detached or mutated through a seed alias.
    let seed_path = &out_ok.seed_paths[0];
    let rel_seed = seed_path.strip_prefix(paths.seeds_dir()).unwrap();
    assert!(rewrite_seed_piece_cow(&paths.seeds_dir(), rel_seed, 0, b"CORRUPT!").is_err());
    assert_eq!(fs::read(seed_path).unwrap(), orig_bytes);
    assert_eq!(
        fs::read(&file1).unwrap(),
        orig_bytes,
        "library inode must remain byte-exact"
    );

    // Trip auto-ingest circuit breaker via an active Sentinel flag on the auto-published release.
    let flagging = SwarmFlaggingService::new(swarm_db.clone(), catalog_db.clone(), swarm_id_hex);
    let flag_out = flagging
        .submit_flag(
            SubmitFlagInput {
                flag_id: "flag-cb-1".into(),
                info_hash_v1: meta.info_hash_v1_hex.clone(),
                reporter_id: "sentinel-1".into(),
                reporter_sponsor_id: "sn_a".into(),
                reporter_subnet: SubnetPrefix::v4(10, 77, 1),
                reporter_rank: Rank::Sentinel,
                reporter_is_supernode: false,
                reason_code: "bad_audio".into(),
                evidence: FlagEvidence::Subjective,
                mismatch_proof: None,
                malware_proof: None,
            },
            now.timestamp(),
            None,
        )
        .await
        .unwrap();
    assert_eq!(flag_out.catalog_state, "active");

    let pause = ingest.sync_circuit_breaker(now).await.unwrap();
    assert!(pause.is_some(), "active flag must trip circuit breaker");
    let blocked = ingest
        .ingest_candidate(&policy, &base_cand("clean-2", &file2), &uploader_sk, 2, now)
        .await
        .unwrap();
    assert_eq!(
        blocked.disposition,
        IngestDisposition::BlockedCircuitBreaker
    );

    // Resolve the flag (2-of-3 Reject) + clear circuit breaker -> publishing resumes.
    let arb_pool = vec![
        monarr_swarm_econ::requests::ArbitratorCandidate {
            member_id: MemberId::new("arb1"),
            rank: Rank::Sentinel,
            is_supernode: false,
            subtree_anchor: MemberId::new("st_1"),
            subnet: SubnetPrefix::v4(10, 81, 1),
        },
        monarr_swarm_econ::requests::ArbitratorCandidate {
            member_id: MemberId::new("arb2"),
            rank: Rank::Sentinel,
            is_supernode: false,
            subtree_anchor: MemberId::new("st_2"),
            subnet: SubnetPrefix::v4(10, 82, 1),
        },
        monarr_swarm_econ::requests::ArbitratorCandidate {
            member_id: MemberId::new("arb3"),
            rank: Rank::Sentinel,
            is_supernode: false,
            subtree_anchor: MemberId::new("st_3"),
            subnet: SubnetPrefix::v4(10, 83, 1),
        },
    ];
    let arbs = flagging
        .assign_flag_arbitrators(
            "flag-cb-1",
            "sn_up",
            &SubnetPrefix::v4(10, 70, 1),
            &arb_pool,
        )
        .await
        .unwrap();
    let _ = flagging
        .vote_flag(
            "flag-cb-1",
            arbs[0].as_str(),
            FlagVerdict::Rejected,
            0,
            now.timestamp(),
            None,
        )
        .await
        .unwrap();
    let _ = flagging
        .vote_flag(
            "flag-cb-1",
            arbs[1].as_str(),
            FlagVerdict::Rejected,
            0,
            now.timestamp() + 1,
            None,
        )
        .await
        .unwrap();
    ingest
        .clear_circuit_breaker(now + Duration::seconds(5))
        .await
        .unwrap();
    assert!(ingest
        .sync_circuit_breaker(now + Duration::seconds(6))
        .await
        .unwrap()
        .is_none());

    let resumed = ingest
        .ingest_candidate(
            &policy,
            &base_cand("clean-3", &file3),
            &uploader_sk,
            3,
            now + Duration::seconds(10),
        )
        .await
        .unwrap();
    assert_eq!(resumed.disposition, IngestDisposition::Publish);
    assert_no_shm_files(paths.root());
}

// ---------------------------------------------------------------------------
// Drill 7: 48h CAPMail Outage Independence (+ real Mirror loopback sync)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn drill_7_48h_capmail_outage_independence() {
    let now = base_time();
    let dir = TempDir::new().unwrap();
    let (_root_sk, _rec_sk, _gen, swarm_id_hex, sns) = make_genesis_and_supernodes(5, now);
    let swarm_id_bytes: [u8; 32] = hex::decode(&swarm_id_hex).unwrap().try_into().unwrap();
    let active_certs: Vec<SwarmSupernodeCert> = sns.iter().map(|s| s.cert.clone()).collect();

    // Verify monarr-capmail primitives work locally before outage, then shut down loopback CAPMail server.
    assert_eq!(CAPMAIL_PROTOCOL_EPOCH, 1);
    let knock = mint_knock_pow(
        "sender@capmail.example",
        "rcpt@capmail.example",
        "hash-48h",
        8,
    );
    assert!(verify_knock_pow(
        "sender@capmail.example",
        "rcpt@capmail.example",
        "hash-48h",
        knock,
        8
    ));

    let capmail_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let capmail_addr = capmail_listener.local_addr().unwrap();
    let mut capmail_client = TcpStream::connect(capmail_addr).await.unwrap();
    let (capmail_peer, client_addr) = capmail_listener.accept().await.unwrap();
    assert_eq!(client_addr, capmail_client.local_addr().unwrap());

    let quorum = WitnessQuorumCoordinator::new(&swarm_id_hex, active_certs.clone()).unwrap();
    let member_id = Uuid::new_v4();
    let witness_refs: Vec<&SupernodeSigner> = sns[1..].iter().collect();
    let issued = quorum
        .issue_lease(
            member_id,
            sns[0].cert.cert_id,
            None,
            StandingState::Active,
            20_813,
            0,
            None,
            None,
            &witness_refs,
            now,
        )
        .unwrap();

    // Observe the actual session ending. A new connection to a released
    // ephemeral port could reach another test. Keep a non-listening socket
    // bound during the outage to make the reconnect probe unambiguous.
    let outage = tokio::net::TcpSocket::new_v4().unwrap();
    outage.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    drop(capmail_listener);
    drop(capmail_peer);
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        use tokio::io::AsyncReadExt;
        assert_eq!(capmail_client.read(&mut [0; 1]).await.unwrap(), 0);
    })
    .await
    .expect("the original CAPMail connection must close");
    // A bound, non-listening socket can silently drop the SYN on macOS.
    // Require an actual failed connection, independent of scheduling the
    // test's async tasks, and reject any other kind of socket error.
    let down_addr = outage.local_addr().unwrap();
    let error = tokio::task::spawn_blocking(move || {
        std::net::TcpStream::connect_timeout(&down_addr, std::time::Duration::from_secs(1))
    })
    .await
    .unwrap()
    .unwrap_err();
    assert!(
        matches!(
            error.kind(),
            std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::TimedOut
        ),
        "{error}"
    );

    // Member continues seamlessly offline across 5h (Active) and 48h (72h SEED_ONLY partition grace).
    let at_5h = quorum
        .evaluate_lease_token(&issued.token, now + Duration::hours(5))
        .unwrap();
    assert_eq!(at_5h.validity, LeaseValidity::Active);
    assert!(at_5h.allow_new_grabs);

    let at_48h = quorum
        .evaluate_lease_token(&issued.token, now + Duration::hours(48))
        .unwrap();
    assert_eq!(at_48h.validity, LeaseValidity::SeedOnlyPartitionFallback);
    assert!(!at_48h.allow_new_grabs);
    assert!(at_48h.hnr_strikes_suppressed);
    let expected_rem = PARTITION_SEED_ONLY_FALLBACK_SECS - (42 * 3600);
    assert_eq!(at_48h.partition_grace_remaining_secs, Some(expected_rem));
    assert!(SwarmStandingLease::decode(&issued.token).is_ok());

    // Offline PoS 2-phase wake + burst challenge passes cleanly without CAPMail.
    let (file, manifest) = make_8piece_file_and_manifest();
    let mut pos = PosCoordinator::new();
    let cid = [0x91; 32];
    let (mut pending, _wake) = pos
        .start_phase1_wake(member_id, manifest.clone(), &[20, 22, 25, 30], cid)
        .unwrap();
    let burst = pos
        .handle_phase1_ready_and_issue_burst(
            &mut pending,
            &MyceliumMessage::PosReady { challenge_id: cid },
            1_200,
            &[0x33; 32],
            [0x44; 32],
        )
        .unwrap()
        .unwrap();
    let MyceliumMessage::PosBurstChallenge { block_indices, .. } = burst else {
        panic!("expected PosBurstChallenge");
    };
    assert_eq!(block_indices.len(), POS_BURST_BLOCK_COUNT);
    let blocks = block_indices
        .iter()
        .map(|&idx| build_bep52_block_proof(&file, manifest.piece_length, idx).unwrap())
        .collect();
    let pos_res = pos
        .verify_phase2_burst_proof(
            &pending,
            &MyceliumMessage::PosBurstProof {
                challenge_id: cid,
                blocks,
            },
            150,
        )
        .unwrap();
    assert_eq!(pos_res.outcome, PosOutcome::Passed);

    // Real keyless loopback Mirror sync + local FTS5 catalog search remain operational offline.
    let pub_sk = SwarmSigningKey::generate().unwrap();
    let pub_pk = pub_sk.public_key_bytes();
    let pub_b64 = pub_sk.public_key_b64();
    let rel_payload = ReleaseManifestPayload {
        log_seq: 1,
        info_hash_v1: "a".repeat(40),
        info_hash_v2: "b".repeat(64),
        raw_info_sha256: "c".repeat(64),
        title: "Outage.Resilient.Film.2026.2160p-MYC".into(),
        clean_title: "outage resilient film 2026".into(),
        category: 2040,
        media_kind: "movie".into(),
        imdb_id: Some("tt1234567".into()),
        tmdb_id: Some(909),
        tvdb_id: None,
        season: None,
        episode: None,
        year: Some(2026),
        mediainfo: ManifestMediaInfo::default(),
        tags: vec!["offline".into()],
        total_bytes: 16_384,
        piece_length: 16_384,
        private: 1,
        info_source: "MONARR-SWARM:chaos-01".into(),
        files: vec![ManifestFileEntry {
            rel_path: "film.mkv".into(),
            length: 16_384,
            pieces_root: "d".repeat(64),
        }],
        uploader_id: "member-1".into(),
        published_at: now,
        is_freeleech: false,
        bounty_milli: 1_000,
        fulfills_request_id: None,
        supersedes: None,
    };
    let rel_manifest = ReleaseManifest::sign(&pub_sk, &swarm_id_hex, rel_payload).unwrap();
    let mirror_store = Arc::new(InMemoryMirrorStore::new());
    mirror_store.insert_manifest(rel_manifest);
    let m_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let m_addr = m_listener.local_addr().unwrap();
    let m_srv = tokio::spawn(async move {
        let _ = axum::serve(
            m_listener,
            mirror_router(MirrorState::new(
                MirrorConfig::strict(swarm_id_bytes),
                mirror_store,
            )),
        )
        .await;
    });
    let m_client = MirrorClient::new(&format!("http://{m_addr}"), swarm_id_bytes).unwrap();
    let page: CatalogDeltaPage = m_client
        .fetch_delta(0, 10, |k| (k == pub_b64).then_some(pub_pk))
        .await
        .unwrap();
    let cat_engine = SwarmCatalogEngine::open(&dir.path().join("swarm_catalog.db")).unwrap();
    cat_engine.ensure_search_indexes().await.unwrap();
    cat_engine
        .apply_verified_delta_page(page, swarm_id_hex.clone(), Some("mirror-1".into()), |k| {
            (k == pub_b64).then_some(pub_pk)
        })
        .await
        .unwrap();
    let hits = cat_engine
        .search(CatalogQuery {
            fts: Some("Resilient".into()),
            ..CatalogQuery::default()
        })
        .await
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].title, "Outage.Resilient.Film.2026.2160p-MYC");
    m_srv.abort();

    // Unwarned strikes rejected; Witness-signed DeliveryAttemptFailed satisfies warning log once grace ends.
    let deadline = now + Duration::hours(72);
    let ob = HnrObligationSnapshot {
        info_hash_v1: "a".repeat(40),
        member_cert_id: member_id,
        window_deadline_at: deadline,
        partition_grace_active: false,
        post_sunset_grace_active: false,
    };
    assert!(quorum.can_finalize_hnr_strike(&ob, &[], deadline).is_err());
    let attempts: Vec<WarningAttemptRecord> = [
        (WarningStage::TMinus24h, deadline - Duration::hours(24)),
        (WarningStage::TMinus12h, deadline - Duration::hours(12)),
        (WarningStage::TMinus2h, deadline - Duration::hours(2)),
    ]
    .into_iter()
    .map(|(stage, at)| {
        WarningAttemptRecord::sign(
            &swarm_id_hex,
            "a".repeat(40),
            member_id,
            stage,
            at,
            deadline,
            WarningAttemptOutcome::DeliveryAttemptFailed {
                error_code: "CAPMAIL_CONN_REFUSED".into(),
                retry_count: 2,
                failed_at: at + Duration::seconds(5),
            },
            &sns[0],
        )
        .unwrap()
    })
    .collect();
    assert!(quorum
        .can_finalize_hnr_strike(&ob, &attempts, deadline)
        .is_ok());
}

// ---------------------------------------------------------------------------
// Drill 8: Abrupt SIGKILL SQLite Recovery
// ---------------------------------------------------------------------------

fn make_balanced_tx(seq: usize) -> LedgerTxInput {
    let amt = ((seq as i64) + 1) * MBP_PER_BP;
    let user = format!("USER:chaos_{}", seq % 5);
    LedgerTxInput {
        tx_id: format!("tx-sigkill-{seq:06}"),
        idem_key: format!("idem:sigkill:{seq:06}"),
        epoch_day: 20_813,
        kind: "RewardMint".into(),
        ref_id: Some(format!("ref-{seq}")),
        quorum_sigs_json: None,
        legs: vec![
            LedgerLegInput {
                account_id: "SYS:TREASURY_MINT".into(),
                delta_mbp: -amt,
            },
            LedgerLegInput {
                account_id: user,
                delta_mbp: amt,
            },
        ],
    }
}

fn make_catalog_row(seq: usize) -> CatalogReleaseInput {
    let mut b1 = [0u8; 20];
    b1[..8].copy_from_slice(&(seq as u64).to_be_bytes());
    let mut b2 = [0u8; 32];
    b2[..8].copy_from_slice(&(seq as u64).to_be_bytes());
    let mut sha = [0u8; 32];
    sha[..8].copy_from_slice(&((seq as u64) + 1_000_000).to_be_bytes());
    let h1 = hex::encode(b1);
    CatalogReleaseInput {
        info_hash_v1: h1,
        info_hash_v2: hex::encode(b2),
        raw_info_sha256: hex::encode(sha),
        log_seq: (seq as i64) + 1,
        title: format!("Sigkill.Test.{seq:06}"),
        clean_title: format!("sigkill test {seq:06}"),
        category: 2000,
        media_kind: "movie".into(),
        imdb_id: None,
        tmdb_id: Some(seq as i64),
        tvdb_id: None,
        season: None,
        episode: None,
        year: Some(2026),
        resolution: Some("1080p".into()),
        video_codec: Some("hevc".into()),
        hdr_format: None,
        audio_codec: Some("flac".into()),
        audio_channels: Some("2.0".into()),
        edition: None,
        release_group: Some("CHAOS".into()),
        tags_text: "sigkill".into(),
        total_bytes: 65_536,
        piece_length: 16_384,
        file_count: 1,
        uploader_id: "chaos".into(),
        published_at: "2026-12-26T12:00:00.000000Z".into(),
        manifest_json: "{}".into(),
        publisher_sig_b64: "sig".into(),
        files: vec![CatalogFileInput {
            pieces_root_hex: hex::encode(b2),
            file_index: 0,
            rel_path: "file.mkv".into(),
            length_bytes: 65_536,
        }],
    }
}

#[tokio::test]
#[ignore = "internal child helper invoked by drill_8_abrupt_sigkill_sqlite_recovery"]
async fn drill_8_sigkill_child_helper() {
    if std::env::var("MONARR_CHAOS_SIGKILL_CHILD").as_deref() != Ok("1") {
        return;
    }
    let db_dir = Path::new(std::env::var("MONARR_CHAOS_DIR").unwrap().as_str()).to_path_buf();
    let ack_path = Path::new(std::env::var("MONARR_CHAOS_ACK_LOG").unwrap().as_str()).to_path_buf();

    let swarm_db = SwarmDb::open(&db_dir.join("swarm.db")).unwrap();
    let cat_db = SwarmCatalogDb::open(&db_dir.join("swarm_catalog.db")).unwrap();
    let mut ack_file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&ack_path)
        .unwrap();

    for seq in 0usize.. {
        let tx = make_balanced_tx(seq);
        let row = make_catalog_row(seq);
        let outcome = swarm_db.commit_ledger_tx(tx.clone()).await.unwrap();
        assert_eq!(outcome, LedgerCommitOutcome::Applied);
        cat_db.upsert_release(row.clone()).await.unwrap();
        writeln!(ack_file, "{}\t{}", tx.tx_id, row.info_hash_v1).unwrap();
        ack_file.flush().unwrap();
    }
}

#[tokio::test]
async fn drill_8_abrupt_sigkill_sqlite_recovery() {
    let dir = TempDir::new().unwrap();
    let ack_path = dir.path().join("committed.ack");
    let exe = std::env::current_exe().unwrap();

    let mut child = Command::new(exe)
        .args([
            "--ignored",
            "--exact",
            "drill_8_sigkill_child_helper",
            "--nocapture",
        ])
        .env("MONARR_CHAOS_SIGKILL_CHILD", "1")
        .env("MONARR_CHAOS_DIR", dir.path())
        .env("MONARR_CHAOS_ACK_LOG", &ack_path)
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn sigkill child");

    // Wait until at least 60 acknowledged ledger+catalog commits hit disk, then send SIGKILL.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(15);
    loop {
        if let Ok(text) = fs::read_to_string(&ack_path) {
            if text.lines().count() >= 60 {
                break;
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "child did not reach 60 committed transactions before timeout"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }

    // Real SIGKILL (kill -9 on Unix) mid-write-loop!
    child.kill().expect("SIGKILL child");
    let status = child.wait().expect("wait killed child");
    assert!(!status.success(), "SIGKILL child must terminate abnormally");

    // Parse all acknowledged committed (tx_id, info_hash_v1) pairs.
    let ack_file = File::open(&ack_path).unwrap();
    let acked: Vec<(String, String)> = BufReader::new(ack_file)
        .lines()
        .map_while(Result::ok)
        .filter_map(|line| {
            let (tx_id, ih) = line.split_once('\t')?;
            Some((tx_id.to_string(), ih.to_string()))
        })
        .collect();
    assert!(acked.len() >= 60);

    // Reopen both DBs via SwarmDb / SwarmCatalogDb and verify integrity, pragmas, and zero -shm.
    let swarm_db = SwarmDb::open(&dir.path().join("swarm.db")).unwrap();
    let cat_db = SwarmCatalogDb::open(&dir.path().join("swarm_catalog.db")).unwrap();

    assert_eq!(swarm_db.integrity_check().await.unwrap(), "ok");
    assert_eq!(cat_db.integrity_check().await.unwrap(), "ok");

    let sp = swarm_db.pragma_snapshot().await.unwrap();
    assert_eq!(sp.locking_mode.to_ascii_lowercase(), "exclusive");
    assert_eq!(sp.journal_mode.to_ascii_lowercase(), "wal");
    assert_eq!(sp.synchronous, 2);
    assert!(sp.foreign_keys);

    let cp = cat_db.pragma_snapshot().await.unwrap();
    assert_eq!(cp.locking_mode.to_ascii_lowercase(), "exclusive");
    assert_eq!(cp.journal_mode.to_ascii_lowercase(), "wal");
    assert_eq!(cp.synchronous, 2);
    assert!(cp.foreign_keys);

    assert_no_shm_files(dir.path());
    drop(swarm_db);
    drop(cat_db);

    // Verify zero lost acknowledged commits + exact SUM(delta_mbp) == 0 via EXCLUSIVE readback.
    let sconn = Connection::open(dir.path().join("swarm.db")).unwrap();
    sconn
        .execute_batch("PRAGMA locking_mode = EXCLUSIVE; PRAGMA journal_mode = WAL; PRAGMA synchronous = FULL;")
        .unwrap();
    let residual: i64 = sconn
        .query_row(
            "SELECT COALESCE(SUM(delta_mbp), 0) FROM swarm_ledger_legs",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        residual, 0,
        "double-entry ledger conservation violated after SIGKILL"
    );
    let present_txs: BTreeSet<String> = sconn
        .prepare("SELECT tx_id FROM swarm_ledger_tx")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    for (tx_id, _) in &acked {
        assert!(
            present_txs.contains(tx_id),
            "committed tx {tx_id} lost across SIGKILL"
        );
    }

    let cconn = Connection::open(dir.path().join("swarm_catalog.db")).unwrap();
    cconn
        .execute_batch("PRAGMA locking_mode = EXCLUSIVE; PRAGMA journal_mode = WAL; PRAGMA synchronous = FULL;")
        .unwrap();
    let present_ihs: BTreeSet<String> = cconn
        .prepare("SELECT info_hash_v1 FROM catalog_releases")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    for (_, ih) in &acked {
        assert!(
            present_ihs.contains(ih),
            "committed catalog row {ih} lost across SIGKILL"
        );
    }

    drop(sconn);
    drop(cconn);
    assert_no_shm_files(dir.path());
}
