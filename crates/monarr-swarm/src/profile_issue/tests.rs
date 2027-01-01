use super::*;
use chrono::Duration;
use monarr_swarm_crypto::{
    certs::{StandingState, SwarmMemberCert, SwarmSupernodeCert},
    generate_x25519_pubkey_b64,
    genesis::{GenesisSupernode, SwarmGenesis},
    AlgId,
};
use uuid::Uuid;

const MAILBOX: &str = "member@mail.example.test";

fn key() -> SwarmSigningKey {
    SwarmSigningKey::generate().unwrap()
}

struct Lab {
    now: DateTime<Utc>,
    issuer: SwarmSigningKey,
    node: SwarmSigningKey,
    member: String,
    swarm: String,
    policy: Value,
    membership: Value,
    lease: SwarmStandingLease,
}

impl Lab {
    fn new() -> Self {
        // An active lease issued today can expire tomorrow. The issuer may
        // answer only while the lease is for the current UTC epoch day.
        let now = DateTime::from_timestamp(21_001 * 86_400 - 600, 0).unwrap();
        let start = DateTime::from_timestamp(21_000 * 86_400, 0).unwrap();
        let root = key();
        let node = key();
        let mut roster = vec![];
        let mut seeds = vec![];
        for _ in 0..4 {
            let signer = key();
            let seed = GenesisSupernode {
                cert_id: Uuid::new_v4(),
                ed25519_pubkey_b64: signer.public_key_b64(),
                x25519_pubkey_b64: generate_x25519_pubkey_b64().unwrap(),
                capmail_commitment: "ab".repeat(32),
                invite_quota: 1,
            };
            let cert = SwarmSupernodeCert::new_uniform(
                seed.cert_id,
                seed.ed25519_pubkey_b64.clone(),
                seed.x25519_pubkey_b64.clone(),
                seed.capmail_commitment.clone(),
                seed.invite_quota,
                start,
            );
            roster.push((signer, cert));
            seeds.push(seed);
        }
        let anchor = seeds[0].cert_id;
        let genesis =
            SwarmGenesis::new(root.public_key_b64(), "dd".repeat(32), start, seeds, vec![])
                .unwrap();
        let swarm = genesis.swarm_id_hex().unwrap();
        let mut cert = SwarmMemberCert {
            cert_id: Uuid::new_v4(),
            tree_depth: 1,
            cluster_anchor_cert_id: anchor,
            parent_id: anchor,
            lineage_path: vec![anchor],
            member_ed25519_pubkey_b64: node.public_key_b64(),
            capmail_commitment: blake3::hash(MAILBOX.as_bytes()).to_hex().to_string(),
            can_invite: false,
            invite_quota: 0,
            issued_at: start,
            expires_at: start + Duration::days(30),
            witness_sigs: vec![],
        };
        cert.sign_witnesses(&swarm, &roster[1..3]).unwrap();
        let mut lease = SwarmStandingLease {
            proto_epoch: 1,
            alg: AlgId::Ed25519V1,
            swarm_id_hex: swarm.clone(),
            lease_id: Uuid::new_v4(),
            member_cert_id: cert.cert_id,
            cluster_anchor_cert_id: anchor,
            sponsor_cert_id: Some(anchor),
            standing_state: StandingState::Active,
            issued_at: now - Duration::minutes(2),
            expires_at: now + Duration::minutes(30),
            operational_epoch_day: 21_000,
            operational_epoch_rev: 0,
            sealed_epoch_psk_b64: None,
            witness_sigs: vec![],
        };
        lease.sign_witnesses(&[&roster[1], &roster[2]]).unwrap();
        let attestations: Vec<_> = roster[1..3]
            .iter()
            .map(|(key, _)| {
                SigEnvelope::sign(
                    key,
                    "monarr.swarm.subnet_attestation.v1",
                    &swarm,
                    json!({"lease_id":lease.lease_id,"member_cert_id":cert.cert_id,
                    "subnet":{"V4":[8,8,8]}}),
                )
                .unwrap()
            })
            .collect();
        let membership = json!({"genesis":genesis.sign_genesis(&root).unwrap(),
            "certificate":cert,"subnet_attestations":attestations});
        let issuer = roster.pop().unwrap().0;
        let policy = json!({
            "swarm_id":swarm, "root_key":root.public_key_b64(),
            "issuer_key":issuer.public_key_b64(), "member_key":node.public_key_b64(),
            "profile_id":key().public_key_b64(), "server":"https://mail.example.test",
            "server_key":key().public_key_b64(), "scopes":["receive","reward"],
            "local_sha256":"ab".repeat(32), "peer_sha256":"cd".repeat(32),
            "governance_generation":0, "mailbox":MAILBOX, "expires_at":lease.expires_at.timestamp()
        });
        Self {
            now,
            issuer,
            node,
            member: cert.cert_id.to_string(),
            swarm,
            policy,
            membership,
            lease,
        }
    }

    fn request(&self, now: DateTime<Utc>) -> Option<Value> {
        sign_request(
            &self.node,
            &self.swarm,
            &self.member,
            0,
            &self.lease.encode().unwrap(),
            &self.membership,
            now,
        )
    }

    fn issue(&self, request: &Value) -> Option<(Uuid, Zeroizing<Vec<u8>>)> {
        issue_request(
            &serde_json::to_vec(&self.policy).unwrap(),
            &self.issuer,
            &serde_json::to_vec(request).unwrap(),
            &self.swarm,
            &self.member,
            &self.node.public_key_b64(),
            0,
            self.now,
        )
    }
}

#[test]
fn signed_profile_matches_offline_approval_and_never_exposes_mailbox_in_request() {
    let lab = Lab::new();
    let request = lab.request(lab.now).unwrap();
    let wire = request.to_string();
    for secret in [
        MAILBOX,
        "epoch_psk",
        "peer_sha256",
        "server_key",
        "scopes",
        "profile_id",
    ] {
        assert!(!wire.contains(secret));
    }
    let (nonce, config) = lab.issue(&request).unwrap();
    assert_eq!(request["payload"]["nonce"], nonce.to_string());
    assert_ne!(
        lab.request(lab.now).unwrap()["payload"]["nonce"],
        nonce.to_string()
    );
    let issued: Value = serde_json::from_slice(&config).unwrap();
    assert!(issued.get("handoff_permit").is_none());
    assert_eq!(issued["mailbox"], MAILBOX);
    assert_eq!(issued["membership"], lab.membership);
    assert_eq!(
        issued["access"]["payload"]["lease_id"],
        lab.lease.lease_id.to_string()
    );
    let permit: Permit = serde_json::from_value(issued["transport_permit"].clone()).unwrap();
    permit
        .verify(&lab.issuer.public_key_b64(), &lab.swarm)
        .unwrap();
    assert_eq!(permit.expires_at, 21_001 * 86_400);
    assert!(lab.lease.expires_at.timestamp() > permit.expires_at);
    assert!(permit.matches_standing(&lab.lease, lab.now));
    let mut mismatch = lab.lease.clone();
    mismatch.operational_epoch_day += 1;
    assert!(!permit.matches_standing(&mismatch, lab.now));
    mismatch.operational_epoch_day -= 1;
    mismatch.issued_at -= Duration::days(1);
    assert!(!permit.matches_standing(&mismatch, lab.now));
    let offline = |policy: &Value| {
        issue_offline(
            &serde_json::to_vec(policy).unwrap(),
            &lab.issuer,
            &serde_json::to_vec(&json!({"mailbox":MAILBOX,"membership":lab.membership})).unwrap(),
            &lab.lease.encode().unwrap(),
            lab.now,
            true,
        )
    };
    assert!(offline(&lab.policy).is_none());
    let mut policy = lab.policy.clone();
    policy.as_object_mut().unwrap().remove("mailbox");
    policy.as_object_mut().unwrap().remove("expires_at");
    assert_eq!(config, offline(&policy).unwrap().config.unwrap());
    let tomorrow = DateTime::from_timestamp(21_001 * 86_400, 0).unwrap();
    assert!(!permit.matches_standing(&lab.lease, tomorrow));
    for execute in [false, true] {
        assert!(issue_offline(
            &serde_json::to_vec(&policy).unwrap(),
            &lab.issuer,
            &serde_json::to_vec(&json!({"mailbox":MAILBOX,"membership":lab.membership})).unwrap(),
            &lab.lease.encode().unwrap(),
            tomorrow,
            execute,
        )
        .is_none());
    }
}

fn route() -> Value {
    json!({"local_sha256":"11".repeat(32), "peer_sha256":"22".repeat(32)})
}

#[test]
fn renewed_handoff_tracks_the_exact_primary_approval_and_utc_boundary() {
    let mut lab = Lab::new();
    let request = lab.request(lab.now).unwrap();
    assert!(!request.to_string().contains("handoff"));
    let (nonce, ordinary) = lab.issue(&request).unwrap();
    let ordinary: Value = serde_json::from_slice(&ordinary).unwrap();
    lab.policy["handoff"] = route();
    let (same, config) = lab.issue(&request).unwrap();
    assert_eq!(nonce, same);
    assert!(config.len() <= PROFILE_LIMIT);
    let mut renewed: Value = serde_json::from_slice(&config).unwrap();
    let extra = renewed
        .as_object_mut()
        .unwrap()
        .remove("handoff_permit")
        .unwrap();
    assert_eq!(renewed, ordinary);
    let incoming = &renewed["transport_permit"];
    let primary: Permit = serde_json::from_value(incoming.clone()).unwrap();
    let outgoing: Permit = serde_json::from_value(extra.clone()).unwrap();
    for p in [&primary, &outgoing] {
        p.verify(&lab.issuer.public_key_b64(), &lab.swarm).unwrap();
        assert_eq!(p.effective_expiry(), 21_001 * 86_400);
        assert!(p.matches_standing(&lab.lease, lab.now));
        assert!(!p.matches_standing(&lab.lease, lab.now + Duration::minutes(10)));
    }
    assert_eq!(extra["local_sha256"], route()["local_sha256"]);
    assert_eq!(extra["peer_sha256"], route()["peer_sha256"]);
    assert!(outgoing.binds_handoff(&primary));
    assert!(!primary.binds_handoff(&outgoing));
    assert!(!outgoing.binds_handoff(&outgoing));
    assert!(!outgoing.binds(
        renewed["access"]["signature_b64"].as_str().unwrap(),
        Some(&outgoing.peer_sha256),
        &["export".into()],
        lab.lease.expires_at,
    ));
    // A different incoming peer gives a valid signature and identical
    // member, lease, times and generation. Mixing the two must still fail.
    lab.policy["peer_sha256"] = json!("ef".repeat(32));
    let switched: Value = serde_json::from_slice(&lab.issue(&request).unwrap().1).unwrap();
    let other: Permit = serde_json::from_value(switched["transport_permit"].clone()).unwrap();
    other
        .verify(&lab.issuer.public_key_b64(), &lab.swarm)
        .unwrap();
    assert!(!outgoing.binds_handoff(&other));
    lab.now += Duration::seconds(1);
    let later: Value = serde_json::from_slice(&lab.issue(&request).unwrap().1).unwrap();
    let replacement: Permit = serde_json::from_value(later["handoff_permit"].clone()).unwrap();
    assert!(!replacement.binds_handoff(&other));
    for (name, bad) in [
        ("issued_at", json!(lab.now.timestamp())),
        ("expires_at", json!(primary.expires_at - 1)),
        ("governance_generation", json!(1)),
        ("receive", json!(true)),
        ("export", json!(false)),
        ("local_sha256", incoming["peer_sha256"].clone()),
        ("peer_sha256", incoming["local_sha256"].clone()),
        ("approval", incoming["approval"].clone()),
    ] {
        let mut changed = extra.clone();
        changed[name] = bad;
        let changed: Permit = serde_json::from_value(changed).unwrap();
        assert!(!changed.binds_handoff(&primary), "{name}");
        assert!(changed
            .verify(&lab.issuer.public_key_b64(), &lab.swarm)
            .is_err());
    }
}

#[test]
fn handoff_requires_four_distinct_pins_and_receive_only_primary_transport() {
    let mut lab = Lab::new();
    let request = lab.request(lab.now).unwrap();
    lab.policy["handoff"] = route();
    lab.policy["scopes"] = json!(["receive"]);
    assert!(lab.issue(&request).is_some());
    let valid = lab.policy.clone();
    let pins = [
        "/local_sha256",
        "/peer_sha256",
        "/handoff/local_sha256",
        "/handoff/peer_sha256",
    ];
    for (i, name) in pins.iter().enumerate() {
        for other in &pins[..i] {
            lab.policy = valid.clone();
            *lab.policy.pointer_mut(name).unwrap() = valid.pointer(other).unwrap().clone();
            assert!(lab.issue(&request).is_none(), "{name} repeats {other}");
        }
    }
    for bad in [
        Value::Null,
        json!(["11".repeat(32), "22".repeat(32)]),
        json!({"local_sha256":"11".repeat(32)}),
        json!({"local_sha256":"11".repeat(32),"peer_sha256":null}),
        json!({"local_sha256":"AA".repeat(32),"peer_sha256":"22".repeat(32)}),
        json!({"local_sha256":"11".repeat(32),"peer_sha256":"bad"}),
        json!({"local_sha256":"11".repeat(32),"peer_sha256":"22".repeat(32),"receive":true}),
    ] {
        lab.policy = valid.clone();
        lab.policy["handoff"] = bad;
        assert!(lab.issue(&request).is_none());
    }
    lab.policy = valid;
    for scopes in [
        json!(["export"]),
        json!(["receive", "export"]),
        json!(["reward"]),
    ] {
        lab.policy["scopes"] = scopes;
        assert!(lab.issue(&request).is_none());
    }
}

#[test]
fn client_requests_and_offline_policy_cannot_add_a_handoff() {
    let mut lab = Lab::new();
    let mut request = lab.request(lab.now).unwrap();
    request["payload"]["handoff"] = route();
    let signed = monarr_swarm_crypto::canonical_json_bytes(&request["payload"]).unwrap();
    request["signature"] = json!(lab.node.sign_b64(&signed));
    assert!(lab.issue(&request).is_none());
    lab.policy.as_object_mut().unwrap().remove("mailbox");
    lab.policy.as_object_mut().unwrap().remove("expires_at");
    let application = json!({"mailbox":MAILBOX,"membership":lab.membership});
    let mut altered = application.clone();
    altered["handoff"] = route();
    let mut operator = lab.policy.clone();
    operator["handoff"] = route();
    for execute in [false, true] {
        for (policy, bundle) in [(&operator, &application), (&lab.policy, &altered)] {
            assert!(issue_offline(
                &serde_json::to_vec(policy).unwrap(),
                &lab.issuer,
                &serde_json::to_vec(bundle).unwrap(),
                &lab.lease.encode().unwrap(),
                lab.now,
                execute,
            )
            .is_none());
        }
    }
}

#[test]
fn strict_request_shape_prevents_forwarding_other_renewal_material() {
    let mut lab = Lab::new();
    let original = lab.membership.clone();
    for pointer in [
        "",
        "/certificate",
        "/genesis/payload",
        "/subnet_attestations/0/payload",
    ] {
        lab.membership.pointer_mut(pointer).unwrap()["epoch_psk"] = json!("private");
        assert!(lab.request(lab.now).is_none());
        lab.membership = original.clone();
    }
    lab.lease.sealed_epoch_psk_b64 = Some("private".into());
    assert!(lab.request(lab.now).is_none());
}

#[test]
fn policy_pins_and_expiry_cannot_be_overridden_by_an_applicant() {
    let mut lab = Lab::new();
    let request = lab.request(lab.now).unwrap();
    let original = lab.policy.clone();
    for (name, value) in [
        ("governance_generation", json!(1)),
        ("governance_generation", Value::Null),
        ("member_key", json!(key().public_key_b64())),
        ("root_key", json!(key().public_key_b64())),
        ("issuer_key", json!(key().public_key_b64())),
        ("mailbox", json!("other@mail.example.test")),
        ("mailbox", Value::Null),
        ("expires_at", json!(lab.lease.expires_at.timestamp() - 1)),
        ("expires_at", json!(lab.now.timestamp() + 31 * 86400 + 1)),
        ("expires_at", Value::Null),
    ] {
        lab.policy[name] = value;
        assert!(lab.issue(&request).is_none(), "{name}");
        lab.policy = original.clone();
    }
    lab.policy.as_object_mut().unwrap().remove("expires_at");
    lab.policy.as_object_mut().unwrap().remove("mailbox");
    assert!(lab.issue(&request).is_none());
    lab.policy = original;
    lab.lease.witness_sigs.pop();
    assert!(lab.issue(&lab.request(lab.now).unwrap()).is_none());
}

#[test]
fn freshness_signature_and_recipient_are_checked_before_returning_a_grant() {
    let mut lab = Lab::new();
    for offset in [-61, -60, 60, 61] {
        let request = lab.request(lab.now + Duration::seconds(offset)).unwrap();
        assert_eq!(lab.issue(&request).is_some(), offset.abs() <= 60);
    }
    let request = lab.request(lab.now).unwrap();
    for (field, value) in [
        ("domain", json!("monarr.swarm.renewal.request.v1")),
        ("nonce", json!(Uuid::new_v4())),
        ("issued_at", json!(lab.now.timestamp() - 1)),
        ("governance_generation", json!(9)),
        ("mailbox", json!(MAILBOX)),
    ] {
        let mut modified = request.clone();
        modified["payload"][field] = value;
        assert!(lab.issue(&modified).is_none());
    }
    lab.member = Uuid::new_v4().to_string();
    assert!(lab.issue(&request).is_none());
    lab.member = lab.lease.member_cert_id.to_string();
    assert!(lab.request(lab.now + Duration::minutes(11)).is_none());
}
