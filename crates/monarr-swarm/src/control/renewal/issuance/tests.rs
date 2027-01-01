use super::*;
use crate::renewal::tests::{pin_old, Lab};

mod daily;
mod rollover;

struct Setup {
    lab: Lab,
    now: DateTime<Utc>,
    policy: Value,
    lease_id: Uuid,
    request: Value,
}

impl Setup {
    fn new() -> Self {
        let now = DateTime::from_timestamp(21000 * 86400 + 200, 0).unwrap();
        let lab = Lab::new(now);
        let epoch = lab.epoch(now - Duration::seconds(60), 0);
        let swarm = lab.genesis.payload.swarm_id_hex().unwrap();
        let policy = json!({
            "swarm_id":swarm,"governance_generation":0,"genesis":lab.genesis,
            "certificate":lab.cert,"subnet":{"V4":[8,8,8]},"epoch":epoch.summary,
            "epoch_psk":STANDARD.encode(*epoch.psk),"valid_from":now.timestamp()-120,
            "valid_until":now.timestamp()+28800,"lease_seconds":21600
        });
        let mut setup = Self {
            lab,
            now,
            policy,
            lease_id: Uuid::new_v4(),
            request: Value::Null,
        };
        setup.request = setup.signed_request(now);
        setup
    }

    fn signed_request(&self, time: DateTime<Utc>) -> Value {
        let payload = json!({
            "domain":"monarr.swarm.renewal.request.v1",
            "swarm_id":self.policy["swarm_id"],"member_id":self.lab.cert.cert_id,
            "previous_lease_id":Uuid::new_v4(),"governance_generation":self.policy["governance_generation"],
            "epoch_day":time.timestamp().div_euclid(86400),"issued_at":time.timestamp(),"nonce":Uuid::new_v4()
        });
        let raw = STANDARD.decode(self.lab.key.expose_secret()).unwrap();
        let member = SwarmSigningKey::from_pkcs8_der(Zeroizing::new(raw)).unwrap();
        json!({"payload":payload,"signature":member.sign_b64(&canonical_json_bytes(&payload).unwrap())})
    }

    fn plan(&self) -> Result<Plan> {
        Plan::prepare(
            &serde_json::to_vec(&self.policy).unwrap(),
            &self.request,
            self.lease_id,
            self.now.timestamp(),
            self.now,
        )
    }

    fn id(&self, index: usize) -> Uuid {
        self.lab.signers[index].cert.cert_id
    }

    fn approval(&self, index: usize) -> Value {
        self.plan()
            .unwrap()
            .approve(self.id(index), &self.lab.signers[index].key)
            .unwrap()
    }
}

#[tokio::test]
async fn separate_approvals_install_for_the_pinned_member_and_only_once() {
    let setup = Setup::new();
    let mut plan = setup.plan().unwrap();
    let lab = &setup.lab;
    let swarm = setup.policy["swarm_id"].as_str().unwrap();
    let member = lab.cert.cert_id.to_string();
    let pk = &lab.cert.member_ed25519_pubkey_b64;
    assert!(plan.matches(swarm, &member, pk, 0));
    assert!(!plan.matches(swarm, &member, pk, 1));
    assert!(!plan.matches(swarm, &member, "another member", 0));
    assert_eq!(plan.threshold(), 2);
    assert_eq!(plan.nonce().to_string(), setup.request["payload"]["nonce"]);
    for i in [3, 1] {
        let response = setup.approval(i);
        assert!(!response.to_string().contains("scap1."));
        assert!(!response
            .to_string()
            .contains(setup.policy["epoch_psk"].as_str().unwrap()));
        assert!(!response.to_string().contains(lab.key.expose_secret()));
        plan.add(setup.id(i), &response).unwrap();
    }
    let body = plan.finish().unwrap();
    let lease = SwarmStandingLease::decode(body["lease"].as_str().unwrap()).unwrap();
    assert_eq!(lease.lease_id, setup.lease_id);
    assert_eq!(lease.expires_at - lease.issued_at, Duration::hours(6));
    let tmp = tempfile::tempdir().unwrap();
    let db = SwarmDb::open(&tmp.path().join("swarm.db")).unwrap();
    assert!(db
        .install_renewal(&body, &lab.key, setup.now, false)
        .await
        .is_err());
    let before = setup.now - Duration::hours(8);
    let expired = lab.grant(before, &lab.epoch(before, 0));
    pin_old(&db, &expired, &lab.key).await;
    for _ in 0..2 {
        db.install_renewal(&body, &lab.key, setup.now, false)
            .await
            .unwrap();
    }
    db.call_conn(|conn| {
        let count: usize = conn
            .query_row(
                "SELECT count(*) FROM swarm_standing_leases WHERE revoked_at IS NULL",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 1);
        Ok(())
    })
    .await
    .unwrap();
}

#[test]
fn no_credit_for_anchor_wrong_key_invalid_nested_proofs_or_duplicates() {
    let setup = Setup::new();
    let mut plan = setup.plan().unwrap();
    let id = setup.id(1);
    let signer = &setup.lab.signers[1].key;
    assert!(!plan.eligible(setup.id(0)));
    assert!(!plan.eligible(Uuid::new_v4()));
    assert!(plan
        .approve(setup.id(0), &setup.lab.signers[0].key)
        .is_err());
    assert!(plan.approve(id, &setup.lab.signers[2].key).is_err());
    let response = setup.approval(1);
    assert!(plan.add(setup.id(2), &response).is_err());
    for name in ["lease_signature", "key_signature", "subnet_attestation"] {
        // The authorized outer signer returns a damaged inner statement.
        let mut bad = response["payload"].clone();
        bad[name]["signature_b64"] = json!(signer.sign_b64(b"unrelated"));
        let signed = SigEnvelope::sign(signer, APPROVAL_DOMAIN, &plan.auth.swarm_id, bad).unwrap();
        assert!(plan.add(id, &json!(signed)).is_err());
    }
    plan.add(id, &response).unwrap();
    assert!(plan.add(id, &response).is_err());
    assert!(plan.finish().is_err());
}

#[test]
fn approvals_cannot_cross_requests_subnets_lease_ids_or_epoch_keys() {
    let mut setup = Setup::new();
    let response = setup.approval(1);
    let id = setup.id(1);
    let previous = setup.request.clone();
    setup.request = setup.signed_request(setup.now);
    assert!(setup.plan().unwrap().add(id, &response).is_err());
    setup.request = previous;
    for (field, replacement) in [
        ("subnet", json!({"V4":[1,1,1]})),
        ("lease_seconds", json!(52)),
        ("epoch_psk", json!(STANDARD.encode([5; 32]))),
    ] {
        let old = std::mem::replace(&mut setup.policy[field], replacement);
        assert!(setup.plan().unwrap().add(id, &response).is_err());
        setup.policy[field] = old;
    }
    setup.lease_id = Uuid::new_v4();
    assert!(setup.plan().unwrap().add(id, &response).is_err());
}

#[test]
fn invalid_authorizations_and_degraded_rosters_cannot_issue_active_leases() {
    let mut setup = Setup::new();
    let now = setup.now.timestamp();
    for (path, replacement) in [
        ("/valid_from", json!(now + 1)),
        ("/valid_until", json!(now + 21599)),
        ("/lease_seconds", json!(21601)),
        ("/lease_seconds", json!(0)),
        ("/lease_seconds", json!(i64::MAX)),
        ("/epoch_psk", json!(STANDARD.encode([0; 32]))),
        ("/epoch/day", json!(20999)),
        ("/epoch/rev", json!(2)),
        ("/epoch/quorum_sigs", json!([])),
        ("/certificate/witness_sigs", json!([])),
        ("/governance_generation", json!(1)),
        ("/subnet", json!({"V4":[127,0,0]})),
        ("/subnet", json!({"V6":[0,0,0]})),
        ("/genesis/signature_b64", json!("invalid")),
    ] {
        let old = std::mem::replace(setup.policy.pointer_mut(path).unwrap(), replacement);
        assert!(setup.plan().is_err(), "{path}");
        *setup.policy.pointer_mut(path).unwrap() = old;
    }
    setup.policy["unexpected"] = json!("field");
    assert!(setup.plan().is_err());
    setup.policy.as_object_mut().unwrap().remove("unexpected");
    for _ in 0..2 {
        setup.policy["genesis"]["payload"]["supernodes"]
            .as_array_mut()
            .unwrap()
            .pop();
        assert!(setup.plan().is_err());
    }
}

#[test]
fn timer_and_day_guards_reject_stale_signatures_and_slow_rounds() {
    let mut setup = Setup::new();
    let mut plan = setup.plan().unwrap();
    let id = setup.id(1);
    let response = setup.approval(1);
    plan.started -= std::time::Duration::from_secs(11);
    assert!(plan.approve(id, &setup.lab.signers[1].key).is_err());
    assert!(plan.add(id, &response).is_err());
    for offset in [-11, 11] {
        assert!(Plan::prepare(
            &serde_json::to_vec(&setup.policy).unwrap(),
            &setup.request,
            setup.lease_id,
            setup.now.timestamp() + offset,
            setup.now
        )
        .is_err());
    }
    setup.request = setup.signed_request(setup.now - Duration::seconds(61));
    assert!(setup.plan().is_err());
    setup.request = setup.signed_request(setup.now);
    setup.request["payload"]["nonce"] = json!(Uuid::new_v4());
    assert!(setup.plan().is_err());
    setup.now += Duration::days(1);
    setup.request = setup.signed_request(setup.now);
    setup.policy["valid_until"] = json!(setup.now.timestamp() + 28800);
    assert!(setup.plan().is_err());
}

#[test]
fn five_supernodes_need_three_approvals_even_when_only_two_answer() {
    use crate::quorum::{PskRolloverOrchestrator, SupernodeSigner};
    use monarr_swarm_crypto::{generate_x25519_pubkey_b64, genesis::GenesisSupernode};

    let mut setup = Setup::new();
    let mut genesis = setup.lab.genesis.payload.clone();
    let root = SwarmSigningKey::generate().unwrap();
    let fifth = SwarmSigningKey::generate().unwrap();
    genesis.root_pubkey_b64 = root.public_key_b64();
    let fifth_id = Uuid::new_v4();
    genesis.supernodes.push(GenesisSupernode {
        cert_id: fifth_id,
        ed25519_pubkey_b64: fifth.public_key_b64(),
        x25519_pubkey_b64: generate_x25519_pubkey_b64().unwrap(),
        capmail_commitment: "ef".repeat(32),
        invite_quota: 1,
    });
    genesis.supernodes.sort_by_key(|s| s.cert_id);
    let swarm = genesis.swarm_id_hex().unwrap();
    let roster = membership::roster_from_genesis(&genesis);
    let signers = &mut setup.lab.signers;
    signers.push(SupernodeSigner {
        cert: roster
            .iter()
            .find(|c| c.cert_id == fifth_id)
            .unwrap()
            .clone(),
        key: fifth,
    });
    let witnesses: Vec<_> = signers[1..4]
        .iter()
        .map(|s| (s.key.clone(), s.cert.clone()))
        .collect();
    setup.lab.cert.sign_witnesses(&swarm, &witnesses).unwrap();
    let epoch = PskRolloverOrchestrator::new(&swarm)
        .unwrap()
        .execute_rollover(21000, 0, &roster, signers, &BTreeSet::new(), setup.now)
        .unwrap();
    setup.policy["swarm_id"] = json!(swarm);
    setup.policy["genesis"] = json!(genesis.sign_genesis(&root).unwrap());
    setup.policy["certificate"] = json!(setup.lab.cert);
    setup.policy["epoch"] = json!(epoch.summary);
    setup.policy["epoch_psk"] = json!(STANDARD.encode(*epoch.psk));
    setup.request = setup.signed_request(setup.now);
    let mut plan = setup.plan().unwrap();
    assert_eq!(plan.threshold(), 3);
    for i in [1, 4] {
        plan.add(setup.id(i), &setup.approval(i)).unwrap();
    }
    assert!(plan.finish().is_err());
    let mut plan = setup.plan().unwrap();
    for i in [1, 4, 3] {
        plan.add(setup.id(i), &setup.approval(i)).unwrap();
    }
    let body = plan.finish().unwrap();
    assert_eq!(body["key_signatures"].as_array().unwrap().len(), 3);
}

#[test]
fn epoch_pin_survives_restart_and_refuses_forks_and_reused_keys() {
    let mut setup = Setup::new();
    let pin = setup.plan().unwrap().epoch_pin();
    let bytes = serde_json::to_vec(&pin).unwrap();
    let first: EpochPin = serde_json::from_slice(&bytes).unwrap();
    assert!(first.accepts(&pin));
    assert!(!first.accepts(&Setup::new().plan().unwrap().epoch_pin()));
    let old_key = setup.policy["epoch_psk"].clone();
    setup.policy["epoch_psk"] = json!(STANDARD.encode([91; 32]));
    assert!(!first.accepts(&setup.plan().unwrap().epoch_pin()));
    let second = setup.lab.epoch(setup.now, 1);
    setup.policy["epoch"] = json!(second.summary);
    setup.policy["epoch_psk"] = old_key;
    assert!(!first.accepts(&setup.plan().unwrap().epoch_pin()));
    setup.policy["epoch_psk"] = json!(STANDARD.encode(*second.psk));
    let rotated = setup.plan().unwrap().epoch_pin();
    assert!(first.accepts(&rotated));
    assert!(!rotated.accepts(&first));
}

#[tokio::test]
async fn quorum_and_member_bind_the_full_history_even_for_identical_rosters() {
    let mut s = Setup::new();
    let first = s.lab.checkpoint(1, s.now - Duration::seconds(100), 4);
    let fork = s.lab.checkpoint(1, s.now - Duration::seconds(99), 4);
    let second = s.lab.checkpoint(2, s.now - Duration::seconds(80), 4);
    s.policy["governance_generation"] = json!(2);
    s.request = s.signed_request(s.now);
    assert!(s.plan().is_err());
    s.policy["governance"] = json!([first, second]);
    let mut plan = s.plan().unwrap();
    let pin = plan.epoch_pin();
    let good = s.approval(1);
    let other = s.approval(2);
    s.policy["governance"] = json!([fork, second]);
    assert!(plan.add(s.id(1), &s.approval(1)).is_err());
    assert!(!pin.accepts(&s.plan().unwrap().epoch_pin()));
    plan.add(s.id(1), &good).unwrap();
    plan.add(s.id(2), &other).unwrap();
    let grant = plan.finish().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let swarm = s.policy["swarm_id"].as_str().unwrap();
    for (index, cp) in [first.clone(), fork.clone()].into_iter().enumerate() {
        let db = SwarmDb::open(&tmp.path().join(format!("test{index}.db"))).unwrap();
        s.lab.pin(&db, s.now).await;
        db.sync_renewal_history(swarm, &[cp, second.clone()], s.now)
            .await
            .unwrap();
        assert_eq!(
            db.install_renewal(&grant, &s.lab.key, s.now, false)
                .await
                .is_ok(),
            index == 0
        );
    }
    // A newer epoch cannot replace an already accepted prefix with a fork.
    let rotated = s.lab.epoch(s.now, 1);
    s.policy["epoch"] = json!(rotated.summary);
    s.policy["epoch_psk"] = json!(STANDARD.encode(*rotated.psk));
    assert!(!pin.accepts(&s.plan().unwrap().epoch_pin()));
    s.policy["governance"] = json!([first, second]);
    assert!(pin.accepts(&s.plan().unwrap().epoch_pin()));
    s.policy["governance"] = json!([first, s.lab.checkpoint(2, s.now - Duration::seconds(10), 4)]);
    let prior = s.lab.epoch(s.now - Duration::seconds(11), 2);
    s.policy["epoch"] = json!(prior.summary);
    s.policy["epoch_psk"] = json!(STANDARD.encode(*prior.psk));
    assert!(s.plan().is_err());
}
