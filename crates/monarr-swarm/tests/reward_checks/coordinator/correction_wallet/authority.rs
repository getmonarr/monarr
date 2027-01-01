use super::*;

#[tokio::test]
async fn separate_approvals_and_original_delivery_are_required_even_after_loss() {
    let (_temp, swarm, f) = fixture().await;
    let mut case = Case::posted(&swarm, &f, 3600).await;
    let t = trust(&f, 38);
    let d = Decision {
        id: case.ack.id.clone(),
        action: Action::Reverse,
        reference: "1b".repeat(32),
        decided_at: case.claim.award.approved_at,
    };
    let approve = |decision: &Decision, signer: &SwarmSigningKey| {
        t.review_correction(&case.claim, &case.ack, decision, None, Some(signer))
    };
    assert!(approve(&d, &f.authority).is_err());
    for bad in [
        Decision {
            reference: "0".repeat(64),
            ..d.clone()
        },
        Decision {
            decided_at: d.decided_at - 1,
            ..d.clone()
        },
        Decision {
            decided_at: i64::MAX,
            ..d.clone()
        },
        Decision {
            action: Action::Restore,
            ..d.clone()
        },
    ] {
        assert!(approve(&bad, &f.issuer).is_err());
    }
    let signed = approve(&d, &f.issuer).unwrap().unwrap();
    let db = &mut case.db;
    db.execute("DELETE FROM rescue_delivery_v1", []).unwrap();
    assert!(t.order_correction(db, &signed, Some(&f.authority)).is_err());
    assert!(!t.reconcile(db, &case.ack, true).unwrap());
    assert!(t.order_correction(db, &signed, Some(&f.issuer)).is_err());
    db.execute_batch("PRAGMA query_only=ON").unwrap();
    assert_eq!(
        t.order_correction(db, &signed, None).unwrap(),
        (false, None)
    );
    db.execute_batch("PRAGMA query_only=OFF").unwrap();
    let (_, order) = t.order_correction(db, &signed, Some(&f.authority)).unwrap();
    assert_eq!(
        t.order_correction(db, &signed, Some(&f.authority)).unwrap(),
        (true, order)
    );
    let other = approve(
        &Decision {
            reference: "c1".repeat(32),
            ..d
        },
        &f.issuer,
    )
    .unwrap()
    .unwrap();
    assert!(t.order_correction(db, &other, Some(&f.authority)).is_err());
    assert!(t.reconcile(db, &case.ack, true).is_err());
    db.execute("DELETE FROM rescue_delivery_v1", []).unwrap();
    assert!(t.reconcile(db, &case.ack, true).is_err());
    assert!(t.order_correction(db, &signed, None).is_err());
}

#[tokio::test]
async fn reversal_keeps_gross_budget_reserved_and_cannot_survive_a_corrupted_history() {
    let (_temp, swarm, f) = fixture().await;
    let mut case = Case::posted(&swarm, &f, 3600).await;
    let t = trust(&f, 38);
    let day = case.claim.award.opening.observation.at / 86400;
    let order = case.order(&f, None);
    let debit = case.apply(&swarm, &f, &order, true).await.unwrap();
    let ack = debit.acknowledge(&case.signer).unwrap();
    case.db
        .execute_batch(
            "CREATE TRIGGER fail_write BEFORE INSERT ON rescue_correction_log_v1
        BEGIN SELECT RAISE(ABORT,'disk error'); END;",
        )
        .unwrap();
    assert!(t.reconcile_correction(&mut case.db, &ack, true).is_err());
    let totals = t.statement(&mut case.db, day).unwrap().corrections.unwrap();
    assert_eq!(
        (
            totals.confirmed_count,
            totals.excluded_count,
            totals.held_mbp
        ),
        (0, 1, 0)
    );
    case.db.execute_batch("DROP TRIGGER fail_write").unwrap();
    case.confirm(&f, &debit);
    let gross = t.statement(&mut case.db, day).unwrap();
    assert_eq!((gross.reserved_mbp, gross.acknowledged_mbp), (38, 38));
    assert_eq!(gross.corrections.unwrap().held_mbp, 38);
    let restore = case.order(&f, Some(&order));
    let totals = t.statement(&mut case.db, day).unwrap().corrections.unwrap();
    assert_eq!(
        (totals.ordered_count, totals.excluded_count, totals.held_mbp),
        (2, 1, 38)
    );
    let credit = case.apply(&swarm, &f, &restore, true).await.unwrap();
    case.confirm(&f, &credit);
    assert!(t.reconcile(&mut case.db, &case.ack, true).unwrap());
    let totals = t.statement(&mut case.db, day).unwrap().corrections.unwrap();
    assert_eq!(
        (totals.excluded_count, totals.held_mbp, totals.returned_mbp),
        (0, 0, 38)
    );
    case.db
        .execute_batch("CREATE TEMP TABLE good AS SELECT * FROM rescue_correction_log_v1")
        .unwrap();
    for damage in [
        "UPDATE rescue_correction_log_v1 SET document='{}' WHERE step=2",
        "DELETE FROM rescue_correction_log_v1 WHERE step=4",
        "DELETE FROM rescue_correction_log_v1 WHERE step=1",
        "DELETE FROM rescue_correction_log_v1",
    ] {
        case.db.execute(damage, []).unwrap();
        assert!(t.statement(&mut case.db, day).is_err());
        assert!(t.reconcile(&mut case.db, &case.ack, true).is_err());
        case.db
            .execute_batch(
                "DELETE FROM rescue_correction_log_v1;
            INSERT INTO rescue_correction_log_v1 SELECT * FROM good",
            )
            .unwrap();
        assert!(t.statement(&mut case.db, day).is_ok());
    }
}
