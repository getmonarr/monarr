use super::*;

fn scheduled() -> (Setup, DateTime<Utc>) {
    let mut s = Setup::new();
    let midnight = DateTime::from_timestamp(21001 * 86400, 0).unwrap();
    let next = s.lab.epoch(midnight, 0);
    s.policy["next_epoch"] = json!({
        "epoch": next.summary,
        "epoch_psk": STANDARD.encode(*next.psk),
    });
    s.policy["governance_generation"] = json!(1);
    s.policy["governance"] = json!([s.lab.checkpoint(1, s.now - Duration::seconds(70), 4)]);
    // Keep approval live past both days so a third day is rejected by the
    // epoch schedule independently of the policy expiration guard.
    s.policy["valid_until"] = json!(midnight.timestamp() + 2 * 86400);
    s.now = midnight - Duration::seconds(5);
    s.request = s.signed_request(s.now);
    (s, midnight)
}

fn collect(s: &Setup) -> Plan {
    let mut plan = s.plan().unwrap();
    assert!(plan.auth.next_epoch.is_none());
    for i in [1, 2] {
        let response = s.approval(i);
        for key in [&s.policy["epoch_psk"], &s.policy["next_epoch"]["epoch_psk"]] {
            assert!(!response.to_string().contains(key.as_str().unwrap()));
        }
        plan.add(s.id(i), &response).unwrap();
    }
    plan
}

#[tokio::test]
async fn midnight_switches_only_the_epoch_and_survives_authority_restart() {
    let (mut s, midnight) = scheduled();
    let before = s.now;
    let tmp = tempfile::tempdir().unwrap();
    let db = SwarmDb::open(&tmp.path().join("swarm.db")).unwrap();
    s.lab.pin(&db, before - Duration::days(1)).await;
    let chain: Vec<Checkpoint> = serde_json::from_value(s.policy["governance"].clone()).unwrap();
    db.sync_renewal_history(s.policy["swarm_id"].as_str().unwrap(), &chain, before)
        .await
        .unwrap();

    let plan = collect(&s);
    let journal = serde_json::to_vec(&plan.epoch_pin()).unwrap();
    let today = plan.finish().unwrap();
    assert_eq!(today["epoch"], s.policy["epoch"]);
    assert_eq!(today["epoch_psk"], s.policy["epoch_psk"]);
    assert!(!today
        .to_string()
        .contains(s.policy["next_epoch"]["epoch_psk"].as_str().unwrap()));
    db.install_renewal(&today, &s.lab.key, before, false)
        .await
        .unwrap();

    s.now = midnight;
    assert!(s.plan().is_err()); // Prior-day signed request is only five seconds old.
    s.request = s.signed_request(midnight);
    s.lease_id = Uuid::new_v4();
    let plan = collect(&s);
    let old: EpochPin = serde_json::from_slice(&journal).unwrap();
    let new = plan.epoch_pin();
    assert!(old.accepts(&new));
    assert!(!new.accepts(&old));
    let tomorrow = plan.finish().unwrap();
    assert_eq!(tomorrow["epoch"], s.policy["next_epoch"]["epoch"]);
    assert_eq!(tomorrow["epoch_psk"], s.policy["next_epoch"]["epoch_psk"]);
    assert!(!tomorrow
        .to_string()
        .contains(s.policy["epoch_psk"].as_str().unwrap()));
    let lease = SwarmStandingLease::decode(tomorrow["lease"].as_str().unwrap()).unwrap();
    assert_eq!(lease.issued_at, midnight);
    assert_eq!(lease.expires_at, midnight + Duration::hours(6));
    assert!(db
        .install_renewal(&tomorrow, &s.lab.key, before, false)
        .await
        .is_err());
    db.install_renewal(&tomorrow, &s.lab.key, midnight, false)
        .await
        .unwrap();
    assert!(db
        .install_renewal(&today, &s.lab.key, before, false)
        .await
        .is_err());
    s.now += Duration::days(1);
    s.request = s.signed_request(s.now);
    assert!(s.plan().is_err());
}

#[test]
fn malformed_schedules_and_unauthorized_extensions_are_held() {
    let (mut s, midnight) = scheduled();
    let skip = s.lab.epoch(midnight + Duration::days(1), 0);
    for (path, replacement) in [
        ("/next_epoch/epoch", json!(skip.summary)),
        ("/next_epoch/epoch", s.policy["epoch"].clone()),
        ("/next_epoch/epoch/quorum_sigs", json!([])),
        ("/next_epoch/epoch_psk", s.policy["epoch_psk"].clone()),
        ("/next_epoch/epoch_psk", json!(STANDARD.encode([0; 32]))),
        (
            "/next_epoch",
            json!({"epoch":s.policy["next_epoch"]["epoch"]}),
        ),
    ] {
        let old = std::mem::replace(s.policy.pointer_mut(path).unwrap(), replacement);
        assert!(s.plan().is_err(), "{path}");
        *s.policy.pointer_mut(path).unwrap() = old;
    }
    s.now = midnight;
    s.request = s.signed_request(midnight);
    let mut next = s
        .policy
        .as_object_mut()
        .unwrap()
        .remove("next_epoch")
        .unwrap();
    assert!(s.plan().is_err());
    next["valid_until"] = json!(midnight.timestamp() + 86400);
    s.policy["next_epoch"] = next;
    assert!(s.plan().is_err());
    s.policy["next_epoch"]
        .as_object_mut()
        .unwrap()
        .remove("valid_until");
    s.policy["valid_until"] = json!(midnight.timestamp() + 21599);
    assert!(s.plan().is_err());
    s.policy["valid_until"] = json!(midnight.timestamp() + 21600);
    assert!(s.plan().is_ok());
    let delayed = s.lab.epoch(midnight + Duration::seconds(1), 0);
    s.policy["next_epoch"] =
        json!({"epoch":delayed.summary,"epoch_psk":STANDARD.encode(*delayed.psk)});
    assert!(s.plan().is_err());
}

#[test]
fn midnight_requires_fresh_quorum_approving_the_same_key() {
    let (mut s, midnight) = scheduled();
    let old_share = s.approval(2);
    let mut slow = collect(&s);
    slow.started -= std::time::Duration::from_secs(5);
    assert!(slow.finish().is_err());
    s.now = midnight;
    s.request = s.signed_request(midnight);
    let mut plan = s.plan().unwrap();
    plan.add(s.id(1), &s.approval(1)).unwrap();
    assert!(plan.add(s.id(2), &old_share).is_err());
    s.policy["next_epoch"]["epoch_psk"] = json!(STANDARD.encode([73; 32]));
    assert!(plan.add(s.id(2), &s.approval(2)).is_err());
    assert!(plan.finish().is_err());
}
