//! Three independent memberships and four peer-specific applications.
//! The synthetic authority can stage two profiles on one UTC schedule.
use super::{authority, membership, TestAuthority};
use crate::{
    allocation::write_document, journal::Journal, local, mail_lab::synthetic_member, pair,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use chrono::Utc;
use monarr_storage::payload::guard_legacy_path;
use monarr_swarm::quorum::{PskRolloverOrchestrator, SupernodeSigner};
use monarr_swarm_crypto::{certs::SwarmStandingLease, SwarmSigningKey};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{collections::BTreeSet, env, fs, os::unix::fs::DirBuilderExt, path::Path};
use uuid::Uuid;

fn create(path: &Path) {
    guard_legacy_path(path).unwrap();
    fs::DirBuilder::new().mode(0o700).create(path).unwrap();
}

fn save(path: &Path, name: &str, bytes: &[u8]) {
    write_document(path, name, bytes, false).unwrap();
}

fn loopback_tls(path: &Path) {
    let rcgen::CertifiedKey { cert, signing_key } =
        rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
    save(path, "cert.der", cert.der());
    save(path, "key.der", &signing_key.serialize_der());
}

// Separate TLS identities for the three swarm-wide signers. Each has only
// the same signing identity as its two member-specific renewal processes.
pub(super) fn epoch_witnesses(root: &Path, network: &TestAuthority) {
    for slot in 1..=3 {
        let path = root.join(format!("epoch-witness{slot}"));
        let (key, cert) = &network.roster[slot];
        create(&path);
        loopback_tls(&path);
        save(&path, "witness.der", key.pkcs8_der());
        let config = json!({
            "id": cert.cert_id,
            "token": format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple()),
        });
        save(&path, "config.json", config.to_string().as_bytes());
    }
}

// Generate one set of epoch materials for the entire test swarm. Distinct
// profile directories must never result in different keys for one epoch.
fn schedule(root: &Path, network: &TestAuthority, midnight: bool) -> Value {
    let roster: Vec<_> = network
        .roster
        .iter()
        .map(|(_, cert)| cert.clone())
        .collect();
    let witnesses: Vec<_> = network.roster[1..4]
        .iter()
        .map(|(key, cert)| SupernodeSigner {
            key: key.clone(),
            cert: cert.clone(),
        })
        .collect();
    let mut operator =
        PskRolloverOrchestrator::new(network.genesis.swarm_id_hex().unwrap()).unwrap();
    let mut revision = |rev, at: chrono::DateTime<Utc>| {
        let material = operator
            .execute_rollover(
                at.timestamp().div_euclid(86400) as u64,
                rev,
                &roster,
                &witnesses,
                &BTreeSet::new(),
                at,
            )
            .unwrap();
        json!({"epoch": material.summary, "epoch_psk": STANDARD.encode(*material.psk)})
    };
    let mut initial = revision(1, network.now);
    // Stage later revisions outside every service directory. The operator
    // can announce them independently of both the lease and permit timers.
    // The two-member fixture also needs one independently staged revision
    // for recovery tests which run away from the real midnight boundary.
    let last_revision = if midnight { 2 } else { 5 };
    for rev in 2..=last_revision {
        save(
            root,
            &format!("operator-revision-{rev}.json"),
            revision(rev, network.now).to_string().as_bytes(),
        );
    }
    if midnight {
        let next = network
            .now
            .date_naive()
            .succ_opt()
            .unwrap()
            .and_hms_opt(0, 0, 0)
            .unwrap()
            .and_utc();
        initial["next_epoch"] = revision(0, next);
        assert_ne!(initial["epoch_psk"], initial["next_epoch"]["epoch_psk"]);
    }
    initial
}

// Keep each member's enrollment and original pair intact. The six-supernode
// genesis needs three independent witnesses. Only B gets an export permit.
fn renewal(
    root: &Path,
    network: &TestAuthority,
    request: &Value,
    lease: &SwarmStandingLease,
    mut issuer_policy: Value,
    handoff: Option<&[String; 4]>,
    schedule: &Value,
) {
    let member = &request["membership"];
    let now = network.now.timestamp();
    let mut policy = json!({
        "swarm_id": lease.swarm_id_hex, "genesis": member["genesis"],
        "governance_generation": 0, "governance": [],
        "certificate": member["certificate"], "subnet": {"V4": [8, 8, 8]},
        "valid_from": now, "valid_until": now + 28800, "lease_seconds": 10800
    });
    policy
        .as_object_mut()
        .unwrap()
        .extend(schedule.as_object().unwrap().clone());
    issuer_policy["mailbox"] = request["mailbox"].clone();
    issuer_policy["expires_at"] = json!(now + 28800);
    if let Some(tls) = handoff {
        issuer_policy["handoff"] = json!({"local_sha256": tls[2], "peer_sha256": tls[3]});
    }
    for (slot, name) in ["coordinator", "witness1", "witness2", "witness3", "issuer"]
        .into_iter()
        .enumerate()
    {
        let path = root.join(name);
        create(&path);
        loopback_tls(&path);
        let config = json!({
            "swarm_id": lease.swarm_id_hex, "member_id": lease.member_cert_id,
            "node_pubkey_b64": member["certificate"]["member_ed25519_pubkey_b64"],
            "governance_generation": 0,
            "token": format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple()),
        });
        save(&path, "config.json", config.to_string().as_bytes());
        if name == "issuer" {
            // The harness moves the offline key to the middle member's
            // issuer. C has its own test process for that same authority.
            if handoff.is_none() {
                save(&path, "issuer.pk8", network.roster[5].0.pkcs8_der());
            }
            save(&path, "policy.json", issuer_policy.to_string().as_bytes());
            continue;
        }
        save(&path, "policy.json", policy.to_string().as_bytes());
        if slot > 0 {
            let (signer, cert) = &network.roster[slot];
            let identity = json!({"id": cert.cert_id});
            save(&path, "identity.json", identity.to_string().as_bytes());
            save(&path, "witness.der", signer.pkcs8_der());
        }
    }
}

#[tokio::test]
#[ignore = "requires an empty private directory for a synthetic member handoff"]
async fn prepare() {
    assert_eq!(env::var("MYCELIUM_SYNTHETIC_LAB").as_deref(), Ok("1"));
    let root = env::current_dir().unwrap();
    guard_legacy_path(&root).unwrap();
    local::check_dir(&root, local::uid().unwrap(), false).unwrap();
    assert!(fs::read_dir(&root).unwrap().next().is_none());

    let mut network = authority();
    network.now = Utc::now();
    let midnight = env::var("MYCELIUM_HANDOFF_MIDNIGHT").as_deref() == Ok("1");
    let renewal_enabled = env::var("MYCELIUM_HANDOFF_RENEW").as_deref() == Ok("1");
    let epochs = if env::var("MYCELIUM_HANDOFF_EPOCH_QUORUM").as_deref() == Ok("1") {
        // Only the resident publisher and its independent signers may
        // create epoch material in this exercise, including tomorrow's key.
        assert!(midnight && renewal_enabled);
        epoch_witnesses(&root, &network);
        Some(json!({"epoch_source": "daily"}))
    } else {
        renewal_enabled.then(|| schedule(&root, &network, midnight))
    };
    let issuer = &network.roster[5].0;
    let server = "https://mail.example.test";
    let server_key = SwarmSigningKey::generate().unwrap().public_key_b64();
    // Each role gets exactly one direction and the other end's TLS pin.
    let roles = [
        ("sender", "export", 1usize),
        ("receiver", "receive", 0),
        ("relay", "export", 3),
        ("recipient", "receive", 2),
    ];
    let tls = roles.map(|(role, _, _)| {
        let path = root.join(format!("{role}-transport"));
        pair::initialize(&path).unwrap();
        hex::encode(Sha256::digest(fs::read(path.join("cert.der")).unwrap()))
    });
    // B uses the same membership, lease and profile for both relationships.
    // It gets a separate TLS identity for its outgoing offer.
    for (index, (name, edges)) in [("sender", 0..1), ("receiver", 1..3), ("recipient", 3..4)]
        .into_iter()
        .enumerate()
    {
        let path = root.join(name);
        create(&path);
        let profile_id = Journal::open(&path).unwrap().profile();
        let (mailbox, bearer) = synthetic_member(index);
        let (member, node, lease) = membership(&network, mailbox);
        let standing = lease.encode().unwrap();
        let request = json!({"mailbox": mailbox, "membership": member});
        let trust = json!({
            "swarm_id": lease.swarm_id_hex, "issuer_key": issuer.public_key_b64(),
            "server": server, "server_key": server_key, "mailbox": mailbox
        });
        save(&path, "member.pk8", node.pkcs8_der());
        save(&path, "standing.scap", standing.as_bytes());
        save(&path, "capmail-trust.json", trust.to_string().as_bytes());
        save(&path, "capmail.token", bearer.as_bytes());
        for edge in edges {
            let (role, scope, peer) = roles[edge];
            let policy = json!({
                "swarm_id": lease.swarm_id_hex, "issuer_key": issuer.public_key_b64(),
                "root_key": network.root.public_key_b64(), "governance_generation": 0,
                "server": server, "server_key": server_key,
                "member_key": node.public_key_b64(), "profile_id": profile_id,
                "local_sha256": tls[edge], "peer_sha256": tls[peer],
                "scopes": [scope, "reward"]
            });
            let operator = root.join(format!("{role}-authority"));
            let bundle = root.join(format!("{role}-application"));
            create(&operator);
            create(&bundle);
            if edge == 0 {
                save(&operator, "issuer.pk8", issuer.pkcs8_der());
            }
            save(&operator, "policy.json", policy.to_string().as_bytes());
            save(&bundle, "request.json", request.to_string().as_bytes());
            save(&bundle, "standing.scap", standing.as_bytes());
            if let Some(epochs) = &epochs {
                if role == "receiver" {
                    renewal(
                        &root,
                        &network,
                        &request,
                        &lease,
                        policy,
                        Some(&tls),
                        epochs,
                    );
                } else if role == "recipient" && midnight {
                    let other = root.join("recipient-renewal");
                    create(&other);
                    renewal(&other, &network, &request, &lease, policy, None, epochs);
                }
            }
        }
    }
}
