//! Two independent signers and an exclusive local journal. Use future
//! service dates so a midnight boundary cannot change the expected split.
use super::*;
use chrono::Utc;
use monarr_swarm::rewards::allocation::funding::{
    batch::{Plan, Request},
    Acceptance, Quote,
};

const DAY: i64 = 86_400;

fn setup(f: &mut Fixture, daily: i64, fund: i64) -> (Trust, Vec<SwarmSigningKey>) {
    let now = Utc::now().timestamp();
    f.policy.terms.valid_from = now - 60;
    f.policy.terms.expires_at = now + 12 * DAY;
    f.policy.signature = f.issuer.sign_b64(&f.policy.terms.signing_bytes().unwrap());
    f.grant.policy_digest = f.policy.terms.commitment().unwrap();
    f.grant.accepted_at = now;
    f.grant.qualified_at = (now / DAY + 1) * DAY;
    let t = Trust {
        require_bound_review: true,
        require_assignments: true,
        batch_only: true,
        funded_mbp: Some(fund),
        ..trust(f, daily)
    };
    (
        t,
        (0..3)
            .map(|_| SwarmSigningKey::generate().unwrap())
            .collect(),
    )
}

fn request(f: &Fixture, keys: &[SwarmSigningKey], day: i64) -> Request {
    let mut offers = Vec::new();
    for (i, sk) in keys.iter().enumerate() {
        let mut g = f.grant.clone();
        g.member_id = Uuid::from_u128(100 + i as u128).to_string();
        g.member_key = sk.public_key_b64();
        g.qualified_at += day * DAY;
        g.term_end = g.qualified_at + 3600;
        g.reservation_id = Uuid::new_v4().simple().to_string();
        let q = Quote {
            target: Member {
                member_id: g.member_id.clone(),
                member_key: g.member_key.clone(),
                lease_id: Uuid::new_v4().to_string(),
                profile_id: SwarmSigningKey::generate().unwrap().public_key_b64(),
                ..f.member.clone()
            },
            latest_qualification: g.qualified_at,
            valid_until: g.accepted_at + 600,
            grant: g,
            rate_mbp_per_hour: 38,
            batch_plan_sha256: None,
        };
        offers.push(q.issue(&f.issuer).unwrap());
    }
    Request {
        id: Uuid::new_v4().simple().to_string(),
        offers,
        policy: f.policy.clone(),
    }
}
fn accept(f: &Fixture, keys: &[SwarmSigningKey], plan: &Plan) -> Vec<Acceptance> {
    plan.quotes
        .iter()
        .map(|q| {
            let sk = keys
                .iter()
                .find(|s| s.public_key_b64() == q.target.member_key)
                .unwrap();
            q.clone().issue(&f.issuer).unwrap().accept(sk).unwrap()
        })
        .collect()
}
fn caps(p: &Plan) -> Vec<i64> {
    p.quotes
        .iter()
        .map(|q| q.grant.bonus_limit_mbp.unwrap_or(38))
        .collect()
}

#[tokio::test]
async fn batch_rotates_across_restart_independent_of_request_or_consent_order() {
    let (tmp, swarm, mut f) = fixture().await;
    let (t, keys) = setup(&mut f, 5, 10);
    let file = tmp.path().join("authority.sqlite");
    let mut db = Connection::open(&file).unwrap();
    t.initialize(&mut db).unwrap();
    let mut first = request(&f, &keys[..2], 0);
    let day_two = request(&f, &keys[..2], 1);
    let stale = t.plan_batch(&mut db, &day_two).unwrap();
    let p = t.plan_batch(&mut db, &first).unwrap();
    assert_eq!((p.requested_mbp, p.allocated_mbp, p.round), (76, 5, 1));
    assert_eq!(caps(&p), [3, 2]);
    let mut approvals = accept(&f, &keys, &p);
    first.offers.reverse();
    approvals.reverse();
    let verify = t.plan_batch(&mut db, &first).unwrap();
    assert_eq!(p.plan_sha256, verify.plan_sha256);
    let original = t
        .fund_batch(&mut db, &first, &approvals, Some(&f.authority))
        .unwrap();
    assert!(!original.replayed);
    drop(db);
    let mut db = Connection::open(&file).unwrap();
    let outdated = accept(&f, &keys, &stale);
    assert!(t
        .fund_batch(&mut db, &day_two, &outdated, Some(&f.authority))
        .is_err());
    let second = t.plan_batch(&mut db, &day_two).unwrap();
    assert_eq!(second.round, 2);
    assert_eq!(caps(&second), [2, 3]);
    let fresh = accept(&f, &keys, &second);
    t.fund_batch(&mut db, &day_two, &fresh, Some(&f.authority))
        .unwrap();
    approvals.reverse();
    let replay = t
        .fund_batch(&mut db, &first, &approvals, Some(&f.authority))
        .unwrap();
    assert!(replay.replayed);
    assert_eq!(
        canonical_json_bytes(&original.commitments).unwrap(),
        canonical_json_bytes(&replay.commitments).unwrap()
    );
    let report = t.funding_statement(&mut db).unwrap();
    assert_eq!(
        (report.committed_mbp, report.issued_mbp, report.offers),
        (10, 0, 4)
    );
    let next = request(&f, &keys, 2);
    let exhausted = t.plan_batch(&mut db, &next).unwrap();
    assert_eq!((exhausted.allocated_mbp, exhausted.omitted.len()), (0, 3));
    assert!(t
        .fund_batch(&mut db, &next, &[], Some(&f.authority))
        .is_err());
    assert_eq!(ledger(&swarm).await, (0, 0, 0));
}

#[tokio::test]
async fn batch_conflicting_aliases_invalid_consent_and_mid_write_error_cannot_spend() {
    let (_tmp, _swarm, mut f) = fixture().await;
    let (t, keys) = setup(&mut f, 50, 5);
    let mut db = Connection::open_in_memory().unwrap();
    t.initialize(&mut db).unwrap();
    let req = request(&f, &keys[..2], 0);
    let first = req.offers[0].clone();
    let single = first.clone().accept(&keys[0]).unwrap();
    assert!(t
        .fund(&mut db, &f.policy, &single, Some(&f.authority))
        .is_err());
    let mut duplicate = req.clone();
    duplicate.offers.push(first.clone());
    assert!(t.plan_batch(&mut db, &duplicate).is_err());
    let mut alias = first.quote;
    alias.grant.reservation_id = Uuid::new_v4().simple().to_string();
    duplicate.offers[2] = alias.clone().issue(&f.issuer).unwrap();
    assert_eq!(
        t.plan_batch(&mut db, &duplicate).err(),
        Some("reward_overlap")
    );
    alias.grant.edition_id = "ac".repeat(32);
    duplicate.offers[2] = alias.issue(&f.issuer).unwrap();
    assert!(t.plan_batch(&mut db, &duplicate).is_err());
    let p = t.plan_batch(&mut db, &req).unwrap();
    let signed = accept(&f, &keys, &p);
    let mut changed = signed.clone();
    changed[1].offer.quote.grant.bonus_limit_mbp = Some(1);
    changed[1] = changed[1]
        .offer
        .quote
        .clone()
        .issue(&f.issuer)
        .unwrap()
        .accept(&keys[1])
        .unwrap();
    for invalid in [
        &changed[..],
        &signed[..1],
        &[signed[0].clone(), signed[0].clone()][..],
    ] {
        assert!(t
            .fund_batch(&mut db, &req, invalid, Some(&f.authority))
            .is_err());
        assert_eq!(t.funding_statement(&mut db).unwrap().offers, 0);
    }
    db.execute_batch("CREATE TRIGGER interrupt BEFORE INSERT ON rescue_batches_v1 BEGIN SELECT RAISE(ABORT,'forced'); END;").unwrap();
    assert!(t
        .fund_batch(&mut db, &req, &signed, Some(&f.authority))
        .is_err());
    assert_eq!(t.funding_statement(&mut db).unwrap().offers, 0);
    db.execute_batch("DROP TRIGGER interrupt").unwrap();
    let committed = t
        .fund_batch(&mut db, &req, &signed, Some(&f.authority))
        .unwrap();
    assert_eq!(committed.plan.round, 1);
    let mut identity = request(&f, &keys[..1], 0);
    let mut other = identity.offers[0].quote.clone();
    other.grant.member_id = Uuid::new_v4().to_string();
    other.target.member_id = other.grant.member_id.clone();
    identity.offers[0] = other.issue(&f.issuer).unwrap();
    assert!(t.plan_batch(&mut db, &identity).is_err());
    let mut substitute = req.clone();
    substitute.offers.pop();
    assert!(t.plan_batch(&mut db, &substitute).is_err());
    db.execute_batch("CREATE TEMP TABLE original AS SELECT * FROM rescue_batches_v1")
        .unwrap();
    for sql in [
        "UPDATE rescue_batches_v1 SET requested=requested+1",
        "UPDATE rescue_batches_v1 SET id=lower(hex(randomblob(16)))",
        "UPDATE rescue_batches_v1 SET round=3",
        "DELETE FROM rescue_batches_v1",
    ] {
        db.execute_batch(sql).unwrap();
        assert!(t.funding_statement(&mut db).is_err());
        assert!(t
            .fund_batch(&mut db, &req, &signed, Some(&f.authority))
            .is_err());
        db.execute_batch(
            "DELETE FROM rescue_batches_v1; INSERT INTO rescue_batches_v1 SELECT * FROM original",
        )
        .unwrap();
    }
    assert_eq!(t.funding_statement(&mut db).unwrap().committed_mbp, 5);
}

#[tokio::test]
async fn batch_one_unit_omits_unfunded_and_weighted_binding_keeps_prior_promises() {
    let (_tmp, _swarm, mut f) = fixture().await;
    let (t, keys) = setup(&mut f, 5, 6);
    let mut db = Connection::open_in_memory().unwrap();
    t.initialize(&mut db).unwrap();
    let mut r = request(&f, &keys[..2], 0);
    let mut long = r.offers[1].quote.clone();
    long.grant.term_end += 3600;
    r.offers[1] = long.issue(&f.issuer).unwrap();
    let p = t.plan_batch(&mut db, &r).unwrap();
    assert_eq!(caps(&p), [2, 3]);
    let approvals = accept(&f, &keys, &p);
    t.fund_batch(&mut db, &r, &approvals, Some(&f.authority))
        .unwrap();
    let next = request(&f, &keys, 1);
    let one = t.plan_batch(&mut db, &next).unwrap();
    assert_eq!(one.omitted.len(), 2);
    assert_eq!(caps(&one), [1]);
    assert_eq!(one.quotes[0].target.member_key, keys[0].public_key_b64());
    t.fund_batch(&mut db, &next, &accept(&f, &keys, &one), Some(&f.authority))
        .unwrap();
    assert_eq!(caps(&t.plan_batch(&mut db, &r).unwrap()), [2, 3]);
    assert_eq!(t.funding_statement(&mut db).unwrap().available_mbp, 0);
}

#[tokio::test]
async fn batch_other_members_cannot_advance_a_tied_pairs_turn() {
    let (_tmp, _swarm, mut f) = fixture().await;
    let (t, keys) = setup(&mut f, 1, 3);
    let mut db = Connection::open_in_memory().unwrap();
    t.initialize(&mut db).unwrap();
    for (day, subset, expected) in [(0, &keys[..2], 0), (1, &keys[2..], 2), (2, &keys[..2], 1)] {
        let req = request(&f, subset, day);
        let p = t.plan_batch(&mut db, &req).unwrap();
        assert_eq!(p.quotes.len(), 1);
        assert_eq!(
            p.quotes[0].target.member_key,
            keys[expected].public_key_b64()
        );
        t.fund_batch(&mut db, &req, &accept(&f, &keys, &p), Some(&f.authority))
            .unwrap();
    }
}
