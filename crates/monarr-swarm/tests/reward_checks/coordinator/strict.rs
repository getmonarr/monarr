use super::*;
use monarr_swarm::peer_transport::DOMAIN_RESCUE_PROBE;
use monarr_swarm::rewards::{
    allocation::{Assignments, Boundary, Decision},
    assignment::{Assignment, Receipt, RESULT_DOMAIN},
    Check,
};
use monarr_swarm_crypto::{canonical_json_bytes, SigEnvelope};
use sha2::{Digest, Sha256};

mod batch;
mod batch_cli;
mod capped;
mod collection;
mod coverage;
mod funding_cli;
mod member_offer;

fn assignment(f: &Fixture, check: &Check) -> Assignment {
    let obs = &check.observation;
    Assignment {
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
        manifest_sha256: None,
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
}

fn boundary(f: &Fixture, a: Assignment, check: &Check, witness: usize) -> Boundary {
    let job = a.issue(&f.issuer, check.observation.at).unwrap();
    let receipt = SigEnvelope::sign(
        &f.witnesses[witness],
        RESULT_DOMAIN,
        &f.member.swarm_id,
        Receipt {
            job_sha256: hex::encode(Sha256::digest(job.to_bounded_json().unwrap())),
            check_sha256: hex::encode(Sha256::digest(canonical_json_bytes(check).unwrap())),
        },
    )
    .unwrap();
    Boundary { job, receipt }
}

fn evidence(f: &Fixture, from: i64) -> (Trust, Decision, Assignments, Review) {
    let legacy = review(f, from, 3000);
    let a = &legacy.award;
    let inputs = |check| Assignment {
        manifest_sha256: Some("45".repeat(32)),
        ..assignment(f, check)
    };
    let pair = Assignments {
        opening: boundary(f, inputs(&a.opening), &a.opening, 0),
        closing: boundary(f, inputs(&a.closing), &a.closing, 1),
    };
    let first = &pair.opening.job.payload;
    let decision = Decision {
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
    let strict = Trust {
        require_assignments: true,
        require_bound_review: true,
        ..trust(f, 31)
    };
    (strict, decision, pair, legacy)
}

#[tokio::test]
async fn strict_review_binds_exact_pair_before_allocation_and_has_no_legacy_downgrade() {
    let (_temp, _swarm, f) = fixture().await;
    let (strict, decision, pair, legacy) = evidence(&f, 0);
    let (first, last) = (&legacy.award.opening, &legacy.award.closing);
    let prepare = |proof: &Assignments, sk: Option<&SwarmSigningKey>| {
        strict.prepare_review(&f.policy, &decision, proof, first, last, sk)
    };
    let verify = |proof: &Assignments, signed: &Review| {
        strict.verify_review(&f.policy, &decision, proof, first, last, signed)
    };
    assert!(prepare(&pair, None).unwrap().is_none());
    assert!(prepare(&pair, Some(&f.authority)).is_err());
    let signed = prepare(&pair, Some(&f.issuer)).unwrap().unwrap();
    assert_eq!(signed.award.authorized_mbp, 31);
    assert_eq!(
        signed.award.review_bytes().unwrap(),
        legacy.award.review_bytes().unwrap()
    );
    assert_ne!(signed.signature, legacy.signature);
    assert_eq!(
        prepare(&pair, Some(&f.issuer)).unwrap().unwrap().signature,
        signed.signature
    );
    verify(&pair, &signed).unwrap();
    assert!(verify(&pair, &legacy).is_err());
    let mut changed = signed.clone();
    changed.award.subnet_used_mbp = 1;
    assert!(verify(&pair, &changed).is_err());

    // Same decision, checks, IDs and principals. The altered job and its
    // receipt are independently valid, but need their own issuer review.
    let mut alternate = pair.closing.job.payload.clone();
    alternate.endpoint.set_port(1235);
    let other = Assignments {
        opening: boundary(&f, pair.opening.job.payload.clone(), first, 0),
        closing: boundary(&f, alternate, last, 1),
    };
    let second = prepare(&other, Some(&f.issuer)).unwrap().unwrap();
    assert_ne!(signed.signature, second.signature);
    verify(&other, &second).unwrap();
    assert!(verify(&other, &signed).is_err());

    let old = trust(&f, 31);
    let mut old_db = Connection::open_in_memory().unwrap();
    old.initialize(&mut old_db).unwrap();
    let mut db = Connection::open_in_memory().unwrap();
    strict.initialize(&mut db).unwrap();
    let before = (db.total_changes(), old_db.total_changes());
    let previous = Trust {
        require_bound_review: false,
        ..strict.clone()
    };
    let invalid = Trust {
        require_assignments: false,
        ..strict.clone()
    };
    assert!(invalid
        .initialize(&mut Connection::open_in_memory().unwrap())
        .is_err());
    for signer in [None, Some(&f.authority)] {
        // Even a genuinely signed v1 approval for these exact observations
        // cannot enter a v2-only journal, including after a trust-file edit.
        for pins in [&strict, &previous] {
            assert!(pins
                .reserve_with_assignments(&mut db, &f.policy, &legacy, Some(&pair), signer)
                .is_err());
        }
        assert!(old
            .reserve(&mut old_db, &f.policy, &signed, signer)
            .is_err());
        assert!(strict.reserve(&mut db, &f.policy, &signed, signer).is_err());
        assert!(strict
            .reserve_with_assignments(&mut db, &f.policy, &signed, Some(&other), signer)
            .is_err());
    }
    assert_eq!(before, (db.total_changes(), old_db.total_changes()));
    for replay in [false, true] {
        let reservation = strict
            .reserve_with_assignments(&mut db, &f.policy, &signed, Some(&pair), Some(&f.authority))
            .unwrap();
        assert_eq!(reservation.replayed, replay);
        assert_eq!(reservation.amount_mbp, 31);
    }
    let report = strict
        .statement(&mut db, first.observation.at / 86400)
        .unwrap();
    assert_eq!((report.reserved_count, report.reserved_mbp), (1, 31));
}

#[tokio::test]
async fn strict_review_requires_independent_matching_jobs_and_operator_pins() {
    let (_temp, _swarm, f) = fixture().await;
    let (strict, d, pair, legacy) = evidence(&f, 0);
    let (opening, closing) = (&legacy.award.opening, &legacy.award.closing);
    let denied = |trust: &Trust, decision: &Decision, proof: &Assignments| {
        for signer in [None, Some(&f.issuer)] {
            assert!(trust
                .prepare_review(&f.policy, decision, proof, opening, closing, signer)
                .is_err());
        }
    };
    denied(&trust(&f, 31), &d, &pair);
    denied(
        &Trust {
            daily_mbp: 30,
            ..strict.clone()
        },
        &d,
        &pair,
    );
    denied(
        &Trust {
            authority_key: f.witnesses[0].public_key_b64(),
            ..strict.clone()
        },
        &d,
        &pair,
    );
    let mut redirected = d.clone();
    redirected.target.profile_id = SwarmSigningKey::generate().unwrap().public_key_b64();
    denied(&strict, &redirected, &pair);
    let mut changed = d.clone();
    changed.grant.edition_id = "f1".repeat(32);
    denied(&strict, &changed, &pair);
    for bad in [
        Decision {
            opening_job_id: d.closing_job_id.clone(),
            ..d.clone()
        },
        Decision {
            manifest_sha256: "00".repeat(32),
            ..d.clone()
        },
        Decision {
            metainfo_sha256: "01".repeat(32),
            ..d.clone()
        },
        Decision {
            governance_digest: "02".repeat(32),
            ..d.clone()
        },
        Decision {
            revocation_delta_seq: 3,
            ..d.clone()
        },
        Decision {
            continuously_authorized: false,
            ..d.clone()
        },
        Decision {
            service_confirmed: false,
            ..d.clone()
        },
        Decision {
            reviewed_full_edition: false,
            ..d.clone()
        },
        Decision {
            approved_at: closing.observation.at - 1,
            ..d.clone()
        },
        Decision {
            valid_until: f.policy.terms.expires_at + 1,
            ..d.clone()
        },
        Decision {
            prior_service_seconds: 1,
            ..d.clone()
        },
        Decision {
            authorized_mbp: 30,
            ..d.clone()
        },
    ] {
        denied(&strict, &bad, &pair);
    }
    let first = &pair.opening.job.payload;
    let last = &pair.closing.job.payload;
    for altered in [
        Assignment {
            observer_id: first.observer_id.clone(),
            ..last.clone()
        },
        Assignment {
            observer_key: first.observer_key.clone(),
            ..last.clone()
        },
        Assignment {
            observer_lease_id: first.observer_lease_id.clone(),
            ..last.clone()
        },
        Assignment {
            revocation_delta_seq: 3,
            ..last.clone()
        },
        Assignment {
            governance_digest: "ef".repeat(32),
            ..last.clone()
        },
        Assignment {
            manifest_sha256: None,
            ..last.clone()
        },
    ] {
        denied(
            &strict,
            &d,
            &Assignments {
                opening: boundary(&f, first.clone(), opening, 0),
                closing: boundary(&f, altered, closing, 1),
            },
        );
    }
    let mut forged = pair;
    forged.closing.receipt.signature_b64 = forged.opening.receipt.signature_b64.clone();
    denied(&strict, &d, &forged);
}

#[tokio::test]
async fn strict_review_preserves_fractional_service_and_shadow_policy_cannot_sign() {
    let (_temp, _swarm, mut f) = fixture().await;
    for shadow in [false, true] {
        f.policy.terms.posting_allowed = !shadow;
        f.policy.signature = f.issuer.sign_b64(&f.policy.terms.signing_bytes().unwrap());
        f.grant.policy_digest = f.policy.terms.commitment().unwrap();
        // 90 s carry plus 2910 s measured costs 31 mBP. Pricing the latter
        // alone would round down to 30 mBP.
        let (strict, mut d, pair, legacy) = evidence(&f, 90);
        let (first, last) = (&legacy.award.opening, &legacy.award.closing);
        assert_eq!(d.authorized_mbp, 31);
        assert!(strict
            .prepare_review(&f.policy, &d, &pair, first, last, None)
            .unwrap()
            .is_none());
        let signed = strict.prepare_review(&f.policy, &d, &pair, first, last, Some(&f.issuer));
        if shadow {
            assert_eq!(signed.err(), Some("reward_shadow_only"));
        } else {
            assert!(signed.unwrap().is_some());
        }
        d.authorized_mbp += 1;
        assert!(strict
            .prepare_review(&f.policy, &d, &pair, first, last, None)
            .is_err());
    }
}

#[tokio::test]
async fn strict_budget_requires_distinct_observers_and_exact_assigned_replay_after_restart() {
    let (temp, _swarm, f) = fixture().await;
    // The fixture uses the last completed UTC hour. Stop ten minutes early so
    // both one-minute jobs have expired by review, even on the hour boundary.
    let r = review(&f, 0, 3000);
    let first = assignment(&f, &r.award.opening);
    let last = assignment(&f, &r.award.closing);
    assert!(last.expires_at < r.award.approved_at);
    assert_ne!(first.witness_key, last.witness_key);
    let pair = |closing| Assignments {
        opening: boundary(&f, first.clone(), &r.award.opening, 0),
        closing: boundary(&f, closing, &r.award.closing, 1),
    };
    let original = pair(last.clone());
    let sign = Some(&f.authority);
    let legacy = trust(&f, 31);
    let strict = Trust {
        require_assignments: true,
        ..legacy.clone()
    };
    let path = temp.path().join("strict.sqlite");
    let mut db = Connection::open(&path).unwrap();
    strict.initialize(&mut db).unwrap();
    let baseline = db.total_changes();
    for signer in [None, sign] {
        assert!(strict.reserve(&mut db, &f.policy, &r, signer).is_err());
        assert!(legacy.reserve(&mut db, &f.policy, &r, signer).is_err());
        assert!(strict
            .reserve_with_assignments(&mut db, &f.policy, &r, None, signer)
            .is_err());
        assert!(legacy
            .reserve_with_assignments(&mut db, &f.policy, &r, Some(&original), signer)
            .is_err());
    }
    // Each job and each receipt is genuinely signed. Reject a single observer
    // trying to cover both boundaries even if only one identity pin matches.
    for duplicate in [
        Assignment {
            observer_id: first.observer_id.clone(),
            ..last.clone()
        },
        Assignment {
            observer_key: first.observer_key.clone(),
            ..last.clone()
        },
        Assignment {
            observer_lease_id: first.observer_lease_id.clone(),
            ..last.clone()
        },
        Assignment {
            id: first.id.clone(),
            ..last.clone()
        },
        Assignment {
            manifest_sha256: Some("55".repeat(32)),
            ..last.clone()
        },
        Assignment {
            metainfo_sha256: "ef".repeat(32),
            ..last.clone()
        },
        Assignment {
            revocation_delta_seq: 1,
            ..last.clone()
        },
    ] {
        let invalid = pair(duplicate);
        for signer in [None, sign] {
            assert_eq!(
                strict
                    .reserve_with_assignments(&mut db, &f.policy, &r, Some(&invalid), signer)
                    .err(),
                Some("reward_coordinator_held")
            );
        }
    }
    assert_eq!(db.total_changes(), baseline);
    let preview = strict
        .reserve_with_assignments(&mut db, &f.policy, &r, Some(&original), None)
        .unwrap();
    assert_eq!(preview.amount_mbp, 31);
    assert!(preview.claim.is_none() && !preview.replayed);
    let committed = strict
        .reserve_with_assignments(&mut db, &f.policy, &r, Some(&original), sign)
        .unwrap();
    assert!(!committed.replayed);
    assert_eq!(committed.amount_mbp, 31);
    drop(db);

    let mut db = Connection::open(&path).unwrap();
    let alternate = pair(Assignment {
        id: Uuid::new_v4().simple().to_string(),
        ..last
    });
    for signer in [None, sign] {
        assert!(legacy.reserve(&mut db, &f.policy, &r, signer).is_err());
        assert!(strict.reserve(&mut db, &f.policy, &r, signer).is_err());
        // A newly authorized closing job and receipt validate independently,
        // yet cannot replace the original pair under the committed award ID.
        assert_eq!(
            strict
                .reserve_with_assignments(&mut db, &f.policy, &r, Some(&alternate), signer)
                .err(),
            Some("reward_id_conflict")
        );
    }
    let retry = strict
        .reserve_with_assignments(&mut db, &f.policy, &r, Some(&original), sign)
        .unwrap();
    assert!(retry.replayed);
    assert_eq!(
        retry.claim.unwrap().signature,
        committed.claim.unwrap().signature
    );
    assert_eq!(db.total_changes(), 0);
    let day = r.award.opening.observation.at / 86400;
    let statement = strict.statement(&mut db, day).unwrap();
    assert_eq!(statement.reserved_mbp, 31);
    assert_eq!(statement.pending_count, 1);
}

#[tokio::test]
async fn strict_review_zero_mbp_interval_carries_into_next_award_and_replays_exactly() {
    let (temp, _swarm, f) = fixture().await;
    let interval = |start: i64, end: i64, amount: i64| {
        let (strict, mut d, mut pair, template) = evidence(&f, start);
        let opening = &template.award.opening;
        let closing = f.check(1, f.grant.qualified_at + end);
        let mut job = assignment(&f, &closing);
        job.manifest_sha256 = Some(d.manifest_sha256.clone());
        d.closing_job_id = job.id.clone();
        pair.closing = boundary(&f, job, &closing, 1);
        d.authorized_mbp = amount;
        let signed = strict
            .prepare_review(&f.policy, &d, &pair, opening, &closing, Some(&f.issuer))
            .unwrap()
            .unwrap();
        strict
            .verify_review(&f.policy, &d, &pair, opening, &closing, &signed)
            .unwrap();
        (strict, signed, pair)
    };
    // At 38 mBP/hour neither interval earns a whole mBP by itself.
    // Together the 95 seconds cross the first whole-unit threshold.
    let (strict, zero, first) = interval(0, 90, 0);
    let (_, one, next) = interval(90, 95, 1);
    let path = temp.path().join("fractional.sqlite");
    let day = f.grant.qualified_at / 86400;
    let reserve = |db: &mut Connection, review: &Review, pair: &Assignments| {
        strict.reserve_with_assignments(db, &f.policy, review, Some(pair), Some(&f.authority))
    };
    let mut db = Connection::open(&path).unwrap();
    strict.initialize(&mut db).unwrap();
    assert_eq!(
        reserve(&mut db, &one, &next).err(),
        Some("reward_allocation_mismatch")
    );
    let first_result = reserve(&mut db, &zero, &first).unwrap();
    assert_eq!((first_result.amount_mbp, first_result.replayed), (0, false));
    let totals = strict.statement(&mut db, day).unwrap();
    assert_eq!((totals.reserved_count, totals.reserved_mbp), (1, 0));
    drop(db);

    let mut db = Connection::open(&path).unwrap();
    let second_result = reserve(&mut db, &one, &next).unwrap();
    assert_eq!(
        (second_result.amount_mbp, second_result.replayed),
        (1, false)
    );
    let before = db.total_changes();
    for (review, pair, original) in [(&zero, &first, first_result), (&one, &next, second_result)] {
        let retry = reserve(&mut db, review, pair).unwrap();
        assert!(retry.replayed);
        assert_eq!(retry.amount_mbp, original.amount_mbp);
        assert_eq!(
            canonical_json_bytes(&retry.claim.unwrap()).unwrap(),
            canonical_json_bytes(&original.claim.unwrap()).unwrap()
        );
    }
    assert_eq!(db.total_changes(), before);
    let totals = strict.statement(&mut db, day).unwrap();
    assert_eq!((totals.reserved_count, totals.reserved_mbp), (2, 1));
}
