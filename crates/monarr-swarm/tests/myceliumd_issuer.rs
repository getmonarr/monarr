//! Exercise offline and online issuance with an ephemeral, self-contained test swarm.
//! Neither secrets nor mailbox identifiers enter command arguments.
#![cfg(unix)]
use chrono::{DateTime, Duration, Utc};
use monarr_swarm_crypto::{
    certs::{StandingState, SwarmMemberCert, SwarmStandingLease, SwarmSupernodeCert},
    generate_x25519_pubkey_b64,
    genesis::{GenesisSupernode, SwarmGenesis},
    governance::{GovernanceEpochCheckpoint, DOMAIN_GOV_CHECKPOINT},
    AlgId, SigEnvelope, SwarmSigningKey,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs;
use std::io::Write;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::process::Command;
use uuid::Uuid;

#[path = "support/profile_skew.rs"]
mod profile_skew;

const MAIL: &str = "test-application@mail.example.test";
fn key() -> SwarmSigningKey {
    SwarmSigningKey::generate().unwrap()
}

fn private(path: &Path, bytes: &[u8]) {
    fs::File::options()
        .write(true)
        .truncate(true)
        .create(true)
        .mode(0o600)
        .open(path)
        .unwrap()
        .write_all(bytes)
        .unwrap();
}

struct Fixture {
    issuer: SwarmSigningKey,
    root: SwarmSigningKey,
    policy: Value,
    request: Value,
    lease: SwarmStandingLease,
    member: SwarmSigningKey,
    roster: Vec<(SwarmSigningKey, SwarmSupernodeCert)>,
}

fn prepare(authority: &Path, bundle: &Path) -> Fixture {
    for dir in [authority, bundle] {
        fs::create_dir(dir).unwrap();
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let start = Utc::now();
    let genesis_time = DateTime::from_timestamp((start.timestamp() / 3600 - 1) * 3600, 0).unwrap();
    let mut roster = vec![];
    let mut genesis_nodes = vec![];
    for _ in 0..8 {
        let sk = key();
        let node = GenesisSupernode {
            cert_id: Uuid::new_v4(),
            ed25519_pubkey_b64: sk.public_key_b64(),
            x25519_pubkey_b64: generate_x25519_pubkey_b64().unwrap(),
            capmail_commitment: "ab".repeat(32),
            invite_quota: 5,
        };
        let cert = SwarmSupernodeCert::new_uniform(
            node.cert_id,
            node.ed25519_pubkey_b64.clone(),
            node.x25519_pubkey_b64.clone(),
            node.capmail_commitment.clone(),
            node.invite_quota,
            genesis_time,
        );
        roster.push((sk, cert));
        genesis_nodes.push(node);
    }
    let root = key();
    let genesis = SwarmGenesis::new(
        root.public_key_b64(),
        "af".repeat(32),
        genesis_time,
        genesis_nodes,
        vec![],
    )
    .unwrap();
    // SwarmGenesis::new sorts by certificate ID. Keep signer roles indexed
    // exactly like the signed genesis when constructing removal checkpoints.
    roster.sort_by_key(|(_, cert)| cert.cert_id);
    let swarm = genesis.swarm_id_hex().unwrap();
    let anchor = roster[0].1.cert_id;
    let member = key();
    let mut cert = SwarmMemberCert {
        cert_id: Uuid::new_v4(),
        tree_depth: 1,
        cluster_anchor_cert_id: anchor,
        parent_id: anchor,
        lineage_path: vec![anchor],
        member_ed25519_pubkey_b64: member.public_key_b64(),
        capmail_commitment: blake3::hash(MAIL.as_bytes()).to_hex().to_string(),
        can_invite: false,
        invite_quota: 0,
        issued_at: start - Duration::minutes(10),
        expires_at: start + Duration::days(30),
        witness_sigs: vec![],
    };
    cert.sign_witnesses(&swarm, &roster[1..4]).unwrap();
    let mut lease = SwarmStandingLease {
        proto_epoch: 1,
        alg: AlgId::Ed25519V1,
        swarm_id_hex: swarm.clone(),
        lease_id: Uuid::new_v4(),
        member_cert_id: cert.cert_id,
        cluster_anchor_cert_id: anchor,
        sponsor_cert_id: Some(anchor),
        standing_state: StandingState::Active,
        issued_at: start,
        expires_at: start + Duration::hours(3),
        operational_epoch_day: (start.timestamp() / 86400) as u64,
        operational_epoch_rev: 0,
        sealed_epoch_psk_b64: None,
        witness_sigs: vec![],
    };
    lease
        .sign_witnesses(&[&roster[2], &roster[3], &roster[4]])
        .unwrap();
    let attestations: Vec<_> = [2, 3, 5]
        .into_iter()
        .map(|index| {
            SigEnvelope::sign(
                &roster[index].0,
                "monarr.swarm.subnet_attestation.v1",
                &swarm,
                json!({"member_cert_id":cert.cert_id,"lease_id":lease.lease_id,
                    "subnet":{"V4":[8,8,8]}}),
            )
            .unwrap()
        })
        .collect();
    let issuer = roster.pop().unwrap().0;
    let policy = json!({"swarm_id":swarm,"root_key":root.public_key_b64(),"issuer_key":issuer.public_key_b64(),
        "member_key":member.public_key_b64(),"profile_id":key().public_key_b64(),
        "server":"https://mail.example.test","server_key":key().public_key_b64(),
        "scopes":["receive","export"],"peer_sha256":"12".repeat(32),
        "local_sha256":"34".repeat(32),"governance_generation":0});
    let request = json!({"mailbox":MAIL,"membership":{"genesis":genesis.sign_genesis(&root).unwrap(),
        "certificate":cert,"subnet_attestations":attestations}});
    private(
        &authority.join("policy.json"),
        policy.to_string().as_bytes(),
    );
    private(&authority.join("issuer.pk8"), issuer.pkcs8_der());
    private(&bundle.join("request.json"), request.to_string().as_bytes());
    private(
        &bundle.join("standing.scap"),
        lease.encode().unwrap().as_bytes(),
    );
    Fixture {
        issuer,
        root,
        policy,
        request,
        lease,
        member,
        roster,
    }
}

fn issue(authority: &Path, bundle: &Path, execute: bool, success: bool) -> Value {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_myceliumd"));
    cmd.arg("issue-access")
        .arg("--authority")
        .arg(authority)
        .arg("--bundle")
        .arg(bundle);
    if execute {
        cmd.arg("--execute");
    }
    let output = cmd.output().unwrap();
    for stream in [&output.stdout, &output.stderr] {
        let text = String::from_utf8_lossy(stream);
        assert!(!text.contains(MAIL) && !text.contains("scap1") && !text.contains("member_key"));
    }
    assert_eq!(output.status.success(), success, "{output:?}");
    if success {
        serde_json::from_slice(&output.stdout).unwrap()
    } else {
        Value::Null
    }
}

// Decode using the same typed payload required by the runtime verifier.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Access {
    profile_id: String,
    member_id: String,
    member_key: String,
    lease_id: String,
    server: String,
    server_key: String,
    scopes: Vec<String>,
    peer_sha256: Option<String>,
}

#[test]
fn offline_issuance_checks_roster_quorum_and_scope_without_replacing_keys_or_outputs() {
    let dir = tempfile::tempdir().unwrap();
    let authority = dir.path().join("authority");
    let bundle = dir.path().join("bundle");
    let Fixture {
        issuer,
        policy,
        request,
        ..
    } = prepare(&authority, &bundle);
    let out = bundle.join("capmail.json");
    assert_eq!(issue(&authority, &bundle, false, true)["signed"], false);
    assert!(!out.exists());
    let key_file = authority.join("issuer.pk8");
    let replacement = key();
    private(&key_file, replacement.pkcs8_der());
    issue(&authority, &bundle, true, false);
    assert_eq!(fs::read(&key_file).unwrap(), replacement.pkcs8_der());
    let mut foreign = policy.clone();
    foreign["issuer_key"] = json!(replacement.public_key_b64());
    private(
        &authority.join("policy.json"),
        foreign.to_string().as_bytes(),
    );
    issue(&authority, &bundle, true, false);
    private(&key_file, issuer.pkcs8_der());
    for (field, invalid) in [
        ("member_key", json!(key().public_key_b64())),
        ("profile_id", policy["member_key"].clone()),
        ("scopes", json!(["admin"])),
        ("peer_sha256", Value::Null),
        ("local_sha256", Value::Null),
        ("local_sha256", policy["peer_sha256"].clone()),
        ("governance_generation", Value::Null),
        ("server", json!("http://localhost")),
        ("root_key", json!(key().public_key_b64())),
    ] {
        let mut modified = policy.clone();
        modified[field] = invalid;
        private(
            &authority.join("policy.json"),
            modified.to_string().as_bytes(),
        );
        issue(&authority, &bundle, true, false);
    }
    private(
        &authority.join("policy.json"),
        policy.to_string().as_bytes(),
    );
    let mut wrong = request.clone();
    wrong["mailbox"] = json!("another@mail.example.test");
    private(&bundle.join("request.json"), wrong.to_string().as_bytes());
    issue(&authority, &bundle, true, false);
    let mut incomplete = request.clone();
    incomplete["membership"]["subnet_attestations"] = json!([]);
    private(
        &bundle.join("request.json"),
        incomplete.to_string().as_bytes(),
    );
    issue(&authority, &bundle, true, false);
    private(&bundle.join("request.json"), request.to_string().as_bytes());
    fs::set_permissions(&key_file, fs::Permissions::from_mode(0o644)).unwrap();
    issue(&authority, &bundle, true, false);
    fs::set_permissions(&key_file, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(!out.exists());
    assert_eq!(issue(&authority, &bundle, true, true)["signed"], true);
    let original = fs::read(&out).unwrap();
    let config: Value = serde_json::from_slice(&original).unwrap();
    assert_eq!(fs::metadata(&out).unwrap().mode() & 0o777, 0o600);
    assert_eq!(config["mailbox"], MAIL);
    assert_eq!(config["membership"], request["membership"]);
    assert_eq!(config["issuer_key"], policy["issuer_key"]);
    let access: SigEnvelope<Access> = serde_json::from_value(config["access"].clone()).unwrap();
    access
        .verify(
            &issuer.public_key_bytes(),
            "monarr.mycelium.profile-access.v1",
            policy["swarm_id"].as_str().unwrap(),
        )
        .unwrap();
    assert_eq!(access.payload.profile_id, policy["profile_id"]);
    assert_eq!(access.payload.member_key, policy["member_key"]);
    assert_eq!(access.payload.peer_sha256.unwrap(), policy["peer_sha256"]);
    let permit = &config["transport_permit"];
    assert_eq!(permit["local_sha256"], policy["local_sha256"]);
    assert_eq!(permit["peer_sha256"], policy["peer_sha256"]);
    assert_eq!(permit["governance_generation"], 0);
    assert_eq!(permit["receive"], true);
    assert_eq!(permit["export"], true);
    assert!(permit["expires_at"].as_i64().unwrap() <= Utc::now().timestamp() + 3600);
    for key in [
        "member_id",
        "member_key",
        "profile_id",
        "mailbox",
        "lease_id",
        "swarm_id",
        "server",
    ] {
        assert!(permit.get(key).is_none());
    }
    issue(&authority, &bundle, true, false);
    assert_eq!(fs::read(out).unwrap(), original);
    assert_eq!(fs::read(key_file).unwrap(), issuer.pkcs8_der());
}

impl Fixture {
    fn checkpoint(
        &self,
        generation: u64,
        issued_at: DateTime<Utc>,
        remove: Option<usize>,
    ) -> Value {
        let genesis: SigEnvelope<SwarmGenesis> =
            serde_json::from_value(self.request["membership"]["genesis"].clone()).unwrap();
        let active_supernode_cert_ids = genesis
            .payload
            .supernodes
            .iter()
            .enumerate()
            .filter_map(|(i, node)| (Some(i) != remove).then_some(node.cert_id))
            .collect();
        let cp = GovernanceEpochCheckpoint {
            generation,
            epoch_month: issued_at.format("%Y-%m").to_string(),
            issued_at,
            active_root_pubkey_b64: self.root.public_key_b64(),
            active_supernode_cert_ids,
            min_alg: AlgId::Ed25519V1,
            min_protocol_version: "1.0.0".into(),
            previous_min_protocol_version: None,
            announced_utc: None,
            sunset_utc: None,
            urgent_cve: false,
            urgent_cve_cosigs: vec![],
            trusted_zk_relay_domains: vec![],
        };
        json!(SigEnvelope::sign(
            &self.root,
            DOMAIN_GOV_CHECKPOINT,
            &self.lease.swarm_id_hex,
            cp
        )
        .unwrap())
    }
}

#[test]
fn offline_profile_uses_operator_signed_history_for_authority_and_transport_generation() {
    let temp = tempfile::tempdir().unwrap();
    let authority = temp.path().join("authority");
    let bundle = temp.path().join("bundle");
    let fixture = prepare(&authority, &bundle);
    let out = bundle.join("capmail.json");
    let issued = fixture.lease.issued_at;
    let first = fixture.checkpoint(1, issued - Duration::minutes(5), None);
    let second = |index| fixture.checkpoint(2, issued - Duration::minutes(1), Some(index));
    // Two shared witnesses plus one distinct signer for each artifact allow
    // each removal to invalidate exactly one approval. The certificate predates
    // both checkpoints, while the lease was issued after the latest one.
    let approved = json!([first, second(6)]);
    let mut policy = fixture.policy.clone();
    policy["governance_generation"] = json!(2);
    policy["governance"] = approved.clone();
    let provision = |policy: &Value| {
        private(
            &authority.join("policy.json"),
            policy.to_string().as_bytes(),
        )
    };
    let reject = |policy: &Value| {
        provision(policy);
        issue(&authority, &bundle, true, false);
        assert!(!out.exists());
    };

    // An applicant cannot override its operator's pinned history.
    for in_membership in [false, true] {
        let mut applicant = fixture.request.clone();
        if in_membership {
            applicant["membership"]["governance"] = approved.clone();
        } else {
            applicant["governance"] = approved.clone();
        }
        private(
            &bundle.join("request.json"),
            applicant.to_string().as_bytes(),
        );
        reject(&policy);
    }
    private(
        &bundle.join("request.json"),
        fixture.request.to_string().as_bytes(),
    );

    // The operator cannot paste an apparently valid active roster over the
    // root's signed removal of the issuer.
    let mut altered = approved.clone();
    altered[1]["signature_b64"] = second(7)["signature_b64"].clone();
    for history in [
        json!([first, second(7)]), // issuer removed
        json!([first, second(1)]), // only the member certificate loses quorum
        json!([first, second(4)]), // only the lease loses quorum
        json!([first, second(5)]), // only the subnet attestations lose quorum
        json!([first, second(0)]), // anchor removed
        json!([
            first,
            fixture.checkpoint(2, issued + Duration::minutes(1), Some(6))
        ]),
        json!([second(6), first]),
        json!([first]),
        json!([]),
        altered,
    ] {
        let mut bad = policy.clone();
        bad["governance"] = history;
        reject(&bad);
    }
    for generation in [json!(0), json!(1), json!(3), Value::Null] {
        let mut bad = policy.clone();
        bad["governance_generation"] = generation;
        reject(&bad);
    }
    let mut rewards = policy.clone();
    rewards["scopes"] = json!(["reward"]);
    for name in ["peer_sha256", "local_sha256", "governance_generation"] {
        rewards.as_object_mut().unwrap().remove(name);
    }
    reject(&rewards);
    let mut genesis_rewards = rewards.clone();
    genesis_rewards
        .as_object_mut()
        .unwrap()
        .remove("governance");
    provision(&genesis_rewards);
    issue(&authority, &bundle, false, true);
    rewards["governance_generation"] = json!(2);
    provision(&rewards);
    issue(&authority, &bundle, false, true);
    assert!(!out.exists());

    provision(&policy);
    issue(&authority, &bundle, false, true);
    assert!(!out.exists());
    issue(&authority, &bundle, true, true);
    let original = fs::read(&out).unwrap();
    let config: Value = serde_json::from_slice(&original).unwrap();
    assert_eq!(config["transport_permit"]["governance_generation"], 2);
    assert_eq!(config["membership"], fixture.request["membership"]);
    assert!(config.get("governance").is_none());
    let envelope: SigEnvelope<Access> = serde_json::from_value(config["access"].clone()).unwrap();
    envelope
        .verify(
            &fixture.issuer.public_key_bytes(),
            "monarr.mycelium.profile-access.v1",
            &fixture.lease.swarm_id_hex,
        )
        .unwrap();
    assert_eq!(
        envelope.payload.lease_id,
        fixture.lease.lease_id.to_string()
    );
    policy["governance"] = json!([first, second(7)]);
    provision(&policy);
    issue(&authority, &bundle, true, false);
    assert_eq!(fs::read(&out).unwrap(), original);
}

#[test]
fn offline_profile_limits_operator_history_without_truncating_it() {
    let temp = tempfile::tempdir().unwrap();
    let authority = temp.path().join("authority");
    let bundle = temp.path().join("bundle");
    let fixture = prepare(&authority, &bundle);
    let mut policy = fixture.policy.clone();
    let start = fixture.lease.issued_at - Duration::minutes(2);
    let history: Vec<_> = (1..=65)
        .map(|n| fixture.checkpoint(n, start + Duration::seconds(n as i64), None))
        .collect();
    let path = authority.join("policy.json");
    for (count, success) in [(64, true), (65, false)] {
        policy["governance_generation"] = json!(count);
        policy["governance"] = json!(&history[..count]);
        let body = serde_json::to_vec(&policy).unwrap();
        private(&path, &body);
        issue(&authority, &bundle, false, success);
    }
    // A valid small approval padded beyond the policy file limit must
    // also be refused, even though its parsed envelope is within bounds.
    let mut padded = serde_json::to_vec(&fixture.policy).unwrap();
    padded.resize(256 * 1024 + 1, b' ');
    private(&path, &padded);
    issue(&authority, &bundle, true, false);
    assert!(!bundle.join("capmail.json").exists());
}
