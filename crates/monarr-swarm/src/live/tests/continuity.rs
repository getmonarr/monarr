use super::*;
use chrono::Duration as Span;

fn assert_transport_held(view: &Value) {
    let status = &view["membership_renewal"];
    assert_eq!(view["peer_transport_available"], false);
    assert_eq!(status["transport_ready"], false);
    for field in [
        "transport_epoch_day",
        "transport_epoch_revision",
        "transport_governance_generation",
        "transport_key_bound",
        "transport_lease_issued_at",
        "transport_lease_expires_at",
        "transport_issuer_activated",
    ] {
        assert_eq!(status.get(field), Some(&Value::Null), "{field}");
    }
}

#[tokio::test]
async fn status_rechecks_live_transport_without_retiring_it_or_exposing_credentials() {
    let dir = tempfile::tempdir().unwrap();
    let m = module(dir.path());
    let backend = m.ensure_opened().await.unwrap();
    let store = Store {
        swarm: backend.swarm_db(),
        db: &Database::open(&dir.path().join("vault.db")).unwrap(),
        vault: &SecretVault::ephemeral(),
    };
    let (key, body) = renewal::tests::enrolled(store.swarm).await;
    put(&store, NODE, key.expose_secret()).await;
    let cancel = CancellationToken::new();
    let installed = exchange(&m, &store, &cancel, &body, async {}).await;
    let lease = SwarmStandingLease::decode(body["lease"].as_str().unwrap()).unwrap();
    let listener = backend.live_transport_arc().unwrap();
    let stored = store.swarm;
    let fingerprint = stored
        .call_conn(|c| {
            c.query_row(
                "SELECT checkpoint_sha256 FROM swarm_governance_epochs WHERE epoch_num=0",
                [],
                |r| r.get::<_, String>(0),
            )
            .map_err(database)
        })
        .await
        .unwrap();
    let read = |action| m.dispatch(action, json!({}), None, None);
    for view in [
        installed,
        read("standing").await.unwrap(),
        read("diagnostics").await.unwrap(),
    ] {
        let status = &view["membership_renewal"];
        assert_eq!(view["peer_transport_available"], true);
        assert_eq!(status["transport_epoch_day"], lease.operational_epoch_day);
        assert_eq!(status["transport_epoch_revision"], 0);
        assert_eq!(status["transport_governance_generation"], 0);
        assert_eq!(status["transport_key_bound"], true);
        assert_eq!(status["transport_issuer_activated"], true);
        assert_eq!(status["transport_lease_issued_at"], json!(lease.issued_at));
        assert_eq!(
            status["transport_lease_expires_at"],
            json!(lease.expires_at)
        );
        assert!(!status.to_string().contains(&lease.lease_id.to_string()));
        assert!(status.get("last_issuer_lease").is_none());
        let raw = view.to_string();
        for value in [
            body["lease"].as_str().unwrap(),
            body["epoch_psk"].as_str().unwrap(),
            &fingerprint,
        ] {
            assert!(!raw.contains(value));
        }
    }
    // An altered checkpoint can have the same generation and positive TTLs.
    // Observing it holds the report but must not mutate the live listener.
    stored.call_conn(|c| {
        c.execute("UPDATE swarm_governance_epochs SET checkpoint_sha256=lower(hex(randomblob(32))) WHERE epoch_num=0", []).map_err(database)?;
        Ok(())
    }).await.unwrap();
    let bad = read("status").await.unwrap();
    assert_eq!(bad["lease_standing"], "ACTIVE");
    assert_transport_held(&bad);
    stored
        .call_conn(move |c| {
            c.execute(
                "UPDATE swarm_governance_epochs SET checkpoint_sha256=?1 WHERE epoch_num=0",
                [fingerprint],
            )
            .map_err(database)?;
            Ok(())
        })
        .await
        .unwrap();
    assert_eq!(
        read("status").await.unwrap()["peer_transport_available"],
        true
    );
    listener.hold_membership();
    assert!(backend.has_live_transport());
    assert!(m.renewal_status.read().await.transport_ready);
    assert_transport_held(&read("status").await.unwrap());
    cancel.cancel();
}

#[tokio::test]
async fn revision_zero_legacy_transport_remains_usable_without_proving_key_binding() {
    let dir = tempfile::tempdir().unwrap();
    let m = module(dir.path());
    let backend = m.ensure_opened().await.unwrap();
    let store = Store {
        swarm: backend.swarm_db(),
        db: &Database::open(&dir.path().join("vault.db")).unwrap(),
        vault: &SecretVault::ephemeral(),
    };
    let (key, body) = renewal::tests::enrolled(store.swarm).await;
    put(&store, NODE, key.expose_secret()).await;
    let cancel = CancellationToken::new();
    let first = exchange(&m, &store, &cancel, &body, async {}).await;
    assert_eq!(first["membership_renewal"]["transport_key_bound"], true);
    let listener = backend.live_transport_arc().unwrap();

    // Merely opening a valid pair, including after a process restart,
    // cannot prove an automatic issuer request by this process.
    m.renewal_status.write().await.last_issuer_lease = None;
    let reopened = run(&m, &store, &cancel).await;
    assert_eq!(reopened["membership_renewal"]["transport_key_bound"], true);
    assert_eq!(
        reopened["membership_renewal"]["transport_issuer_activated"],
        false
    );

    // Model the pre-upgrade, unbound metadata while preserving the valid
    // signed lease and the existing reader. Revision zero alone is ambiguous.
    store.swarm.call_conn(|c| {
        c.execute("UPDATE swarm_standing_leases SET capabilities_json=json_remove(capabilities_json,'$.renewal')", []).map_err(database)?;
        Ok(())
    }).await.unwrap();
    let legacy = run(&m, &store, &cancel).await;
    assert_eq!(legacy["lease_standing"], "ACTIVE");
    assert_eq!(legacy["peer_transport_available"], true);
    let status = &legacy["membership_renewal"];
    assert_eq!(status["state"], "current");
    assert_eq!(status["transport_epoch_revision"], 0);
    assert_eq!(status["transport_key_bound"], false);
    assert_eq!(status["transport_issuer_activated"], false);
    assert!(Arc::ptr_eq(
        &listener,
        &backend.live_transport_arc().unwrap()
    ));
    cancel.cancel();
}

#[tokio::test]
async fn membership_views_hide_stale_readiness_during_promotion() {
    let dir = tempfile::tempdir().unwrap();
    let m = module(dir.path());
    let backend = m.ensure_opened().await.unwrap();
    let db = backend.swarm_db();
    let (key, body) = renewal::tests::enrolled(db).await;

    // Pause after the standing commit but before the worker publishes its
    // result. Cover both first activation and a previously healthy cache.
    let pass = m.renewal_lock.lock().await;
    db.install_renewal(&body, &key, Utc::now(), false)
        .await
        .unwrap();
    for previous in [false, true] {
        if previous {
            *m.renewal_status.write().await = RenewalStatus {
                checked_at: Some(Utc::now()),
                state: "current",
                transport_ready: true,
                governance_generation: Some(1),
                ..Default::default()
            };
        }
        for action in ["status", "standing", "diagnostics"] {
            let view = tokio::time::timeout(
                Duration::from_secs(5),
                m.dispatch(action, json!({}), None, None),
            )
            .await
            .expect("dashboard must not wait on the issuer")
            .unwrap();
            let renewal = &view["membership_renewal"];
            assert_eq!(renewal["state"], "renewing");
            assert_eq!(renewal.get("governance_generation"), Some(&Value::Null));
            assert_transport_held(&view);
            if action != "diagnostics" {
                assert_eq!(view["lease_standing"], "ACTIVE");
                assert_eq!(view["standing_state"], 1);
                assert_eq!(view["standing_label"], "Renewing membership");
                assert_eq!(view["obligations"].is_array(), action == "standing");
            }
        }
    }
    let mut status = m.renewal_status.write().await;
    assert_eq!(status.governance_generation, Some(1));
    status.governance_generation = Some(2);
    status.state = "activation_held";
    status.transport_ready = false;
    drop(status);
    drop(pass);
    let after = m.dispatch("status", json!({}), None, None).await.unwrap();
    assert_eq!(after["membership_renewal"]["governance_generation"], 2);
    assert_eq!(after["standing_label"], "Peer credentials unavailable");
}

// Exercise the bridge credential lifecycle without starting any HTTP loop.
// The signed mailbox protocol and recipient binding are tested in the bridge.
#[tokio::test]
async fn capmail_holds_with_bad_vault_or_signer_but_recovers_through_expired_standing() {
    let dir = tempfile::tempdir().unwrap();
    let m = module(dir.path());
    let backend = m.ensure_opened().await.unwrap();
    let store = Store {
        swarm: backend.swarm_db(),
        db: &Database::open(&dir.path().join("vault.db")).unwrap(),
        vault: &SecretVault::ephemeral(),
    };
    let now = Utc::now();
    let node = SwarmSigningKey::generate().unwrap();
    let key = SecretString::new(STANDARD.encode(node.pkcs8_der()));
    let lab = renewal::tests::Lab::for_member(now, Some(&node.public_key_b64()));
    let old = now - Span::hours(8);
    let expired = lab.grant(old, &lab.epoch(old, 0));
    renewal::tests::pin_old(store.swarm, &expired, &key).await;
    let cancel = CancellationToken::new();
    let mailbox = SecretString::new("mbx_lifecycle");
    let bridge = Arc::new(
        SwarmCapmailBridge::new(
            SwarmCapmailConfig {
                server_url: "https://mail.example.test".into(),
                address: "fixture@mail.example.test".into(),
                peers: vec![],
                p2p_advertise: None,
                poll_secs: 60,
                beacon_interval_secs: 120,
                allow_private_endpoints: false,
            },
            expired["swarm_id"].as_str().unwrap().into(),
            expired["membership"]["certificate"]["cert_id"]
                .as_str()
                .unwrap()
                .into(),
            node,
            mailbox.clone(),
            store.swarm.clone(),
            backend.catalog_db().clone(),
            m.paths(),
            m.config(),
        )
        .unwrap(),
    );
    m.attach_capmail_bridge(bridge.clone()).await;
    put(&store, NODE, key.expose_secret()).await;
    put(&store, LEASE, expired["lease"].as_str().unwrap()).await;
    put(&store, PSK, expired["epoch_psk"].as_str().unwrap()).await;
    let stamp = store.snapshot().await.unwrap().stamp;
    put(&store, MAILBOX, mailbox.expose_secret()).await;
    assert_eq!(store.snapshot().await.unwrap().stamp, stamp);
    let status = run(&m, &store, &cancel).await;
    assert_eq!(status["lease_standing"], "EXPIRED");
    assert!(bridge.has_token() && !backend.has_live_transport());

    // Both the direct activation and worker paths must clear the prior
    // token when a node key disappears or cannot be decoded or matched.
    let wrong = SwarmSigningKey::generate().unwrap();
    let other_key = SecretString::new(STANDARD.encode(wrong.pkcs8_der()));
    let invalid = SecretString::new("invalid PKCS#8");
    for replacement in [None, Some(&invalid), Some(&other_key)] {
        let _ = m
            .try_start_live_services(replacement, Some(&mailbox), None, None, cancel.clone())
            .await;
        assert!(!bridge.has_token());
        run(&m, &store, &cancel).await;
        assert!(bridge.has_token());
        if let Some(value) = replacement {
            put(&store, NODE, value.expose_secret()).await;
        } else {
            assert!(store.db.delete_vault_secret(NODE).await.unwrap());
        }
        run(&m, &store, &cancel).await;
        assert!(!bridge.has_token());
        put(&store, NODE, key.expose_secret()).await;
        run(&m, &store, &cancel).await;
        assert!(bridge.has_token());
    }

    // A failed Vault read, failure to open the node key, or an unreadable
    // mailbox slot must all invalidate the previously accepted token.
    let closed = Database::open(&dir.path().join("closed.db")).unwrap();
    closed.close_for_shutdown().await.unwrap();
    m.reconcile_membership(&closed, store.vault, cancel.clone())
        .await;
    assert!(!bridge.has_token());
    run(&m, &store, &cancel).await;
    assert!(bridge.has_token());
    m.reconcile_membership(store.db, &SecretVault::ephemeral(), cancel.clone())
        .await;
    assert!(!bridge.has_token());
    run(&m, &store, &cancel).await;
    assert!(bridge.has_token());
    let (cipher, nonce) = SecretVault::ephemeral()
        .seal(MAILBOX, "mbx_changed")
        .unwrap();
    store
        .db
        .upsert_vault_secret(MAILBOX, &cipher, &nonce, MAILBOX, "")
        .await
        .unwrap();
    run(&m, &store, &cancel).await;
    assert!(!bridge.has_token());
    put(&store, MAILBOX, mailbox.expose_secret()).await;
    run(&m, &store, &cancel).await;
    assert!(bridge.has_token());
    assert!(store.db.delete_vault_secret(MAILBOX).await.unwrap());
    run(&m, &store, &cancel).await;
    assert!(!bridge.has_token());
    put(&store, MAILBOX, mailbox.expose_secret()).await;
    run(&m, &store, &cancel).await;
    assert!(bridge.has_token());

    // Even an operator who changes the stored key and Vault together has
    // not changed the existing bridge's signer. It must remain withdrawn.
    let pk = wrong.public_key_b64();
    store
        .swarm
        .call_conn(move |c| {
            c.execute(
                "UPDATE swarm_identity SET node_pubkey_b64=?1 WHERE singleton=1",
                [pk],
            )
            .map_err(database)?;
            Ok(())
        })
        .await
        .unwrap();
    put(&store, NODE, other_key.expose_secret()).await;
    m.reconcile_membership(store.db, store.vault, cancel.clone())
        .await;
    assert!(!bridge.has_token());
    cancel.cancel();
}

// A peer observes a connection attempt only when the membership gate admits it.
// Drop the test socket immediately. No peer can authenticate or send payload.
async fn check_gate(listener: &SwarmPeerTransport, probe: &tokio::net::TcpListener, ready: bool) {
    let ih = "55".repeat(20);
    let digest = "66".repeat(32);
    let attempt = listener.fetch_metainfo_from_peers(&ih, &digest);
    tokio::time::timeout(Duration::from_secs(3), async {
        if ready {
            let (result, ()) = tokio::join!(attempt, async {
                let (stream, _) = probe.accept().await.unwrap();
                drop(stream);
            });
            assert!(result.is_err());
        } else {
            assert!(matches!(attempt.await, Err(MonarrError::Policy(_))));
        }
    })
    .await
    .unwrap();
}

async fn outage(
    m: &SwarmModule,
    store: &Store<'_>,
    cancel: &CancellationToken,
    during: impl std::future::Future<Output = ()>,
) -> Value {
    // Drop the HTTPS socket at the first opportunity to simulate an issuer outage.
    let unreachable = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let config = json!({"url": format!("https://{}/renew", unreachable.local_addr().unwrap()),
        "token": Uuid::new_v4().simple().to_string()});
    put(store, SOURCE, &config.to_string()).await;
    let (offline, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(run(m, store, cancel), async {
            let socket = unreachable.accept().await.unwrap();
            during.await;
            drop(socket);
        })
    })
    .await
    .unwrap();
    offline
}

#[tokio::test]
async fn due_member_survives_issuer_failure_but_respects_vault_withdrawal() {
    // Stay on one UTC day and leave room for a valid lease already past half-life.
    let day_seconds = Utc::now().timestamp().rem_euclid(86400);
    if !(30..86390).contains(&day_seconds) {
        tokio::time::sleep(Duration::from_secs(
            (30 - day_seconds).rem_euclid(86400) as u64
        ))
        .await;
    }
    let dir = tempfile::tempdir().unwrap();
    let m = module(dir.path());
    let backend = m.ensure_opened().await.unwrap();
    let store = Store {
        swarm: backend.swarm_db(),
        db: &Database::open(&dir.path().join("vault.db")).unwrap(),
        vault: &SecretVault::ephemeral(),
    };
    let now = Utc::now();
    let node = SwarmSigningKey::generate().unwrap();
    let key = SecretString::new(STANDARD.encode(node.pkcs8_der()));
    put(&store, NODE, key.expose_secret()).await;
    let lab = renewal::tests::Lab::for_member(now, Some(&node.public_key_b64()));
    let old = now - Span::hours(8);
    let expired = lab.grant(old, &lab.epoch(old, 0));
    renewal::tests::pin_old(store.swarm, &expired, &key).await;
    let start = now - Span::seconds(30);
    let due = lab.timed_grant(start, &lab.epoch(start, 0), Some(60));
    let replacement = lab.grant(now, &lab.epoch(now, 1));
    let cancel = CancellationToken::new();
    store
        .stage(
            &key,
            &SecretString::new(due.to_string()),
            store.snapshot().await.unwrap().stamp,
        )
        .await
        .unwrap();
    let current = run(&m, &store, &cancel).await;
    assert_eq!(current["lease_standing"], "ACTIVE");
    assert_eq!(current["membership_renewal"]["state"], "source_missing");
    assert_eq!(current["membership_renewal"]["transport_ready"], true);
    let listener = backend.live_transport_arc().unwrap();
    let probe = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    listener
        .register_peer_addr(probe.local_addr().unwrap())
        .await;

    let offline = outage(&m, &store, &cancel, async {
        let during = m.dispatch("status", json!({}), None, None).await.unwrap();
        assert!(backend.has_live_transport());
        assert_transport_held(&during);
        assert_eq!(during["membership_renewal"]["state"], "renewing");
    })
    .await;
    assert_eq!(offline["membership_renewal"]["state"], "issuer_unavailable");
    assert_eq!(offline["membership_renewal"]["transport_ready"], true);
    assert_eq!(offline["peer_transport_available"], true);
    check_gate(&listener, &probe, true).await;

    let withdrawn = outage(&m, &store, &cancel, async {
        assert!(store.db.delete_vault_secret(NODE).await.unwrap());
    })
    .await;
    assert_eq!(
        withdrawn["membership_renewal"]["state"],
        "configuration_changed"
    );
    assert_transport_held(&withdrawn);
    check_gate(&listener, &probe, false).await;
    put(&store, NODE, key.expose_secret()).await;

    let mut invalid = replacement.clone();
    invalid["epoch_psk"] = json!(STANDARD.encode([9; 32]));
    let rejected = exchange(&m, &store, &cancel, &invalid, async {}).await;
    assert_eq!(rejected["membership_renewal"]["state"], "bundle_rejected");
    assert_eq!(rejected["membership_renewal"]["transport_ready"], true);
    assert!(store.read(PENDING).await.unwrap().is_none());
    check_gate(&listener, &probe, true).await;

    let changed = exchange(&m, &store, &cancel, &replacement, async {
        assert!(store.db.delete_vault_secret(SOURCE).await.unwrap());
    })
    .await;
    assert_eq!(
        changed["membership_renewal"]["state"],
        "configuration_changed"
    );
    assert_eq!(changed["membership_renewal"]["transport_ready"], true);
    assert_eq!(changed["membership_renewal"]["source_configured"], false);
    assert_eq!(
        store.read(LEASE).await.unwrap().unwrap().expose_secret(),
        due["lease"]
    );
    assert_eq!(
        store.read(PSK).await.unwrap().unwrap().expose_secret(),
        due["epoch_psk"]
    );
    check_gate(&listener, &probe, true).await;

    // A replacement in flight cannot overwrite an operator's change of credential.
    let held = exchange(&m, &store, &cancel, &replacement, async {
        assert!(store.db.delete_vault_secret(PSK).await.unwrap());
    })
    .await;
    assert_eq!(held["membership_renewal"]["state"], "configuration_changed");
    assert_eq!(held["membership_renewal"]["transport_ready"], false);
    assert!(store.read(PENDING).await.unwrap().is_none());
    assert!(store.read(PSK).await.unwrap().is_none());
    check_gate(&listener, &probe, false).await;

    let recovered = exchange(&m, &store, &cancel, &replacement, async {}).await;
    assert_eq!(recovered["membership_renewal"]["state"], "current");
    assert_eq!(recovered["membership_renewal"]["transport_ready"], true);
    assert_eq!(
        recovered["membership_renewal"]["transport_epoch_revision"],
        1
    );
    assert!(Arc::ptr_eq(
        &listener,
        &backend.live_transport_arc().unwrap()
    ));
    assert_eq!(
        store.read(LEASE).await.unwrap().unwrap().expose_secret(),
        replacement["lease"]
    );
    assert_eq!(
        store.read(PSK).await.unwrap().unwrap().expose_secret(),
        replacement["epoch_psk"]
    );
    check_gate(&listener, &probe, true).await;
    // A prior, authentically signed but expired bearer cannot reactivate
    // the listener even while the database records a newer, healthy lease.
    assert!(store.db.delete_vault_secret(SOURCE).await.unwrap());
    put(&store, LEASE, expired["lease"].as_str().unwrap()).await;
    let stale = run(&m, &store, &cancel).await;
    assert_eq!(stale["membership_renewal"]["state"], "source_missing");
    assert_eq!(stale["membership_renewal"]["transport_ready"], false);
    check_gate(&listener, &probe, false).await;
    cancel.cancel();
}

#[tokio::test]
async fn withdrawn_source_rejects_pending_after_restart_on_either_side_of_commit() {
    for committed in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("vault.db");
        let vault = SecretVault::ephemeral();
        let source = json!({"url":"https://127.0.0.1:1/renew",
            "token": Uuid::new_v4().simple().to_string()})
        .to_string();
        let (key, package) = {
            let m = module(dir.path());
            let backend = m.ensure_opened().await.unwrap();
            let store = Store {
                swarm: backend.swarm_db(),
                db: &Database::open(&db_path).unwrap(),
                vault: &vault,
            };
            let (key, body) = renewal::tests::enrolled(store.swarm).await;
            put(&store, NODE, key.expose_secret()).await;
            put(&store, SOURCE, &source).await;
            let package = SecretString::new(body.to_string());
            let stamp = store.snapshot().await.unwrap().stamp;
            assert!(store.stage(&key, &package, stamp).await.unwrap());
            if committed {
                store
                    .swarm
                    .install_renewal(&body, &key, Utc::now(), false)
                    .await
                    .unwrap();
            }
            assert!(store.db.delete_vault_secret(SOURCE).await.unwrap());
            m.shutdown_graceful(Duration::from_secs(2)).await;
            (key, package)
        };

        // Open fresh connections. The service must not resurrect the
        // old staged grant, even when its metadata has already committed.
        let m = module(dir.path());
        let backend = m.ensure_opened().await.unwrap();
        let store = Store {
            swarm: backend.swarm_db(),
            db: &Database::open(&db_path).unwrap(),
            vault: &vault,
        };
        let cancel = CancellationToken::new();
        let held = run(&m, &store, &cancel).await;
        assert_eq!(held["membership_renewal"]["state"], "pending_rejected");
        assert_eq!(held["membership_renewal"]["transport_ready"], false);
        assert!(store.read(LEASE).await.unwrap().is_none());
        assert!(store.read(PSK).await.unwrap().is_none());

        // Re-importing identical cleartext does not revive the old decision.
        put(&store, SOURCE, &source).await;
        assert!(store.promote(&key).await.is_err());
        assert!(store.read(LEASE).await.unwrap().is_none());
        assert!(store.read(PSK).await.unwrap().is_none());
        let stamp = store.snapshot().await.unwrap().stamp;
        assert!(store.stage(&key, &package, stamp).await.unwrap());
        let restored = run(&m, &store, &cancel).await;
        assert_eq!(restored["membership_renewal"]["state"], "current");
        assert_eq!(restored["membership_renewal"]["transport_ready"], true);
        assert!(store.read(PENDING).await.unwrap().is_none());
        cancel.cancel();
    }
}

#[tokio::test]
async fn pending_and_stage_require_exact_vault_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let m = module(dir.path());
    let backend = m.ensure_opened().await.unwrap();
    let store = Store {
        swarm: backend.swarm_db(),
        db: &Database::open(&dir.path().join("vault.db")).unwrap(),
        vault: &SecretVault::ephemeral(),
    };
    let (key, body) = renewal::tests::enrolled(store.swarm).await;
    let package = SecretString::new(body.to_string());
    put(&store, NODE, key.expose_secret()).await;
    put(&store, SOURCE, "prior source").await;
    put(&store, LEASE, "prior lease").await;
    put(&store, PSK, "prior key").await;
    put(&store, PENDING, package.expose_secret()).await;
    assert!(store.promote(&key).await.is_err());
    for name in [SOURCE, NODE, LEASE, PSK] {
        let original = store.read(name).await.unwrap().unwrap();
        let stamp = store.snapshot().await.unwrap().stamp;
        assert!(store.stage(&key, &package, stamp).await.unwrap());
        assert!(store.db.delete_vault_secret(name).await.unwrap());
        assert!(store.promote(&key).await.is_err());
        assert!(store.read(name).await.unwrap().is_none());
        put(&store, name, original.expose_secret()).await;
        assert!(store.promote(&key).await.is_err());
        assert!(!store.stage(&key, &package, stamp).await.unwrap());
        assert_eq!(
            store.read(LEASE).await.unwrap().unwrap().expose_secret(),
            "prior lease"
        );
        assert_eq!(
            store.read(PSK).await.unwrap().unwrap().expose_secret(),
            "prior key"
        );
    }
}
