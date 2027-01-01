//! Synthetic identities and deterministic UTC instants. No wallet or payload.
use super::*;
use uuid::Uuid;
const MIDNIGHT: i64 = 24_000 * DAY;
struct Setup {
    signer: SwarmSigningKey,
    authority: SwarmSigningKey,
    policy: Policy,
    trust: Trust,
}

impl Setup {
    fn new() -> Self {
        let signer = SwarmSigningKey::generate().unwrap();
        let authority = SwarmSigningKey::generate().unwrap();
        let trust = Trust {
            swarm_id: "02".repeat(32),
            issuer_key: signer.public_key_b64(),
            authority_key: authority.public_key_b64(),
            daily_mbp: 200_000,
            require_bound_review: true,
            require_assignments: true,
            funded_mbp: Some(500_000),
            batch_only: false,
        };
        let terms = PolicyTerms {
            swarm_id: trust.swarm_id.clone(),
            issuer_key: trust.issuer_key.clone(),
            authority_key: trust.authority_key.clone(),
            witness_keys: (0..2)
                .map(|_| SwarmSigningKey::generate().unwrap().public_key_b64())
                .collect(),
            valid_from: MIDNIGHT - DAY,
            expires_at: MIDNIGHT + 15 * DAY,
            posting_allowed: true,
            require_coverage: false,
            member_daily_mbp: 20_000,
            subnet_daily_mbp: 100_000,
            swarm_daily_mbp: 200_000,
        };
        let policy = Policy {
            signature: signer.sign_b64(&terms.signing_bytes().unwrap()),
            terms,
        };
        Self {
            signer,
            authority,
            policy,
            trust,
        }
    }
    fn quote(&self, offer: i64, late: i64, term: i64, member: &SwarmSigningKey) -> Quote {
        let target = Member {
            swarm_id: self.trust.swarm_id.clone(),
            issuer_key: self.trust.issuer_key.clone(),
            member_id: Uuid::new_v4().to_string(),
            lease_id: Uuid::new_v4().to_string(),
            member_key: member.public_key_b64(),
            profile_id: SwarmSigningKey::generate().unwrap().public_key_b64(),
        };
        let grant = Grant {
            member_id: target.member_id.clone(),
            member_key: target.member_key.clone(),
            swarm_id: target.swarm_id.clone(),
            policy_digest: self.policy.terms.commitment().unwrap(),
            reservation_id: Uuid::new_v4().simple().to_string(),
            edition_id: "03".repeat(32),
            generation: "04".repeat(32),
            info_hash_v1: "05".repeat(20),
            pieces_root: "06".repeat(32),
            subnet_tag: "07".repeat(32),
            pack: None,
            bonus_limit_mbp: None,
            coverage_v1: None,
            size_bytes: 5 * 1024 * 1024,
            piece_bytes: 16384,
            audio_or_ebook: true,
            verified_at_acceptance: 4,
            accepted_at: offer,
            qualified_at: offer,
            term_end: offer + late + term,
        };
        Quote {
            target,
            grant,
            latest_qualification: offer + late,
            batch_plan_sha256: None,
            valid_until: offer + 60,
            rate_mbp_per_hour: 38,
        }
    }
    fn insert(&self, book: &mut Book, q: Quote, key: &SwarmSigningKey) {
        let maximum = q.validate(&self.trust, &self.policy).unwrap();
        let at = q.grant.accepted_at;
        let acceptance = q.issue(&self.signer).unwrap().accept(key).unwrap();
        let commitment =
            Commitment::new(&self.trust, &acceptance, at, maximum, Some(&self.authority)).unwrap();
        let contract = Contract {
            policy: self.policy.clone(),
            acceptance,
            commitment,
        };
        contract.verify(&self.trust, at).unwrap();
        book.insert(contract, None, None).unwrap();
    }
}

#[test]
fn midnight_holds_the_fraction_on_tomorrows_budget() {
    let ctx = Setup::new();
    let key = SwarmSigningKey::generate().unwrap();
    let mut book = Book::default();
    let q = ctx.quote(MIDNIGHT - 90, 0, 95, &key);
    ctx.insert(&mut book, q, &key);
    let mut daily = Capacity::default();
    let mut totals = FundingStatement::default();
    let e = book.contracts.values().next().unwrap();
    daily
        .add(e, &ctx.trust, MIDNIGHT - 90, &mut totals)
        .unwrap();
    assert_eq!(totals.committed_mbp, 1);
    assert_eq!(daily.days.len(), 6);
    assert!(daily
        .days
        .iter()
        .all(|((day, _, _), (n, _))| *n == i64::from(*day == MIDNIGHT / DAY)));
}

#[test]
fn ten_possible_dates_do_not_create_ten_days_of_pay() {
    let ctx = Setup::new();
    let key = SwarmSigningKey::generate().unwrap();
    let mut book = Book::default();
    let t = MIDNIGHT - 90;
    let q = ctx.quote(t, 3 * DAY, WEEK, &key);
    ctx.insert(&mut book, q.clone(), &key);
    let mut daily = Capacity::default();
    let mut totals = FundingStatement::default();
    let e = book.contracts.values().next().unwrap();
    daily.add(e, &ctx.trust, t, &mut totals).unwrap();
    assert_eq!(totals.committed_mbp, 6384);
    // No whole milli-point is available for the first 90 seconds. Ten
    // later UTC dates need space, including the last day of a late start.
    assert_eq!(daily.days.len(), 33);
    let mut actual = q.grant.clone();
    actual.qualified_at += 2 * DAY;
    actual.term_end = actual.qualified_at + WEEK;
    let e = book.contracts.values_mut().next().unwrap();
    e.actual = Some(actual.clone());
    e.recovery = Some(Closure {
        at: actual.qualified_at + 60,
        signature: String::new(),
    });
    assert_eq!(e.end(), actual.qualified_at + DAY);
    assert_eq!(
        book.statement(&ctx.trust, actual.qualified_at + 60)
            .unwrap()
            .committed_mbp,
        912
    );
    let e = book.contracts.values_mut().next().unwrap();
    let cutoff = actual.qualified_at + HOUR;
    e.stop = Some(Closure {
        at: cutoff,
        signature: String::new(),
    });
    let boundary = actual.qualified_at + 90;
    e.issued.push((actual.qualified_at, boundary, 0));
    e.issued.push((boundary, actual.qualified_at + 1800, 19));
    let pending = book
        .statement(&ctx.trust, cutoff + REVIEW_WINDOW - 1)
        .unwrap();
    assert_eq!(
        (
            pending.committed_mbp,
            pending.issued_mbp,
            pending.remaining_mbp
        ),
        (38, 19, 19)
    );
    let expired = book.statement(&ctx.trust, cutoff + REVIEW_WINDOW).unwrap();
    assert_eq!(
        (
            expired.committed_mbp,
            expired.issued_mbp,
            expired.remaining_mbp
        ),
        (19, 19, 0)
    );
}

#[test]
fn one_budget_covers_every_holder_and_every_alias() {
    let mut ctx = Setup::new();
    let mut book = Book::default();
    for i in 0..6 {
        let key = SwarmSigningKey::generate().unwrap();
        let mut q = ctx.quote(MIDNIGHT, 3 * DAY, WEEK, &key);
        q.grant.verified_at_acceptance = 1;
        q.rate_mbp_per_hour = 150;
        q.grant.info_hash_v1 = format!("{i:040x}");
        q.grant.generation = format!("{i:064x}");
        ctx.insert(&mut book, q, &key);
        let report = book.statement(&ctx.trust, MIDNIGHT);
        if i < 5 {
            assert_eq!(report.unwrap().committed_mbp, 25200 * (i + 1));
        } else {
            assert_eq!(report.unwrap_err(), INSUFFICIENT);
        }
    }
    book.contracts.pop_first();
    ctx.trust.daily_mbp = 17_999;
    assert_eq!(
        book.statement(&ctx.trust, MIDNIGHT).unwrap_err(),
        INSUFFICIENT
    );
    ctx.trust.daily_mbp = 18_000;
    assert_eq!(
        book.statement(&ctx.trust, MIDNIGHT).unwrap().committed_mbp,
        126_000
    );
}

#[test]
fn equivalent_files_cannot_reopen_under_another_budget_or_member_alias() {
    let ctx = Setup::new();
    let key = SwarmSigningKey::generate().unwrap();
    let q = ctx.quote(MIDNIGHT, 0, DAY, &key);
    for rename in [true, false] {
        let mut book = Book::default();
        ctx.insert(&mut book, q.clone(), &key);
        let mut alias = q.clone();
        alias.grant.reservation_id = Uuid::new_v4().simple().to_string();
        alias.grant.info_hash_v1 = "ac".repeat(20);
        alias.grant.generation = "be".repeat(32);
        if rename {
            alias.grant.edition_id = "cd".repeat(32);
        }
        ctx.insert(&mut book, alias, &key);
        assert!(book.statement(&ctx.trust, MIDNIGHT).is_err());
    }
}

#[test]
fn competing_offers_are_serialized_and_partial_restore_fails_closed() {
    let mut ctx = Setup::new();
    let now = Utc::now().timestamp();
    ctx.trust.funded_mbp = Some(912);
    ctx.policy.terms.valid_from = now - 60;
    ctx.policy.terms.expires_at = now + 4 * DAY;
    ctx.policy.signature = ctx
        .signer
        .sign_b64(&ctx.policy.terms.signing_bytes().unwrap());
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("holds.sqlite");
    ctx.trust
        .initialize(&mut Connection::open(&path).unwrap())
        .unwrap();
    let barrier = std::sync::Barrier::new(2);
    let results = std::thread::scope(|scope| {
        let race = || {
            let member = SwarmSigningKey::generate().unwrap();
            let a = ctx
                .quote(now, 0, DAY, &member)
                .issue(&ctx.signer)
                .unwrap()
                .accept(&member)
                .unwrap();
            let mut db = Connection::open(&path).unwrap();
            db.busy_timeout(std::time::Duration::from_secs(5)).unwrap();
            assert!(
                !ctx.trust
                    .fund(&mut db, &ctx.policy, &a, None)
                    .unwrap()
                    .replayed
            );
            barrier.wait();
            ctx.trust
                .fund(&mut db, &ctx.policy, &a, Some(&ctx.authority))
                .map(|r| r.maximum_mbp)
        };
        let a = scope.spawn(race);
        let b = scope.spawn(race);
        [a.join().unwrap(), b.join().unwrap()]
    });
    assert!(results.contains(&Ok(912)) && results.contains(&Err(INSUFFICIENT)));
    let mut db = Connection::open(&path).unwrap();
    let report = ctx.trust.funding_statement(&mut db).unwrap();
    assert_eq!(
        (report.offers, report.issued_mbp, report.available_mbp),
        (1, 0, 0)
    );
    db.execute("DELETE FROM rescue_funding_v1", []).unwrap();
    assert!(ctx.trust.funding_statement(&mut db).is_err());
    assert!(ctx.trust.statement(&mut db, now / DAY).is_err());
    let member = SwarmSigningKey::generate().unwrap();
    let a = ctx
        .quote(now, 0, DAY, &member)
        .issue(&ctx.signer)
        .unwrap()
        .accept(&member)
        .unwrap();
    assert!(ctx
        .trust
        .fund(&mut db, &ctx.policy, &a, Some(&ctx.authority))
        .is_err());
}

#[test]
fn later_dates_keep_the_lowest_accepted_prefix_member_and_network_limits() {
    let key = SwarmSigningKey::generate().unwrap();
    for shared in ["member", "subnet", "swarm"] {
        let mut ctx = Setup::new();
        let mut book = Book::default();
        let mut first = ctx.quote(MIDNIGHT - 90, 0, DAY + 90, &key);
        let mut second = first.clone();
        match shared {
            "member" => ctx.policy.terms.member_daily_mbp = 1823,
            "subnet" => ctx.policy.terms.subnet_daily_mbp = 1823,
            _ => ctx.policy.terms.swarm_daily_mbp = 1823,
        }
        ctx.policy.signature = ctx
            .signer
            .sign_b64(&ctx.policy.terms.signing_bytes().unwrap());
        first.grant.policy_digest = ctx.policy.terms.commitment().unwrap();
        ctx.insert(&mut book, first, &key);
        ctx.policy.terms.member_daily_mbp = 20000;
        ctx.policy.terms.subnet_daily_mbp = 100000;
        ctx.policy.terms.swarm_daily_mbp = 200000;
        ctx.policy.signature = ctx
            .signer
            .sign_b64(&ctx.policy.terms.signing_bytes().unwrap());
        second.grant.policy_digest = ctx.policy.terms.commitment().unwrap();
        second.grant.reservation_id = Uuid::new_v4().simple().to_string();
        second.grant.edition_id = "12".repeat(32);
        second.grant.pieces_root = "34".repeat(32);
        second.grant.info_hash_v1 = "56".repeat(20);
        second.grant.generation = "78".repeat(32);
        if shared != "member" {
            second.target.member_id = Uuid::new_v4().to_string();
            second.grant.member_id = second.target.member_id.clone();
        }
        if shared == "swarm" {
            second.grant.subnet_tag = "94".repeat(32);
        }
        ctx.insert(&mut book, second, &key);
        assert_eq!(
            book.statement(&ctx.trust, MIDNIGHT - 90).unwrap_err(),
            INSUFFICIENT
        );
    }
}

#[test]
fn staggered_sibling_qualifications_always_have_one_hard_end() {
    let ctx = Setup::new();
    let member = SwarmSigningKey::generate().unwrap();
    let mut q = ctx.quote(MIDNIGHT, 3 * DAY, WEEK, &member);
    let g = &mut q.grant;
    let file = CoverageFile {
        edition_id: g.edition_id.clone(),
        pieces_root: g.pieces_root.clone(),
        size_bytes: g.size_bytes,
    };
    let next = CoverageFile {
        edition_id: "cb".repeat(32),
        pieces_root: "ab".repeat(32),
        size_bytes: g.size_bytes,
    };
    g.coverage_v1 = Some(EditionCoverage {
        budget_id: "fe".repeat(32),
        files: vec![file, next.clone()],
    });
    q.rate_mbp_per_hour = g.supplement_mbp_per_hour().unwrap();
    assert!(q.clone().issue(&ctx.signer).is_err());
    q.grant.term_end = MIDNIGHT + WEEK;
    let mut other = q.clone();
    other.grant.reservation_id = Uuid::new_v4().simple().to_string();
    other.grant.generation = "ca".repeat(32);
    other.grant.info_hash_v1 = "bc".repeat(20);
    other.grant.edition_id = next.edition_id;
    other.grant.pieces_root = next.pieces_root;
    other.rate_mbp_per_hour = other.grant.supplement_mbp_per_hour().unwrap();
    let mut book = Book::default();
    ctx.insert(&mut book, q.clone(), &member);
    ctx.insert(&mut book, other.clone(), &member);
    let committed = book.statement(&ctx.trust, MIDNIGHT).unwrap().committed_mbp;
    assert_eq!(committed, 6384);
    other.grant.qualified_at += 2 * DAY;
    assert!(coverage::compatible(&q.grant, &other.grant));
    let e = book.contracts.get_mut(&other.grant.reservation_id).unwrap();
    e.actual = Some(other.grant);
    assert_eq!(
        book.statement(&ctx.trust, MIDNIGHT + 2 * DAY)
            .unwrap()
            .committed_mbp,
        6384 - 2 * 24 * 19
    );
}

#[test]
fn midnight_zero_claim_keeps_its_signed_cap() {
    let mut ctx = Setup::new();
    ctx.trust.daily_mbp = 3;
    let key = SwarmSigningKey::generate().unwrap();
    let q = ctx.quote(MIDNIGHT - 90, 0, 95, &key);
    let mut book = Book::default();
    ctx.insert(&mut book, q, &key);
    let e = book.contracts.values().next().unwrap();
    let mut c = Capacity::default();
    c.days
        .insert((MIDNIGHT / DAY - 1, 2, &e.grant().swarm_id), (4, 100));
    assert_eq!(
        c.add(
            e,
            &ctx.trust,
            MIDNIGHT - 90,
            &mut FundingStatement::default()
        ),
        Err(INSUFFICIENT)
    );
}

#[test]
fn paid_cap_releases_tomorrow_but_keeps_historical_charge() {
    let mut ctx = Setup::new();
    ctx.trust.batch_only = true;
    let key = SwarmSigningKey::generate().unwrap();
    let mut book = Book::default();
    let mut q = ctx.quote(MIDNIGHT, 0, WEEK, &key);
    q.grant.bonus_limit_mbp = Some(1);
    q.batch_plan_sha256 = Some("ac".repeat(32));
    ctx.insert(&mut book, q, &key);
    let entry = book.contracts.values_mut().next().unwrap();
    entry.issued.push((MIDNIGHT, MIDNIGHT + 95, 1));
    let (limits, totals) = book.capacity(&ctx.trust, MIDNIGHT + 95).unwrap();
    assert_eq!(
        (
            totals.committed_mbp,
            totals.issued_mbp,
            totals.remaining_mbp
        ),
        (1, 1, 0)
    );
    assert_eq!(limits.days.len(), 21);
    for ((day, _, _), (value, _)) in limits.days {
        assert_eq!(value, i64::from(day == MIDNIGHT / DAY));
    }
    let expired = book
        .statement(&ctx.trust, MIDNIGHT + WEEK + REVIEW_WINDOW)
        .unwrap();
    assert_eq!(expired.committed_mbp, 1);
}
