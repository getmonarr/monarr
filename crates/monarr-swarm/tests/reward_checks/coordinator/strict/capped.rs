//! A lifetime limit is part of the signed grant. Neither a new observation
//! nor reopening the wallet restores the amount already paid.
use super::*;
use monarr_swarm::rewards::{CoverageFile, EditionCoverage, Grant};

#[tokio::test]
async fn grant_limit_preserves_legacy_bytes_and_is_bound_to_the_selected_rate() {
    let (_temp, _swarm, mut f) = fixture().await;
    let legacy = canonical_json_bytes(&f.grant).unwrap();
    assert!(serde_json::to_value(&f.grant)
        .unwrap()
        .get("bonus_limit_mbp")
        .is_none());
    let restored: Grant = serde_json::from_slice(&legacy).unwrap();
    assert_eq!(canonical_json_bytes(&restored).unwrap(), legacy);
    let check = f.check(0, f.grant.qualified_at);
    check.verify(&f.policy.terms, &restored, &f.member).unwrap();
    f.grant.bonus_limit_mbp = Some(6384);
    // Late qualification can leave a term shorter than the accepted limit.
    assert_eq!(f.grant.supplement_mbp_per_hour(), Ok(38));
    assert!(check.verify(&f.policy.terms, &f.grant, &f.member).is_err());
    for limit in [-1, 0, 6385] {
        f.grant.bonus_limit_mbp = Some(limit);
        assert!(f.grant.supplement_mbp_per_hour().is_err());
        let check = f.check(0, f.grant.qualified_at);
        assert!(assignment(&f, &check)
            .issue(&f.issuer, check.observation.at)
            .is_err());
    }

    let g = &mut f.grant;
    g.coverage_v1 = Some(EditionCoverage {
        budget_id: "ab".repeat(32),
        files: vec![
            CoverageFile {
                edition_id: g.edition_id.clone(),
                pieces_root: g.pieces_root.clone(),
                size_bytes: g.size_bytes,
            },
            CoverageFile {
                edition_id: "0a".repeat(32),
                pieces_root: "5c".repeat(32),
                size_bytes: g.size_bytes,
            },
        ],
    });
    g.bonus_limit_mbp = Some(3193);
    assert!(g.supplement_mbp_per_hour().is_err());
    g.bonus_limit_mbp = Some(3192);
    assert_eq!(g.supplement_mbp_per_hour(), Ok(19));
}

// Sign wallet inputs directly with the synthetic authority. This isolates
// wallet enforcement even when a signer misstates the approved amount.
fn interval(f: &Fixture, start: i64, end: i64, amount: i64, paid: i64) -> Claim {
    let (strict, mut d, mut pair, template) = evidence(f, start);
    let opening = &template.award.opening;
    let closing = f.check(1, f.grant.qualified_at + end);
    let mut job = assignment(f, &closing);
    job.manifest_sha256 = Some(d.manifest_sha256.clone());
    d.closing_job_id = job.id.clone();
    pair.closing = boundary(f, job, &closing, 1);
    d.authorized_mbp = amount + 1;
    assert_eq!(
        strict
            .prepare_review(&f.policy, &d, &pair, opening, &closing, Some(&f.issuer))
            .err(),
        Some("reward_allocation_mismatch")
    );
    d.authorized_mbp = amount;
    let signed = strict
        .prepare_review(&f.policy, &d, &pair, opening, &closing, Some(&f.issuer))
        .unwrap()
        .unwrap();
    strict
        .verify_review(&f.policy, &d, &pair, opening, &closing, &signed)
        .unwrap();
    let mut award = signed.award;
    award.member_used_mbp = paid;
    award.subnet_used_mbp = paid;
    award.swarm_used_mbp = paid;
    Claim {
        signature: f.authority.sign_b64(&award.signing_bytes().unwrap()),
        award,
    }
}

#[tokio::test]
async fn strict_review_and_restarted_wallet_apply_the_same_lifetime_limit() {
    let (_temp, swarm, mut f) = fixture().await;
    f.grant.bonus_limit_mbp = Some(3);
    let first = interval(&f, 0, 90, 0, 0);
    let second = interval(&f, 90, 95, 1, 0);
    let partial = interval(&f, 95, 3000, 2, 1);
    let exhausted = interval(&f, 3000, 3600, 0, 3);
    for claim in [&first, &second] {
        let receipt = settle(&swarm, &f, claim, true).await.unwrap();
        assert_eq!(receipt.amount_mbp, claim.award.authorized_mbp);
    }
    assert_eq!(ledger(&swarm).await, (2, 0, 1));
    swarm.ensure_opened().await.unwrap();
    for claim in [&partial, &exhausted] {
        let mut overpaid = claim.clone();
        overpaid.award.authorized_mbp += 1;
        overpaid.signature = f
            .authority
            .sign_b64(&overpaid.award.signing_bytes().unwrap());
        for post in [false, true] {
            assert_eq!(
                settle(&swarm, &f, &overpaid, post).await.unwrap_err(),
                "reward_allocation_mismatch"
            );
            let receipt = settle(&swarm, &f, claim, post).await.unwrap();
            assert_eq!(receipt.posted, post);
            assert_eq!(receipt.amount_mbp, claim.award.authorized_mbp);
            assert_eq!(receipt.supplement_mbp_per_hour, 38);
        }
    }
    assert_eq!(ledger(&swarm).await, (4, 0, 3));
    swarm.ensure_opened().await.unwrap();
    for claim in [&first, &second, &partial, &exhausted] {
        let retry = settle(&swarm, &f, claim, true).await.unwrap();
        assert!(retry.replayed);
        assert_eq!(retry.amount_mbp, claim.award.authorized_mbp);
    }
    assert_eq!(ledger(&swarm).await, (4, 0, 3));
}
