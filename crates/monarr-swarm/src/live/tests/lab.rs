//! Cross-host harness. All private material is synthetic and per run.
use super::*;
use std::fs;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::Path;

fn save(path: &str, bytes: &[u8]) {
    let mut file = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(path)
        .unwrap();
    file.write_all(bytes).unwrap();
}
fn governance() -> bool {
    std::env::var("LAB_GOVERNANCE").as_deref() == Ok("1")
}
fn epoch_hint() -> bool {
    std::env::var("LAB_EPOCH_HINT").as_deref() == Ok("1")
}
fn utc_rollover() -> bool {
    std::env::var("LAB_UTC_ROLLOVER").as_deref() == Ok("1")
}
fn guard() {
    assert_eq!(std::env::var("MYCELIUM_SYNTHETIC_LAB").as_deref(), Ok("1"));
    assert!(!(epoch_hint() && governance()));
    assert!(!utc_rollover() || epoch_hint());
}

// Restore an authentic, expired fixture at its recorded installation time.
// The worker, TLS peers, replay journals and all recovery checks use wall time.
async fn restore_yesterday(store: &Store<'_>, key: &SecretString, prior: &Value) {
    let raw = prior["lease"].as_str().unwrap();
    let lease = SwarmStandingLease::decode(raw).unwrap();
    let now = Utc::now();
    assert!(lease.expires_at < now);
    assert_eq!(
        lease.operational_epoch_day + 1,
        now.timestamp().div_euclid(86400) as u64
    );
    assert_eq!(lease.operational_epoch_rev, 7);
    store
        .swarm
        .install_renewal(prior, key, lease.issued_at, false)
        .await
        .unwrap();
    put(store, LEASE, raw).await;
    put(store, PSK, prior["epoch_psk"].as_str().unwrap()).await;
    assert!(store
        .swarm
        .install_renewal(prior, key, now, true)
        .await
        .is_err());
}

fn check_selected(bootstrap: &Value, lease: &SwarmStandingLease, key: &SecretString) {
    let today = Utc::now().timestamp().div_euclid(86400) as u64;
    assert_eq!(lease.operational_epoch_day, today);
    assert_eq!(lease.issued_at.timestamp().div_euclid(86400) as u64, today);
    assert_eq!(bootstrap["yesterday"]["epoch"]["day"], today - 1);
    assert!(bootstrap["yesterday"]["epoch_psk"] != key.expose_secret());
    let digest = blake3::hash(key.expose_secret().as_bytes());
    assert!(
        bootstrap["expected_keys"][lease.operational_epoch_rev as usize]
            == digest.to_hex().as_str()
    );
}
#[test]
#[ignore = "isolated two-machine rehearsal"]
fn member_key() {
    guard();
    let node = SwarmSigningKey::generate().unwrap();
    save("lab-member.der", node.pkcs8_der());
    save("lab-member.pub", node.public_key_b64().as_bytes());
}
#[tokio::test]
#[ignore = "isolated two-machine rehearsal"]
async fn authority() {
    guard();
    let pk = std::env::var("LAB_PUBLIC").unwrap();
    decode_ed25519_pubkey_b64(&pk).unwrap();
    let ip = std::env::var("LAB_ADDR")
        .unwrap()
        .parse::<std::net::IpAddr>()
        .unwrap();
    let (old, current, next) = renewal::tests::scheduled_grants(&pk);
    let expired = SwarmStandingLease::decode(old["lease"].as_str().unwrap()).unwrap();
    assert!(expired.expires_at < Utc::now());
    let token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    let config = json!({"swarm_id":expired.swarm_id_hex,"member_id":expired.member_cert_id,
        "node_pubkey_b64":pk,"governance_generation":0,"token":token});
    let rcgen::CertifiedKey { cert, signing_key } =
        rcgen::generate_simple_self_signed(vec![ip.to_string()]).unwrap();
    fs::DirBuilder::new().mode(0o700).create("issuer").unwrap();
    save("issuer/cert.der", cert.der());
    save("issuer/key.der", &signing_key.serialize_der());
    save("issuer/config.json", config.to_string().as_bytes());
    save("issuer/bundle.json", current.to_string().as_bytes());
    save("issuer/next.json", next.to_string().as_bytes());
    // This bootstrap contains a long-expired fixture token and HTTPS credentials.
    // The current lease and epoch key are available only from the relay.
    save(
        "bootstrap.json",
        json!({"old":{"lease":old["lease"],"swarm_id":old["swarm_id"],
        "membership":old["membership"]},"tls_root_der":STANDARD.encode(cert.der()),"token":token})
        .to_string()
        .as_bytes(),
    );
}
#[tokio::test]
#[ignore = "isolated two-machine rehearsal"]
async fn member_renew() {
    guard();
    let bootstrap: Value = serde_json::from_slice(&fs::read("bootstrap.json").unwrap()).unwrap();
    let address = std::env::var("LAB_RELAY")
        .unwrap()
        .parse::<SocketAddr>()
        .unwrap();
    if utc_rollover() {
        assert!(address.ip().is_loopback() && address.port() != 0);
    }
    let key = SecretString::new(STANDARD.encode(fs::read("lab-member.der").unwrap()));
    let m = module(Path::new("."));
    let backend = m.ensure_opened().await.unwrap();
    let store = Store {
        swarm: backend.swarm_db(),
        db: &Database::open(Path::new("./renew.db")).unwrap(),
        vault: &SecretVault::ephemeral(),
    };
    renewal::tests::pin_old(store.swarm, &bootstrap["old"], &key).await;
    put(&store, NODE, key.expose_secret()).await;
    if utc_rollover() {
        restore_yesterday(&store, &key, &bootstrap["yesterday"]).await;
    }
    let cancel = CancellationToken::new();
    let before = run(&m, &store, &cancel).await;
    assert_eq!(before["lease_standing"], "EXPIRED");
    assert_eq!(before["membership_renewal"]["state"], "source_missing");
    assert_eq!(store.read(PSK).await.unwrap().is_some(), utc_rollover());
    let mut config = json!({"url":format!("https://{address}/renew"),
        "tls_root_der":bootstrap["tls_root_der"],"token":Uuid::new_v4().simple().to_string()});
    put(&store, SOURCE, &config.to_string()).await;
    let denied = run(&m, &store, &cancel).await;
    assert_eq!(denied["membership_renewal"]["state"], "issuer_unavailable");
    assert!(!backend.has_live_transport());
    config["token"] = bootstrap["token"].clone();
    if governance() || epoch_hint() {
        config["sync_governance"] = json!(true);
    }
    put(&store, SOURCE, &config.to_string()).await;
    if governance() {
        let value = store.read(SOURCE).await.unwrap().unwrap();
        let source = Source::parse(&value).unwrap();
        let url = format!("https://{address}/governance");
        let probe = Source {
            url: &url,
            ..source
        };
        let renewal = store.swarm.renewal_request(&key).await.unwrap().unwrap();
        assert!(probe.request(renewal).await.is_err());
        let signed = store
            .swarm
            .signed_request(&key, renewal::POLL_DOMAIN)
            .await
            .unwrap()
            .unwrap();
        assert!(source.request(signed.clone()).await.is_err());
        let reply = probe.request(signed.clone()).await.unwrap();
        let history: Vec<renewal::governance::Checkpoint> =
            serde_json::from_str(reply.expose_secret()).unwrap();
        assert_eq!(history.len(), 1);
        assert!(probe.request(signed).await.is_err());
        assert!(!backend.has_live_transport());
    } else if bootstrap.get("peer").is_some() && (!epoch_hint() || utc_rollover()) {
        let request = store.swarm.renewal_request(&key).await.unwrap().unwrap();
        let value = store.read(SOURCE).await.unwrap().unwrap();
        let source = Source::parse(&value).unwrap();
        assert!(source.request(request.clone()).await.is_err());
        assert!(!backend.has_live_transport());
        if utc_rollover() {
            assert!(store.read(PENDING).await.unwrap().is_none());
            assert!(
                store.read(PSK).await.unwrap().unwrap().expose_secret()
                    == bootstrap["yesterday"]["epoch_psk"]
            );
            save(
                "rejected.json",
                request["payload"]["nonce"].to_string().as_bytes(),
            );
        } else {
            save("rejected.json", request.to_string().as_bytes());
        }
        wait_for_file("retry").await;
        // A new quorum cannot revive a failed, already consumed request.
        assert!(source.request(request).await.is_err());
    }
    let worker =
        m.run_membership_worker(store.db, store.vault, cancel.clone(), || async { Some(()) });
    let watch = async {
        let mut first = None;
        loop {
            // Promotion writes Vault before the worker publishes status.
            // Observe a single completed pass and release the guard before
            // doing any peer I/O. A mixed revision is a real test failure.
            let snapshot = {
                let _pass = m.renewal_lock.lock().await;
                let state = m.renewal_status.read().await.clone();
                if state.transport_ready {
                    let key = store.read(PSK).await.unwrap().unwrap();
                    let raw = store.read(LEASE).await.unwrap().unwrap();
                    let lease = SwarmStandingLease::decode(raw.expose_secret()).unwrap();
                    Some((state, key, lease))
                } else {
                    None
                }
            };
            if let Some((state, key, lease)) = snapshot {
                if utc_rollover() {
                    check_selected(&bootstrap, &lease, &key);
                }
                match (&first, lease.operational_epoch_rev) {
                    (None, 0) => {
                        let t = backend.live_transport_arc().unwrap();
                        if governance() {
                            assert_eq!(state.governance_generation, Some(1));
                            assert_eq!(lease.witness_sigs.len(), 3);
                        }
                        if epoch_hint() {
                            assert_eq!(state.governance_generation, Some(0));
                            assert_eq!(lease.witness_sigs.len(), 2);
                            assert_eq!((lease.expires_at - lease.issued_at).num_seconds(), 21600);
                            assert!(!lease.needs_renewal(Utc::now()));
                            // Poll the identical epoch once before the operator
                            // publishes revision 1. No fresh lease should be sought.
                            let same = run(&m, &store, &cancel).await;
                            assert_eq!(same["membership_renewal"]["state"], "current");
                            assert_eq!(
                                same["membership_renewal"]["last_attempt"],
                                json!(state.last_attempt)
                            );
                            assert!(Arc::ptr_eq(&t, &backend.live_transport_arc().unwrap()));
                        }
                        check_neighbor(&bootstrap, &t, 0).await;
                        first = Some((key, lease, t));
                        // The relay reserves a nonce before its final bundle
                        // recheck. Only the receiver can confirm installation.
                        if bootstrap.get("peer").is_none() {
                            save("renewal-v0.ready", b"1");
                        }
                    }
                    (Some((previous, old, listener)), 1) => {
                        assert_ne!(&key, previous);
                        assert_ne!(lease.lease_id, old.lease_id);
                        assert_eq!(
                            old.needs_renewal(Utc::now()),
                            !(governance() || epoch_hint())
                        );
                        if governance() {
                            assert_eq!(state.governance_generation, Some(2));
                            assert_eq!(lease.witness_sigs.len(), 2);
                        }
                        if epoch_hint() {
                            assert_eq!(state.governance_generation, Some(0));
                            assert_eq!(lease.witness_sigs.len(), 2);
                            assert!(old.member_cert_id == lease.member_cert_id);
                            assert!(old.swarm_id_hex == lease.swarm_id_hex);
                            assert_eq!(old.operational_epoch_day, lease.operational_epoch_day);
                            assert!(lease.issued_at > old.issued_at);
                            assert!(!lease.needs_renewal(Utc::now()));
                        }
                        assert!(Utc::now() < old.expires_at);
                        assert!(Arc::ptr_eq(
                            listener,
                            &backend.live_transport_arc().unwrap()
                        ));
                        check_neighbor(&bootstrap, listener, 1).await;
                        break;
                    }
                    _ => {}
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };
    tokio::select! {
        _=worker=>panic!("renewal worker exited"),
        _=watch=>{},
        _=tokio::time::sleep(Duration::from_secs(72))=>panic!("membership worker timed out ({})",m.renewal_status.read().await.state)
    }
    let after = m.dispatch("status", json!({}), None, None).await.unwrap();
    assert_eq!(after["membership_renewal"]["state"], "current");
    assert_eq!(after["lease_standing"], "ACTIVE");
    let retry = run(&m, &store, &cancel).await;
    assert_eq!(
        after["membership_renewal"]["last_attempt"],
        retry["membership_renewal"]["last_attempt"]
    );
    assert!(store.read(PENDING).await.unwrap().is_none());
    if utc_rollover() {
        let prior = &bootstrap["yesterday"];
        let at = SwarmStandingLease::decode(prior["lease"].as_str().unwrap())
            .unwrap()
            .issued_at;
        // Even at its own valid timestamp, yesterday can no longer replace
        // the committed renewal. Check both daily records and all revisions.
        assert!(store
            .swarm
            .install_renewal(prior, &key, at, true)
            .await
            .is_err());
        let rows: (i64, String) = store
            .swarm
            .call_conn(|c| {
                c.query_row(
                    "SELECT (SELECT COUNT(*) FROM swarm_operational_epochs), group_concat(rev, ',')
                         FROM (SELECT json_extract(capabilities_json,'$.renewal.rev') rev
                               FROM swarm_standing_leases ORDER BY julianday(issued_at))",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .map_err(database)
            })
            .await
            .unwrap();
        assert_eq!(rows, (2, "7,0,1".into()));
    }
    if bootstrap.get("peer").is_some() {
        application(&store, &bootstrap).await;
    }
    save(
        "membership-result.json",
        json!({"synthetic":true,"denied_wrong_token":true,
        "state_before":before["lease_standing"],"state_after":after["lease_standing"],
        "lease_ttl_secs":after["lease_ttl_secs"],"psk_ttl_secs":after["psk_ttl_secs"],
        "governance_generation":after["membership_renewal"]["governance_generation"],
        "transport_ready":true,"repeated_request":false,"mailbox_used":false,
        "renewed_before_expiry":true,"listener_preserved":true,"epoch_revision":1})
        .to_string()
        .as_bytes(),
    );
    cancel.cancel();
}

// The synthetic operator disappears before the workers start. Only expired
// enrollment and a time-limited authorization for each witness remain.
#[test]
#[ignore = "isolated multi-process issuance rehearsal"]
fn quorum_setup() {
    guard();
    let a = std::env::var("LAB_PUBLIC").unwrap();
    let b = std::env::var("LAB_OTHER_PUBLIC").unwrap();
    let mut fixtures = renewal::tests::two_members(&a, &b, governance(), utc_rollover());
    if governance() {
        save(
            "operator-revision.json",
            fixtures
                .next_revision
                .take()
                .unwrap()
                .to_string()
                .as_bytes(),
        );
    }
    if epoch_hint() {
        // Keep the entire admission policy fixed except for the signed
        // operational epoch and key. The regular half-life timer is hours away.
        for pair in &mut fixtures.policies {
            pair[0]["lease_seconds"] = json!(21600);
        }
    }
    if let Some(previous) = &fixtures.yesterday {
        for (pair, old) in fixtures.policies.iter_mut().zip(previous) {
            for policy in pair {
                policy["next_epoch"] =
                    json!({"epoch":policy["epoch"],"epoch_psk":policy["epoch_psk"]});
                policy["epoch"] = old["epoch"].clone();
                policy["epoch_psk"] = old["epoch_psk"].clone();
            }
        }
    }
    let public = [a, b];
    let mail = SwarmSigningKey::generate().unwrap().public_key_b64();
    let pins = ["12".repeat(32), "34".repeat(32)];
    for (i, public_key) in public.iter().enumerate() {
        let old = &fixtures.old[i];
        let peer = &fixtures.old[1 - i]["membership"]["certificate"];
        let member = &old["membership"]["certificate"];
        let pair = format!("pair{i}");
        fs::DirBuilder::new().mode(0o700).create(&pair).unwrap();
        let dir = format!("{pair}/offline");
        fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let authority = &fixtures.signers[3].key;
        let access = json!({
            "swarm_id":old["swarm_id"],"root_key":old["membership"]["genesis"]["payload"]["root_pubkey_b64"],
            "issuer_key":authority.public_key_b64(),"member_key":public_key,
            "profile_id":SwarmSigningKey::generate().unwrap().public_key_b64(),
            "server":"https://mail.example.test","server_key":mail,
            "scopes":[if i==0{"export"}else{"receive"}],
            "local_sha256":pins[i],"peer_sha256":pins[1-i],"governance_generation":fixtures.policies[i][1]["governance_generation"],
            "governance":fixtures.policies[i][1]["governance"]
        });
        save(&format!("{dir}/policy.json"), access.to_string().as_bytes());
        save(&format!("{dir}/issuer.pk8"), authority.pkcs8_der());
        for slot in 0..4 {
            let path = format!("{pair}/role{slot}");
            fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
            let rcgen::CertifiedKey { cert, signing_key } =
                rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
            let token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
            let cfg = json!({"swarm_id":old["swarm_id"],"member_id":member["cert_id"],
              "node_pubkey_b64":public_key,"governance_generation":fixtures.policies[i][0]["governance_generation"],"token":token});
            save(&format!("{path}/config.json"), cfg.to_string().as_bytes());
            save(&format!("{path}/cert.der"), cert.der());
            save(&format!("{path}/key.der"), &signing_key.serialize_der());
            save(
                &format!("{path}/policy.json"),
                fixtures.policies[i][0].to_string().as_bytes(),
            );
            save(
                &format!("{path}/next.json"),
                fixtures.policies[i][1].to_string().as_bytes(),
            );
            if slot == 0 {
                let mut bootstrap = json!({
                   "old":{"swarm_id":old["swarm_id"],"lease":old["lease"],"membership":old["membership"]},
                   "tls_root_der":STANDARD.encode(cert.der()),"token":token,
                   "peer":{"id":peer["cert_id"],"key":peer["member_ed25519_pubkey_b64"]}
                });
                if let Some(previous) = &fixtures.yesterday {
                    bootstrap["yesterday"] = previous[i].clone();
                    bootstrap["expected_keys"] = json!(fixtures.policies[i].each_ref().map(|p| {
                        blake3::hash(p["next_epoch"]["epoch_psk"].as_str().unwrap().as_bytes())
                            .to_hex()
                            .to_string()
                    }));
                }
                save(
                    &format!("{pair}/bootstrap.json"),
                    bootstrap.to_string().as_bytes(),
                );
            } else {
                let signer = &fixtures.signers[if governance() && slot == 3 { 4 } else { slot }];
                save(
                    &format!("{path}/identity.json"),
                    json!({"id":signer.cert.cert_id}).to_string().as_bytes(),
                );
                save(&format!("{path}/witness.der"), signer.key.pkcs8_der());
            }
        }
    }
}

async fn wait_for_file(name: &str) -> String {
    tokio::time::timeout(std::time::Duration::from_secs(18), async {
        loop {
            if let Ok(v) = fs::read_to_string(name) {
                if !v.is_empty() {
                    return v;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        }
    })
    .await
    .expect("local peer rendezvous timed out")
}

async fn check_neighbor(
    bootstrap: &Value,
    transport: &crate::peer_transport::SwarmPeerTransport,
    rev: u32,
) {
    let Some(peer) = bootstrap.get("peer") else {
        return;
    };
    let other = match std::env::var("LAB_PAIR").unwrap().as_str() {
        "0" => "../member1",
        "1" => "../member0",
        _ => panic!("invalid fixture index"),
    };
    let id = peer["id"].as_str().unwrap();
    if rev == 0 {
        transport
            .register_peer_pubkey(
                id,
                decode_ed25519_pubkey_b64(peer["key"].as_str().unwrap()).unwrap(),
            )
            .await
            .unwrap();
    }
    let addr = transport.local_addr().unwrap();
    assert!(addr.ip().is_loopback());
    save(".addr", addr.to_string().as_bytes());
    fs::rename(".addr", format!("addr{rev}")).unwrap();
    let remote = wait_for_file(&format!("{other}/addr{rev}"))
        .await
        .parse::<SocketAddr>()
        .unwrap();
    assert!(remote.ip().is_loopback());
    transport.lab_check_peer(remote, id, rev).await;
    save(&format!("verified{rev}"), b"1");
    wait_for_file(&format!("{other}/verified{rev}")).await;
}

// Exercise the separate standalone operator only with material created by
// this test harness. Never export the member signing key or the epoch PSK.
async fn application(store: &Store<'_>, bootstrap: &Value) {
    let pair = std::env::var("LAB_PAIR").unwrap();
    let mut membership = bootstrap["old"]["membership"].clone();
    let (id, proof): (String, String) = store
        .swarm
        .call_conn(|conn| {
            conn.query_row(
                "SELECT lease_id,json_extract(capabilities_json,'$.subnet_attestations')
            FROM swarm_standing_leases WHERE revoked_at IS NULL AND standing='ACTIVE'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(database)
        })
        .await
        .unwrap();
    let token = store.read(LEASE).await.unwrap().unwrap();
    let lease = SwarmStandingLease::decode(token.expose_secret()).unwrap();
    assert_eq!(lease.lease_id.to_string(), id);
    assert_eq!(lease.operational_epoch_rev, 1);
    membership["subnet_attestations"] = serde_json::from_str(&proof).unwrap();
    let app = json!({"mailbox":format!("member{pair}@mail.example.test"),"membership":membership});
    fs::DirBuilder::new()
        .mode(0o700)
        .create("application")
        .unwrap();
    save("application/request.json", app.to_string().as_bytes());
    save(
        "application/standing.scap",
        token.expose_secret().as_bytes(),
    );
}
