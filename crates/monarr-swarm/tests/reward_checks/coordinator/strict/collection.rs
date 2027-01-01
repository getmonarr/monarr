use super::*;
use chrono::Utc;

fn pins(f: &Fixture) -> Trust {
    Trust {
        require_assignments: true,
        require_bound_review: true,
        // A valid collection cannot depend on the size of the remaining budget.
        ..trust(f, 1)
    }
}

fn job(f: &Fixture, check: &Check) -> Assignment {
    Assignment {
        manifest_sha256: Some("45".repeat(32)),
        ..assignment(f, check)
    }
}

fn pair(f: &Fixture, first: &Check, last: &Check) -> Assignments {
    Assignments {
        opening: boundary(f, job(f, first), first, 0),
        closing: boundary(f, job(f, last), last, 1),
    }
}

#[tokio::test]
async fn retrieval_requires_two_distinct_jobs_under_the_same_approval_before_dial() {
    let (_temp, _swarm, f) = fixture().await;
    let strict = pins(&f);
    let id = &f.grant.reservation_id;
    let start = f.grant.qualified_at;
    let first = f.check(0, start);
    let last = f.check(1, start + 3000);
    let proof = pair(&f, &first, &last);
    let a = &proof.opening.job;
    let b = &proof.closing.job;
    strict.verify_archive(&f.policy, id, a, b).unwrap();
    assert!(strict.verify_archive(&f.policy, id, b, a).is_err());
    assert!(strict.verify_archive(&f.policy, id, a, a).is_err());
    assert!(strict
        .verify_archive(&f.policy, &"f".repeat(32), a, b)
        .is_err());
    let mut stale = f.policy.clone();
    stale.terms.expires_at = start + 3100;
    stale.signature = f.issuer.sign_b64(&stale.terms.signing_bytes().unwrap());
    assert!(strict.verify_archive(&stale, id, a, b).is_err());
    let mut altered = b.clone();
    altered.payload.endpoint = "127.0.0.1:99".parse().unwrap();
    assert!(strict.verify_archive(&f.policy, id, a, &altered).is_err());
    let mut different = job(&f, &last);
    different.manifest_sha256 = Some("fe".repeat(32));
    let end = boundary(&f, different, &last, 1);
    assert!(strict.verify_archive(&f.policy, id, a, &end.job).is_err());
}

#[tokio::test]
async fn archived_replies_require_a_current_policy_and_exact_strict_pins() {
    let (_temp, _swarm, mut f) = fixture().await;
    let strict = pins(&f);
    let start = f.grant.qualified_at;
    let first = f.check(0, start);
    let last = f.check(1, start + 3000);
    let proof = pair(&f, &first, &last);
    assert!(proof.closing.job.payload.expires_at < Utc::now().timestamp());
    let verify =
        |trust: &Trust, id: &str| trust.verify_collection(&f.policy, id, &proof, &first, &last);
    let id = &f.grant.reservation_id;
    verify(&strict, id).unwrap();
    assert!(verify(&strict, &Uuid::new_v4().simple().to_string()).is_err());
    for wrong in [
        Trust {
            require_bound_review: false,
            ..strict.clone()
        },
        Trust {
            require_assignments: false,
            ..strict.clone()
        },
        Trust {
            swarm_id: "ff".repeat(32),
            ..strict.clone()
        },
        Trust {
            issuer_key: f.witnesses[0].public_key_b64(),
            ..strict.clone()
        },
        Trust {
            authority_key: f.witnesses[1].public_key_b64(),
            ..strict.clone()
        },
    ] {
        assert!(verify(&wrong, id).is_err());
    }
    let mut other = f.policy.clone();
    other.terms.member_daily_mbp -= 1;
    other.signature = f.issuer.sign_b64(&other.terms.signing_bytes().unwrap());
    assert!(strict
        .verify_collection(&other, id, &proof, &first, &last)
        .is_err());

    // Both jobs still have valid signatures, windows and receipts at the
    // observation times, but their independently pinned policy has expired.
    f.policy.terms.expires_at = start + 3200;
    f.policy.signature = f.issuer.sign_b64(&f.policy.terms.signing_bytes().unwrap());
    f.grant.policy_digest = f.policy.terms.commitment().unwrap();
    f.grant.term_end = f.policy.terms.expires_at;
    let first = f.check(0, start);
    let last = f.check(1, start + 3000);
    let expired = pair(&f, &first, &last);
    assert!(strict
        .verify_collection(&f.policy, id, &expired, &first, &last)
        .is_err());
}

#[tokio::test]
async fn matching_signatures_cannot_join_unrelated_jobs_or_checks() {
    let (_temp, _swarm, mut f) = fixture().await;
    let strict = pins(&f);
    let first = f.check(0, f.grant.qualified_at);
    let last = f.check(1, f.grant.qualified_at + 3000);
    let id = f.grant.reservation_id.clone();
    let start = job(&f, &first);
    let end = job(&f, &last);
    let verify = |p: &Assignments| strict.verify_collection(&f.policy, &id, p, &first, &last);
    // Re-sign each edited job and its receipt to isolate pair-level checks.
    for changed in [
        Assignment {
            id: start.id.clone(),
            ..end.clone()
        },
        Assignment {
            observer_id: start.observer_id.clone(),
            ..end.clone()
        },
        Assignment {
            observer_lease_id: start.observer_lease_id.clone(),
            ..end.clone()
        },
        Assignment {
            observer_key: start.observer_key.clone(),
            ..end.clone()
        },
        Assignment {
            governance_digest: "ff".repeat(32),
            ..end.clone()
        },
        Assignment {
            revocation_delta_seq: start.revocation_delta_seq + 1,
            ..end.clone()
        },
        Assignment {
            manifest_sha256: Some("78".repeat(32)),
            ..end.clone()
        },
        Assignment {
            metainfo_sha256: "78".repeat(32),
            ..end.clone()
        },
    ] {
        let proof = Assignments {
            opening: boundary(&f, start.clone(), &first, 0),
            closing: boundary(&f, changed, &last, 1),
        };
        assert!(verify(&proof).is_err());
    }
    let legacy = Assignments {
        opening: boundary(&f, assignment(&f, &first), &first, 0),
        closing: boundary(&f, assignment(&f, &last), &last, 1),
    };
    assert!(verify(&legacy).is_err());
    let mut bad = pair(&f, &first, &last);
    bad.closing.receipt = pair(&f, &first, &last).closing.receipt;
    assert!(verify(&bad).is_err());
    // Authenticating another encoding of the same fields does not authorize
    // delivery of the canonical Check stored with this collection.
    let mut bad = pair(&f, &first, &last);
    bad.closing.receipt = SigEnvelope::sign(
        &f.witnesses[1],
        RESULT_DOMAIN,
        &f.member.swarm_id,
        Receipt {
            job_sha256: bad.closing.receipt.payload.job_sha256.clone(),
            check_sha256: hex::encode(Sha256::digest(serde_json::to_vec_pretty(&last).unwrap())),
        },
    )
    .unwrap();
    assert!(verify(&bad).is_err());
    let mut bad = pair(&f, &first, &last);
    bad.opening.job.payload.endpoint.set_port(4321);
    assert!(verify(&bad).is_err());

    // Even a freshly signed observation and matching receipt cannot silently
    // change the reservation terms or recipient between the two jobs.
    let mut proof = pair(&f, &first, &last);
    let original = f.grant.edition_id.clone();
    for redirect in [false, true] {
        if redirect {
            f.grant.edition_id.clone_from(&original);
            f.member.profile_id = SwarmSigningKey::generate().unwrap().public_key_b64();
        } else {
            f.grant.edition_id = "cc".repeat(32);
        }
        let changed = f.check(1, last.observation.at);
        proof.closing = boundary(&f, job(&f, &changed), &changed, 1);
        assert!(strict
            .verify_collection(&f.policy, &id, &proof, &first, &changed)
            .is_err());
    }
}

#[tokio::test]
async fn proofs_require_distinct_challenges_and_a_reviewable_utc_interval() {
    let (_temp, _swarm, mut f) = fixture().await;
    let now = Utc::now().timestamp();
    let midnight = now.div_euclid(86400) * 86400;
    let start = midnight - 3 * 86400;
    f.policy.terms.valid_from = start;
    f.policy.signature = f.issuer.sign_b64(&f.policy.terms.signing_bytes().unwrap());
    f.grant.policy_digest = f.policy.terms.commitment().unwrap();
    f.grant.accepted_at = start;
    f.grant.qualified_at = start;
    f.grant.term_end = f.policy.terms.expires_at;
    let strict = pins(&f);
    let verify = |first: &Check, last: &Check| {
        strict.verify_collection(
            &f.policy,
            &f.grant.reservation_id,
            &pair(&f, first, last),
            first,
            last,
        )
    };
    let first = f.check(0, midnight - 3600);
    verify(&first, &f.check(1, midnight)).unwrap();
    for (a, b) in [
        (start, start + 1),
        (midnight - 3601, midnight),
        (midnight - 1, midnight + 1),
        (midnight - 2, midnight - 2),
        (midnight - 1, midnight - 2),
        (now + 60, now + 61),
    ] {
        assert!(verify(&f.check(0, a), &f.check(1, b)).is_err());
    }
    let mut last = f.check(1, midnight);
    last.observation
        .challenge_id
        .clone_from(&first.observation.challenge_id);
    let sign = |c: &mut Check| {
        let w = &f.witnesses[1];
        c.observation.pos_signature =
            w.sign_b64(&c.observation.pos_signing_bytes(&f.grant).unwrap());
        c.signature = w.sign_b64(&c.observation.signing_bytes(&f.grant, &f.member).unwrap());
    };
    sign(&mut last);
    assert!(verify(&first, &last).is_err());
    let mut corrupt = f.check(1, midnight);
    corrupt.observation.samples[0].leaf = "00".repeat(32);
    sign(&mut corrupt);
    assert!(verify(&first, &corrupt).is_err());
}
