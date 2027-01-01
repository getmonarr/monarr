//! Offline issuer + budget journal + real member DB actor + profile signatures.
use super::*;
use monarr_swarm::rewards::correction::{Action, Adjustment, Decision, Order};
use monarr_swarm::rewards::delivery::Acknowledgment;

mod authority;
mod wallet_audit;

struct Case {
    db: Connection,
    claim: Claim,
    signer: SwarmSigningKey,
    ack: Acknowledgment,
}

impl Case {
    async fn posted(swarm: &SwarmModule, f: &Fixture, seconds: i64) -> Self {
        Self::posted_interval(swarm, f, 0, seconds).await
    }

    async fn posted_interval(swarm: &SwarmModule, f: &Fixture, start: i64, end: i64) -> Self {
        let t = trust(f, 38);
        let mut db = Connection::open_in_memory().unwrap();
        t.initialize(&mut db).unwrap();
        if start > 0 {
            let first = t
                .reserve(&mut db, &f.policy, &review(f, 0, start), Some(&f.authority))
                .unwrap()
                .claim
                .unwrap();
            assert!(settle(swarm, f, &first, true).await.unwrap().posted);
        }
        let claim = t
            .reserve(
                &mut db,
                &f.policy,
                &review(f, start, end),
                Some(&f.authority),
            )
            .unwrap()
            .claim
            .unwrap();
        assert!(settle(swarm, f, &claim, true).await.unwrap().posted);
        let signer = crate::journal::Journal::open(swarm.paths().root())
            .unwrap()
            .signer;
        let ack = swarm
            .rescue_posting(f.member.clone(), claim.clone())
            .await
            .unwrap()
            .acknowledge(&signer)
            .unwrap();
        assert!(!t.reconcile(&mut db, &ack, true).unwrap());
        Self {
            db,
            claim,
            signer,
            ack,
        }
    }

    fn order(&mut self, f: &Fixture, previous: Option<&Order>) -> Order {
        let t = trust(f, 38);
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
        let review = t
            .review_correction(&self.claim, &self.ack, &decision, previous, Some(&f.issuer))
            .unwrap()
            .unwrap();
        t.order_correction(&mut self.db, &review, Some(&f.authority))
            .unwrap()
            .1
            .unwrap()
    }

    async fn apply(
        &self,
        swarm: &SwarmModule,
        f: &Fixture,
        order: &Order,
        post: bool,
    ) -> std::result::Result<Adjustment, &'static str> {
        swarm
            .correct_rescue(
                f.member.clone(),
                f.policy.clone(),
                self.claim.clone(),
                order.clone(),
                post,
                FixedSession(f.member.clone()),
            )
            .await
    }

    async fn recover(
        &self,
        swarm: &SwarmModule,
        f: &Fixture,
        action: Action,
    ) -> std::result::Result<Adjustment, &'static str> {
        swarm
            .rescue_correction_posting(f.member.clone(), self.claim.clone(), action)
            .await
    }

    fn confirm(&mut self, f: &Fixture, adjustment: &Adjustment) {
        let receipt = adjustment.acknowledge(&self.signer).unwrap();
        for replay in [false, true] {
            assert_eq!(
                trust(f, 38)
                    .reconcile_correction(&mut self.db, &receipt, true)
                    .unwrap(),
                replay
            );
        }
    }

    async fn held(&self, swarm: &SwarmModule, f: &Fixture) {
        assert!(swarm
            .rescue_posting(f.member.clone(), self.claim.clone())
            .await
            .is_err());
        assert!(settle(swarm, f, &self.claim, true).await.is_err());
    }
}

fn member_db(swarm: &SwarmModule) -> Connection {
    Connection::open(swarm.paths().swarm_db_path()).unwrap()
}

#[tokio::test]
async fn uncapped_carry_must_survive_before_replay_or_correction_confirmation() {
    // The first 90 seconds have no wallet legs. The next five cross the
    // first milli-point boundary only because the original interval exists.
    let (_temp, swarm, f) = fixture().await;
    let mut case = Case::posted_interval(&swarm, &f, 90, 95).await;
    assert!(case.claim.award.grant.bonus_limit_mbp.is_none());
    assert_eq!(case.ack.amount_mbp, 1);
    let reverse = case.order(&f, None);
    assert!(
        settle(&swarm, &f, &case.claim, true)
            .await
            .unwrap()
            .replayed
    );
    assert_eq!(ledger(&swarm).await, (2, 0, 1));
    let lose = |first: bool| {
        let db = member_db(&swarm);
        if first {
            db.execute_batch(
                "CREATE TABLE saved AS SELECT * FROM swarm_rescue_issued_v1 WHERE amount=0",
            )
            .unwrap();
        }
        assert_eq!(
            db.execute("DELETE FROM swarm_rescue_issued_v1 WHERE amount=0", [])
                .unwrap(),
            1
        );
    };
    let repair = || {
        assert_eq!(
            member_db(&swarm)
                .execute("INSERT INTO swarm_rescue_issued_v1 SELECT * FROM saved", [])
                .unwrap(),
            1
        );
    };
    lose(true);
    swarm.ensure_opened().await.unwrap();
    case.held(&swarm, &f).await;
    assert!(case.apply(&swarm, &f, &reverse, true).await.is_err());
    assert_eq!(ledger(&swarm).await, (2, 0, 1));
    repair();
    swarm.ensure_opened().await.unwrap();
    let debit = case.apply(&swarm, &f, &reverse, true).await.unwrap();
    assert!(debit.posted && !debit.replayed);
    assert_eq!(ledger(&swarm).await, (4, 0, 0));
    lose(false);
    swarm.ensure_opened().await.unwrap();
    assert!(case.recover(&swarm, &f, Action::Reverse).await.is_err());
    assert_eq!(ledger(&swarm).await, (4, 0, 0));
    repair();
    swarm.ensure_opened().await.unwrap();
    let recovered = case.recover(&swarm, &f, Action::Reverse).await.unwrap();
    assert!(recovered.replayed);
    assert_eq!(
        recovered.acknowledge(&case.signer).unwrap(),
        debit.acknowledge(&case.signer).unwrap()
    );
    assert_eq!(ledger(&swarm).await, (4, 0, 0));
}

#[tokio::test]
async fn recover_correction_after_lost_receipt_without_a_new_posting_policy() {
    use crate::rewards::{Command, Rewards};
    use std::fs;
    use std::io::Write;
    let (_temp, swarm, mut f, auth) = authenticated().await;
    let mut case = Case::posted(&swarm, &f, 3600).await;
    let reverse = case.order(&f, None);
    let id = case.claim.award.id.clone();
    let profile = swarm.paths().root();
    let service = Rewards::open(profile).unwrap();
    let journal = std::sync::Mutex::new(crate::journal::Journal::open(profile).unwrap());
    let output = profile.join(format!("correction-ack-reverse-{id}.json"));
    crate::local::private_file(&profile.join(format!("reward-{id}.json")), true)
        .unwrap()
        .write_all(&serde_json::to_vec(&case.claim).unwrap())
        .unwrap();
    let recover = || {
        service.execute(
            Command::AcknowledgeCorrection {
                id: id.clone(),
                action: Action::Reverse,
            },
            &auth,
            &swarm,
            &journal,
        )
    };
    assert!(recover().await.is_err());
    assert!(!output.exists());
    let debit = case.apply(&swarm, &f, &reverse, true).await.unwrap();
    assert!(debit.posted && !debit.replayed);
    let receipt = debit.acknowledge(&case.signer).unwrap();
    let expected = serde_json::to_vec(&receipt).unwrap();

    // No receipt was delivered before posting permission ended. The original
    // signed claim and wallet journal must be sufficient to recover it.
    f.policy.terms.expires_at = chrono::Utc::now().timestamp() - 1;
    f.policy.signature = f.issuer.sign_b64(&f.policy.terms.signing_bytes().unwrap());
    assert!(case.apply(&swarm, &f, &reverse, true).await.is_err());
    assert!(!profile.join("rewards-policy.json").exists());
    for _ in 0..2 {
        let reply = recover().await.unwrap();
        assert_eq!(reply["acknowledged"], true);
        assert_eq!(reply["amount_mbp"], 38);
        assert_eq!(fs::read(&output).unwrap(), expected);
    }
    assert!(!trust(&f, 38)
        .reconcile_correction(&mut case.db, &receipt, true)
        .unwrap());
    fs::write(&output, b"conflicting receipt").unwrap();
    assert!(recover().await.is_err());
    assert_eq!(fs::read(&output).unwrap(), b"conflicting receipt");
    // Auth owns another handle to the exclusive database actor. Release it
    // before ledger() shuts down the module and opens a read-only connection.
    drop(auth);
    assert_eq!(ledger(&swarm).await, (4, 0, 0));
}

#[tokio::test]
async fn correction_recovery_requires_original_actor_claim_and_unrevoked_authority() {
    let (_temp, swarm, f) = fixture().await;
    let mut case = Case::posted(&swarm, &f, 3600).await;
    let reverse = case.order(&f, None);
    case.apply(&swarm, &f, &reverse, true).await.unwrap();
    assert!(case.recover(&swarm, &f, Action::Restore).await.is_err());
    let mut wrong = f.member.clone();
    wrong.profile_id = f.issuer.public_key_b64();
    assert!(swarm
        .rescue_correction_posting(wrong, case.claim.clone(), Action::Reverse)
        .await
        .is_err());
    let mut claim = case.claim.clone();
    claim.award.authorized_mbp += 1;
    assert!(swarm
        .rescue_correction_posting(f.member.clone(), claim, Action::Reverse)
        .await
        .is_err());
    let recovered = case.recover(&swarm, &f, Action::Reverse).await.unwrap();
    assert!(recovered.posted && recovered.replayed);
    assert!(recovered.acknowledge(&f.issuer).is_err());
    // Stop the exclusive actor before injecting a revocation out of band.
    assert_eq!(ledger(&swarm).await, (4, 0, 0));
    member_db(&swarm)
        .execute("INSERT INTO swarm_revocation_deltas VALUES(500,'key',?1,'revoke','test','test','[]',datetime('now'))",
            [&f.policy.terms.authority_key]).unwrap();
    swarm.ensure_opened().await.unwrap();
    assert!(case.recover(&swarm, &f, Action::Reverse).await.is_err());
    assert_eq!(ledger(&swarm).await, (4, 0, 0));
}

#[tokio::test]
async fn reverse_then_restore_exactly_once_even_across_races_restarts_and_lost_replies() {
    let (_temp, swarm, f) = fixture().await;
    let mut case = Case::posted(&swarm, &f, 3600).await;
    let reverse = case.order(&f, None);
    let preview = case.apply(&swarm, &f, &reverse, false).await.unwrap();
    assert!(!preview.posted && !preview.replayed && preview.shortfall_mbp == 0);
    assert!(preview.acknowledge(&case.signer).is_err());
    assert_eq!(ledger(&swarm).await, (2, 0, 38));
    swarm.ensure_opened().await.unwrap();

    let (a, b) = tokio::join!(
        case.apply(&swarm, &f, &reverse, true),
        case.apply(&swarm, &f, &reverse, true)
    );
    let (a, b) = (a.unwrap(), b.unwrap());
    assert!(a.posted && b.posted && a.replayed != b.replayed);
    assert_eq!(ledger(&swarm).await, (4, 0, 0));
    swarm.ensure_opened().await.unwrap();
    case.held(&swarm, &f).await;
    let retry = case.apply(&swarm, &f, &reverse, true).await.unwrap();
    assert!(retry.replayed && retry.posted && retry.amount_mbp == 38);
    assert_eq!(
        a.acknowledge(&case.signer).unwrap(),
        retry.acknowledge(&case.signer).unwrap()
    );
    case.confirm(&f, &retry);

    let restore = case.order(&f, Some(&reverse));
    let restored = case.apply(&swarm, &f, &restore, true).await.unwrap();
    assert!(restored.posted && !restored.replayed);
    assert!(case.recover(&swarm, &f, Action::Reverse).await.is_err());
    assert_eq!(
        case.recover(&swarm, &f, Action::Restore)
            .await
            .unwrap()
            .acknowledge(&case.signer)
            .unwrap(),
        restored.acknowledge(&case.signer).unwrap()
    );
    case.confirm(&f, &restored);
    assert_eq!(ledger(&swarm).await, (6, 0, 38));
    swarm.ensure_opened().await.unwrap();
    assert!(
        case.apply(&swarm, &f, &restore, true)
            .await
            .unwrap()
            .replayed
    );
    assert!(case.apply(&swarm, &f, &reverse, true).await.is_err());
    assert!(
        settle(&swarm, &f, &case.claim, true)
            .await
            .unwrap()
            .replayed
    );
    assert_eq!(
        swarm
            .rescue_posting(f.member.clone(), case.claim.clone())
            .await
            .unwrap()
            .acknowledge(&case.signer)
            .unwrap(),
        case.ack
    );
    assert_eq!(ledger(&swarm).await, (6, 0, 38));

    let db = member_db(&swarm);
    assert_eq!(
        db.query_row(
            "SELECT SUM(delta_mbp) FROM swarm_ledger_legs
        WHERE account_id='SYS:TREASURY_MINT'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        -38
    );
    assert_eq!(
        db.execute(
            "UPDATE swarm_rescue_wallet_corrections_v1 SET document='{}'
        WHERE action='reverse'",
            []
        )
        .unwrap(),
        1
    );
    drop(db);
    swarm.ensure_opened().await.unwrap();
    case.held(&swarm, &f).await;
    assert!(case.apply(&swarm, &f, &restore, true).await.is_err());
    assert!(case.recover(&swarm, &f, Action::Restore).await.is_err());
    assert_eq!(ledger(&swarm).await, (6, 0, 38));
}

#[tokio::test]
async fn withdrawal_and_interrupted_reversal_leave_the_original_untouched() {
    let (_temp, swarm, f) = fixture().await;
    let mut case = Case::posted(&swarm, &f, 3600).await;
    let reverse = case.order(&f, None);
    let mut other = f.member.clone();
    other.lease_id = Uuid::new_v4().to_string();
    assert!(swarm
        .correct_rescue(
            f.member.clone(),
            f.policy.clone(),
            case.claim.clone(),
            reverse.clone(),
            true,
            FixedSession(other)
        )
        .await
        .is_err());
    let mut forged = reverse.clone();
    forged.review.decision.reference = "de".repeat(32);
    assert!(case.apply(&swarm, &f, &forged, true).await.is_err());
    let mut disabled = f.policy.clone();
    disabled.terms.posting_allowed = false;
    disabled.signature = f.issuer.sign_b64(&disabled.terms.signing_bytes().unwrap());
    assert!(swarm
        .correct_rescue(
            f.member.clone(),
            disabled,
            case.claim.clone(),
            reverse.clone(),
            true,
            FixedSession(f.member.clone())
        )
        .await
        .is_err());
    assert_eq!(ledger(&swarm).await, (2, 0, 38));
    member_db(&swarm)
        .execute_batch(
            "CREATE TRIGGER stop_second_leg BEFORE INSERT ON swarm_ledger_legs
        WHEN NEW.leg_idx=1 BEGIN SELECT RAISE(ABORT,'interrupted'); END;",
        )
        .unwrap();
    swarm.ensure_opened().await.unwrap();
    assert!(case.apply(&swarm, &f, &reverse, true).await.is_err());
    assert_eq!(ledger(&swarm).await, (2, 0, 38));
    member_db(&swarm)
        .execute_batch("DROP TRIGGER stop_second_leg;")
        .unwrap();
    swarm.ensure_opened().await.unwrap();
    assert!(
        settle(&swarm, &f, &case.claim, true)
            .await
            .unwrap()
            .replayed
    );
    assert!(case.apply(&swarm, &f, &reverse, true).await.unwrap().posted);
    assert_eq!(ledger(&swarm).await, (4, 0, 0));

    // Both amounts still balance, but the offset must be the exact sink.
    let reroute = |from: &str, to: &str| {
        assert_eq!(
            member_db(&swarm)
                .execute(
                    "UPDATE swarm_ledger_legs SET account_id=?2 WHERE account_id=?1",
                    [from, to],
                )
                .unwrap(),
            1
        );
    };
    reroute("SYS:CLAWBACK_SINK", "SYS:BURN_SINK");
    swarm.ensure_opened().await.unwrap();
    assert!(case.apply(&swarm, &f, &reverse, true).await.is_err());
    assert!(case.recover(&swarm, &f, Action::Reverse).await.is_err());
    assert_eq!(ledger(&swarm).await, (4, 0, 0));
    reroute("SYS:BURN_SINK", "SYS:CLAWBACK_SINK");

    // Losing only the metadata must not allow the same debit or delivery again.
    member_db(&swarm)
        .execute("DELETE FROM swarm_rescue_wallet_corrections_v1", [])
        .unwrap();
    swarm.ensure_opened().await.unwrap();
    case.held(&swarm, &f).await;
    assert!(case.apply(&swarm, &f, &reverse, true).await.is_err());
    assert!(case.recover(&swarm, &f, Action::Reverse).await.is_err());
    assert_eq!(ledger(&swarm).await, (4, 0, 0));
}

#[tokio::test]
async fn a_short_wallet_does_not_create_debt_partial_payments_or_a_confirmation() {
    let (_temp, swarm, f) = fixture().await;
    let mut case = Case::posted(&swarm, &f, 3600).await;
    let reverse = case.order(&f, None);
    assert_eq!(ledger(&swarm).await, (2, 0, 38));
    let db = member_db(&swarm);
    db.execute_batch(
        "INSERT INTO swarm_ledger_tx(tx_id,idem_key,epoch_day,kind,created_at)
        VALUES('spent','spent',1,'spend',datetime('now'));",
    )
    .unwrap();
    db.execute(
        "INSERT INTO swarm_ledger_legs VALUES('spent',0,?1,-11),('spent',1,'SYS:BURN_SINK',11)",
        [format!("USER:{}", f.member.member_id)],
    )
    .unwrap();
    drop(db);
    swarm.ensure_opened().await.unwrap();
    for post in [false, true] {
        let held = case.apply(&swarm, &f, &reverse, post).await.unwrap();
        assert!(!held.posted && !held.replayed);
        assert_eq!((held.amount_mbp, held.shortfall_mbp), (38, 11));
        assert!(held.acknowledge(&case.signer).is_err());
    }
    assert!(case.recover(&swarm, &f, Action::Reverse).await.is_err());
    assert_eq!(ledger(&swarm).await, (4, 0, 27));
    let db = member_db(&swarm);
    assert_eq!(
        db.query_row(
            "SELECT COALESCE(SUM(unpaid_clawback_debt_mbp),0) FROM swarm_member_state",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
    db.execute("INSERT INTO swarm_revocation_deltas VALUES(500,'key',?1,'revoke','test','test','[]',datetime('now'))",
        [&f.policy.terms.authority_key]).unwrap();
    drop(db);
    swarm.ensure_opened().await.unwrap();
    assert!(case.apply(&swarm, &f, &reverse, true).await.is_err());
    assert_eq!(ledger(&swarm).await, (4, 0, 27));
}

#[tokio::test]
async fn zero_mbp_correction_changes_delivery_eligibility_without_creating_legs() {
    let (_temp, swarm, f) = fixture().await;
    let mut case = Case::posted(&swarm, &f, 90).await;
    let reverse = case.order(&f, None);
    let applied = case.apply(&swarm, &f, &reverse, true).await.unwrap();
    assert!(applied.posted && applied.amount_mbp == 0);
    assert_eq!(
        case.recover(&swarm, &f, Action::Reverse)
            .await
            .unwrap()
            .acknowledge(&case.signer)
            .unwrap(),
        applied.acknowledge(&case.signer).unwrap()
    );
    case.confirm(&f, &applied);
    assert_eq!(ledger(&swarm).await, (0, 0, 0));
    swarm.ensure_opened().await.unwrap();
    case.held(&swarm, &f).await;
    let restore = case.order(&f, Some(&reverse));
    let restored = case.apply(&swarm, &f, &restore, true).await.unwrap();
    case.confirm(&f, &restored);
    assert!(
        settle(&swarm, &f, &case.claim, true)
            .await
            .unwrap()
            .replayed
    );
    assert_eq!(ledger(&swarm).await, (0, 0, 0));
}
