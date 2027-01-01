use super::*;

fn separate(s: &Setup) -> (Value, Value) {
    let mut policy = s.policy.clone();
    let map = policy.as_object_mut().unwrap();
    let epoch = json!({
        "epoch":map.remove("epoch").unwrap(),
        "epoch_psk":map.remove("epoch_psk").unwrap(),
    });
    policy["epoch_source"] = json!("daily");
    (policy, epoch)
}

fn prepare(s: &Setup, policy: &Value, daily: &Value) -> Result<Plan> {
    Plan::prepare_with_epoch(
        &serde_json::to_vec(policy).unwrap(),
        Some(&serde_json::to_vec(daily).unwrap()),
        &s.request,
        s.lease_id,
        s.now.timestamp(),
        s.now,
    )
}

#[test]
fn one_policy_covers_four_daily_quorums_without_extending_authorization() {
    let mut s = Setup::new();
    let (mut policy, mut day) = separate(&s);
    policy["valid_until"] = json!(s.now.timestamp() + 4 * 86400);
    let unchanged = serde_json::to_vec(&policy).unwrap();
    let mut previous: Option<EpochPin> = None;
    for _ in 0..4 {
        let mut plan = prepare(&s, &policy, &day).unwrap();
        let pin = plan.epoch_pin();
        if let Some(old) = &previous {
            assert!(old.accepts(&pin));
            assert!(!pin.accepts(old));
        }
        previous = Some(pin);
        for i in [1, 2] {
            let vote = prepare(&s, &policy, &day)
                .unwrap()
                .approve(s.id(i), &s.lab.signers[i].key)
                .unwrap();
            assert!(!vote
                .to_string()
                .contains(day["epoch_psk"].as_str().unwrap()));
            plan.add(s.id(i), &vote).unwrap();
        }
        let grant = plan.finish().unwrap();
        assert_eq!(grant["epoch"], day["epoch"]);
        assert_eq!(grant["epoch_psk"], day["epoch_psk"]);
        let next = s.lab.epoch(s.now + Duration::days(1), 0);
        let fresh = json!({"epoch":next.summary,"epoch_psk":STANDARD.encode(*next.psk)});
        assert!(prepare(&s, &policy, &fresh).is_err());
        s.now += Duration::days(1);
        s.lease_id = Uuid::new_v4();
        s.request = s.signed_request(s.now);
        assert!(prepare(&s, &policy, &day).is_err());
        day = fresh;
    }
    assert!(prepare(&s, &policy, &day).is_err());
    assert_eq!(serde_json::to_vec(&policy).unwrap(), unchanged);
}

#[test]
fn daily_material_cannot_replace_policy_or_choose_a_witness_key() {
    let s = Setup::new();
    let (policy, day) = separate(&s);
    let mut main = prepare(&s, &policy, &day).unwrap();
    assert!(main.epoch_pin().accepts(&s.plan().unwrap().epoch_pin()));
    assert!(Plan::prepare(
        &serde_json::to_vec(&policy).unwrap(),
        &s.request,
        s.lease_id,
        s.now.timestamp(),
        s.now
    )
    .is_err());
    assert!(prepare(&s, &s.policy, &day).is_err());
    for name in ["epoch", "epoch_psk", "next_epoch"] {
        let mut mixed = policy.clone();
        mixed[name] = Value::Null;
        assert!(prepare(&s, &mixed, &day).is_err());
    }
    for (name, value) in [
        ("certificate", s.policy["certificate"].clone()),
        ("valid_until", json!(s.now.timestamp() + 86400)),
        ("governance_generation", json!(0)),
        ("lease_seconds", json!(1)),
        ("next_epoch", day.clone()),
        ("epoch_psk", json!(STANDARD.encode([0; 32]))),
        ("epoch_psk", json!("malformed")),
    ] {
        let mut bad = day.clone();
        bad[name] = value;
        assert!(prepare(&s, &policy, &bad).is_err(), "{name}");
    }
    let mut conflicting = day.clone();
    conflicting["epoch_psk"] = json!(STANDARD.encode([9; 32]));
    let witness = prepare(&s, &policy, &conflicting).unwrap();
    assert!(!main.epoch_pin().accepts(&witness.epoch_pin()));
    let vote = witness.approve(s.id(1), &s.lab.signers[1].key).unwrap();
    assert!(main.add(s.id(1), &vote).is_err());
    assert!(main.finish().is_err());
}
