//! Integration of signed service checks, the production actor and wallet ledger.
mod coordinator;
mod pack;
mod renewal;
mod reward_fixtures;
use monarr_core::EventBus;
use monarr_swarm::rewards::{Claim, Member, Receipt, SettlementAccess};
use monarr_swarm::{SwarmConfig, SwarmModule};
use reward_fixtures::Fixture;
use std::time::Duration;
use uuid::Uuid;

async fn fixture() -> (tempfile::TempDir, SwarmModule, Fixture) {
    let (temp, module, f, _auth) = authenticated().await;
    (temp, module, f)
}

async fn authenticated() -> (tempfile::TempDir, SwarmModule, Fixture, crate::auth::Auth) {
    authenticated_with(None).await
}

async fn authenticated_with(
    external_settler: Option<&str>,
) -> (tempfile::TempDir, SwarmModule, Fixture, crate::auth::Auth) {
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
    let (auth, issuer, ops) =
        crate::auth::fixture_for_profile(profile, db, profile_id, external_settler).await;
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
    (temp, module, Fixture::new(issuer, member, ops), auth)
}

#[tokio::test]
async fn private_import_uses_current_member_and_holds_revoked_lease() {
    use super::{Command, Rewards};
    use std::io::Write;
    let (_temp, swarm, f, auth) = authenticated().await;
    let claim = f.claim(0, 3600, 0);
    let profile = swarm.paths().root();
    let service = Rewards::open(profile).unwrap();
    let journal = std::sync::Mutex::new(crate::journal::Journal::open(profile).unwrap());
    let command = |post| Command::Settle {
        id: claim.award.id.clone(),
        post,
    };
    assert!(service
        .execute(command(true), &auth, &swarm, &journal)
        .await
        .is_err());
    for (name, doc) in [
        (
            "rewards-policy.json".to_string(),
            serde_json::to_vec(&f.policy).unwrap(),
        ),
        (
            format!("reward-{}.json", claim.award.id),
            serde_json::to_vec(&claim).unwrap(),
        ),
    ] {
        let mut file = crate::local::private_file(&profile.join(name), true).unwrap();
        file.write_all(&doc).unwrap();
    }
    let result = service
        .execute(command(false), &auth, &swarm, &journal)
        .await
        .unwrap();
    assert_eq!(result["receipt"]["posted"], false);
    let result = service
        .execute(command(true), &auth, &swarm, &journal)
        .await
        .unwrap();
    assert_eq!(result["receipt"]["posted"], true);
    assert_eq!(result["receipt"]["amount_mbp"], 38);
    drop(auth);
    assert_eq!(ledger(&swarm).await, (2, 0, 38));
    // Simulate an authority revocation in the isolated, offline test profile.
    {
        let db = rusqlite::Connection::open(swarm.paths().swarm_db_path()).unwrap();
        db.execute(
            "UPDATE swarm_standing_leases SET revoked_at=datetime('now')",
            [],
        )
        .unwrap();
    }
    swarm.ensure_opened().await.unwrap();
    assert_eq!(
        settle(&swarm, &f, &claim, true).await.unwrap_err(),
        "reward_authority_held"
    );
    assert_eq!(ledger(&swarm).await, (2, 0, 38));
}

async fn settle(
    module: &SwarmModule,
    f: &Fixture,
    c: &Claim,
    post: bool,
) -> Result<Receipt, &'static str> {
    module
        .settle_rescue(
            f.member.clone(),
            f.policy.clone(),
            c.clone(),
            post,
            FixedSession(f.member.clone()),
        )
        .await
}

// The ledger-only tests deliberately shut down and reopen the database
// between requests. They supply a fixed caller without retaining a DB handle.
struct FixedSession(Member);
impl SettlementAccess for FixedSession {
    fn with_session<T>(
        self,
        expected: &Member,
        action: impl FnOnce() -> super::Result<T>,
    ) -> super::Result<T> {
        if self.0 != *expected {
            return Err("reward_authority_held");
        }
        action()
    }
}

#[tokio::test]
async fn withdrawn_mailbox_session_rolls_back_pending_wallet_commit() {
    // Let the real DB actor reach its final decision with the transaction
    // open. Simulate a failed mailbox refresh at that exact boundary.
    struct Barrier {
        access: crate::auth::RewardAccess,
        arrived: tokio::sync::oneshot::Sender<()>,
        proceed: std::sync::mpsc::Receiver<()>,
    }
    impl SettlementAccess for Barrier {
        fn with_session<T>(
            self,
            expected: &Member,
            action: impl FnOnce() -> super::Result<T>,
        ) -> super::Result<T> {
            self.arrived.send(()).unwrap();
            self.proceed.recv_timeout(Duration::from_secs(10)).unwrap();
            self.access.with_session(expected, action)
        }
    }
    let (_temp, swarm, f, auth) = authenticated().await;
    let claim = f.claim(0, 3600, 0);
    let (arrived, pending) = tokio::sync::oneshot::channel();
    let (release, proceed) = std::sync::mpsc::channel();
    let gate = Barrier {
        access: auth.reward_access().unwrap().1,
        arrived,
        proceed,
    };
    let posting = swarm.settle_rescue(
        f.member.clone(),
        f.policy.clone(),
        claim.clone(),
        true,
        gate,
    );
    let withdraw = async {
        pending.await.unwrap();
        assert!(auth.authorize("reward").is_ok());
        // Fixture credentials were injected in memory. A refresh with no
        // provisioned files must clear the session without network activity.
        assert!(auth.refresh().await.is_err());
        assert!(auth.authorize("reward").is_err());
        release.send(()).unwrap();
    };
    let (result, ()) = tokio::join!(posting, withdraw);
    assert_eq!(result.unwrap_err(), "authentication_required");
    drop(auth);
    assert_eq!(ledger(&swarm).await, (0, 0, 0));
    swarm.ensure_opened().await.unwrap();
    let clean = settle(&swarm, &f, &claim, true).await.unwrap();
    assert!(clean.posted && !clean.replayed);
    assert_eq!(ledger(&swarm).await, (2, 0, 38));
}

async fn ledger(module: &SwarmModule) -> (i64, i64, i64) {
    module.shutdown_graceful(Duration::from_secs(3)).await;
    let db = rusqlite::Connection::open_with_flags(
        module.paths().swarm_db_path(),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    db.query_row(
        "SELECT COUNT(*),COALESCE(SUM(delta_mbp),0),
        COALESCE(SUM(CASE WHEN account_id LIKE 'USER:%' THEN delta_mbp ELSE 0 END),0)
        FROM swarm_ledger_legs",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )
    .unwrap()
}

#[tokio::test]
async fn shadow_then_racing_settlements_post_one_balanced_pair_and_survive_restart() {
    let (_temp, swarm, f) = fixture().await;
    let claim = f.claim(0, 3600, 0);
    let shadow = settle(&swarm, &f, &claim, false).await.unwrap();
    assert_eq!(shadow.amount_mbp, 38);
    assert!(!shadow.posted);
    assert_eq!(ledger(&swarm).await, (0, 0, 0));
    swarm.ensure_opened().await.unwrap();
    let (a, b) = tokio::join!(
        settle(&swarm, &f, &claim, true),
        settle(&swarm, &f, &claim, true)
    );
    let (a, b) = (a.unwrap(), b.unwrap());
    assert_ne!(a.replayed, b.replayed);
    assert!(a.posted && b.posted);
    assert_eq!(ledger(&swarm).await, (2, 0, 38));
    swarm.ensure_opened().await.unwrap();
    assert!(settle(&swarm, &f, &claim, true).await.unwrap().replayed);
    let different = f.claim(600, 1800, 38);
    assert_eq!(
        settle(&swarm, &f, &different, true).await.unwrap_err(),
        "reward_overlap"
    );
    let mut conflicting = f.claim(0, 3600, 38);
    conflicting.award.id = claim.award.id.clone();
    conflicting.signature = f
        .authority
        .sign_b64(&conflicting.award.signing_bytes().unwrap());
    assert_eq!(
        settle(&swarm, &f, &conflicting, true).await.unwrap_err(),
        "reward_id_conflict"
    );
    assert_eq!(ledger(&swarm).await, (2, 0, 38));
}

#[tokio::test]
async fn interrupted_ledger_post_rolls_back_both_legs_and_replay_claim() {
    let (_temp, swarm, f) = fixture().await;
    let c = f.claim(0, 3600, 0);
    // Inject a failed credit at the ledger boundary in this offline fixture.
    // Reopening without the test trigger must allow the exact same claim once.
    assert_eq!(ledger(&swarm).await, (0, 0, 0));
    {
        let db = rusqlite::Connection::open(swarm.paths().swarm_db_path()).unwrap();
        db.execute_batch(
            "CREATE TRIGGER fail_reward_leg BEFORE INSERT ON swarm_ledger_legs
            WHEN NEW.leg_idx=1 BEGIN SELECT RAISE(ABORT,'synthetic credit failure'); END;",
        )
        .unwrap();
    }
    swarm.ensure_opened().await.unwrap();
    assert_eq!(
        settle(&swarm, &f, &c, true).await.unwrap_err(),
        "reward_ledger_unavailable"
    );
    assert_eq!(ledger(&swarm).await, (0, 0, 0));
    {
        let db = rusqlite::Connection::open(swarm.paths().swarm_db_path()).unwrap();
        db.execute_batch("DROP TRIGGER fail_reward_leg;").unwrap();
    }
    swarm.ensure_opened().await.unwrap();
    assert!(!settle(&swarm, &f, &c, true).await.unwrap().replayed);
    assert!(settle(&swarm, &f, &c, true).await.unwrap().replayed);
    assert_eq!(ledger(&swarm).await, (2, 0, 38));
}

#[tokio::test]
async fn enforce_service_and_authority_separation_even_when_budget_authority_approves() {
    let (_temp, swarm, mut f) = fixture().await;
    let claim = f.claim(0, 3600, 0);
    let mut altered = claim.clone();
    altered.award.grant.verified_at_acceptance = 1;
    assert!(settle(&swarm, &f, &altered, true).await.is_err());
    let mut overpaid = claim.clone();
    overpaid.award.authorized_mbp += 1;
    overpaid.signature = f
        .authority
        .sign_b64(&overpaid.award.signing_bytes().unwrap());
    assert_eq!(
        settle(&swarm, &f, &overpaid, true).await.unwrap_err(),
        "reward_allocation_mismatch"
    );
    let mut replayed = claim.clone();
    replayed.award.profile_id = f.authority.public_key_b64();
    replayed.signature = f
        .authority
        .sign_b64(&replayed.award.signing_bytes().unwrap());
    assert_eq!(
        settle(&swarm, &f, &replayed, true).await.unwrap_err(),
        "invalid_service_evidence"
    );
    let mut forged = claim.clone();
    forged.award.closing = f.check(0, f.grant.qualified_at + 3600);
    forged.signature = f.authority.sign_b64(&forged.award.signing_bytes().unwrap());
    assert!(settle(&swarm, &f, &forged, true).await.is_err());
    let mut outsider = f.member.clone();
    outsider.member_id = Uuid::new_v4().to_string();
    assert!(swarm
        .settle_rescue(
            outsider,
            f.policy.clone(),
            claim.clone(),
            true,
            FixedSession(f.member.clone())
        )
        .await
        .is_err());
    let mut stale = claim.clone();
    stale.award.valid_until = stale.award.approved_at - 1;
    stale.signature = f.authority.sign_b64(&stale.award.signing_bytes().unwrap());
    assert!(settle(&swarm, &f, &stale, true).await.is_err());
    let mut revoked = claim.clone();
    revoked.award.continuously_authorized = false;
    revoked.signature = f
        .authority
        .sign_b64(&revoked.award.signing_bytes().unwrap());
    assert!(settle(&swarm, &f, &revoked, true).await.is_err());
    // Wrong sibling remains invalid even if both witnesses sign it.
    f.samples[3].siblings[0] = "ff".repeat(32);
    let bad_root = f.claim(0, 3600, 0);
    assert_eq!(
        settle(&swarm, &f, &bad_root, true).await.unwrap_err(),
        "invalid_reward_proof"
    );
    f.policy.terms.witness_keys[1] = f.member.member_key.clone();
    f.policy.signature = f.issuer.sign_b64(&f.policy.terms.signing_bytes().unwrap());
    assert_eq!(
        settle(&swarm, &f, &claim, true).await.unwrap_err(),
        "reward_roles_overlap"
    );
    assert_eq!(ledger(&swarm).await, (0, 0, 0));
}

#[tokio::test]
async fn capped_or_unsigned_payouts_are_held_and_partial_credit_carries() {
    let (_temp, swarm, mut f) = fixture().await;
    for (user, subnet, total) in [(4999, 4999, 4999), (0, 8999, 8999), (0, 0, 9999)] {
        let mut c = f.claim(0, 3600, 0);
        c.award.member_used_mbp = user;
        c.award.subnet_used_mbp = subnet;
        c.award.swarm_used_mbp = total;
        c.signature = f.authority.sign_b64(&c.award.signing_bytes().unwrap());
        assert_eq!(
            settle(&swarm, &f, &c, true).await.unwrap_err(),
            "reward_budget_held"
        );
    }
    let mut c = f.claim(0, 3600, 0);
    c.signature.clear();
    assert!(settle(&swarm, &f, &c, true).await.is_err());
    let a = f.claim(0, 1200, 0);
    let b = f.claim(1200, 3600, 12);
    assert_eq!(settle(&swarm, &f, &a, true).await.unwrap().amount_mbp, 12);
    assert_eq!(settle(&swarm, &f, &b, true).await.unwrap().amount_mbp, 26);
    f.policy.terms.posting_allowed = false;
    f.policy.signature = f.issuer.sign_b64(&f.policy.terms.signing_bytes().unwrap());
    assert_eq!(
        settle(&swarm, &f, &a, true).await.unwrap_err(),
        "reward_shadow_only"
    );
    assert_eq!(ledger(&swarm).await, (4, 0, 38));
}
