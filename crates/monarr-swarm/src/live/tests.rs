use super::*;
use base64::engine::general_purpose::STANDARD;
use monarr_swarm_crypto::decode_ed25519_pubkey_b64;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

fn module(path: &std::path::Path) -> SwarmModule {
    SwarmModule::new(
        SwarmConfig {
            enabled: true,
            data_dir: path.join("member"),
            listen_addr: "127.0.0.1:0".into(),
            ..Default::default()
        },
        EventBus::default(),
    )
}
async fn put(store: &Store<'_>, slot: &str, val: &str) {
    let (cipher, nonce) = store.vault.seal(slot, val).unwrap();
    store
        .db
        .upsert_vault_secret(slot, &cipher, &nonce, slot, "")
        .await
        .unwrap();
}
async fn run(m: &SwarmModule, store: &Store<'_>, cancel: &CancellationToken) -> Value {
    m.reconcile_membership(store.db, store.vault, cancel.clone())
        .await;
    m.dispatch("status", json!({}), None, None).await.unwrap()
}
// Pause after authentication to exercise operator changes during the HTTPS request.
async fn exchange(
    m: &SwarmModule,
    store: &Store<'_>,
    cancel: &CancellationToken,
    body: &Value,
    during: impl std::future::Future<Output = ()>,
) -> Value {
    exchange_endpoint(m, store, cancel, body, None, during).await
}

async fn exchange_endpoint(
    m: &SwarmModule,
    store: &Store<'_>,
    cancel: &CancellationToken,
    body: &Value,
    history: Option<&Value>,
    during: impl std::future::Future<Output = ()>,
) -> Value {
    one_reply(body, history, None, during, async |config| {
        put(store, SOURCE, &config.to_string()).await;
        let after = run(m, store, cancel).await;
        assert!(!after
            .to_string()
            .contains(config["token"].as_str().unwrap()));
        after
    })
    .await
}

async fn one_reply<T>(
    body: &Value,
    history: Option<&Value>,
    hint: Option<&str>,
    during: impl std::future::Future<Output = ()>,
    pass: impl AsyncFnOnce(Value) -> T,
) -> T {
    coordinator_replies(body, history, hint, false, during, pass).await
}

async fn coordinator_replies<T>(
    body: &Value,
    history: Option<&Value>,
    hint: Option<&str>,
    renew_after_history: bool,
    during: impl std::future::Future<Output = ()>,
    pass: impl AsyncFnOnce(Value) -> T,
) -> T {
    let node = &body["membership"]["certificate"]["member_ed25519_pubkey_b64"];
    decode_ed25519_pubkey_b64(node.as_str().unwrap()).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("https://{}/renew", listener.local_addr().unwrap());
    let rcgen::CertifiedKey { cert, signing_key } =
        rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()]).unwrap();
    let secret = Uuid::new_v4().simple().to_string();
    let config = json!({"url":url,"sync_governance":history.is_some(),"token":secret,"tls_root_der":STANDARD.encode(cert.der())});
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let tls = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![cert.der().clone()],
            rustls::pki_types::PrivatePkcs8KeyDer::from(signing_key.serialize_der()).into(),
        )
        .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls));
    let mut during = Some(during);
    let mut reply = async |socket, history: Option<&Value>| {
        let stream = acceptor.accept(socket).await.unwrap();
        let mut reader = BufReader::new(stream);
        let mut length = None;
        let mut auth = false;
        let mut start_line = String::new();
        reader.read_line(&mut start_line).await.unwrap();
        assert_eq!(
            start_line.trim(),
            if history.is_some() {
                "POST /governance HTTP/1.1"
            } else {
                "POST /renew HTTP/1.1"
            }
        );
        loop {
            let mut line = String::new();
            assert!(reader.read_line(&mut line).await.unwrap() > 0);
            if line == "\r\n" {
                break;
            }
            if let Some(len) = line.strip_prefix("content-length: ") {
                length = Some(len.trim().parse::<usize>().unwrap());
            }
            if line.trim() == format!("authorization: Bearer {secret}") {
                auth = true;
            }
        }
        assert!(auth);
        let mut payload = vec![0; length.unwrap()];
        reader.read_exact(&mut payload).await.unwrap();
        let request: Value = serde_json::from_slice(&payload).unwrap();
        let cert = &body["membership"]["certificate"];
        let verify = if history.is_some() {
            renewal::verify_governance_request
        } else {
            renewal::verify_renewal_request
        };
        verify(
            &request,
            cert["member_ed25519_pubkey_b64"].as_str().unwrap(),
            body["swarm_id"].as_str().unwrap(),
            cert["cert_id"].as_str().unwrap(),
            0,
            Utc::now(),
        )
        .unwrap();
        assert!(!String::from_utf8_lossy(&payload).contains("scap1."));
        if let Some(f) = during.take() {
            f.await;
        }
        let reply = history.unwrap_or(body).to_string();
        let mut stream = reader.into_inner();
        let header = hint
            .map(|h| format!("X-Mycelium-Epoch: {h}\r\n"))
            .unwrap_or_default();
        stream.write_all(format!("HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\n{header}Content-Length: {}\r\n\r\n{}",reply.len(),reply).as_bytes()).await.unwrap();
        stream.shutdown().await.unwrap();
    };
    let serve = async {
        let last = if renew_after_history {
            assert!(history.is_some());
            reply(listener.accept().await.unwrap().0, history).await;
            None
        } else {
            history
        };
        let (socket, _) = listener.accept().await.unwrap();
        // No repeated /renew can succeed.
        drop(listener);
        reply(socket, last).await;
    };
    let (after, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(pass(config), serve)
    })
    .await
    .unwrap();
    after
}

#[tokio::test]
async fn expired_member_recovers_over_https_without_mailbox_or_restart() {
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
    let initial = run(&m, &store, &cancel).await;
    assert_eq!(initial["lease_standing"], "EXPIRED");
    assert_eq!(initial["membership_renewal"]["state"], "source_missing");
    assert!(!backend.has_live_transport());
    let after = exchange(&m, &store, &cancel, &body, async {}).await;
    assert_eq!(after["membership_renewal"]["state"], "current");
    assert_eq!(after["lease_standing"], "ACTIVE");
    assert!(after["psk_ttl_secs"].as_u64().unwrap() > 0);
    assert_eq!(after["membership_renewal"]["transport_ready"], true);
    let listener = backend.live_transport_arc().unwrap();
    let again = run(&m, &store, &cancel).await;
    assert_eq!(
        after["membership_renewal"]["last_attempt"],
        again["membership_renewal"]["last_attempt"]
    );
    assert!(Arc::ptr_eq(
        &listener,
        &backend.live_transport_arc().unwrap()
    ));
    assert!(!again.to_string().contains("scap1."));
    let active = store.read(LEASE).await.unwrap().unwrap();
    let lease = SwarmStandingLease::decode(active.expose_secret()).unwrap();
    assert!(!renewal_due(Some(&active), true, lease.issued_at));
    assert!(renewal_due(
        Some(&active),
        true,
        lease.issued_at + (lease.expires_at - lease.issued_at) / 2
    ));
    assert!(renewal_due(Some(&active), true, lease.expires_at));
    cancel.cancel();
}

#[tokio::test]
async fn recover_pending_on_either_side_of_commit_and_hold_wrong_key() {
    for committed in [false, true] {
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
        let mut wrong = body.clone();
        wrong["epoch_psk"] = json!(STANDARD.encode([7; 32]));
        assert!(store
            .stage(
                &key,
                &SecretString::new(wrong.to_string()),
                store.snapshot().await.unwrap().stamp
            )
            .await
            .is_err());
        assert!(store.read(PENDING).await.unwrap().is_none());
        store
            .stage(
                &key,
                &SecretString::new(body.to_string()),
                store.snapshot().await.unwrap().stamp,
            )
            .await
            .unwrap();
        if committed {
            store
                .swarm
                .install_renewal(&body, &key, Utc::now(), false)
                .await
                .unwrap();
        }
        assert!(store.read(LEASE).await.unwrap().is_none());
        let cancel = CancellationToken::new();
        let after = run(&m, &store, &cancel).await;
        assert_eq!(after["membership_renewal"]["state"], "current_no_source");
        assert_eq!(after["membership_renewal"]["transport_ready"], true);
        assert!(store.read(PENDING).await.unwrap().is_none());
        assert_eq!(
            store.read(LEASE).await.unwrap().unwrap().expose_secret(),
            body["lease"]
        );
        assert_eq!(
            store.read(PSK).await.unwrap().unwrap().expose_secret(),
            body["epoch_psk"]
        );
        put(&store, PSK, wrong["epoch_psk"].as_str().unwrap()).await;
        let held = run(&m, &store, &cancel).await;
        assert_eq!(held["membership_renewal"]["transport_ready"], false);
        assert_eq!(held["standing_label"], "Peer credentials unavailable");
        cancel.cancel();
    }
}

#[test]
fn reject_ambiguous_routes_and_cross_use_of_mail_or_lease_tokens() {
    let token = "x".repeat(34);
    for url in [
        "http://localhost/",
        "https://alice@invalid/",
        "https://example.org/?token=z",
        "https://example.org/#a",
    ] {
        assert!(Source::parse(&SecretString::new(
            json!({"url":url,"token":token}).to_string()
        ))
        .is_err());
    }
    for prefix in ["cap1.", "scap1.", "svch1."] {
        assert!(Source::parse(&SecretString::new(
            json!({"url":"https://example.org","token":format!("{prefix}{token}")}).to_string()
        ))
        .is_err());
    }
}

mod continuity;
mod epoch;
mod skew;

#[cfg(unix)]
mod lab;

#[tokio::test]
async fn bad_governance_delivery_does_not_replace_a_current_grant() {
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
    let initial = exchange(&m, &store, &cancel, &body, async {}).await;
    let before = store.read(LEASE).await.unwrap().unwrap();
    let update = exchange_endpoint(&m, &store, &cancel, &body, Some(&json!([])), async {}).await;
    assert_eq!(update["membership_renewal"]["state"], "current");
    assert!(update["membership_renewal"]["last_governance_sync"].is_string());
    let malformed =
        exchange_endpoint(&m, &store, &cancel, &body, Some(&json!([{}])), async {}).await;
    let unavailable = run(&m, &store, &cancel).await;
    for (response, state) in [
        (malformed, "governance_rejected"),
        (unavailable, "governance_unavailable"),
    ] {
        let status = &response["membership_renewal"];
        assert_eq!(status["state"], state);
        assert_eq!(
            status["last_governance_sync"],
            update["membership_renewal"]["last_governance_sync"]
        );
        assert_eq!(
            status["last_attempt"],
            initial["membership_renewal"]["last_attempt"]
        );
        assert_eq!(status["transport_ready"], true);
        assert_eq!(status["governance_generation"], 0);
    }
    let changed = exchange_endpoint(&m, &store, &cancel, &body, Some(&json!([])), async {
        put(&store, SOURCE, "withdrawn").await;
    })
    .await;
    assert_eq!(
        changed["membership_renewal"]["state"],
        "configuration_changed"
    );
    assert_eq!(changed["membership_renewal"]["transport_ready"], false);
    assert!(store.read(LEASE).await.unwrap().as_ref() == Some(&before));
    assert!(store.read(PENDING).await.unwrap().is_none());
    cancel.cancel();
}
