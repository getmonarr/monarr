use super::*;
use monarr_swarm::rewards::allocation::{Review, Trust};
use monarr_swarm_crypto::SwarmSigningKey;
use rusqlite::Connection;

mod correction_wallet;
mod lab;
mod strict;

pub(super) fn trust(f: &Fixture, daily_mbp: i64) -> Trust {
    Trust {
        swarm_id: f.member.swarm_id.clone(),
        issuer_key: f.issuer.public_key_b64(),
        authority_key: f.authority.public_key_b64(),
        daily_mbp,
        require_assignments: false,
        require_bound_review: false,
        funded_mbp: None,
        batch_only: false,
    }
}
pub(super) fn review(f: &Fixture, from: i64, to: i64) -> Review {
    let award = f.claim(from, to, 0).award;
    Review {
        signature: f.issuer.sign_b64(&award.review_bytes().unwrap()),
        award,
    }
}

#[tokio::test]
async fn offline_review_to_reserved_award_and_authenticated_wallet() {
    use crate::allocation::run;
    use std::fs;
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    let (temp, swarm, f, auth) = authenticated().await;
    let dir = temp.path().join("authority");
    fs::create_dir(&dir).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    let write = |dir: &std::path::Path, name: &str, bytes: &[u8]| {
        crate::local::private_file(&dir.join(name), true)
            .unwrap()
            .write_all(bytes)
            .unwrap();
    };
    // An invalid version pin must fail even in preview. Avoid stranding an
    // empty budget file which could be mistaken for an existing journal.
    let invalid = Trust {
        require_bound_review: true,
        ..trust(&f, 38)
    };
    write(
        &dir,
        "reward-trust.json",
        &serde_json::to_vec(&invalid).unwrap(),
    );
    for execute in [false, true] {
        assert!(run(&dir, None, execute).is_err());
        assert!(!dir.join("allocations.sqlite").exists());
    }
    fs::remove_file(dir.join("reward-trust.json")).unwrap();
    write(
        &dir,
        "reward-trust.json",
        &serde_json::to_vec(&trust(&f, 38)).unwrap(),
    );
    write(&dir, "authority.pk8", f.authority.pkcs8_der());
    let policy = serde_json::to_vec(&f.policy).unwrap();
    write(&dir, "rewards-policy.json", &policy);
    write(swarm.paths().root(), "rewards-policy.json", &policy);
    let r = review(&f, 0, 3600);
    let id = r.award.id.as_str();
    write(
        &dir,
        &format!("review-{id}.json"),
        &serde_json::to_vec(&r).unwrap(),
    );
    let name = format!("reward-{id}.json");
    assert!(run(&dir, Some(id), true).is_err());
    assert_eq!(run(&dir, None, false).unwrap()["initialized"], false);
    assert!(!dir.join("allocations.sqlite").exists());
    run(&dir, None, true).unwrap();
    assert!(run(&dir, None, true).is_err());
    assert_eq!(run(&dir, Some(id), false).unwrap()["reserved"], false);
    assert!(!dir.join(&name).exists());
    assert_eq!(run(&dir, Some(id), true).unwrap()["amount_mbp"], 38);
    // Simulate delivery failure and recover exactly the committed bytes.
    let bytes = fs::read(dir.join(&name)).unwrap();
    fs::rename(dir.join(&name), dir.join("undelivered")).unwrap();
    assert_eq!(run(&dir, Some(id), true).unwrap()["replayed"], true);
    assert_eq!(fs::read(dir.join(&name)).unwrap(), bytes);
    write(swarm.paths().root(), &name, &bytes);
    let service = super::super::Rewards::open(swarm.paths().root()).unwrap();
    let journal =
        std::sync::Mutex::new(crate::journal::Journal::open(swarm.paths().root()).unwrap());
    let acknowledge = || super::super::Command::Acknowledge { id: id.to_owned() };
    let ack_name = format!("ack-{id}.json");
    let day = chrono::DateTime::from_timestamp(r.award.opening.observation.at, 0)
        .unwrap()
        .date_naive()
        .to_string();
    let statement = || crate::allocation::statement(&dir, &day, None).unwrap()["statement"].clone();
    assert_eq!(statement()["pending_mbp"], 38);
    assert!(service
        .execute(acknowledge(), &auth, &swarm, &journal)
        .await
        .is_err());
    assert!(!swarm.paths().root().join(&ack_name).exists());
    for replay in [false, true] {
        let result = service
            .execute(
                super::super::Command::Settle {
                    id: id.to_owned(),
                    post: true,
                },
                &auth,
                &swarm,
                &journal,
            )
            .await
            .unwrap();
        assert_eq!(result["receipt"]["posted"], true);
        assert_eq!(result["receipt"]["replayed"], replay);
    }
    // Both sides can recover from dropped replies. Neither needs the
    // authority's signing key or another allocation to reconcile.
    fs::rename(dir.join("authority.pk8"), dir.join("retired.pk8")).unwrap();
    for _ in 0..2 {
        let result = service
            .execute(acknowledge(), &auth, &swarm, &journal)
            .await
            .unwrap();
        assert_eq!(result["acknowledged"], true);
    }
    let ack_bytes = fs::read(swarm.paths().root().join(&ack_name)).unwrap();
    let mut forged: serde_json::Value = serde_json::from_slice(&ack_bytes).unwrap();
    assert_eq!(forged.as_object().unwrap().len(), 4);
    forged["amount_mbp"] = serde_json::json!(37);
    write(&dir, &ack_name, &serde_json::to_vec(&forged).unwrap());
    let reconcile = |apply| crate::allocation::reconcile(&dir, id, apply);
    assert!(reconcile(true).is_err());
    fs::rename(dir.join(&ack_name), dir.join("rejected.json")).unwrap();
    write(&dir, &ack_name, &ack_bytes);
    assert_eq!(reconcile(false).unwrap()["acknowledged"], false);
    assert_eq!(statement()["pending_count"], 1);
    assert_eq!(reconcile(true).unwrap()["replayed"], false);
    assert_eq!(reconcile(true).unwrap()["replayed"], true);
    let report = statement();
    assert_eq!(report["reserved_mbp"], 38);
    assert_eq!(report["pending_mbp"], 0);
    assert_eq!(report["acknowledged_mbp"], 38);
    assert_eq!(report["acknowledged_count"], 1);
    // A corrupted confirmation must hold the statement and the retry.
    let db = Connection::open(dir.join("allocations.sqlite")).unwrap();
    db.execute("UPDATE rescue_delivery_v1 SET report='{}'", [])
        .unwrap();
    assert!(crate::allocation::statement(&dir, &day, None).is_err());
    assert!(reconcile(true).is_err());
    drop(auth);
    assert_eq!(ledger(&swarm).await, (2, 0, 38));
}

#[tokio::test]
async fn signed_reviews_cannot_redirect_or_downgrade_witness_checks() {
    let (_temp, _swarm, f) = fixture().await;
    let t = trust(&f, 38);
    let mut db = Connection::open_in_memory().unwrap();
    t.initialize(&mut db).unwrap();
    let baseline = db.total_changes();
    let original = review(&f, 0, 3600);
    let sign = Some(&f.authority);

    // Keep the member, grant and service interval unchanged. Even a fresh
    // issuer review cannot move the observations to another valid identity.
    let mut profile = original.clone();
    profile.award.profile_id = SwarmSigningKey::generate().unwrap().public_key_b64();
    let mut lease = original.clone();
    lease.award.lease_id = Uuid::new_v4().to_string();
    let mut attempts = vec![profile, lease];
    // Exercise genuine v1 signatures at either boundary and on both together.
    for (opening, closing) in [(true, false), (false, true), (true, true)] {
        let mut legacy = original.clone();
        let a = &mut legacy.award;
        for (downgrade, check, signer) in [
            (opening, &mut a.opening, &f.witnesses[0]),
            (closing, &mut a.closing, &f.witnesses[1]),
        ] {
            if downgrade {
                assert_eq!(check.observation.witness_key, signer.public_key_b64());
                let bytes = monarr_swarm_crypto::canonical_json_bytes(&(
                    "monarr.mycelium.service-observation.v1",
                    &a.grant,
                    &check.observation,
                ))
                .unwrap();
                check.signature = signer.sign_b64(&bytes);
            }
        }
        attempts.push(legacy);
    }
    for mut attempt in attempts {
        attempt.signature = f.issuer.sign_b64(&attempt.award.review_bytes().unwrap());
        for signer in [None, sign] {
            assert_eq!(
                t.reserve(&mut db, &f.policy, &attempt, signer).err(),
                Some("invalid_reward_signature")
            );
            assert_eq!(db.total_changes(), baseline);
        }
    }

    let first = t.reserve(&mut db, &f.policy, &original, sign).unwrap();
    assert!(!first.replayed);
    assert_eq!(first.amount_mbp, 38);
    let committed = db.total_changes();
    assert!(committed > baseline);
    let retry = t.reserve(&mut db, &f.policy, &original, sign).unwrap();
    assert!(retry.replayed);
    assert_eq!(
        first.claim.unwrap().signature,
        retry.claim.unwrap().signature
    );
    assert_eq!(db.total_changes(), committed);
}

#[tokio::test]
async fn competing_members_cannot_reserve_the_same_last_funds() {
    let (temp, _swarm, mut f) = fixture().await;
    let t = trust(&f, 38);
    let journal = temp.path().join("coordinator.sqlite");
    let mut db = Connection::open(&journal).unwrap();
    t.initialize(&mut db).unwrap();
    let first = review(&f, 0, 3600);
    f.grant.member_id = Uuid::new_v4().to_string();
    f.grant.member_key = SwarmSigningKey::generate().unwrap().public_key_b64();
    f.member.member_id.clone_from(&f.grant.member_id);
    f.member.member_key.clone_from(&f.grant.member_key);
    f.grant.reservation_id = Uuid::new_v4().simple().to_string();
    f.member.lease_id = Uuid::new_v4().to_string();
    f.member.profile_id = SwarmSigningKey::generate().unwrap().public_key_b64();
    let second = review(&f, 0, 3600);
    let gate = std::sync::Barrier::new(2);
    let reserve = |r: Review| {
        let mut db = Connection::open(&journal).unwrap();
        gate.wait();
        t.reserve(&mut db, &f.policy, &r, Some(&f.authority))
    };
    let (x, y) = std::thread::scope(|s| {
        let worker = s.spawn(|| reserve(first));
        let other = reserve(second);
        (worker.join().unwrap(), other)
    });
    let (win, lose) = if x.is_ok() { (x, y) } else { (y, x) };
    assert!(win.unwrap().claim.is_some());
    assert_eq!(lose.err(), Some("reward_budget_held"));
    assert_eq!(
        db.query_row(
            "SELECT SUM(amount) FROM swarm_rescue_issued_v1",
            [],
            |row| row.get::<_, i64>(0)
        )
        .unwrap(),
        38
    );
}

#[tokio::test]
async fn changed_scope_review_overlap_and_partial_failure_do_not_spend() {
    let (_temp, swarm, f) = fixture().await;
    let t = trust(&f, 38);
    let mut db = Connection::open_in_memory().unwrap();
    t.initialize(&mut db).unwrap();
    let sign = Some(&f.authority);
    let a = review(&f, 0, 1200);
    let b = review(&f, 1200, 3600);
    let mut forged = a.clone();
    forged.award.id = Uuid::new_v4().simple().to_string();
    assert!(t.reserve(&mut db, &f.policy, &forged, sign).is_err());
    assert!(trust(&f, 39).reserve(&mut db, &f.policy, &a, sign).is_err());
    assert!(t.reserve(&mut db, &f.policy, &a, Some(&f.issuer)).is_err());
    db.execute_batch("CREATE TRIGGER fail BEFORE INSERT ON swarm_rescue_issued_v1 BEGIN SELECT RAISE(ABORT,'test'); END;").unwrap();
    assert!(t.reserve(&mut db, &f.policy, &a, sign).is_err());
    assert_eq!(
        db.query_row("SELECT COUNT(*) FROM swarm_ledger_tx", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
    db.execute_batch("DROP TRIGGER fail;").unwrap();
    let first = t
        .reserve(&mut db, &f.policy, &a, sign)
        .unwrap()
        .claim
        .unwrap();
    assert!(t
        .reserve(&mut db, &f.policy, &a, None)
        .unwrap()
        .claim
        .is_none());
    let overlap = review(&f, 0, 600);
    assert_eq!(
        t.reserve(&mut db, &f.policy, &overlap, sign).err(),
        Some("reward_overlap")
    );
    let second = t
        .reserve(&mut db, &f.policy, &b, sign)
        .unwrap()
        .claim
        .unwrap();
    assert_eq!(second.award.swarm_used_mbp, 12);
    assert_eq!(second.award.subnet_used_mbp, 12);
    assert_eq!(second.award.member_used_mbp, 12);
    assert_eq!(
        settle(&swarm, &f, &first, true).await.unwrap().amount_mbp,
        12
    );
    assert_eq!(
        settle(&swarm, &f, &second, true).await.unwrap().amount_mbp,
        26
    );
    assert_eq!(ledger(&swarm).await, (4, 0, 38));
}

#[tokio::test]
async fn partial_allocation_restore_holds_fresh_reviews_before_any_writes() {
    let (_temp, _swarm, f) = fixture().await;
    let t = trust(&f, 38);
    let sign = Some(&f.authority);
    let original = review(&f, 0, 1200);
    // Both have new IDs, measurements and signatures. The second would be
    // payable in full if the first interval's journal were still intact.
    let overlap = review(&f, 0, 1200);
    let next = review(&f, 1200, 3600);
    for (damage, rows) in [
        ("DELETE FROM swarm_rescue_issued_v1", 1),
        ("UPDATE swarm_rescue_issued_v1 SET amount=1", 1),
        ("UPDATE swarm_rescue_issued_v1 SET day=day+1", 1),
        ("DELETE FROM swarm_rescue_checks_v1", 2),
    ] {
        let mut db = Connection::open_in_memory().unwrap();
        t.initialize(&mut db).unwrap();
        let first = t.reserve(&mut db, &f.policy, &original, sign).unwrap();
        assert!(!first.replayed && first.claim.is_some());
        assert_eq!(first.amount_mbp, 12);
        assert_eq!(db.execute(damage, []).unwrap(), rows);
        let baseline = db.total_changes();
        for fresh in [&overlap, &next] {
            assert_ne!(fresh.award.id, original.award.id);
            for signer in [None, sign] {
                assert_eq!(
                    t.reserve(&mut db, &f.policy, fresh, signer).err(),
                    Some("reward_reconciliation_held"),
                    "{damage}, start offset {}, execute {}",
                    fresh.award.prior_service_seconds,
                    signer.is_some()
                );
                assert_eq!(db.total_changes(), baseline);
            }
        }
    }
}

#[tokio::test]
async fn partial_wallet_or_changed_allocation_cannot_report_success() {
    let (_temp, swarm, f) = fixture().await;
    let t = trust(&f, 38);
    let mut authority = Connection::open_in_memory().unwrap();
    t.initialize(&mut authority).unwrap();
    let review = review(&f, 0, 3600);
    let claim = t
        .reserve(&mut authority, &f.policy, &review, Some(&f.authority))
        .unwrap()
        .claim
        .unwrap();
    let day = claim.award.opening.observation.at / 86400;
    let sign = Some(&f.authority);
    settle(&swarm, &f, &claim, true).await.unwrap();
    swarm
        .rescue_posting(f.member.clone(), claim.clone())
        .await
        .unwrap();
    assert_eq!(ledger(&swarm).await, (2, 0, 38));
    // Simulate an incomplete wallet restore. No replay or report may
    // manufacture the missing leg. Operator reconciliation is required.
    {
        let db = Connection::open(swarm.paths().swarm_db_path()).unwrap();
        db.execute("DELETE FROM swarm_ledger_legs WHERE leg_idx=1", [])
            .unwrap();
    }
    swarm.ensure_opened().await.unwrap();
    assert_eq!(
        swarm
            .rescue_posting(f.member.clone(), claim.clone())
            .await
            .unwrap_err(),
        "reward_reconciliation_held"
    );
    assert_eq!(
        settle(&swarm, &f, &claim, true).await.unwrap_err(),
        "reward_reconciliation_held"
    );
    assert_eq!(ledger(&swarm).await, (1, -38, 0));
    authority
        .execute("UPDATE swarm_rescue_issued_v1 SET amount=1", [])
        .unwrap();
    assert!(t.statement(&mut authority, day).is_err());
    assert!(t.reserve(&mut authority, &f.policy, &review, sign).is_err());
}

#[tokio::test]
async fn separate_grants_for_one_wallet_can_be_retried_in_order() {
    let (_temp, swarm, mut f) = fixture().await;
    let t = trust(&f, 38);
    let mut db = Connection::open_in_memory().unwrap();
    t.initialize(&mut db).unwrap();
    // Two non-overlapping terms, so the second slot's own service counter
    // is zero even though this wallet has twelve milli-points due first.
    let start = f.grant.qualified_at;
    f.grant.term_end = start + 1200;
    let first = t
        .reserve(&mut db, &f.policy, &review(&f, 0, 1200), Some(&f.authority))
        .unwrap()
        .claim
        .unwrap();
    f.grant.reservation_id = Uuid::new_v4().simple().to_string();
    f.grant.accepted_at = start + 1200;
    f.grant.qualified_at = start + 1200;
    f.grant.term_end = start + 3600;
    let second = t
        .reserve(&mut db, &f.policy, &review(&f, 0, 2400), Some(&f.authority))
        .unwrap()
        .claim
        .unwrap();
    assert_eq!(second.award.member_used_mbp, 12);
    for post in [false, true] {
        assert_eq!(
            settle(&swarm, &f, &second, post).await.unwrap_err(),
            "reward_order_held"
        );
    }
    assert_eq!(
        settle(&swarm, &f, &first, true).await.unwrap().amount_mbp,
        12
    );
    assert_eq!(
        settle(&swarm, &f, &second, true).await.unwrap().amount_mbp,
        25
    );
    assert!(settle(&swarm, &f, &first, true).await.unwrap().replayed);
    assert_eq!(ledger(&swarm).await, (4, 0, 37));
}

#[tokio::test]
async fn renewed_lease_needs_new_boundaries_but_retains_grant_fraction() {
    let (_temp, _swarm, mut f) = fixture().await;
    let t = trust(&f, 38);
    let mut db = Connection::open_in_memory().unwrap();
    t.initialize(&mut db).unwrap();
    let first = review(&f, 0, 1200);
    let first = t
        .reserve(&mut db, &f.policy, &first, Some(&f.authority))
        .unwrap()
        .claim
        .unwrap();
    assert_eq!(first.award.authorized_mbp, 12);
    let before_renewal = review(&f, 1200, 3600);
    f.member.lease_id = Uuid::new_v4().to_string();
    let new = review(&f, 1200, 3600);
    let mut mixed = new.clone();
    mixed.award.opening = before_renewal.award.opening;
    mixed.signature = f.issuer.sign_b64(&mixed.award.review_bytes().unwrap());
    assert_eq!(
        t.reserve(&mut db, &f.policy, &mixed, Some(&f.authority))
            .err(),
        Some("invalid_reward_signature")
    );
    let next = t
        .reserve(&mut db, &f.policy, &new, Some(&f.authority))
        .unwrap()
        .claim
        .unwrap();
    assert_eq!(next.award.authorized_mbp, 26);
    assert_eq!(next.award.lease_id, f.member.lease_id);
    assert_eq!(
        next.award.grant.reservation_id,
        first.award.grant.reservation_id
    );
}

#[tokio::test]
async fn late_fractional_interval_records_time_without_spending_again() {
    let (_temp, swarm, mut f) = fixture().await;
    let t = trust(&f, 38);
    let mut db = Connection::open_in_memory().unwrap();
    t.initialize(&mut db).unwrap();
    let start = f.grant.qualified_at;
    f.grant.term_end = start + 60;
    let first = t
        .reserve(&mut db, &f.policy, &review(&f, 0, 60), Some(&f.authority))
        .unwrap()
        .claim
        .unwrap();
    assert_eq!(first.award.authorized_mbp, 0);
    f.grant.reservation_id = Uuid::new_v4().simple().to_string();
    f.grant.accepted_at = start + 60;
    f.grant.qualified_at = start + 60;
    f.grant.term_end = start + 3600;
    let second = t
        .reserve(&mut db, &f.policy, &review(&f, 0, 3540), Some(&f.authority))
        .unwrap()
        .claim
        .unwrap();
    assert_eq!(second.award.member_used_mbp, 0);
    assert_eq!(
        settle(&swarm, &f, &second, true).await.unwrap().amount_mbp,
        37
    );
    let receipt = settle(&swarm, &f, &first, true).await.unwrap();
    assert_eq!((receipt.amount_mbp, receipt.seconds), (0, 60));
    assert!(settle(&swarm, &f, &first, true).await.unwrap().replayed);
    assert_eq!(ledger(&swarm).await, (2, 0, 37));
}
