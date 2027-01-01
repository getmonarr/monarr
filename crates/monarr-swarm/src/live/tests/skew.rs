use super::*;
use chrono::Duration as Span;

async fn allow_room_before_midnight() {
    let left = 86_400 - Utc::now().timestamp().rem_euclid(86_400);
    if left < 12 {
        tokio::time::sleep(Duration::from_secs(left as u64 + 1)).await;
    }
}

async fn expired(store: &Store<'_>) -> (SecretString, renewal::tests::Lab, Value) {
    let node = SwarmSigningKey::generate().unwrap();
    let key = SecretString::new(STANDARD.encode(node.pkcs8_der()));
    put(store, NODE, key.expose_secret()).await;
    let lab = renewal::tests::Lab::for_member(Utc::now(), Some(&node.public_key_b64()));
    let old = Utc::now() - Span::hours(8);
    let prior = lab.grant(old, &lab.epoch(old, 0));
    renewal::tests::pin_old(store.swarm, &prior, &key).await;
    (key, lab, prior)
}

#[tokio::test]
async fn stale_pending_cannot_suppress_a_pinned_same_day_revision() {
    allow_room_before_midnight().await;
    let dir = tempfile::tempdir().unwrap();
    let m = module(dir.path());
    let backend = m.ensure_opened().await.unwrap();
    let store = Store {
        swarm: backend.swarm_db(),
        db: &Database::open(&dir.path().join("vault.db")).unwrap(),
        vault: &SecretVault::ephemeral(),
    };
    let (key, lab, _) = expired(&store).await;
    let cancel = CancellationToken::new();
    let now = Utc::now();
    let midnight = now.date_naive().and_hms_opt(0, 0, 0).unwrap().and_utc();
    let start = (now - Span::seconds(30)).max(midnight);
    let active = lab.grant(start, &lab.epoch(start, 0));
    let initial = exchange(&m, &store, &cancel, &active, async {}).await;
    let status = &initial["membership_renewal"];
    assert_eq!(status["state"], "current");
    let listener = backend.live_transport_arc().unwrap();
    let day = status["transport_epoch_day"].as_u64().unwrap();
    let newer = format!("{day}.1");

    // Stage a signed package, then rotate the source credential before
    // promotion. This package is no longer authorized by the vault stamp.
    let issued = Utc::now();
    let epoch = lab.epoch(issued, 1);
    let candidate = lab.grant(issued, &epoch);
    assert!(store
        .stage(
            &key,
            &SecretString::new(candidate.to_string()),
            store.snapshot().await.unwrap().stamp,
        )
        .await
        .unwrap());
    let pending = store.read(PENDING).await.unwrap().unwrap();
    for (hint, expected) in [
        (None, "pending_rejected"),
        (Some(format!("{day}.0")), "pending_rejected"),
        (Some(newer.clone()), "issuer_unavailable"),
    ] {
        let view = one_reply(
            &candidate,
            Some(&json!([])),
            hint.as_deref(),
            async {},
            async |config| {
                put(&store, SOURCE, &config.to_string()).await;
                run(&m, &store, &cancel).await
            },
        )
        .await;
        let status = &view["membership_renewal"];
        assert_eq!(status["state"], expected);
        assert_eq!(status["transport_ready"], true);
        assert_eq!(status["transport_epoch_revision"], 0);
        assert!(store.read(PENDING).await.unwrap().as_ref() == Some(&pending));
        for (slot, field) in [(LEASE, "lease"), (PSK, "epoch_psk")] {
            assert!(store.read(slot).await.unwrap().unwrap().expose_secret() == active[field]);
        }
    }

    // A working coordinator now supplies a separate, freshly verified lease.
    let fresh = lab.grant(Utc::now(), &epoch);
    assert!(fresh["lease"] != candidate["lease"]);
    let view = coordinator_replies(
        &fresh,
        Some(&json!([])),
        Some(&newer),
        true,
        async {},
        async |config| {
            put(&store, SOURCE, &config.to_string()).await;
            run(&m, &store, &cancel).await
        },
    )
    .await;
    let status = &view["membership_renewal"];
    assert_eq!(status["state"], "current");
    assert_eq!(status["transport_issuer_activated"], true);
    assert_eq!(status["transport_epoch_revision"], 1);
    assert!(Arc::ptr_eq(
        &listener,
        &backend.live_transport_arc().unwrap()
    ));
    assert!(store.read(PENDING).await.unwrap().is_none());
    for (slot, field) in [(LEASE, "lease"), (PSK, "epoch_psk")] {
        assert!(store.read(slot).await.unwrap().unwrap().expose_secret() == fresh[field]);
    }
    cancel.cancel();
}

#[tokio::test]
async fn one_https_response_from_a_fast_coordinator_recovers_an_expired_member() {
    allow_room_before_midnight().await;
    let dir = tempfile::tempdir().unwrap();
    let m = module(dir.path());
    let backend = m.ensure_opened().await.unwrap();
    let store = Store {
        swarm: backend.swarm_db(),
        db: &Database::open(&dir.path().join("vault.db")).unwrap(),
        vault: &SecretVault::ephemeral(),
    };
    let (key, lab, _) = expired(&store).await;
    let cancel = CancellationToken::new();
    let issued = Utc::now() + Span::seconds(2);
    let body = lab.grant(issued, &lab.epoch(issued, 0));
    assert!(store
        .swarm
        .install_renewal(&body, &key, Utc::now(), true)
        .await
        .is_err());
    let check = exchange(&m, &store, &cancel, &body, async {});
    let observe = async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(Utc::now() < issued);
        for slot in [PENDING, LEASE, PSK] {
            assert!(store.read(slot).await.unwrap().is_none());
        }
        assert!(!backend.has_live_transport());
    };
    let (status, ()) = tokio::join!(check, observe);
    assert!(Utc::now() >= issued);
    assert_eq!(status["membership_renewal"]["state"], "current");
    assert_eq!(status["membership_renewal"]["transport_ready"], true);
    assert_eq!(
        store.read(LEASE).await.unwrap().unwrap().expose_secret(),
        body["lease"].as_str().unwrap()
    );
    assert!(store.read(PENDING).await.unwrap().is_none());
    cancel.cancel();
}

#[tokio::test]
async fn skew_does_not_stage_a_replaced_or_invalid_grant() {
    allow_room_before_midnight().await;
    let dir = tempfile::tempdir().unwrap();
    let m = module(dir.path());
    let backend = m.ensure_opened().await.unwrap();
    let store = Store {
        swarm: backend.swarm_db(),
        db: &Database::open(&dir.path().join("vault.db")).unwrap(),
        vault: &SecretVault::ephemeral(),
    };
    let (_, lab, _) = expired(&store).await;
    for case in ["far", "cancel", "edited", "invalid"] {
        let cancel = CancellationToken::new();
        let issued = Utc::now() + Span::seconds(if case == "far" { 120 } else { 2 });
        let mut body = lab.grant(issued, &lab.epoch(issued, 0));
        if case == "invalid" {
            body["epoch_psk"] = json!(STANDARD.encode([9; 32]));
        }
        let (sent, replied) = tokio::sync::oneshot::channel();
        let check = exchange(&m, &store, &cancel, &body, async { sent.send(()).unwrap() });
        let change = async {
            replied.await.unwrap();
            tokio::time::sleep(Duration::from_millis(200)).await;
            match case {
                "cancel" => cancel.cancel(),
                "edited" => put(&store, SOURCE, "withdrawn").await,
                _ => {}
            }
        };
        let (status, ()) = tokio::join!(check, change);
        let state = &status["membership_renewal"]["state"];
        match case {
            "cancel" | "edited" => assert_eq!(state, "configuration_changed", "{case}"),
            _ => assert_eq!(state, "bundle_rejected", "{case}"),
        }
        if case == "far" || case == "cancel" {
            assert!(Utc::now() < issued);
        }
        for slot in [PENDING, LEASE, PSK] {
            assert!(store.read(slot).await.unwrap().is_none());
        }
        assert!(!backend.has_live_transport());
        cancel.cancel();
    }
}

#[cfg(unix)]
#[tokio::test]
async fn standalone_skew_reaches_the_issuer_only_after_verified_quorum_start() {
    allow_room_before_midnight().await;
    let dir = tempfile::tempdir().unwrap();
    let m = module(dir.path());
    let backend = m.ensure_opened().await.unwrap();
    let store = Store {
        swarm: backend.swarm_db(),
        db: &Database::open(&dir.path().join("vault.db")).unwrap(),
        vault: &SecretVault::ephemeral(),
    };
    let (key, lab, prior) = expired(&store).await;
    let lease = SecretString::new(prior["lease"].as_str().unwrap());
    let original = SwarmStandingLease::decode(lease.expose_secret())
        .unwrap()
        .lease_id;
    let issued = Utc::now() + Span::seconds(2);
    let body = lab.grant(issued, &lab.epoch(issued, 0));
    let stage = coordinator_replies(
        &body,
        Some(&json!([])),
        None,
        true,
        async {},
        async |coordinator| {
            let source = SecretString::new(
                json!({
                    "coordinator":coordinator,
                    "issuer":{"url":"https://127.0.0.1:1/profile", "token":"y".repeat(40),
                        "tls_root_der":"AQ=="}
                })
                .to_string(),
            );
            let mut stage = ProfileRenewalStage::Enrollment;
            let result = store
                .swarm
                .fetch_profile_successor_observed(
                    &source,
                    &key,
                    &SecretString::new("fixture"),
                    (&lease, None),
                    true,
                    (|| panic!("unchanged governance"), &mut stage),
                )
                .await;
            // This issuer is intentionally unavailable. The caller must
            // reach it with one /renew and leave the old enrollment intact.
            assert!(result.is_err());
            stage
        },
    )
    .await;
    assert_eq!(stage, ProfileRenewalStage::IssuerRequest);
    assert!(Utc::now() >= issued);
    let request = store.swarm.renewal_request(&key).await.unwrap().unwrap();
    assert_eq!(
        request["payload"]["previous_lease_id"],
        original.to_string()
    );
}
