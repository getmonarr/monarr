//! Delayed wallet import after two membership rotations. Start with an enrolled
//! test profile, simulate its successors in SQLite, and use signed observations,
//! the production award verifier and the wallet actor for every settlement.
use super::*;
use chrono::{DateTime, Utc};
use rusqlite::{params, Connection};

fn at(unix: i64) -> String {
    DateTime::<Utc>::from_timestamp(unix, 0)
        .unwrap()
        .to_rfc3339()
}

async fn rotate(swarm: &SwarmModule, f: &Fixture) -> [Member; 3] {
    let a = f.member.clone();
    let next = || Member {
        lease_id: Uuid::new_v4().to_string(),
        ..f.member.clone()
    };
    let b = next();
    let c = next();
    let backend = swarm.ensure_opened().await.unwrap();
    backend.swarm_db().record_reward_session(&a).await.unwrap();
    drop(backend);
    swarm.shutdown_graceful(Duration::from_secs(3)).await;
    let actor = a.reward_actor_digest().unwrap();
    assert!(actor == b.reward_actor_digest().unwrap() && actor == c.reward_actor_digest().unwrap());
    let mut db = Connection::open(swarm.paths().swarm_db_path()).unwrap();
    let tx = db.transaction().unwrap();
    let start = f.grant.qualified_at;
    for (prior, current, offset, expires) in [
        (&a, &b, 1201, 3000), // B is retired and also expired by import.
        (&b, &c, 2401, 10800),
    ] {
        let opened = start + offset;
        let hash = blake3::hash(current.lease_id.as_bytes())
            .to_hex()
            .to_string();
        assert_eq!(tx.execute(
            "UPDATE swarm_standing_leases SET revoked_at=?2 WHERE lease_id=?1 AND revoked_at IS NULL",
            params![prior.lease_id, at(opened)],
        ).unwrap(), 1);
        assert_eq!(
            tx.execute(
                "UPDATE swarm_rescue_sessions_v1 SET successor=?2,retired_at=?3 WHERE lease_id=?1",
                params![prior.lease_id, current.lease_id, at(opened)],
            )
            .unwrap(),
            1
        );
        tx.execute(
            "INSERT INTO swarm_standing_leases
              (lease_id,member_id,standing,capabilities_json,witness_sigs_json,raw_token,issued_at,expires_at)
              VALUES(?1,?2,'ACTIVE','{}','[]',?3,?4,?5)",
            params![current.lease_id, current.member_id, hash, at(opened), at(start+expires)],
        ).unwrap();
        tx.execute(
            "INSERT INTO swarm_rescue_sessions_v1(lease_id,token_hash,actor_hash,started)
             VALUES(?1,?2,?3,?4)",
            params![current.lease_id, hash, actor, opened],
        )
        .unwrap();
    }
    tx.commit().unwrap();
    drop(db);
    swarm.ensure_opened().await.unwrap();
    [a, b, c]
}

// Keep measured seconds separate from the elapsed wall time between jobs.
fn award(f: &Fixture, from: i64, to: i64, prior: i64) -> Claim {
    let used = prior * 38 / 3600;
    let mut claim = f.claim(from, to, used);
    claim.award.prior_service_seconds = prior;
    claim.award.authorized_mbp = (prior + to - from) * 38 / 3600 - used;
    claim.signature = f.authority.sign_b64(&claim.award.signing_bytes().unwrap());
    claim
}

#[tokio::test]
async fn delayed_settlement_uses_the_service_lease_and_the_current_wallet_session() {
    let (_tmp, swarm, mut f) = fixture().await;
    let [a, b, c] = rotate(&swarm, &f).await;
    let first = award(&f, 0, 1200, 0);
    f.member = b;
    let second = award(&f, 1210, 2400, 1200);
    f.member = c;
    let third = award(&f, 2410, 3600, 2390);
    assert!(settle(&swarm, &f, &second, true).await.is_err());
    let preview = settle(&swarm, &f, &first, false).await.unwrap();
    assert!(!preview.posted && !preview.replayed && preview.amount_mbp == 12);
    // Losing the current login at commit must roll back even when the actor
    // now presents the exact service lease named in the signed evidence.
    assert!(swarm
        .settle_rescue(
            f.member.clone(),
            f.policy.clone(),
            first.clone(),
            true,
            FixedSession(a)
        )
        .await
        .is_err());
    assert_eq!(ledger(&swarm).await, (0, 0, 0));
    swarm.ensure_opened().await.unwrap();
    let (left, right) = tokio::join!(
        settle(&swarm, &f, &first, true),
        settle(&swarm, &f, &first, true)
    );
    assert_ne!(left.unwrap().replayed, right.unwrap().replayed);
    assert_eq!(
        settle(&swarm, &f, &second, true).await.unwrap().amount_mbp,
        13
    );
    assert_eq!(
        settle(&swarm, &f, &third, true).await.unwrap().amount_mbp,
        12
    );
    assert_eq!(ledger(&swarm).await, (6, 0, 37));
    swarm.ensure_opened().await.unwrap();
    assert!(settle(&swarm, &f, &first, true).await.unwrap().replayed);
    let posting = swarm
        .rescue_posting(f.member.clone(), first.clone())
        .await
        .unwrap();
    let journal = crate::journal::Journal::open(swarm.paths().root()).unwrap();
    let ack = posting.acknowledge(&journal.signer).unwrap();
    assert_eq!(ack.id, first.award.id);
    assert_eq!(ack.amount_mbp, 12);
    assert_eq!(ledger(&swarm).await, (6, 0, 37));
}

#[tokio::test]
async fn a_retired_zero_amount_interval_carries_into_the_next_lease() {
    let (_tmp, swarm, mut f) = fixture().await;
    let [_, b, c] = rotate(&swarm, &f).await;
    let zero = award(&f, 0, 90, 0);
    f.member = b;
    let one = award(&f, 1210, 1215, 90);
    f.member = c;
    assert!(settle(&swarm, &f, &one, true).await.is_err());
    let credit = settle(&swarm, &f, &zero, true).await.unwrap();
    assert!(credit.posted && credit.amount_mbp == 0 && credit.seconds == 90);
    assert!(settle(&swarm, &f, &zero, true).await.unwrap().replayed);
    assert_eq!(ledger(&swarm).await, (0, 0, 0));
    swarm.ensure_opened().await.unwrap();
    assert_eq!(settle(&swarm, &f, &one, true).await.unwrap().amount_mbp, 1);
    assert!(settle(&swarm, &f, &one, true).await.unwrap().replayed);
    swarm.rescue_posting(f.member.clone(), one).await.unwrap();
    assert_eq!(ledger(&swarm).await, (2, 0, 1));
}

#[tokio::test]
async fn uncapped_carry_checks_prior_amount_before_accepting_more_seconds() {
    let (_tmp, swarm, mut f) = fixture().await;
    let [_, b, c] = rotate(&swarm, &f).await;
    let first = award(&f, 0, 90, 0);
    f.member = b;
    let next = award(&f, 1210, 1211, 90);
    assert_eq!(next.award.authorized_mbp, 0);
    f.member = c;
    settle(&swarm, &f, &first, true).await.unwrap();
    assert_eq!(ledger(&swarm).await, (0, 0, 0));
    // Even a zero-credit follow-up must refuse a damaged carry. Its own
    // daily debit would be zero, so a ceiling check alone cannot catch this.
    let set_prior = |amount: i64| {
        let db = Connection::open(swarm.paths().swarm_db_path()).unwrap();
        assert_eq!(
            db.execute(
                "UPDATE swarm_rescue_issued_v1 SET amount=?1 WHERE id=?2",
                params![amount, first.award.id],
            )
            .unwrap(),
            1
        );
    };
    set_prior(1);
    swarm.ensure_opened().await.unwrap();
    for post in [false, true] {
        assert_eq!(
            settle(&swarm, &f, &next, post).await.unwrap_err(),
            "reward_allocation_mismatch"
        );
    }
    assert_eq!(ledger(&swarm).await, (0, 0, 0));
    set_prior(0);
    swarm.ensure_opened().await.unwrap();
    assert!(!settle(&swarm, &f, &next, true).await.unwrap().replayed);
    assert_eq!(ledger(&swarm).await, (0, 0, 0));
}

// The actor owns its database exclusively. Restore the fixture between
// cases with the actor stopped, keeping all wallet state intact.
async fn inject(swarm: &SwarmModule, fault: &str, target: &Member) {
    inject_with_ledger(swarm, fault, &target.lease_id, (0, 0, 0)).await;
}

async fn inject_with_ledger(
    swarm: &SwarmModule,
    fault: &str,
    target: &str,
    expected: (i64, i64, i64),
) {
    assert_eq!(ledger(swarm).await, expected);
    {
        let db = Connection::open(swarm.paths().swarm_db_path()).unwrap();
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS test_sessions AS SELECT * FROM swarm_rescue_sessions_v1;
             CREATE TABLE IF NOT EXISTS test_leases AS SELECT * FROM swarm_standing_leases;
             DELETE FROM swarm_revocation_deltas;
             DELETE FROM swarm_rescue_sessions_v1;
             DELETE FROM swarm_standing_leases;
             INSERT INTO swarm_standing_leases SELECT * FROM test_leases;
             INSERT INTO swarm_rescue_sessions_v1 SELECT * FROM test_sessions;",
        )
        .unwrap();
        if fault.is_empty() {
            db.execute_batch("DROP TABLE test_sessions; DROP TABLE test_leases;")
                .unwrap();
        } else {
            assert_eq!(db.execute(fault, [target]).unwrap(), 1);
        }
    }
    swarm.ensure_opened().await.unwrap();
}

#[tokio::test]
async fn acknowledgment_requires_the_current_unrevoked_reward_session() {
    let (_tmp, swarm, f) = fixture().await;
    let claim = f.claim(0, 3600, 0);
    assert!(settle(&swarm, &f, &claim, true).await.unwrap().posted);
    let posting = || swarm.rescue_posting(f.member.clone(), claim.clone());
    posting().await.unwrap();
    let expected = (2, 0, 38);
    let lease = f.member.lease_id.as_str();
    let member = f.member.member_id.as_str();
    for (fault, target) in [
        ("DELETE FROM swarm_rescue_sessions_v1 WHERE lease_id=?1", lease),
        ("UPDATE swarm_rescue_sessions_v1 SET actor_hash=lower(hex(zeroblob(32))) WHERE lease_id=?1", lease),
        ("UPDATE swarm_rescue_sessions_v1 SET token_hash=lower(hex(zeroblob(32))) WHERE lease_id=?1", lease),
        ("UPDATE swarm_rescue_sessions_v1 SET successor='other',retired_at=datetime('now') WHERE lease_id=?1", lease),
        ("UPDATE swarm_rescue_sessions_v1 SET started=unixepoch()+3600 WHERE lease_id=?1", lease),
        ("INSERT INTO swarm_revocation_deltas VALUES(1,'key',?1,'revoke','fixture','fake','[]',datetime('now'))",
            f.member.profile_id.as_str()),
        ("INSERT INTO swarm_revocation_deltas SELECT 1,'cert',sponsor_cert_id,'revoke','fixture','fake','[]',datetime('now')
          FROM swarm_identity WHERE member_id=?1", member),
        ("INSERT INTO swarm_revocation_deltas SELECT 1,'cert',cluster_supernode_id,'revoke','fixture','fake','[]',datetime('now')
          FROM swarm_identity WHERE member_id=?1", member),
    ] {
        inject_with_ledger(&swarm, fault, target, expected).await;
        assert_eq!(posting().await.unwrap_err(), "reward_authority_held", "{fault}");
    }
    inject_with_ledger(&swarm, "", lease, expected).await;
    posting().await.unwrap();
    assert_eq!(ledger(&swarm).await, expected);
}

#[tokio::test]
async fn same_lease_requires_the_original_reward_login_by_the_opening() {
    let (_tmp, swarm, f) = fixture().await;
    let claim = f.claim(0, 3600, 0);
    let opening = claim.award.opening.observation.at;
    let valid = format!("UPDATE swarm_rescue_sessions_v1 SET started={opening} WHERE lease_id=?1");
    inject(&swarm, &valid, &f.member).await;
    assert!(!settle(&swarm, &f, &claim, false).await.unwrap().posted);
    let late = format!(
        "UPDATE swarm_rescue_sessions_v1 SET started={} WHERE lease_id=?1",
        opening + 1
    );
    for fault in [
        late.as_str(),
        "DELETE FROM swarm_rescue_sessions_v1 WHERE lease_id=?1",
        "UPDATE swarm_rescue_sessions_v1 SET started=0 WHERE lease_id=?1",
        "UPDATE swarm_rescue_sessions_v1 SET actor_hash=lower(hex(zeroblob(32))) WHERE lease_id=?1",
        "UPDATE swarm_rescue_sessions_v1 SET token_hash=lower(hex(zeroblob(32))) WHERE lease_id=?1",
        "UPDATE swarm_standing_leases SET raw_token=lower(hex(zeroblob(32))) WHERE lease_id=?1",
        "UPDATE swarm_rescue_sessions_v1 SET successor='other',retired_at=datetime('now') WHERE lease_id=?1",
    ] {
        inject(&swarm, fault, &f.member).await;
        for post in [false, true] {
            assert_eq!(settle(&swarm, &f, &claim, post).await.unwrap_err(),
                       "reward_authority_held", "{fault}");
        }
    }
    inject(&swarm, "", &f.member).await;
    assert!(!settle(&swarm, &f, &claim, true).await.unwrap().replayed);
    assert_eq!(ledger(&swarm).await, (2, 0, 38));
}

#[tokio::test]
async fn a_fresh_login_cannot_recreate_service_history_but_can_acknowledge_a_posting() {
    let (_tmp, swarm, f) = fixture().await;
    let first = f.claim(0, 1800, 0);
    let second = f.claim(1800, 3600, 19);
    assert!(settle(&swarm, &f, &first, true).await.unwrap().posted);
    assert_eq!(
        settle(&swarm, &f, &second, false).await.unwrap().amount_mbp,
        19
    );
    assert_eq!(ledger(&swarm).await, (2, 0, 19));
    {
        let db = Connection::open(swarm.paths().swarm_db_path()).unwrap();
        assert_eq!(
            db.execute("DELETE FROM swarm_rescue_sessions_v1", [])
                .unwrap(),
            1
        );
    }
    {
        let backend = swarm.ensure_opened().await.unwrap();
        backend
            .swarm_db()
            .record_reward_session(&f.member)
            .await
            .unwrap();
    }
    for claim in [&first, &second] {
        for post in [false, true] {
            assert_eq!(
                settle(&swarm, &f, claim, post).await.unwrap_err(),
                "reward_authority_held"
            );
        }
    }
    let posting = swarm
        .rescue_posting(f.member.clone(), first.clone())
        .await
        .unwrap();
    let journal = crate::journal::Journal::open(swarm.paths().root()).unwrap();
    let ack = posting.acknowledge(&journal.signer).unwrap();
    assert_eq!(ack.id, first.award.id);
    assert_eq!(ack.amount_mbp, 19);
    assert_eq!(ledger(&swarm).await, (2, 0, 19));
}

#[tokio::test]
async fn damaged_or_revoked_lease_links_hold_preview_and_payment() {
    let (_tmp, swarm, mut f) = fixture().await;
    let [a, b, c] = rotate(&swarm, &f).await;
    let valid = award(&f, 0, 1200, 0);
    let at_retirement = award(&f, 0, 1201, 0);
    let after_retirement = award(&f, 0, 1250, 0);
    // Even fresh signatures under a different profile cannot appropriate
    // the service. Neither may a refresh replace the recorded actor.
    f.member.profile_id = monarr_swarm_crypto::SwarmSigningKey::generate()
        .unwrap()
        .public_key_b64();
    let redirected = award(&f, 0, 1200, 0);
    f.member.lease_id = c.lease_id.clone();
    assert!(settle(&swarm, &f, &redirected, true).await.is_err());
    {
        let backend = swarm.ensure_opened().await.unwrap();
        let db = backend.swarm_db();
        assert!(db.record_reward_session(&f.member).await.is_err());
        let mut reissued = c.clone();
        reissued.issuer_key = f.witnesses[0].public_key_b64();
        assert!(db.record_reward_session(&reissued).await.is_err());
        db.record_reward_session(&c).await.unwrap();
    }
    f.member = c.clone();
    let backdated = award(&f, 0, 1200, 0);
    for invalid in [&at_retirement, &after_retirement, &backdated] {
        assert!(settle(&swarm, &f, invalid, true).await.is_err());
    }
    assert!(settle(&swarm, &f, &valid, false).await.is_ok());
    let late = valid.award.opening.observation.at + 1;
    let expiry = at(valid.award.closing.observation.at);
    for fault in [
        format!("UPDATE swarm_rescue_sessions_v1 SET started={late} WHERE lease_id=?1"),
        format!("UPDATE swarm_standing_leases SET expires_at='{expiry}' WHERE lease_id=?1"),
    ] {
        inject(&swarm, &fault, &a).await;
        assert!(settle(&swarm, &f, &valid, true).await.is_err());
    }
    for target in [&a, &b, &c] {
        for fault in [
            "DELETE FROM swarm_rescue_sessions_v1 WHERE lease_id=?1",
            "DELETE FROM swarm_standing_leases WHERE lease_id=?1",
            "UPDATE swarm_rescue_sessions_v1 SET token_hash=lower(hex(zeroblob(32))) WHERE lease_id=?1",
            "UPDATE swarm_standing_leases SET raw_token=lower(hex(zeroblob(32))) WHERE lease_id=?1",
            "UPDATE swarm_rescue_sessions_v1 SET actor_hash=lower(hex(zeroblob(32))) WHERE lease_id=?1",
            "UPDATE swarm_standing_leases SET standing='SEED_ONLY' WHERE lease_id=?1",
            "INSERT INTO swarm_revocation_deltas VALUES(1,'lease',?1,'revoke','fixture','fake','[]',datetime('now'))",
        ] {
            inject(&swarm, fault, target).await;
            for post in [false, true] {
                assert!(settle(&swarm, &f, &valid, post).await.is_err(), "{fault}");
            }
        }
    }
    // A broken intermediate retirement must not be inferred from the
    // existence of a newer, otherwise valid current session.
    for fault in [
        "UPDATE swarm_rescue_sessions_v1 SET successor=NULL,retired_at=NULL WHERE lease_id=?1",
        "UPDATE swarm_rescue_sessions_v1 SET retired_at='2020-01-01T00:00:00+00:00' WHERE lease_id=?1",
        "UPDATE swarm_rescue_sessions_v1 SET successor='aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa' WHERE lease_id=?1",
    ] {
        inject(&swarm, fault, &b).await;
        assert!(settle(&swarm, &f, &valid, true).await.is_err());
    }
    inject(&swarm, "", &a).await;
    assert!(!settle(&swarm, &f, &valid, true).await.unwrap().replayed);
    assert_eq!(ledger(&swarm).await, (2, 0, 12));
}
