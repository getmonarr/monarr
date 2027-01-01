use super::{files::Directory, service::serve};
use base64::{engine::general_purpose::STANDARD, Engine};
use chrono::{Duration, Utc};
use monarr_swarm_crypto::{
    canonical_json_bytes,
    certs::{StandingState, SwarmStandingLease, WitnessSignature},
    AlgId, SwarmSigningKey,
};
use serde_json::{json, Value};
use std::fs::{self, File};
use std::io::Write;
use std::os::unix::fs::{symlink, OpenOptionsExt, PermissionsExt};
use std::path::Path;
use tempfile::TempDir;
use tokio::net::TcpListener;
use uuid::Uuid;

fn directory() -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

fn publish(dir: &Path, name: &str, data: &[u8]) {
    let next = dir.join(".updating");
    let mut f = File::options()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&next)
        .unwrap();
    f.write_all(data).unwrap();
    fs::rename(next, dir.join(name)).unwrap();
}

#[tokio::test]
async fn profile_issuer_requires_its_own_pinned_key_and_serves_only_profile() {
    use super::{authority::Role, service::serve_role};
    let dir = directory();
    let path = dir.path();
    let tls = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519).unwrap();
    let cert = rcgen::CertificateParams::new(vec!["127.0.0.1".into()])
        .unwrap()
        .self_signed(&tls)
        .unwrap();
    publish(path, "cert.der", cert.der());
    publish(path, "key.der", &tls.serialize_der());
    let public = || SwarmSigningKey::generate().unwrap().public_key_b64();
    let key = SwarmSigningKey::generate().unwrap();
    let token = "t".repeat(48);
    let node = public();
    let swarm = "ab".repeat(32);
    let config = json!({
        "swarm_id":swarm, "member_id":Uuid::new_v4(), "node_pubkey_b64":node,
        "governance_generation":0, "token":token
    });
    let policy = json!({
        "swarm_id":swarm, "root_key":public(), "issuer_key":key.public_key_b64(),
        "member_key":node, "profile_id":public(), "server":"https://mail.example.test",
        "mailbox":"member0@mail.example.test", "server_key":public(), "scopes":["reward"],
        "governance_generation":0, "expires_at":Utc::now().timestamp()+1800
    });
    publish(path, "config.json", &serde_json::to_vec(&config).unwrap());
    publish(path, "policy.json", &serde_json::to_vec(&policy).unwrap());
    // Witness keys are never a fallback for an unprovisioned issuer.
    publish(path, "witness.der", key.pkcs8_der());
    let rejected = async || {
        let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let run = serve_role(tcp, Directory::open(path).unwrap(), Role::ProfileIssuer);
        assert!(tokio::time::timeout(std::time::Duration::from_secs(3), run)
            .await
            .unwrap()
            .is_err());
        assert!(!path.join("nonces.json").exists());
    };
    rejected().await;
    fs::remove_file(path.join("witness.der")).unwrap();
    publish(
        path,
        "issuer.pk8",
        SwarmSigningKey::generate().unwrap().pkcs8_der(),
    );
    rejected().await;
    publish(path, "issuer.pk8", key.pkcs8_der());
    // Explicit online consent cannot be inferred from an offline policy.
    let mut offline = policy.clone();
    offline.as_object_mut().unwrap().remove("mailbox");
    offline.as_object_mut().unwrap().remove("expires_at");
    publish(path, "policy.json", &serde_json::to_vec(&offline).unwrap());
    rejected().await;
    for (field, wrong) in [
        ("member_key", json!(public())),
        ("swarm_id", json!("cd".repeat(32))),
        ("governance_generation", json!(1)),
        ("expires_at", json!(Utc::now().timestamp() - 1)),
    ] {
        let mut changed = policy.clone();
        changed[field] = wrong;
        publish(path, "policy.json", &serde_json::to_vec(&changed).unwrap());
        rejected().await;
    }
    publish(path, "policy.json", &serde_json::to_vec(&policy).unwrap());
    let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("https://{}", tcp.local_addr().unwrap());
    let task = tokio::spawn(serve_role(
        tcp,
        Directory::open(path).unwrap(),
        Role::ProfileIssuer,
    ));
    let client = reqwest::Client::builder()
        .no_proxy()
        .add_root_certificate(reqwest::Certificate::from_der(cert.der()).unwrap())
        .timeout(std::time::Duration::from_secs(3))
        .build()
        .unwrap();
    let post = |route: &str| client.post(format!("{base}/{route}")).bearer_auth(&token);
    for route in ["renew", "governance", "approve"] {
        assert_eq!(
            post(route).json(&json!({})).send().await.unwrap().status(),
            404
        );
    }
    assert_eq!(
        client
            .get(format!("{base}/profile"))
            .send()
            .await
            .unwrap()
            .status(),
        405
    );
    for route in ["profile", "profile?member=other"] {
        let reply = post(route)
            .json(&json!({"invalid":"x".repeat(8192)}))
            .send()
            .await
            .unwrap();
        assert_eq!(reply.status(), 403);
        assert_eq!(reply.headers()["cache-control"], "no-store");
        assert!(reply.bytes().await.unwrap().is_empty());
    }
    let oversized = json!({"x":"x".repeat(128 * 1024)});
    assert_eq!(
        post("profile")
            .json(&oversized)
            .send()
            .await
            .unwrap()
            .status(),
        413
    );
    let journal: Value =
        serde_json::from_slice(&fs::read(path.join("nonces.json")).unwrap()).unwrap();
    assert_eq!(journal["nonces"], json!({}));
    task.abort();
}

#[tokio::test]
async fn nonce_window_persists_and_fails_closed() {
    let dir = directory();
    let nonce = Uuid::new_v4();
    let db = Directory::open(dir.path()).unwrap();
    db.init_journal().unwrap();
    db.reserve(nonce, 100).unwrap();
    assert!(Directory::open(dir.path()).is_err());
    drop(db);
    let db = Directory::open(dir.path()).unwrap();
    db.init_journal().unwrap();
    assert!(db.reserve(nonce, 220).is_err());
    assert!(db.reserve(Uuid::new_v4(), 99).is_err());
    db.reserve(nonce, 221).unwrap();
    let mut nonces = serde_json::Map::new();
    for _ in 0..512 {
        nonces.insert(Uuid::new_v4().to_string(), json!(221));
    }
    publish(
        dir.path(),
        "nonces.json",
        &serde_json::to_vec(&json!({"last":221,"nonces":nonces})).unwrap(),
    );
    assert!(db.reserve(Uuid::new_v4(), 221).is_err());
    publish(dir.path(), "nonces.json", b"{");
    assert!(db.reserve(Uuid::new_v4(), 221).is_err());
}

#[tokio::test]
async fn credential_files_must_be_single_private_regular_files() {
    let dir = directory();
    let db = Directory::open(dir.path()).unwrap();
    publish(dir.path(), "secret", b"never disclosed");
    symlink("secret", dir.path().join("link")).unwrap();
    assert!(db.read("link", 4096).is_err());
    assert!(db.read("secret", 4).is_err());
    fs::hard_link(dir.path().join("secret"), dir.path().join("alias")).unwrap();
    assert!(db.read("secret", 4096).is_err());
    publish(dir.path(), "config.json", b"{}");
    fs::set_permissions(
        dir.path().join("config.json"),
        fs::Permissions::from_mode(0o644),
    )
    .unwrap();
    assert!(db.read("config.json", 4096).is_err());
}

#[tokio::test]
async fn tls_requires_bearer_and_fresh_signed_nonce_for_the_pinned_member() {
    let dir = directory();
    let path = dir.path();
    let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519).unwrap();
    let cert = rcgen::CertificateParams::new(vec!["127.0.0.1".into()])
        .unwrap()
        .self_signed(&key)
        .unwrap();
    publish(path, "cert.der", cert.der());
    publish(path, "key.der", &key.serialize_der());
    let token = "x".repeat(48);
    let signing = SwarmSigningKey::generate().unwrap();
    let swarm = "aa".repeat(32);
    let member = Uuid::new_v4();
    let node = signing.public_key_b64();
    let config = json!({"swarm_id":swarm,"member_id":member,"node_pubkey_b64":node,"governance_generation":0,"token":token});
    publish(path, "config.json", &serde_json::to_vec(&config).unwrap());
    let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("https://{}/renew", tcp.local_addr().unwrap());
    let task = tokio::spawn(serve(tcp, Directory::open(path).unwrap()));
    let client = reqwest::Client::builder()
        .no_proxy()
        .add_root_certificate(reqwest::Certificate::from_der(cert.der()).unwrap())
        .timeout(std::time::Duration::from_secs(3))
        .build()
        .unwrap();
    let now = Utc::now();
    let day = now.timestamp().div_euclid(86400) as u64;
    let payload = json!({"domain":"monarr.swarm.renewal.request.v1","swarm_id":swarm,
        "member_id":member,"previous_lease_id":null,"governance_generation":0,
        "epoch_day":day,"issued_at":now.timestamp(),"nonce":Uuid::new_v4()});
    let request = json!({"payload":payload,"signature":signing.sign_b64(&canonical_json_bytes(&payload).unwrap())});
    let submit = |token: &str, body: &Value| client.post(&url).bearer_auth(token).json(body).send();
    let anchor = Uuid::new_v4();
    // Opaque test signature placeholders. A relay never creates authority and
    // these fixtures cannot pass the independent receiving client's checks.
    let sig = WitnessSignature {
        signer_cert_id: Uuid::new_v4(),
        alg: AlgId::Ed25519V1,
        signature_b64: "fixture".into(),
    };
    let lease = SwarmStandingLease {
        proto_epoch: 1,
        alg: AlgId::Ed25519V1,
        swarm_id_hex: swarm.clone(),
        lease_id: Uuid::new_v4(),
        member_cert_id: member,
        cluster_anchor_cert_id: anchor,
        sponsor_cert_id: Some(anchor),
        standing_state: StandingState::Active,
        issued_at: now,
        expires_at: now + Duration::hours(1),
        operational_epoch_day: day,
        operational_epoch_rev: 0,
        sealed_epoch_psk_b64: None,
        witness_sigs: vec![sig.clone()],
    };
    let package = json!({"swarm_id":swarm,"membership":{"certificate":{"cert_id":member,"tree_depth":1,
        "cluster_anchor_cert_id":anchor,"parent_id":anchor,"lineage_path":[anchor],"member_ed25519_pubkey_b64":node,
        "capmail_commitment":"cc".repeat(32),"can_invite":false,"invite_quota":0,
        "issued_at":now,"expires_at":now+Duration::hours(2),"witness_sigs":[sig]}},
        "lease":lease.encode().unwrap(),"epoch_psk":STANDARD.encode([9;32]),"key_signatures":[sig],
        "epoch":{"swarm_id_hex":swarm,"day":day,"rev":0,"committed_cert_ids":[],"revealed_cert_ids":[],
            "epoch_beacon_hex":"ee".repeat(32),"issued_at":now,"quorum_sigs":[sig]}});
    let mut wrong_package = package.clone();
    wrong_package["membership"]["certificate"]["member_ed25519_pubkey_b64"] = json!("another");
    publish(
        path,
        "bundle.json",
        &serde_json::to_vec(&wrong_package).unwrap(),
    );
    assert_eq!(submit(&token, &request).await.unwrap().status(), 403);
    let good = serde_json::to_vec(&package).unwrap();
    publish(path, "bundle.json", &good);
    assert_eq!(submit("incorrect", &request).await.unwrap().status(), 403);
    let mut bad = request.clone();
    bad["payload"]["nonce"] = json!(Uuid::new_v4());
    assert_eq!(submit(&token, &bad).await.unwrap().status(), 403);
    assert_eq!(
        submit(&token, &json!({"x":"x".repeat(4096)}))
            .await
            .unwrap()
            .status(),
        413
    );
    let (a, b) = tokio::join!(submit(&token, &request), submit(&token, &request));
    let (a, b) = (a.unwrap(), b.unwrap());
    let (ok, replay) = if a.status() == 200 { (a, b) } else { (b, a) };
    assert_eq!(ok.status(), 200);
    assert_eq!(ok.headers()["cache-control"], "no-store");
    assert!(!ok.headers().contains_key("x-mycelium-epoch"));
    assert_eq!(ok.bytes().await.unwrap().as_ref(), good);
    assert_eq!(replay.status(), 403);
    assert!(replay.bytes().await.unwrap().is_empty());
    task.abort();
}

#[tokio::test]
async fn only_authenticated_governance_polls_receive_the_epoch_hint() {
    use super::{authority::Role, service::serve_role};
    use monarr_swarm_crypto::{
        governance::{GovernanceEpochCheckpoint, DOMAIN_GOV_CHECKPOINT},
        SigEnvelope,
    };
    let dir = directory();
    let path = dir.path();
    let tls = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519).unwrap();
    let cert = rcgen::CertificateParams::new(vec!["127.0.0.1".into()])
        .unwrap()
        .self_signed(&tls)
        .unwrap();
    publish(path, "cert.der", cert.der());
    publish(path, "key.der", &tls.serialize_der());
    let peer = |name: &str| {
        let tls = rcgen::generate_simple_self_signed(vec![name.into()]).unwrap();
        json!({"id":Uuid::new_v4(),"url":format!("https://{name}/approve"),
            "token":Uuid::new_v4().simple().to_string(),"tls_root_der":STANDARD.encode(tls.cert.der())})
    };
    let peers = json!({"witnesses":[peer("a.invalid"),peer("b.invalid")]});
    publish(path, "witnesses.json", &serde_json::to_vec(&peers).unwrap());
    let member = Uuid::new_v4();
    let signing = SwarmSigningKey::generate().unwrap();
    let swarm = "ab".repeat(32);
    let token = "z".repeat(48);
    let config = json!({"swarm_id":swarm,"member_id":member,"node_pubkey_b64":signing.public_key_b64(),
        "governance_generation":1,"token":token});
    publish(path, "config.json", &serde_json::to_vec(&config).unwrap());
    let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("https://{}/governance", tcp.local_addr().unwrap());
    let task = tokio::spawn(serve_role(
        tcp,
        Directory::open(path).unwrap(),
        Role::Coordinator,
    ));
    let client = reqwest::Client::builder()
        .no_proxy()
        .add_root_certificate(reqwest::Certificate::from_der(cert.der()).unwrap())
        .timeout(std::time::Duration::from_secs(3))
        .build()
        .unwrap();
    let submit = |token: &str, body: &Value| client.post(&url).bearer_auth(token).json(body).send();
    let now = Utc::now();
    let day = now.timestamp().div_euclid(86400);
    let root = SwarmSigningKey::generate().unwrap();
    let anchor = Uuid::new_v4();
    let checkpoint = GovernanceEpochCheckpoint {
        generation: 1,
        issued_at: now,
        epoch_month: now.format("%Y-%m").to_string(),
        active_root_pubkey_b64: root.public_key_b64(),
        active_supernode_cert_ids: vec![anchor, Uuid::new_v4(), Uuid::new_v4()],
        min_alg: AlgId::Ed25519V1,
        min_protocol_version: "1.0.0".into(),
        previous_min_protocol_version: None,
        announced_utc: None,
        sunset_utc: None,
        urgent_cve: false,
        urgent_cve_cosigs: vec![],
        trusted_zk_relay_domains: vec![],
    };
    let history = [SigEnvelope::sign(&root, DOMAIN_GOV_CHECKPOINT, &swarm, checkpoint).unwrap()];
    let expected = serde_json::to_vec(&history).unwrap();
    let sig = WitnessSignature {
        signer_cert_id: anchor,
        alg: AlgId::Ed25519V1,
        signature_b64: "fixture".into(),
    };
    let mut policy = json!({"swarm_id":swarm,"governance_generation":1,"governance":history,
        "certificate":{"cert_id":member,"tree_depth":1,"cluster_anchor_cert_id":anchor,
            "parent_id":anchor,"lineage_path":[anchor],"member_ed25519_pubkey_b64":signing.public_key_b64(),
            "capmail_commitment":"cc".repeat(32),"can_invite":false,"invite_quota":0,
            "issued_at":now,"expires_at":now+Duration::hours(2),"witness_sigs":[sig]},
        "epoch":{"swarm_id_hex":swarm,"day":day,"rev":7,"committed_cert_ids":[anchor],
            "revealed_cert_ids":[anchor],"epoch_beacon_hex":"ee".repeat(32),"issued_at":now,"quorum_sigs":[sig]},
        "epoch_psk":"must-never-be-returned"});
    let poll = || {
        let payload = json!({"domain":"monarr.swarm.governance.request.v1","swarm_id":swarm,
            "member_id":member,"previous_lease_id":null,"governance_generation":0,
            "epoch_day":day,"issued_at":now.timestamp(),"nonce":Uuid::new_v4()});
        json!({"payload":payload,"signature":signing.sign_b64(&canonical_json_bytes(&payload).unwrap())})
    };
    publish(path, "policy.json", &serde_json::to_vec(&policy).unwrap());
    let request = poll();
    let mut bad = poll();
    bad["payload"]["nonce"] = json!(Uuid::new_v4());
    for (auth, body) in [("wrong", &request), (token.as_str(), &bad)] {
        let denied = submit(auth, body).await.unwrap();
        assert_eq!(denied.status(), 403);
        assert!(!denied.headers().contains_key("x-mycelium-epoch"));
    }
    let ok = submit(&token, &request).await.unwrap();
    assert_eq!(ok.status(), 200);
    assert_eq!(ok.headers()["x-mycelium-epoch"], format!("{day}.7"));
    assert_eq!(ok.bytes().await.unwrap().as_ref(), expected);
    let replay = submit(&token, &request).await.unwrap();
    assert_eq!(replay.status(), 403);
    assert!(!replay.headers().contains_key("x-mycelium-epoch"));
    for invalid in [Some(json!("malformed")), None] {
        if let Some(value) = invalid {
            policy["epoch"] = value;
        } else {
            policy.as_object_mut().unwrap().remove("epoch");
        }
        publish(path, "policy.json", &serde_json::to_vec(&policy).unwrap());
        let ok = submit(&token, &poll()).await.unwrap();
        assert_eq!(ok.status(), 200);
        assert!(!ok.headers().contains_key("x-mycelium-epoch"));
        assert_eq!(ok.bytes().await.unwrap().as_ref(), expected);
    }
    task.abort();
}

#[tokio::test]
async fn rejected_epoch_does_not_consume_nonce_or_erase_the_durable_pin() {
    let dir = directory();
    let pin = |rev: u32, key: u8| {
        serde_json::from_value(json!({
        "member":"82dc1a64-7026-4b6a-84da-27b610584486","swarm":"bb".repeat(32),
        "binding":{"day":21100,"rev":rev,"epoch_digest":"aa".repeat(32),"key_digest":hex::encode([key;32])}
    })).unwrap()
    };
    let first = Directory::open(dir.path()).unwrap();
    first.init_journal().unwrap();
    first
        .reserve_at(Uuid::new_v4(), 80, Some(pin(1, 1)))
        .unwrap();
    drop(first);
    let restart = Directory::open(dir.path()).unwrap();
    let nonce = Uuid::new_v4();
    assert!(restart.reserve_at(nonce, 250, Some(pin(0, 7))).is_err());
    assert!(restart.reserve_at(nonce, 250, Some(pin(1, 9))).is_err());
    assert!(restart.reserve_at(nonce, 250, Some(pin(2, 1))).is_err());
    assert!(restart.reserve(nonce, 250).is_err());
    restart.reserve_at(nonce, 250, Some(pin(2, 2))).unwrap();
    assert!(restart.reserve_at(nonce, 250, Some(pin(2, 2))).is_err());
}

#[tokio::test]
async fn daily_lookup_tracks_local_utc_and_pins_input_through_release() {
    use super::service::epoch;
    let temp = directory();
    let dir = temp.path();
    let local = Directory::open(dir).unwrap();
    let swarm = "de".repeat(32);
    let at = chrono::DateTime::from_timestamp(21000 * 86400, 0).unwrap();
    let tomorrow = at + Duration::days(1);
    let policy = br#"{"epoch_source":"daily"}"#;
    let slot = |now: chrono::DateTime<Utc>, rev: u32| {
        let id = Uuid::new_v4();
        serde_json::to_vec(&json!({"epoch_psk":"example","epoch":{
            "swarm_id_hex":swarm,"day":now.timestamp()/86400,"rev":rev,
            "issued_at":now, "committed_cert_ids":[id],"revealed_cert_ids":[id],
            "epoch_beacon_hex":"ab".repeat(32),
            "quorum_sigs":[{"signer_cert_id":id,"alg":"ed25519-v1","signature_b64":"fixture"}]
        }}))
        .unwrap()
    };
    let name = "epoch-21000.json";
    let path = dir.join(name);
    publish(dir, "epoch-21001.json", &slot(tomorrow, 0));
    let hint = |now| epoch::current_hint(&local, policy, &swarm, now);
    assert_eq!(hint(at), None);
    assert_eq!(hint(tomorrow), Some((21001, 0)));
    assert!(epoch::read(&local, policy, at).is_err());
    publish(dir, name, &slot(at, 1));
    let first = epoch::read(&local, policy, at).unwrap().unwrap().pin();
    assert_eq!(hint(at), Some((21000, 1)));
    assert!(first.check(&local, at).is_some());
    assert!(first.check(&local, tomorrow).is_none());
    publish(dir, name, &slot(at, 2));
    assert!(first.check(&local, at).is_none());
    assert_eq!(hint(at), Some((21000, 2)));
    let second = epoch::read(&local, policy, at).unwrap().unwrap().pin();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(second.check(&local, at).is_none());
    assert_eq!(hint(at), None);
    fs::remove_file(&path).unwrap();
    assert!(second.check(&local, at).is_none());
    symlink("epoch-21001.json", &path).unwrap();
    assert!(epoch::read(&local, policy, at).is_err());
    fs::remove_file(&path).unwrap();
    fs::hard_link(dir.join("epoch-21001.json"), &path).unwrap();
    assert!(epoch::read(&local, policy, at).is_err());
    assert!(epoch::read(&local, policy, tomorrow).is_err());
    assert!(epoch::read(&local, br#"{"epoch_source":"../other"}"#, at).is_err());
    assert!(epoch::read(&local, br#"{}"#, at).unwrap().is_none());
}
