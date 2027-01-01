//! End-to-end integration checks for private wallet audits and offline verification.
use super::*;
use crate::allocation::{issue_progress, run, verify_wallet};
use crate::rewards::{Command, Rewards};
use chrono::Utc;
use monarr_swarm::peer_transport::DOMAIN_RESCUE_PROBE;
use monarr_swarm::rewards::{
    allocation::{funding::Quote, Assignments, Boundary, Decision as AllocationDecision},
    assignment::{Assignment, Receipt as JobReceipt, RESULT_DOMAIN},
    delivery::{ServiceCard, WalletReport},
    Check,
};
use monarr_swarm_crypto::{canonical_json_bytes, SigEnvelope};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

const DAY: i64 = 86_400;

fn write_private(path: &Path, bytes: &[u8]) {
    let mut file = crate::local::private_file(path, true).unwrap();
    file.set_len(0).unwrap();
    file.write_all(bytes).unwrap();
}

fn parse_card(bytes: &[u8]) -> ServiceCard {
    serde_json::from_slice(bytes).unwrap()
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

struct WalletAuditEnv {
    authority: PathBuf,
    profile: PathBuf,
    trust: Trust,
    db: Connection,
    claim: Claim,
    ack: Acknowledgment,
    member_key: SwarmSigningKey,
    wallet_signer: SwarmSigningKey,
    rewards: Rewards,
    journal: Mutex<crate::journal::Journal>,
}

async fn authenticated_with_key() -> (
    tempfile::TempDir,
    SwarmModule,
    Fixture,
    crate::auth::Auth,
    SwarmSigningKey,
) {
    let temp = tempfile::tempdir().unwrap();
    let module = SwarmModule::new(
        SwarmConfig {
            enabled: true,
            data_dir: temp.path().join("profile"),
            auto_ingest: false,
            listen_addr: "127.0.0.1:0".to_owned(),
            ..Default::default()
        },
        EventBus::new(8),
    );
    let profile = module.paths().root();
    crate::local::check_dir(profile, crate::local::uid().unwrap(), true).unwrap();
    let profile_id = crate::journal::Journal::open(profile).unwrap().profile();
    let db = module.ensure_opened().await.unwrap().swarm_db().clone();
    let (auth, issuer, ops, member_key) =
        crate::auth::reward_consent_fixture(profile, db, profile_id).await;
    let auth = auth.historical_reward_fixture(&module).await;
    let authorized = auth.authorize("reward").unwrap();
    let member = Member {
        issuer_key: authorized.issuer_key,
        swarm_id: authorized.swarm_id,
        member_id: authorized.member_id,
        member_key: authorized.member_key,
        lease_id: authorized.lease_id,
        profile_id: authorized.profile_id,
    };
    (
        temp,
        module,
        Fixture::new(issuer, member, ops),
        auth,
        member_key,
    )
}

impl WalletAuditEnv {
    async fn setup(
        root: &Path,
        swarm: &SwarmModule,
        f: &mut Fixture,
        member_key: SwarmSigningKey,
        scoped: bool,
    ) -> Self {
        let authority = root.join(if scoped {
            "authority"
        } else {
            "unscoped-authority"
        });
        fs::create_dir(&authority).unwrap();
        fs::set_permissions(&authority, fs::Permissions::from_mode(0o700)).unwrap();

        let profile = swarm.paths().root().to_path_buf();
        assert_eq!(member_key.public_key_b64(), f.member.member_key);

        let now = Utc::now().timestamp();
        f.policy.terms.valid_from = now - 900;
        f.policy.terms.expires_at = now + 12 * DAY;
        f.policy.signature = f.issuer.sign_b64(&f.policy.terms.signing_bytes().unwrap());
        f.grant.policy_digest = f.policy.terms.commitment().unwrap();
        f.grant.accepted_at = now - 700;
        f.grant.qualified_at = now - 700;
        f.grant.term_end = now - 700 + 7 * DAY;

        let t = Trust {
            require_assignments: true,
            require_bound_review: true,
            funded_mbp: Some(20_000),
            ..trust(f, 5_000)
        };
        let offer = Quote {
            target: f.member.clone(),
            grant: f.grant.clone(),
            latest_qualification: f.grant.qualified_at,
            valid_until: now + 150,
            rate_mbp_per_hour: 38,
            batch_plan_sha256: None,
        }
        .issue(&f.issuer)
        .unwrap();
        let acceptance = if scoped {
            offer.accept_for(&member_key, &t, &f.policy).unwrap()
        } else {
            offer.accept(&member_key).unwrap()
        };

        let trust_bytes = serde_json::to_vec(&t).unwrap();
        let policy_bytes = serde_json::to_vec(&f.policy).unwrap();
        write_private(&authority.join("reward-trust.json"), &trust_bytes);
        write_private(&authority.join("rewards-policy.json"), &policy_bytes);
        write_private(&authority.join("authority.pk8"), f.authority.pkcs8_der());
        write_private(&profile.join("reward-trust.json"), &trust_bytes);
        write_private(&profile.join("rewards-policy.json"), &policy_bytes);

        assert_eq!(run(&authority, None, true).unwrap()["initialized"], true);
        let mut db = Connection::open(authority.join("allocations.sqlite")).unwrap();
        t.fund(&mut db, &f.policy, &acceptance, Some(&f.authority))
            .unwrap();
        // Backdate the synthetic commitment timestamp to simulate 700s of elapsed
        // service without sleeping. Every signature remains genuine.
        let slot = &f.grant.reservation_id;
        let raw_contract: Vec<u8> = db
            .query_row(
                "SELECT contract FROM rescue_funding_v1 WHERE slot=?1",
                [slot],
                |r| r.get(0),
            )
            .unwrap();
        let mut contract: Value = serde_json::from_slice(&raw_contract).unwrap();
        let committed_at = f.grant.qualified_at;
        contract["commitment"]["committed_at"] = json!(committed_at);
        let msg = canonical_json_bytes(&(
            "monarr.mycelium.rescue-commitment.v1",
            contract["commitment"]["acceptance_sha256"]
                .as_str()
                .unwrap(),
            contract["commitment"]["scope_sha256"].as_str().unwrap(),
            committed_at,
            contract["commitment"]["maximum_mbp"].as_i64().unwrap(),
        ))
        .unwrap();
        contract["commitment"]["signature"] = json!(f.authority.sign_b64(&msg));
        let reencoded = canonical_json_bytes(&contract).unwrap();
        db.execute(
            "UPDATE rescue_funding_v1 SET contract=?1 WHERE slot=?2",
            rusqlite::params![reencoded, slot],
        )
        .unwrap();
        db.execute(
            "UPDATE rescue_funding_counts_v1 SET stamp=?1 WHERE singleton=1",
            [committed_at],
        )
        .unwrap();

        let claim = reserve_bound(&t, &mut db, f, 0, 600);
        assert!(claim.award.authorized_mbp > 0);
        assert!(settle(swarm, f, &claim, true).await.unwrap().posted);

        let wallet_signer = crate::journal::Journal::open(&profile).unwrap().signer;
        let ack = swarm
            .rescue_posting(f.member.clone(), claim.clone())
            .await
            .unwrap()
            .acknowledge(&wallet_signer)
            .unwrap();
        assert!(!t.reconcile(&mut db, &ack, true).unwrap());

        let rewards = Rewards::open(&profile).unwrap();
        let journal = Mutex::new(crate::journal::Journal::open(&profile).unwrap());
        Self {
            authority,
            profile,
            trust: t,
            db,
            claim,
            ack,
            member_key,
            wallet_signer,
            rewards,
            journal,
        }
    }

    fn order(&mut self, f: &Fixture, previous: Option<&Order>) -> Order {
        let decision = Decision {
            id: self.claim.award.id.clone(),
            action: if previous.is_some() {
                Action::Restore
            } else {
                Action::Reverse
            },
            reference: if previous.is_some() { "ab" } else { "cd" }.repeat(32),
            decided_at: self.claim.award.approved_at,
        };
        let rev = self
            .trust
            .review_correction(&self.claim, &self.ack, &decision, previous, Some(&f.issuer))
            .unwrap()
            .unwrap();
        self.trust
            .order_correction(&mut self.db, &rev, Some(&f.authority))
            .unwrap()
            .1
            .unwrap()
    }

    async fn apply(&self, swarm: &SwarmModule, f: &Fixture, order: &Order) -> Adjustment {
        let adj = swarm
            .correct_rescue(
                f.member.clone(),
                f.policy.clone(),
                self.claim.clone(),
                order.clone(),
                true,
                FixedSession(f.member.clone()),
            )
            .await
            .unwrap();
        assert!(adj.posted && !adj.replayed);
        adj
    }

    fn reconcile_correction(&mut self, adj: &Adjustment) {
        let receipt = adj.acknowledge(&self.wallet_signer).unwrap();
        assert!(!self
            .trust
            .reconcile_correction(&mut self.db, &receipt, true)
            .unwrap());
    }

    fn issue_and_install_card(&self) -> (String, Vec<u8>, ServiceCard) {
        let id = &self.claim.award.id;
        let preview = issue_progress(&self.authority, id, false).unwrap();
        assert_eq!(
            preview,
            json!({"ok": true, "preview": true, "document": null})
        );

        let issued = issue_progress(&self.authority, id, true).unwrap();
        let name = issued["document"].as_str().unwrap().to_owned();
        let bytes = fs::read(self.authority.join(&name)).unwrap();
        assert_eq!(format!("progress-{}.json", sha256_hex(&bytes)), name);
        let dest = self.profile.join("service-progress.json");
        if dest.exists() {
            fs::remove_file(&dest).unwrap();
        }
        write_private(&dest, &bytes);
        let card = serde_json::from_slice(&bytes).unwrap();
        (name, bytes, card)
    }

    fn audit_files(&self) -> Vec<String> {
        let mut files: Vec<String> = fs::read_dir(&self.profile)
            .unwrap()
            .filter_map(|e| {
                let name = e.unwrap().file_name().to_string_lossy().into_owned();
                name.starts_with("wallet-audit-").then_some(name)
            })
            .collect();
        files.sort();
        files
    }

    async fn execute_audit(
        &self,
        auth: &crate::auth::Auth,
        swarm: &SwarmModule,
        execute: bool,
    ) -> std::result::Result<Value, &'static str> {
        self.rewards
            .execute(Command::AuditWallet { execute }, auth, swarm, &self.journal)
            .await
    }

    fn copy_report_to_authority(&self, name: &str) -> (String, Vec<u8>) {
        let bytes = fs::read(self.profile.join(name)).unwrap();
        let hash = sha256_hex(&bytes);
        assert_eq!(format!("wallet-audit-{hash}.json"), name);
        let dest = self.authority.join(name);
        if dest.exists() {
            fs::remove_file(&dest).unwrap();
        }
        write_private(&dest, &bytes);
        (hash, bytes)
    }
}

fn reserve_bound(t: &Trust, db: &mut Connection, f: &Fixture, from: i64, to: i64) -> Claim {
    let legacy = review(f, from, to);
    let a = &legacy.award;
    let make_boundary = |check: &Check, witness: usize| {
        let obs = &check.observation;
        let job = Assignment {
            id: Uuid::new_v4().simple().to_string(),
            issued_at: obs.at,
            expires_at: obs.at + 60,
            endpoint: "127.0.0.1:1234".parse().unwrap(),
            observer_id: Uuid::new_v4().to_string(),
            observer_lease_id: Uuid::new_v4().to_string(),
            observer_key: SwarmSigningKey::generate().unwrap().public_key_b64(),
            witness_key: obs.witness_key.clone(),
            target: f.member.clone(),
            governance_digest: "ab".repeat(32),
            revocation_delta_seq: 2,
            manifest_sha256: Some("45".repeat(32)),
            metainfo_sha256: "cd".repeat(32),
            deadline_ms: obs.deadline_ms,
            policy: f.policy.clone(),
            approval: SigEnvelope::sign(
                &f.issuer,
                DOMAIN_RESCUE_PROBE,
                &f.member.swarm_id,
                f.grant.clone(),
            )
            .unwrap(),
        }
        .issue(&f.issuer, obs.at)
        .unwrap();
        let receipt = SigEnvelope::sign(
            &f.witnesses[witness],
            RESULT_DOMAIN,
            &f.member.swarm_id,
            JobReceipt {
                job_sha256: sha256_hex(&job.to_bounded_json().unwrap()),
                check_sha256: sha256_hex(&canonical_json_bytes(check).unwrap()),
            },
        )
        .unwrap();
        Boundary { job, receipt }
    };
    let pair = Assignments {
        opening: make_boundary(&a.opening, 0),
        closing: make_boundary(&a.closing, 1),
    };
    let first = &pair.opening.job.payload;
    let decision = AllocationDecision {
        id: a.id.clone(),
        target: f.member.clone(),
        grant: f.grant.clone(),
        prior_service_seconds: from,
        authorized_mbp: a.authorized_mbp,
        approved_at: a.approved_at,
        valid_until: a.valid_until,
        continuously_authorized: true,
        reviewed_full_edition: true,
        service_confirmed: true,
        opening_job_id: first.id.clone(),
        closing_job_id: pair.closing.job.payload.id.clone(),
        manifest_sha256: first.manifest_sha256.clone().unwrap(),
        metainfo_sha256: first.metainfo_sha256.clone(),
        governance_digest: first.governance_digest.clone(),
        revocation_delta_seq: first.revocation_delta_seq,
    };
    let bound = t
        .prepare_review(
            &f.policy,
            &decision,
            &pair,
            &a.opening,
            &a.closing,
            Some(&f.issuer),
        )
        .unwrap()
        .unwrap();
    t.reserve_with_assignments(db, &f.policy, &bound, Some(&pair), Some(&f.authority))
        .unwrap()
        .claim
        .unwrap()
}

fn expected_totals(amount: i64, reversed: i64, restored: i64) -> Value {
    json!({
        "awards": 1,
        "issued_mbp": amount,
        "reversed_mbp": reversed,
        "restored_mbp": restored,
        "net_mbp": amount - reversed + restored,
    })
}

#[tokio::test]
async fn wallet_audit_happy_path_preview_idempotent_execute_and_verify() {
    let (temp, swarm, mut f, auth, member_key) = authenticated_with_key().await;
    let mut env = WalletAuditEnv::setup(temp.path(), &swarm, &mut f, member_key, true).await;
    let amount = env.claim.award.authorized_mbp;
    let id = env.claim.award.id.clone();

    let (_card_name, card_bytes, card) = env.issue_and_install_card();
    let expected = expected_totals(amount, 0, 0);

    // Preview writes no file.
    let preview = env.execute_audit(&auth, &swarm, false).await.unwrap();
    assert_eq!(
        preview,
        json!({
            "ok": true,
            "preview": true,
            "document": null,
            "posted": false,
            "totals": expected,
        })
    );
    assert!(env.audit_files().is_empty());

    // Execute writes a single 0600 file and is idempotent on replay.
    let first = env.execute_audit(&auth, &swarm, true).await.unwrap();
    let doc_name = first["document"].as_str().unwrap().to_owned();
    assert_eq!(first["preview"], false);
    assert_eq!(first["posted"], false);
    assert_eq!(first["totals"], expected);
    assert_eq!(env.audit_files(), vec![doc_name.clone()]);
    let doc_path = env.profile.join(&doc_name);
    assert_eq!(
        fs::metadata(&doc_path).unwrap().permissions().mode() & 0o077,
        0
    );
    let doc_bytes = fs::read(&doc_path).unwrap();

    let replay = env.execute_audit(&auth, &swarm, true).await.unwrap();
    assert_eq!(replay, first);
    assert_eq!(fs::read(&doc_path).unwrap(), doc_bytes);
    assert_eq!(env.audit_files(), vec![doc_name.clone()]);

    // Direct library path + CLI verify_wallet agree on exact WalletTotals.
    let direct_audit = swarm
        .audit_rescue_wallet(
            f.member.clone(),
            env.trust.clone(),
            f.policy.clone(),
            parse_card(&card_bytes),
            FixedSession(f.member.clone()),
        )
        .await
        .unwrap();
    assert_eq!(
        serde_json::to_value(direct_audit.totals()).unwrap(),
        expected
    );
    let direct_report = direct_audit.sign(&env.wallet_signer).unwrap();
    let direct_totals = env
        .trust
        .verify_wallet(&mut env.db, &id, &f.policy, &card, &direct_report)
        .unwrap();
    assert_eq!(serde_json::to_value(direct_totals).unwrap(), expected);

    let (report_hash, _) = env.copy_report_to_authority(&doc_name);
    let verified = verify_wallet(&env.authority, &id, &report_hash).unwrap();
    assert_eq!(
        verified,
        json!({
            "ok": true,
            "matched": true,
            "posted": false,
            "totals": expected,
        })
    );

    drop(auth);
    assert_eq!(ledger(&swarm).await, (2, 0, amount));
}

#[tokio::test]
async fn wallet_audit_reversal_and_restoration_lifecycle() {
    let (temp, swarm, mut f, auth, member_key) = authenticated_with_key().await;
    let mut env = WalletAuditEnv::setup(temp.path(), &swarm, &mut f, member_key, true).await;
    let amount = env.claim.award.authorized_mbp;
    let id = env.claim.award.id.clone();

    let (_initial_card_name, initial_card_bytes, initial_card) = env.issue_and_install_card();
    let initial_reply = env.execute_audit(&auth, &swarm, true).await.unwrap();
    let initial_doc = initial_reply["document"].as_str().unwrap().to_owned();
    let (initial_hash, initial_report_bytes) = env.copy_report_to_authority(&initial_doc);
    let initial_report: WalletReport = serde_json::from_slice(&initial_report_bytes).unwrap();
    assert_eq!(
        verify_wallet(&env.authority, &id, &initial_hash).unwrap()["totals"],
        expected_totals(amount, 0, 0)
    );

    // 1. Pending reversal order blocks verify-wallet and issue-progress.
    let reverse = env.order(&f, None);
    assert!(issue_progress(&env.authority, &id, true).is_err());
    assert!(verify_wallet(&env.authority, &id, &initial_hash).is_err());
    assert!(env
        .trust
        .verify_wallet(&mut env.db, &id, &f.policy, &initial_card, &initial_report)
        .is_err());

    // 2. Local reversal rejects the old card in audit-wallet without mutating files.
    let reverse_adj = env.apply(&swarm, &f, &reverse).await;
    let before_files = env.audit_files();
    assert!(swarm
        .audit_rescue_wallet(
            f.member.clone(),
            env.trust.clone(),
            f.policy.clone(),
            parse_card(&initial_card_bytes),
            FixedSession(f.member.clone()),
        )
        .await
        .is_err());
    assert_eq!(
        env.execute_audit(&auth, &swarm, true).await.unwrap_err(),
        "reward_wallet_audit_held"
    );
    assert_eq!(env.audit_files(), before_files);

    // 3. After reconcile + new card, audit-wallet + verify-wallet succeed with net_mbp = 0.
    env.reconcile_correction(&reverse_adj);
    let (_rev_card_name, _rev_card_bytes, rev_card) = env.issue_and_install_card();
    let rev_expected = expected_totals(amount, amount, 0);
    let rev_reply = env.execute_audit(&auth, &swarm, true).await.unwrap();
    assert_eq!(rev_reply["totals"], rev_expected);
    let rev_doc = rev_reply["document"].as_str().unwrap().to_owned();
    let (rev_hash, _) = env.copy_report_to_authority(&rev_doc);
    assert_eq!(
        verify_wallet(&env.authority, &id, &rev_hash).unwrap()["totals"],
        rev_expected
    );
    assert!(verify_wallet(&env.authority, &id, &initial_hash).is_err());

    // 4. Restoration lifecycle: pending blocks, then reconcile + new card yields net_mbp = amount.
    let restore = env.order(&f, Some(&reverse));
    assert!(issue_progress(&env.authority, &id, true).is_err());
    assert!(verify_wallet(&env.authority, &id, &rev_hash).is_err());
    let restore_adj = env.apply(&swarm, &f, &restore).await;
    assert!(swarm
        .audit_rescue_wallet(
            f.member.clone(),
            env.trust.clone(),
            f.policy.clone(),
            rev_card,
            FixedSession(f.member.clone()),
        )
        .await
        .is_err());
    env.reconcile_correction(&restore_adj);
    let (_rest_card_name, _rest_card_bytes, _rest_card) = env.issue_and_install_card();
    let rest_expected = expected_totals(amount, amount, amount);
    assert_eq!(rest_expected["net_mbp"], amount);
    let rest_reply = env.execute_audit(&auth, &swarm, true).await.unwrap();
    assert_eq!(rest_reply["totals"], rest_expected);
    let rest_doc = rest_reply["document"].as_str().unwrap().to_owned();
    let (rest_hash, _) = env.copy_report_to_authority(&rest_doc);
    assert_eq!(
        verify_wallet(&env.authority, &id, &rest_hash).unwrap()["totals"],
        rest_expected
    );

    // Original pre-reversal report/card is STILL rejected even with identical net_mbp.
    assert!(env
        .trust
        .verify_wallet(&mut env.db, &id, &f.policy, &initial_card, &initial_report)
        .is_err());
    assert!(verify_wallet(&env.authority, &id, &initial_hash).is_err());
    assert!(swarm
        .audit_rescue_wallet(
            f.member.clone(),
            env.trust.clone(),
            f.policy.clone(),
            initial_card,
            FixedSession(f.member.clone()),
        )
        .await
        .is_err());
    // Re-installing the stale initial card fails the CLI audit-wallet command too.
    fs::remove_file(env.profile.join("service-progress.json")).unwrap();
    write_private(
        &env.profile.join("service-progress.json"),
        &initial_card_bytes,
    );
    assert_eq!(
        env.execute_audit(&auth, &swarm, true).await.unwrap_err(),
        "reward_wallet_audit_held"
    );

    drop(auth);
    assert_eq!(ledger(&swarm).await, (6, 0, amount));
}

#[tokio::test]
async fn wallet_audit_holds_stray_legs_pending_unscoped_and_tampered_inputs() {
    let (temp, swarm, mut f, auth, member_key) = authenticated_with_key().await;
    let mut env = WalletAuditEnv::setup(temp.path(), &swarm, &mut f, member_key, true).await;
    let amount = env.claim.award.authorized_mbp;
    let id = env.claim.award.id.clone();

    let (card_name, card_bytes, card) = env.issue_and_install_card();
    let audit_reply = env.execute_audit(&auth, &swarm, true).await.unwrap();
    let doc_name = audit_reply["document"].as_str().unwrap().to_owned();
    let (report_hash, report_bytes) = env.copy_report_to_authority(&doc_name);
    let report: WalletReport = serde_json::from_slice(&report_bytes).unwrap();
    let db_path = env.authority.join("allocations.sqlite");
    let before_db = fs::read(&db_path).unwrap();

    // 1. Wrong signer cannot sign a WalletAudit.
    let direct = swarm
        .audit_rescue_wallet(
            f.member.clone(),
            env.trust.clone(),
            f.policy.clone(),
            parse_card(&card_bytes),
            FixedSession(f.member.clone()),
        )
        .await
        .unwrap();
    assert!(direct.sign(&f.issuer).is_err());
    assert!(direct.sign(&env.member_key).is_err());

    // 2. Tampered WalletReport (signature and totals) rejected.
    let mut bad_sig: Value = serde_json::from_slice(&report_bytes).unwrap();
    let sig = bad_sig["signature"].as_str().unwrap().to_owned();
    let flipped = if sig.starts_with('A') { "B" } else { "A" };
    bad_sig["signature"] = json!(format!("{flipped}{}", &sig[1..]));
    let bad_sig_report: WalletReport = serde_json::from_value(bad_sig).unwrap();
    assert!(env
        .trust
        .verify_wallet(&mut env.db, &id, &f.policy, &card, &bad_sig_report)
        .is_err());

    let mut bad_totals: Value = serde_json::from_slice(&report_bytes).unwrap();
    bad_totals["totals"]["net_mbp"] = json!(amount + 1);
    let bad_totals_report: WalletReport = serde_json::from_value(bad_totals).unwrap();
    assert!(env
        .trust
        .verify_wallet(&mut env.db, &id, &f.policy, &card, &bad_totals_report)
        .is_err());

    // 3. Newline-appended bytes fail SHA-256 pins on both report and card.
    let report_path = env.authority.join(&doc_name);
    let mut with_nl = report_bytes.clone();
    with_nl.push(b'\n');
    fs::remove_file(&report_path).unwrap();
    write_private(&report_path, &with_nl);
    assert!(verify_wallet(&env.authority, &id, &report_hash).is_err());
    fs::remove_file(&report_path).unwrap();
    write_private(&report_path, &report_bytes);

    let card_path = env.authority.join(&card_name);
    let mut card_nl = card_bytes.clone();
    card_nl.push(b'\n');
    fs::remove_file(&card_path).unwrap();
    write_private(&card_path, &card_nl);
    assert!(verify_wallet(&env.authority, &id, &report_hash).is_err());
    fs::remove_file(&card_path).unwrap();
    write_private(&card_path, &card_bytes);

    // 4. Wrong award ID and wrong policy held.
    let wrong_id = Uuid::new_v4().simple().to_string();
    assert!(env
        .trust
        .verify_wallet(&mut env.db, &wrong_id, &f.policy, &card, &report)
        .is_err());
    assert!(verify_wallet(&env.authority, &wrong_id, &report_hash).is_err());

    let mut wrong_policy = f.policy.clone();
    wrong_policy.terms.posting_allowed = false;
    wrong_policy.signature = f
        .issuer
        .sign_b64(&wrong_policy.terms.signing_bytes().unwrap());
    assert!(env
        .trust
        .verify_wallet(&mut env.db, &id, &wrong_policy, &card, &report)
        .is_err());
    assert!(swarm
        .audit_rescue_wallet(
            f.member.clone(),
            env.trust.clone(),
            wrong_policy,
            parse_card(&card_bytes),
            FixedSession(f.member.clone()),
        )
        .await
        .is_err());

    // 5. Expired card held.
    let mut expired_json: Value = serde_json::from_slice(&card_bytes).unwrap();
    let now = Utc::now().timestamp();
    expired_json["body"]["view"]["as_of"] = json!(now - 120);
    expired_json["body"]["view"]["valid_until"] = json!(now - 1);
    let body_msg = monarr_swarm_crypto::canonical_json_bytes(&(
        "monarr.mycelium.service-progress.v1",
        &expired_json["body"],
    ))
    .unwrap();
    expired_json["signature"] = json!(f.authority.sign_b64(&body_msg));
    let expired_bytes = serde_json::to_vec(&expired_json).unwrap();
    let expired_card: ServiceCard = parse_card(&expired_bytes);
    assert!(swarm
        .audit_rescue_wallet(
            f.member.clone(),
            env.trust.clone(),
            f.policy.clone(),
            parse_card(&expired_bytes),
            FixedSession(f.member.clone()),
        )
        .await
        .is_err());
    assert!(env
        .trust
        .verify_wallet(&mut env.db, &id, &f.policy, &expired_card, &report)
        .is_err());

    assert_eq!(fs::read(&db_path).unwrap(), before_db);

    // 6. Pending award in authority DB holds verify-wallet.
    // Carry crosses 7 mbp: floor(690 * 38 / 3600) - floor(600 * 38 / 3600) = 7 - 6 = 1.
    let pending_claim = reserve_bound(&env.trust, &mut env.db, &f, 600, 690);
    assert_eq!(pending_claim.award.authorized_mbp, 1);
    assert!(env
        .trust
        .verify_wallet(&mut env.db, &id, &f.policy, &card, &report)
        .is_err());
    assert!(verify_wallet(&env.authority, &id, &report_hash).is_err());

    // 7. Unscoped award in authority DB holds verify-wallet.
    let (temp_u, swarm_u, mut f_u, auth_u, member_key_u) = authenticated_with_key().await;
    let mut unscoped =
        WalletAuditEnv::setup(temp_u.path(), &swarm_u, &mut f_u, member_key_u, false).await;
    let (_uc_name, _uc_bytes, uc) = unscoped.issue_and_install_card();
    let u_reply = unscoped
        .execute_audit(&auth_u, &swarm_u, true)
        .await
        .unwrap();
    let u_doc = u_reply["document"].as_str().unwrap().to_owned();
    let (u_hash, u_bytes) = unscoped.copy_report_to_authority(&u_doc);
    let u_report: WalletReport = serde_json::from_slice(&u_bytes).unwrap();
    assert!(unscoped
        .trust
        .verify_wallet(
            &mut unscoped.db,
            &unscoped.claim.award.id,
            &f_u.policy,
            &uc,
            &u_report,
        )
        .is_err());
    assert!(verify_wallet(&unscoped.authority, &unscoped.claim.award.id, &u_hash).is_err());
    drop(auth_u);

    // 8. Stray cancelling rescue legs in wallet ledger hold audit-wallet without mutating files.
    let files_before = env.audit_files();
    drop(auth);
    assert_eq!(ledger(&swarm).await, (2, 0, amount));
    {
        let db = member_db(&swarm);
        db.execute_batch(
            "INSERT INTO swarm_ledger_tx(tx_id,idem_key,epoch_day,kind,created_at)
             VALUES('rescue:v1:stray','rescue:v1:stray',1,'rescue_supplement_v1',datetime('now')),
                   ('rescue:reverse:v1:stray','rescue:reverse:v1:stray',1,'rescue_correction_v1',datetime('now'));",
        )
        .unwrap();
        db.execute(
            "INSERT INTO swarm_ledger_legs VALUES('rescue:v1:stray',1,?1,50),('rescue:reverse:v1:stray',0,?1,-50)",
            [format!("USER:{}", f.member.member_id)],
        )
        .unwrap();
    }
    swarm.ensure_opened().await.unwrap();
    assert!(swarm
        .audit_rescue_wallet(
            f.member.clone(),
            env.trust.clone(),
            f.policy.clone(),
            parse_card(&card_bytes),
            FixedSession(f.member.clone()),
        )
        .await
        .is_err());
    assert_eq!(env.audit_files(), files_before);
    assert_eq!(ledger(&swarm).await, (4, 0, amount));

    // 9. Revoked session holds audit-wallet even with clean ledger.
    {
        let db = member_db(&swarm);
        db.execute_batch(
            "DELETE FROM swarm_ledger_legs WHERE tx_id IN ('rescue:v1:stray','rescue:reverse:v1:stray');
             DELETE FROM swarm_ledger_tx WHERE tx_id IN ('rescue:v1:stray','rescue:reverse:v1:stray');",
        )
        .unwrap();
        db.execute(
            "UPDATE swarm_standing_leases SET revoked_at=datetime('now')",
            [],
        )
        .unwrap();
    }
    swarm.ensure_opened().await.unwrap();
    assert!(swarm
        .audit_rescue_wallet(
            f.member.clone(),
            env.trust.clone(),
            f.policy.clone(),
            card,
            FixedSession(f.member.clone()),
        )
        .await
        .is_err());
    assert_eq!(env.audit_files(), files_before);
    assert_eq!(ledger(&swarm).await, (2, 0, amount));
}
