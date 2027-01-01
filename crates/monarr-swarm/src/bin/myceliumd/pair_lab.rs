//! Standalone half of the synthetic quorum rehearsal. The issuer consumes
//! these exact profile and TLS identities before this process can transfer.
use super::*;
use crate::mail_lab::MailLab;

fn root() -> PathBuf {
    assert_eq!(std::env::var("MYCELIUM_SYNTHETIC_LAB").as_deref(), Ok("1"));
    let path = std::env::current_dir().unwrap();
    assert!(path.is_absolute());
    local::check_dir(&path, local::uid().unwrap(), false).unwrap();
    path
}

#[tokio::test]
#[ignore = "requires an isolated synthetic quorum rehearsal"]
async fn prepare() {
    let root = root();
    for path in [
        "sender",
        "receiver",
        "sender-transport",
        "receiver-transport",
        "pair-pins.json",
    ] {
        assert_eq!(
            root.join(path).symlink_metadata().unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
    }
    let pins = ["sender", "receiver"].map(|name| {
        let profile = root.join(name);
        fs::DirBuilder::new().mode(0o700).create(&profile).unwrap();
        let issuer = root.join(format!("{name}-issuer"));
        fs::DirBuilder::new().mode(0o700).create(&issuer).unwrap();
        let tls = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
        write_new(issuer.join("cert.der"), tls.cert.der().as_ref()).unwrap();
        write_new(issuer.join("key.der"), &tls.signing_key.serialize_der()).unwrap();
        let journal = Journal::open(&profile).unwrap();
        let identity = root.join(format!("{name}-transport"));
        initialize(&identity).unwrap();
        let der = fs::read(identity.join("cert.der")).unwrap();
        json!({"profile_id":journal.profile(), "local_sha256":hex::encode(Sha256::digest(der))})
    });
    write_new(
        root.join("pair-pins.json"),
        &serde_json::to_vec(&pins).unwrap(),
    )
    .unwrap();
}

// Inspect the filesystem as well as the broker. An unregistered staging file
// must fail this check, even if the broker reports just one managed object.
fn sole_payload(pool: &Path, name: &str, expected: &[u8]) -> (u64, u64) {
    let files: Vec<_> = fs::read_dir(pool)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p != &pool.join(".monarr-storage-pool"))
        .collect();
    assert_eq!(files, [pool.join(name)]);
    let meta = files[0].symlink_metadata().unwrap();
    assert!(meta.is_file());
    assert_eq!(meta.nlink(), 1);
    assert_eq!(
        Sha256::digest(fs::read(&files[0]).unwrap()),
        Sha256::digest(expected)
    );
    (meta.dev(), meta.ino())
}

async fn verify_role(daemon: &Daemon, role: &str) -> auth::Member {
    let status = daemon.execute(Request::Status {}).await.unwrap();
    assert_eq!(status["capmail"]["authenticated"], true);
    assert_eq!(status["capmail"]["governance_generation"], 2);
    assert_eq!(status["capmail"]["scopes"], json!([role]));
    assert_eq!(status["member_transport_version"], 2);
    assert_eq!(status["isolated_pair"], false);
    assert_eq!(status["local_export_authorized"], role == "export");
    assert_eq!(status["local_receive_authorized"], role == "receive");
    let denied = if role == "export" {
        "receive"
    } else {
        "export"
    };
    assert!(matches!(
        daemon.paired_authority(denied),
        Err("scope_denied")
    ));
    daemon.auth.authorize(role).unwrap()
}

// Block until the parent has installed its directory event observers.
// All synchronization markers live outside the two payload pools.
async fn observe(root: &Path, stage: &str) {
    write_new(root.join(format!("{stage}.ready")), b"1").unwrap();
    let go = root.join(format!("{stage}.go"));
    timeout(Duration::from_secs(8), async {
        while !go.try_exists().unwrap() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("pool observer did not acknowledge stage");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires issued synthetic member profiles and reciprocal permits"]
async fn transfer() {
    let root = root();
    let base = &root.join("pools");
    fs::DirBuilder::new().mode(0o700).create(base).unwrap();
    let source = base.join("s");
    let destination = base.join("d");
    for dir in [&source, &destination] {
        local::check_dir(dir, local::uid().unwrap(), true).unwrap();
    }
    let bytes: Vec<_> = (0..3 * payload::BLOCK + 42)
        .map(|i| (i % 251) as u8)
        .collect();
    let digest = hex::encode(Sha256::digest(&bytes));
    write_new(source.join("original.bin"), &bytes).unwrap();
    let original = sole_payload(&source, "original.bin", &bytes);
    let (a, task_a) = broker(base, "a", source.clone()).await;
    let (b, task_b) = broker(base, "b", destination.clone()).await;
    let local = Client::new(&a);
    let remote = Client::new(&b);
    assert_ne!(
        local.health().await.unwrap().pool_id,
        remote.health().await.unwrap().pool_id
    );
    // The broker rotates the allocation marker before creating a new file.
    // A second allocation would remain visible even if the file disappeared.
    let allocation = |pool: &Path| fs::read(pool.join(".monarr-storage-pool")).unwrap();
    let untouched = allocation(&source);
    let empty = allocation(&destination);
    observe(&root, "adopt").await;
    let seed = local.adopt("other-tracker", "original.bin").await.unwrap();
    assert_eq!(seed.sha256, digest);
    assert_eq!((seed.device, seed.inode), original);
    let mut pinned = local.pin("other-tracker").await.unwrap();

    // quorum_setup creates one public discovery key before either standalone
    // grant is issued. Neither target profile supplies the server's identity.
    let policy: serde_json::Value =
        serde_json::from_slice(&fs::read(root.join("pair0/offline/policy.json")).unwrap()).unwrap();
    let mail = MailLab::start(policy["server_key"].as_str().unwrap().to_owned()).await;
    let (sender, listener) = activated(
        &root,
        "sender",
        a,
        "receiver",
        None,
        Authority::Issued(&mail),
    )
    .await;
    let listener = listener.unwrap();
    let endpoint = listener.local_addr().unwrap();
    assert!(endpoint.ip().is_loopback());
    let (receiver, _) = activated(
        &root,
        "receiver",
        b,
        "sender",
        Some(endpoint),
        Authority::Issued(&mail),
    )
    .await;
    let from = verify_role(&sender, "export").await;
    let to = verify_role(&receiver, "receive").await;
    assert_eq!(from.swarm_id, to.swarm_id);
    assert_ne!(from.member_id, to.member_id);
    assert_ne!(from.member_key, to.member_key);
    assert_ne!(from.profile_id, to.profile_id);
    let bound = sender
        .execute(Request::Bind {
            object_id: seed.object_id.clone(),
            sha256: digest.clone(),
        })
        .await
        .unwrap();
    let source_id = bound["binding"]["id"].as_str().unwrap();
    let grant = sender
        .execute(Request::Grant {
            id: source_id.to_owned(),
            ttl_seconds: 60,
        })
        .await
        .unwrap();
    let id = grant["export_id"].as_str().unwrap();
    use std::sync::atomic::{AtomicUsize, Ordering};
    let connections = Arc::new(AtomicUsize::new(0));
    let accepted = connections.clone();
    let server = sender.clone();
    let serving = tokio::spawn(async move {
        let mut tasks = tokio::task::JoinSet::new();
        loop {
            let (tcp, _) = listener.accept().await.unwrap();
            accepted.fetch_add(1, Ordering::SeqCst);
            tasks.spawn(Pair::serve(server.clone(), tcp));
        }
    });

    // Until the two renewal services are provisioned, the original
    // credentials must still pass every independent CAPMail check.
    let endpoints = root.join("receiver/renewal.json");
    let offline = root.join("receiver/withheld.json");
    fs::rename(&endpoints, &offline).unwrap();
    let pull = |max_blocks| {
        receiver.execute(Request::Receive {
            id: id.into(),
            sha256: digest.clone(),
            max_blocks,
        })
    };
    // Even a well-formed discovery document at a trusted TLS endpoint
    // must not receive the bearer if its advertised key has changed.
    let other = MailLab::start(SwarmSigningKey::generate().unwrap().public_key_b64()).await;
    assert_eq!(
        receiver.auth.lab_refresh(&other).await.unwrap_err(),
        "capmail_access_denied"
    );
    assert_eq!(other.report()["discovered"], 1);
    for counter in ["successful", "denied", "unexpected"] {
        assert_eq!(other.report()[counter], 0);
    }
    assert_eq!(pull(None).await.unwrap_err(), "authentication_required");
    // A domain credential and the other member's real synthetic credential
    // must both fail, before any destination reservation.
    let token = root.join("receiver/capmail.token");
    let original_token = fs::read(&token).unwrap();
    let replace_token = |bytes: &[u8]| {
        let next = token.with_extension("next");
        write_new(next.clone(), bytes).unwrap();
        fs::rename(next, &token).unwrap();
    };
    for bad in [
        b"mbx_lab_only_domain_private_synthetic_00000000001".to_vec(),
        fs::read(root.join("sender/capmail.token")).unwrap(),
    ] {
        replace_token(&bad);
        assert_eq!(
            receiver.auth.lab_refresh(&mail).await.unwrap_err(),
            "capmail_access_denied"
        );
        assert_eq!(pull(None).await.unwrap_err(), "authentication_required");
        assert_eq!(allocation(&destination), empty);
        assert_eq!(remote.health().await.unwrap().objects, 0);
    }
    replace_token(&original_token);
    receiver.auth.lab_refresh(&mail).await.unwrap();
    assert_eq!(
        verify_role(&receiver, "receive").await.member_id,
        to.member_id
    );
    assert_eq!(
        receiver.auth.status()["renewal"]["state"],
        "renewal_unavailable"
    );
    assert_eq!(
        receiver.auth.status()["renewal"]["held_at"],
        "configuration"
    );
    fs::rename(&offline, &endpoints).unwrap();
    for (daemon, role) in [(&sender, "export"), (&receiver, "receive")] {
        daemon.auth.lab_initial_rotation(&mail, role).await;
        verify_role(daemon, role).await;
    }
    // The parent releases revision 2 only after both members have
    // installed revision 1. The member daemons stay running.
    observe(&root, "initial-grants").await;

    observe(&root, "allocate").await;
    let pair = receiver.pair.as_ref().unwrap();
    let (signal, mut blocks) = tokio::sync::mpsc::channel(1);
    pair.block_observer.set(signal).unwrap();
    let block = payload::BLOCK;
    let target_id = receiver.journal().unwrap().binding_id(&digest);
    let target = target_id.as_str();
    let filename = format!("mycelium-{target}.bin");
    // Arm the directory observer while only the empty destination exists.
    // The first payload block cannot even be requested until it is armed.
    let rotate = async {
        let (offset, start) = blocks.recv().await.unwrap();
        assert_eq!(offset, 0);
        let first = sole_payload(&destination, &filename, &[]);
        let reserved = allocation(&destination);
        assert_ne!(reserved, empty);
        assert_ne!(first, original);
        observe(&root, "resume").await;
        start.send(()).unwrap();
        let (offset, next) = blocks.recv().await.unwrap();
        assert_eq!(offset, block as u64);
        assert_eq!(
            sole_payload(&destination, &filename, &bytes[..block]),
            first
        );
        assert_eq!(allocation(&destination), reserved);
        assert_eq!(connections.load(Ordering::SeqCst), 1);
        assert_eq!(remote.health().await.unwrap().writers, 1);
        let epoch = sender.auth.lab_renew(&mail, "export").await;
        verify_role(&sender, "export").await;
        assert_eq!(allocation(&destination), reserved);
        next.send(()).unwrap();
        let (offset, last) = blocks.recv().await.unwrap();
        assert_eq!(offset, (2 * block) as u64);
        assert_eq!(connections.load(Ordering::SeqCst), 2);
        assert_eq!(remote.health().await.unwrap().writers, 1);
        assert_eq!(
            sole_payload(&destination, &filename, &bytes[..2 * block]),
            first
        );
        let installed = receiver.auth.lab_renew(&mail, "receive").await;
        assert!(epoch == installed);
        verify_role(&receiver, "receive").await;
        assert_eq!(allocation(&destination), reserved);
        last.send(()).unwrap();
        (first, reserved)
    };
    let (partial, (first, reserved)) = timeout(Duration::from_secs(22), async {
        tokio::try_join!(pull(Some(3)), async { Ok(rotate.await) })
    })
    .await
    .unwrap()
    .unwrap();
    drop(blocks);
    assert_eq!(partial["complete"], false);
    assert_eq!(partial["received_bytes"], 3 * block);
    assert_eq!(partial["id"], target);
    assert_eq!(connections.load(Ordering::SeqCst), 3);
    assert_eq!(allocation(&destination), reserved);
    assert_eq!(
        sole_payload(&destination, &filename, &bytes[..3 * block]),
        first
    );
    assert_eq!(sole_payload(&source, "original.bin", &bytes), original);
    let unchanged = sender.grant(source_id.to_owned(), 60).await.unwrap();
    assert_eq!(unchanged["reused"], true);
    assert_eq!(unchanged["export_id"], id);
    assert_eq!(unchanged["expires_at"], grant["expires_at"]);
    // This second authenticated channel stays idle for the entire outage.
    // Presenting the same permit again must not resurrect its authority.
    let mut idle = pair.connect().await.unwrap();
    pair.handshake(&receiver.auth, &mut idle, true)
        .await
        .unwrap();
    assert_eq!(connections.load(Ordering::SeqCst), 4);
    mail.revoke(0, true);
    assert_eq!(
        sender.auth.lab_refresh(&mail).await.unwrap_err(),
        "capmail_access_denied"
    );
    assert_eq!(sender.auth.status()["authenticated"], false);
    assert_eq!(
        receiver
            .remote_block(id, (3 * block) as u64)
            .await
            .unwrap_err(),
        "peer_refused"
    );
    assert_eq!(allocation(&destination), reserved);
    assert_eq!(
        sole_payload(&destination, &filename, &bytes[..3 * block]),
        first
    );
    assert_eq!(allocation(&source), untouched);
    mail.revoke(0, false);
    sender.auth.lab_refresh(&mail).await.unwrap();
    assert_eq!(
        verify_role(&sender, "export").await.member_id,
        from.member_id
    );

    assert!(pair.outbound.lock().await.is_none());
    assert_eq!(connections.load(Ordering::SeqCst), 4);
    write(
        &mut idle,
        &Query::Block {
            id: id.into(),
            offset: (3 * block) as u64,
        },
        MAX_QUERY,
    )
    .await
    .unwrap();
    assert!(matches!(
        read::<Reply>(&mut idle, MAX_REPLY).await.unwrap(),
        Reply::Held
    ));
    let complete = pull(None).await.unwrap();
    assert_eq!(connections.load(Ordering::SeqCst), 5);
    assert_eq!(complete["complete"], true);
    assert_eq!(complete["received_bytes"], bytes.len() - 3 * block);
    assert_eq!(complete["binding"]["id"], target);
    assert_eq!(complete["binding"]["verified"], true);
    assert_eq!(sole_payload(&destination, &filename, &bytes), first);
    assert_eq!(allocation(&destination), reserved);
    let replay = pull(None).await.unwrap();
    assert_eq!(replay["received_bytes"], 0);
    assert_eq!(replay["reused"], true);
    assert_eq!(replay["binding"], complete["binding"]);
    assert_eq!(sole_payload(&destination, &filename, &bytes), first);
    assert_eq!(sole_payload(&source, "original.bin", &bytes), original);
    assert_eq!(allocation(&source), untouched);
    assert_eq!(allocation(&destination), reserved);
    let (incoming, _) = receiver
        .check(&receiver.get(target).unwrap())
        .await
        .unwrap();
    assert_eq!((incoming.device, incoming.inode), first);
    assert_eq!(incoming.sha256, digest);
    assert_eq!(incoming.pieces_root, seed.pieces_root);
    let (exported, _) = sender.check(&sender.get(source_id).unwrap()).await.unwrap();
    assert_eq!(exported, local.inspect("other-tracker").await.unwrap());
    assert_eq!(exported.object_id, seed.object_id);
    let mut observed = vec![];
    pinned.read_to_end(&mut observed).unwrap();
    assert_eq!(hex::encode(Sha256::digest(observed)), digest);
    let sent = local.health().await.unwrap();
    let received = remote.health().await.unwrap();
    assert_eq!((sent.objects, sent.bindings, sent.writers), (1, 2, 0));
    assert_eq!(
        (received.objects, received.bindings, received.writers),
        (1, 1, 0)
    );
    serving.abort();
    task_a.abort();
    task_b.abort();
    let checks = mail.report();
    assert_eq!(checks["revoked"], 1);
    assert_eq!(checks["domain_denied"], 1);
    assert_eq!(checks["wrong_selector"], 1);
    assert_eq!(checks["unexpected"], 0);
    assert_eq!(checks["explicit"], json!([5, 5]));
    assert_eq!(checks["implicit"], json!([6, 5]));
    let report = json!({
        "observed_from_empty_inode":true, "mid_transfer_renewals":2,"single_writer_during_renewals":true,
        "permit_reconnects":2,"export_deadline_preserved":true,"idle_channel_revoked":true,
        "terminal_denial_dropped_channel":true,"bytes_after_reauthentication":complete["received_bytes"],
        "timer_passes":4,"epoch_permit_replacements":2,"recovered_pending_profiles":2,"tampered_epoch_denials":2,
        "auto_renewed_profiles":2,"matching_epoch_installed":true,"prior_grants_held":true,
        "mailbox":checks, "discovery_pin_blocked_bearer":true, "authority_withdrawn_before_allocation":true,
        "revocation_blocked_next_block":true, "reauthenticated_before_resume":true,
        "governance_generation":2, "member_transport_version":2, "verified":true,
        "received_bytes":bytes.len(), "replay_bytes":replay["received_bytes"],
        "original_inode_preserved":true, "resumed_in_place":true, "allocation_markers_preserved":true,
        "sender_objects":sent.objects, "receiver_objects":received.objects,
        "sender_bindings":sent.bindings, "receiver_bindings":received.bindings
    });
    write_new(root.join("pair-result.json"), report.to_string().as_bytes()).unwrap();
}
