mod mail {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../crates/monarr-swarm/tests/support/mail.rs"
    ));
}
use super::*;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use chrono::Duration as LeaseDuration;
#[cfg(not(feature = "media-movies"))]
use monarr_core::{AddTransferRequest, TransferSource};
use monarr_core::{IndexerSearchIntent, TransferBackend, TransferState};
use monarr_swarm::{
    catalog::ReleaseManifest,
    peer_transport::{SwarmPeerTransport, SwarmTransportIdentity},
};
use monarr_swarm::{SwarmCapmailBridge, SwarmCapmailConfig};
use monarr_swarm_crypto::{
    certs::{StandingState, SwarmMemberCert, SwarmStandingLease, SwarmSupernodeCert},
    generate_x25519_pubkey_b64,
    genesis::{GenesisSupernode, SwarmGenesis},
    AlgId, SigEnvelope, SwarmSigningKey,
};
fn make_roster(count: usize) -> Vec<(SwarmSigningKey, SwarmSupernodeCert)> {
    let start =
        DateTime::from_timestamp((Utc::now().timestamp().div_euclid(3600) - 1) * 3600, 0).unwrap();
    (0..count)
        .map(|i| {
            let sk = SwarmSigningKey::generate().unwrap();
            let cert = SwarmSupernodeCert::new_uniform(
                Uuid::new_v4(),
                sk.public_key_b64(),
                generate_x25519_pubkey_b64().unwrap(),
                hex::encode([i as u8 + 1; 32]),
                10,
                start,
            );
            (sk, cert)
        })
        .collect()
}

fn mint_lease(
    swarm_id_hex: &str,
    member_uuid: Uuid,
    standing_state: StandingState,
    witnesses: &[(SwarmSigningKey, SwarmSupernodeCert)],
) -> (Uuid, String) {
    let now = Utc::now();
    let lease_id = Uuid::new_v4();
    let mut lease = SwarmStandingLease {
        proto_epoch: 1,
        alg: AlgId::Ed25519V1,
        swarm_id_hex: swarm_id_hex.to_string(),
        lease_id,
        member_cert_id: member_uuid,
        cluster_anchor_cert_id: witnesses[0].1.cert_id,
        sponsor_cert_id: Some(witnesses[0].1.cert_id),
        standing_state,
        issued_at: now,
        expires_at: now + LeaseDuration::hours(4),
        operational_epoch_day: now.timestamp().div_euclid(86_400) as u64,
        operational_epoch_rev: 0,
        sealed_epoch_psk_b64: None,
        witness_sigs: Vec::new(),
    };
    let refs: Vec<&(SwarmSigningKey, SwarmSupernodeCert)> = witnesses[1..3].iter().collect();
    lease.sign_witnesses(&refs).unwrap();
    (lease_id, lease.encode().unwrap())
}

async fn enroll_peer(
    node: &SwarmModule,
    mailbox: &str,
    subnet: [u8; 3],
    genesis: &SigEnvelope<SwarmGenesis>,
    witnesses: &[(SwarmSigningKey, SwarmSupernodeCert)],
) -> (Uuid, SwarmSigningKey, String) {
    let signer = SwarmSigningKey::generate().unwrap();
    let swarm = &genesis.swarm_id_hex;
    let anchor = witnesses[0].1.cert_id;
    let id = Uuid::new_v4();
    let mut cert = SwarmMemberCert {
        cert_id: id,
        tree_depth: 1,
        cluster_anchor_cert_id: anchor,
        parent_id: anchor,
        lineage_path: vec![anchor],
        member_ed25519_pubkey_b64: signer.public_key_b64(),
        capmail_commitment: monarr_capmail::payload_blake3_hex(mailbox.as_bytes()),
        can_invite: true,
        invite_quota: 2,
        issued_at: Utc::now() - LeaseDuration::minutes(5),
        expires_at: Utc::now() + LeaseDuration::days(30),
        witness_sigs: vec![],
    };
    cert.sign_witnesses(swarm, &witnesses[1..3]).unwrap();
    let (lease_id, lease) = mint_lease(swarm, id, StandingState::Active, witnesses);
    let attestations: Vec<_> = witnesses[1..3]
        .iter()
        .map(|(key, _)| {
            SigEnvelope::sign(
                key,
                "monarr.swarm.subnet_attestation.v1",
                swarm,
                json!({
                    "lease_id": lease_id, "member_cert_id": id, "subnet": {"V4": subnet},
                }),
            )
            .unwrap()
        })
        .collect();
    let key = SecretString::new(STANDARD.encode(signer.pkcs8_der()));
    let token = SecretString::new(lease.clone());
    node.dispatch("invites", json!({
        "dry_run": false, "swarm_id": swarm,
        "membership": {"genesis": genesis, "certificate": cert, "subnet_attestations": attestations}
    }), Some(&token), Some(&key)).await.unwrap();
    (id, signer, lease)
}

#[tokio::test]
async fn existing_library_to_authenticated_peer() {
    let tmp = TempDir::new().unwrap();
    let events = EventBus::default();
    let db = Database::open(&tmp.path().join("library.db")).unwrap();
    let vault = SecretVault::ephemeral();
    let node = |dir: &str| {
        Arc::new(SwarmModule::new(
            SwarmConfig {
                enabled: true,
                data_dir: tmp.path().join(dir),
                listen_addr: "127.0.0.1:0".into(),
                ..Default::default()
            },
            events.clone(),
        ))
    };
    let source = node("source");
    let dest = node("dest");
    let from = "node-a@mail.example.test";
    let to = "node-b@mail.example.test";
    let witnesses = make_roster(4);
    let root = SwarmSigningKey::generate().unwrap();
    let seeds = witnesses
        .iter()
        .map(|(_, sn)| GenesisSupernode {
            cert_id: sn.cert_id,
            ed25519_pubkey_b64: sn.ed25519_pubkey_b64.clone(),
            x25519_pubkey_b64: sn.sn_x25519_pubkey_b64.clone(),
            capmail_commitment: sn.capmail_commitment.clone(),
            invite_quota: sn.invite_quota,
        })
        .collect();
    let genesis = SwarmGenesis::new(
        root.public_key_b64(),
        "ef".repeat(32),
        witnesses[0].1.issued_at,
        seeds,
        vec![],
    )
    .unwrap();
    let swarm_id = genesis.swarm_id().unwrap();
    let genesis = genesis.sign_genesis(&root).unwrap();
    let (member, signer, source_lease) =
        enroll_peer(&source, from, [8, 8, 8], &genesis, &witnesses).await;
    let (remote, peer_key, dest_lease) =
        enroll_peer(&dest, to, [1, 1, 1], &genesis, &witnesses).await;
    source
        .dispatch(
            "ingest_policy_set",
            json!({
                "dry_run": false, "allow_qbittorrent": true, "auto_publish_enabled": true,
                "auto_cross_seed_enabled": true, "require_probe_ok": false
            }),
            None,
            None,
        )
        .await
        .unwrap();
    let (ciphertext, nonce) = vault
        .seal(NODE_KEY_VAULT_SLOT, &STANDARD.encode(signer.pkcs8_der()))
        .unwrap();
    db.upsert_vault_secret(
        NODE_KEY_VAULT_SLOT,
        &ciphertext,
        &nonce,
        "Swarm Node Ed25519 Key",
        "ed25519",
    )
    .await
    .unwrap();
    let mut bytes=hex::decode("1a45dfa38b4282886d6174726f736b6118538067ff1654ae6b96ae948381018685565f565039e088b0820500ba8202d0").unwrap();
    bytes.resize(32768, 0);
    // No FileImported events. Force a second page with blocked history.
    for (id, domain, hash) in [
        ("a", "broadcasthe.net", "a"),
        ("x", "private.example", "b"),
        ("y", "other.example", "c"),
    ] {
        let file = tmp.path().join(format!("private-canary-{id}.mkv"));
        match id {
            "a" => {
                // The blocked release is unrelated to the two eligible tracker names.
                let mut blocked = bytes.clone();
                *blocked.last_mut().unwrap() = 1;
                std::fs::write(&file, blocked).unwrap();
            }
            "x" => std::fs::write(&file, &bytes).unwrap(),
            "y" => std::fs::hard_link(tmp.path().join("private-canary-x.mkv"), &file).unwrap(),
            _ => unreachable!(),
        }
        seed_imported_movie(
            &db,
            id,
            id,
            &file,
            bytes.len() as i64,
            &hash.repeat(40),
            "qbittorrent",
            true,
            Some(domain),
        )
        .await;
    }
    db.with_conn(|c|{
 c.execute("WITH RECURSIVE nums(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM nums WHERE x<128)
 INSERT INTO media_files(id,catalog_item_id,path,size_bytes,source_info_hash,imported_at,superseded)
 SELECT 'blocked-'||x,catalog_item_id,path||x,size_bytes,source_info_hash,imported_at,0 FROM media_files,nums WHERE id='a'",[]).map_err(|e|MonarrError::Database(e.to_string()))?;
 Ok(())}).await.unwrap();
    let (url, _hub) =
        mail::spawn_mock_hub(SwarmSigningKey::generate().unwrap().public_key_b64()).await;
    let receiver = dest.ensure_opened().await.unwrap();
    let mail_config = |address: &str, peer: &str| SwarmCapmailConfig {
        server_url: url.clone(),
        address: address.into(),
        peers: vec![peer.into()],
        p2p_advertise: None,
        poll_secs: 5,
        beacon_interval_secs: 60,
        allow_private_endpoints: true,
    };
    {
        let sender = source.ensure_opened().await.unwrap();
        let outbox = SwarmCapmailBridge::new(
            mail_config(from, to),
            hex::encode(swarm_id),
            member.to_string(),
            signer.clone(),
            SecretString::new("mbx_node_a"),
            sender.swarm_db().clone(),
            sender.catalog_db().clone(),
            source.paths(),
            source.config(),
        )
        .unwrap();
        outbox.discover_server().await.unwrap();
        assert_eq!(outbox.broadcast_beacon().await.unwrap(), 1);
        source.attach_capmail_bridge(Arc::new(outbox)).await;
    }
    let inbox = SwarmCapmailBridge::new(
        mail_config(to, from),
        hex::encode(swarm_id),
        remote.to_string(),
        peer_key.clone(),
        SecretString::new("mbx_node_b"),
        receiver.swarm_db().clone(),
        receiver.catalog_db().clone(),
        dest.paths(),
        dest.config(),
    )
    .unwrap();
    inbox.discover_server().await.unwrap();
    // Learn the source key from a verified peer beacon before accepting its releases.
    assert_eq!(inbox.poll_inbox_once().await.unwrap(), 1);
    let status = inbox.status_snapshot().await.unwrap();
    assert!(status.capmail_connected);
    assert_eq!(status.capmail_peers[0].member_id, member.to_string());
    let (jobs, rx) = backfill::Backfill::new();
    let stop = CancellationToken::new();
    let task = tokio::spawn({
        let (w, s, d, v, c) = (
            jobs.clone(),
            source.clone(),
            db.clone(),
            vault.clone(),
            stop.clone(),
        );
        async move { w.worker(rx, s, d, v, c, || async { Ok(()) }).await }
    });
    let stale = jobs
        .request(&source, &db, &vault, "operator-a", &json!({"dry_run":true}))
        .await
        .unwrap();
    for enabled in [false, true] {
        source
            .dispatch_as(
                "ingest_policy_set",
                json!({"auto_publish_enabled":enabled, "dry_run":false}),
                None,
                None,
                "operator-a",
            )
            .await
            .unwrap();
    }
    let changed = jobs
        .request(
            &source,
            &db,
            &vault,
            "operator-a",
            &json!({"dry_run":false,"plan_id":stale["plan_id"]}),
        )
        .await
        .unwrap_err();
    assert!(changed.to_string().contains("sharing rules changed"));
    assert!(jobs.status().await.is_null());
    let preview = jobs
        .request(&source, &db, &vault, "operator-a", &json!({"dry_run":true}))
        .await
        .unwrap();
    assert_eq!(preview["scanned"], 131);
    assert_eq!(preview["total"], 2);
    assert!(source.seeded_imports().await.unwrap().is_empty());
    assert!(!preview.to_string().contains("operator-a"));
    let commit = json!({"dry_run":false,"plan_id":preview["plan_id"], "actor":"operator-a"});
    for other in ["", "operator-b"] {
        assert!(jobs
            .request(&source, &db, &vault, other, &commit)
            .await
            .is_err());
    }
    assert!(jobs.status().await.is_null());
    assert!(source.seeded_imports().await.unwrap().is_empty());
    jobs.request(
        &source,
        &db,
        &vault,
        "operator-a",
        &json!({"dry_run":false,"plan_id":preview["plan_id"]}),
    )
    .await
    .unwrap();
    let result = tokio::time::timeout(Duration::from_secs(12), async {
        loop {
            let s = jobs.status().await;
            if s["state"] != "running" {
                break s;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(result["published"], 1, "{result}");
    assert_eq!(result["matched"], 1, "{result}");
    assert!(!result.to_string().contains("operator-a"));
    assert!(jobs
        .request(&source, &db, &vault, "operator-a", &commit)
        .await
        .is_err());
    let repeat = jobs
        .request(&source, &db, &vault, "operator-a", &json!({"dry_run":true}))
        .await
        .unwrap();
    assert_eq!(repeat["total"], 0);
    assert_eq!(repeat["existing"], 2);
    stop.cancel();
    task.await.unwrap();
    #[cfg(feature = "media-tv")]
    let releases = publish_tv(&source, &db, &vault, tmp.path(), &bytes).await;
    source.shutdown_graceful(Duration::from_secs(2)).await;
    #[cfg(feature = "media-tv")]
    {
        let raw: String = monarr_db::rusqlite::Connection::open(source.paths().catalog_db_path())
            .unwrap()
            .query_row(
                "SELECT manifest_json FROM catalog_releases WHERE info_hash_v1=?1",
                [&releases[0]],
                |r| r.get(0),
            )
            .unwrap();
        let pack = ReleaseManifest::from_bounded_json(raw.as_bytes()).unwrap();
        pack.verify(&signer.public_key_bytes(), &hex::encode(swarm_id))
            .unwrap();
        assert_eq!(pack.payload().files.len(), 3);
        assert_eq!(pack.payload().season, Some(1));
        assert_eq!(pack.payload().episode, None);
        assert_pack_private(&raw);
    }
    let raw: String = monarr_db::rusqlite::Connection::open(source.paths().catalog_db_path())
        .unwrap()
        .query_row(
            "SELECT manifest_json FROM catalog_releases WHERE media_kind='movie'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let manifest = ReleaseManifest::from_bounded_json(raw.as_bytes()).unwrap();

    manifest
        .verify(&signer.public_key_bytes(), &hex::encode(swarm_id))
        .unwrap();
    let hash = manifest.payload().info_hash_v1.clone();
    let sender = source.ensure_opened().await.unwrap();
    assert_eq!(
        inbox.poll_inbox_once().await.unwrap(),
        if cfg!(feature = "media-tv") { 4 } else { 1 }
    );
    let identity = |id: Uuid, key: SwarmSigningKey, lease: String| SwarmTransportIdentity {
        swarm_id,
        member_id: id.to_string(),
        local_signer: key,
        standing_lease_b64: lease,
        epoch_psk: [42; 32],
        prev_epoch_psk: None,
        epoch_day: Utc::now().timestamp().div_euclid(86400) as u64,
        witness_roster: witnesses.iter().map(|(_, c)| c.clone()).collect(),
        revocation_delta_seq: 1,
        sunset_policy: None,
        handshake_timeout: Duration::from_secs(3),
        is_revoked: None,
    };

    let a = Arc::new(
        SwarmPeerTransport::new(
            identity(member, signer.clone(), source_lease),
            source.paths().clone(),
            source.config(),
            sender.swarm_db().clone(),
            sender.catalog_db().clone(),
        )
        .unwrap(),
    );
    let b = Arc::new(
        SwarmPeerTransport::new(
            identity(remote, peer_key.clone(), dest_lease),
            dest.paths().clone(),
            dest.config(),
            receiver.swarm_db().clone(),
            receiver.catalog_db().clone(),
        )
        .unwrap(),
    );
    a.register_peer_pubkey(&remote.to_string(), peer_key.public_key_bytes())
        .await
        .unwrap();
    b.register_peer_pubkey(&member.to_string(), signer.public_key_bytes())
        .await
        .unwrap();
    b.register_peer_addr(a.bind("127.0.0.1:0".parse().unwrap()).await.unwrap())
        .await;
    sender.attach_live_transport(a.clone()).await;
    receiver.attach_live_transport(b).await;
    let cancel = CancellationToken::new();
    let token = cancel.clone();
    let accept = tokio::spawn(async move { a.run_accept_loop(token).await });
    let cfg=serde_json::from_value(json!({"id":"monarr_swarm","name":"Mycelium","kind":"monarr_swarm","url":"monarr-swarm+https://swarm.local/","categories":[2000,5000]})).unwrap();
    let remote_db = Database::open(&tmp.path().join("remote.db")).unwrap();
    let hub = monarr_indexers::IndexerHub::from_configs(&[cfg], remote_db.clone(), events.clone())
        .unwrap();
    hub.set_swarm_catalog_provider(Some(Arc::new(SwarmCatalogRuntimeAdapter::new(
        dest.clone(),
        true,
    ))))
    .await;
    #[cfg(feature = "media-movies")]
    let manager = {
        use monarr_core::{config::MediaConfig, CatalogItem, ImportMode};
        let router = monarr_clients::TransferRouter::new(Default::default());
        router
            .register_swarm_backend(receiver.clone())
            .await
            .unwrap();
        let root = tmp.path().join("movies");
        std::fs::create_dir_all(&root).unwrap();
        let mgr = monarr_media::MediaManager::new(
            MediaConfig {
                movie_root: root.clone(),
                movie_automation_enabled: true,
                movie_automation_dry_run: false,
                ..Default::default()
            },
            ImportMode::Hardlink,
            remote_db.clone(),
            monarr_storage::StorageEngine::new(remote_db.clone()),
            hub.clone(),
            router,
            events.clone(),
        );
        let now = Utc::now();
        remote_db.upsert_catalog_item(&CatalogItem{
            id:"wanted".into(),kind:MediaKind::Movie,title:"Harbor Drift".into(),year:Some(2026),external_id:None,
            monitored:true,quality_profile:"default".into(),root_path:root,status:"missing".into(),
            metadata_json:json!({"digital_release":(now-ChronoDuration::days(30)).to_rfc3339()}),created_at:now,updated_at:now
        }).await.unwrap();
        // Run the same cycle as the background task, with no prior search or manual grab.
        mgr.run_movie_backlog_cycle(&cancel).await.unwrap();
        let bindings = remote_db
            .find_transfer_bindings_by_hash(&hash)
            .await
            .unwrap();
        assert_eq!(bindings.len(), 1);
        assert_eq!(bindings[0].catalog_item_id, "wanted");
        assert_eq!(bindings[0].indexer_id.as_deref(), Some("monarr_swarm"));
        mgr
    };
    let hits = hub
        .search_with_intent(
            &SearchQuery {
                text: Some("Harbor Drift 2026".into()),
                kind: Some(MediaKind::Movie),
                categories: vec![2000, 2040],
                ..Default::default()
            },
            IndexerSearchIntent::BacklogHunt,
        )
        .await;
    assert_eq!(hits.results.len(), 1);
    let torrent = hub
        .download_torrent_bytes(Some("monarr_swarm"), &hits.results[0].download_url, 8388608)
        .await
        .unwrap();
    for secret in [
        "private-canary",
        "secret-tag-canary",
        "private.example",
        "other.example",
        "announce",
        &"b".repeat(40),
        &"c".repeat(40),
    ] {
        assert!(!raw.contains(secret) && !String::from_utf8_lossy(&torrent).contains(secret));
    }
    #[cfg(not(feature = "media-movies"))]
    {
        let mut req = AddTransferRequest::from_source(TransferSource::TorrentBytes(torrent));
        req.paused = false;
        receiver.add_bound_transfer(req).await.unwrap();
    }
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let row = receiver.get_transfer(&hash).await.unwrap().unwrap();
            assert_ne!(row.state, TransferState::Error, "{row:?}");
            if row.state == TransferState::Seeding {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    #[cfg(feature = "media-movies")]
    {
        let attempt = remote_db.torrent_attempt(&hash).await.unwrap().unwrap();
        let observed = receiver.get_transfer(&hash).await.unwrap().unwrap();
        assert_eq!(
            attempt.reference().unwrap().driver,
            monarr_core::TransferBackendKind::MonarrSwarm
        );
        assert!(attempt.owns_live_row(&observed));
        assert_eq!(manager.reconcile_pending_imports(None).await.unwrap(), 1);
        let imported = remote_db
            .list_media_files(Some("wanted".into()))
            .await
            .unwrap();
        assert_eq!(imported.len(), 1);
        assert_eq!(std::fs::read(&imported[0].path).unwrap(), bytes);
        manager.run_movie_backlog_cycle(&cancel).await.unwrap();
        assert_eq!(
            remote_db
                .torrent_attempts_for_hash(&hash)
                .await
                .unwrap()
                .len(),
            1
        );
    }
    assert_eq!(
        std::fs::read(dest.paths().seeds_dir().join(hash).join("media.mkv")).unwrap(),
        bytes
    );
    assert_eq!(
        std::fs::read(tmp.path().join("private-canary-x.mkv")).unwrap(),
        bytes
    );
    #[cfg(feature = "media-tv")]
    verify_tv(
        &hub,
        &remote_db,
        &dest,
        &events,
        tmp.path(),
        &releases,
        &bytes,
    )
    .await;
    cancel.cancel();
    let _ = accept.await;
}

#[tokio::test]
async fn automatic_library_backfill_restarts_and_reconciles_missed_events() {
    let tmp = TempDir::new().unwrap();
    let db = Database::open(&tmp.path().join("library.db")).unwrap();
    let vault = SecretVault::ephemeral();
    let node = || {
        Arc::new(SwarmModule::new(
            SwarmConfig {
                enabled: true,
                data_dir: tmp.path().join("swarm"),
                ..Default::default()
            },
            EventBus::default(),
        ))
    };
    let source = node();
    enroll_active_member_and_enable_policy(&source, &db, &vault).await;
    let add = |id: &'static str| {
        let file = tmp.path().join(format!("{id}.mkv"));
        let original = tmp.path().join("a.mkv");
        let db = db.clone();
        async move {
            let mut bytes=hex::decode("1a45dfa38b4282886d6174726f736b6118538067ff1654ae6b96ae948381018685565f565039e088b0820500ba8202d0").unwrap();
            bytes.resize(32768, 0);
            if file == original {
                std::fs::write(&file, &bytes).unwrap();
            } else {
                std::fs::hard_link(original, &file).unwrap();
            }
            seed_imported_movie(
                &db,
                id,
                id,
                &file,
                bytes.len() as i64,
                &id.repeat(40),
                "qbittorrent",
                true,
                Some("private.example"),
            )
            .await;
        }
    };
    let start = |s: Arc<SwarmModule>| {
        let (mut jobs, rx) = backfill::Backfill::new();
        Arc::get_mut(&mut jobs).unwrap().interval = Duration::from_millis(100);
        let stop = CancellationToken::new();
        let (w, d, v, c) = (jobs.clone(), db.clone(), vault.clone(), stop.clone());
        let task = tokio::spawn(async move { w.worker(rx, s, d, v, c, || async { Ok(()) }).await });
        (jobs, stop, task)
    };
    async fn wait(s: &SwarmModule, count: usize) {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if s.seeded_imports().await.unwrap().len() == count {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
    }
    add("a").await;
    let (jobs, stop, task) = start(source.clone());
    source
        .dispatch_as(
            "ingest_policy_set",
            json!({"auto_backfill_enabled":true,"max_auto_publishes_per_hour":1,"dry_run":false}),
            None,
            None,
            "manual-authorizer",
        )
        .await
        .unwrap();
    jobs.settings_changed();
    wait(&source, 1).await;
    let status = jobs.status().await;
    assert_eq!(status["service"], "monarr:library-backfill");
    assert!(status["policy_revision"].is_string());
    assert_eq!(status["schedule_id"], status["policy_revision"]);
    assert_eq!(status["limit"], 1);
    assert!(!status.to_string().contains("manual-authorizer"));
    stop.cancel();
    task.await.unwrap();
    source.shutdown_graceful(Duration::from_secs(2)).await;
    drop(source);
    add("b").await;
    let restarted = node();
    restarted.ensure_opened().await.unwrap();
    let (jobs, stop, task) = start(restarted.clone());
    wait(&restarted, 2).await;
    assert_eq!(jobs.status().await["schedule_id"], status["schedule_id"]);
    assert_eq!(
        jobs.status().await["policy_revision"],
        status["policy_revision"]
    );
    // No event or policy update. The periodic scan must find this file.
    add("c").await;
    wait(&restarted, 3).await;
    stop.cancel();
    task.await.unwrap();
    assert_eq!(
        restarted
            .dispatch("ingest_policy", json!({}), None, None)
            .await
            .unwrap()["recent_auto_publishes_1h"],
        1
    );
}

#[cfg(feature = "media-tv")]
fn episode_bytes(base: &[u8], season: i32, ep: i32) -> Vec<u8> {
    let mut data = base.to_vec();
    data.extend(vec![(season * 10 + ep) as u8; ep as usize * 173]);
    data
}

#[cfg(feature = "media-tv")]
async fn publish_tv(
    source: &Arc<SwarmModule>,
    db: &Database,
    vault: &SecretVault,
    dir: &Path,
    base: &[u8],
) -> Vec<String> {
    let key = open_vault_slot(db, vault, NODE_KEY_VAULT_SLOT)
        .await
        .unwrap();
    let mut hashes = vec![qbit_season(source, db, vault, dir, base).await];
    // A newer individual upload must not hide the complete pack.
    for season in [2, 1] {
        let path = dir.join(format!("North.Pass.S{season:02}E01.mkv"));
        let data = episode_bytes(base, season, 1);
        if season == 1 {
            std::fs::hard_link(
                dir.join("private-canary-d/private-canary-S01E01.mkv"),
                &path,
            )
            .unwrap();
        } else {
            std::fs::write(&path, &data).unwrap();
        }
        let input = json!({"title":"North Pass","media_kind":"tv","season":season,"episode":1,
            "media_file_id":format!("release-{season}"),"catalog_item_id":"north",
            "source_backend":"qbittorrent","source_tracker_domain":"private.example",
            "library_path":path,"length_bytes":data.len(),"tvdb_id":123456});
        let hash = source
            .auto_ingest_candidate(input, Some(&key))
            .await
            .unwrap()
            .expect("TV release");
        hashes.push(hash);
    }
    hashes
}

#[cfg(feature = "media-tv")]
async fn verify_tv(
    hub: &monarr_indexers::IndexerHub,
    db: &Database,
    dest: &SwarmModule,
    events: &EventBus,
    dir: &Path,
    hashes: &[String],
    base: &[u8],
) {
    use monarr_core::{
        config::MediaConfig, CatalogItem, CatalogNode, CatalogNodeKind, ImportMode, NodeStatus,
    };
    let receiver = dest.ensure_opened().await.unwrap();
    let router = monarr_clients::TransferRouter::new(Default::default());
    router
        .register_swarm_backend(receiver.clone())
        .await
        .unwrap();
    let root = dir.join("tv");
    let show = root.join("North Pass");
    std::fs::create_dir_all(&show).unwrap();
    let mgr = monarr_media::MediaManager::new(
        MediaConfig {
            tv_root: root,
            tv_automation_enabled: true,
            tv_automation_dry_run: false,
            ..Default::default()
        },
        ImportMode::Hardlink,
        db.clone(),
        monarr_storage::StorageEngine::new(db.clone()),
        hub.clone(),
        router,
        events.clone(),
    );
    let now = Utc::now();
    db.upsert_catalog_item(&CatalogItem {
        id: "north".into(),
        kind: MediaKind::Tv,
        title: "North Pass".into(),
        year: Some(2023),
        external_id: None,
        monitored: true,
        quality_profile: "default".into(),
        root_path: show,
        status: "wanted".into(),
        metadata_json: json!({"tvdb_id":123456}),
        created_at: now,
        updated_at: now,
    })
    .await
    .unwrap();
    // A library with only episode records still needs a full-season query.
    for (season, count) in [(1, 3), (2, 1)] {
        for ep in 1..=count {
            db.upsert_catalog_node(&CatalogNode {
                id: format!("{season}-{ep}"),
                catalog_item_id: "north".into(),
                parent_node_id: None,
                node_kind: CatalogNodeKind::Episode,
                index_number: Some(season),
                secondary_index: Some(ep),
                title: format!("Part {ep}"),
                monitored: true,
                air_or_release_at: Some(now - ChronoDuration::days(30)),
                status: NodeStatus::Wanted,
                cutoff_met: false,
                domain_meta: json!({}),
                created_at: now,
                updated_at: now,
            })
            .await
            .unwrap();
        }
    }
    assert_eq!(db.list_wanted_missing_tv_nodes().await.unwrap().len(), 4);
    let report = mgr.run_tv_backlog_hunt(10, None).await.unwrap();
    assert_eq!(report.grabbed_count, 2, "{report:?}");
    let page = hub
        .search_with_intent(
            &SearchQuery {
                kind: Some(MediaKind::Tv),
                tvdb_id: Some(123456),
                season: Some(1),
                season_pack: Some(true),
                categories: vec![5000],
                limit: Some(1),
                ..Default::default()
            },
            IndexerSearchIntent::BacklogHunt,
        )
        .await;
    assert_eq!(page.results.len(), 1);
    assert_eq!(page.results[0].info_hash.as_ref(), Some(&hashes[0]));
    let torrent = hub
        .download_torrent_bytes(Some("monarr_swarm"), &page.results[0].download_url, 8388608)
        .await
        .unwrap();
    let exported = String::from_utf8_lossy(&torrent);
    assert_pack_private(&exported);
    for ep in 1..=3 {
        assert!(exported.contains(&format!("S01E{ep:02}.mkv")));
    }
    assert!(receiver.get_transfer(&hashes[2]).await.unwrap().is_none());
    for (hash, n) in hashes.iter().zip([3, 1]) {
        let bindings = db.find_transfer_bindings_by_hash(hash).await.unwrap();
        assert_eq!(bindings.len(), 1);
        assert_eq!(bindings[0].node_ids.len(), n);
        assert_eq!(bindings[0].indexer_id.as_deref(), Some("monarr_swarm"));
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let row = receiver.get_transfer(hash).await.unwrap().unwrap();
                assert_ne!(row.state, TransferState::Error, "{row:?}");
                if row.state == TransferState::Seeding {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
    }
    let count = mgr.reconcile_pending_imports(None).await.unwrap();
    let files = db.list_media_files(Some("north".into())).await.unwrap();
    let details = db.list_media_file_details_for_item("north").await.unwrap();
    assert_eq!(count, 4, "{details:?}");
    assert_eq!(files.len(), 4);
    for (season, n) in [(1, 3), (2, 1)] {
        for ep in 1..=n {
            let id = format!("{season}-{ep}");
            let detail = details.iter().find(|d| d.node_ids == [id.clone()]).unwrap();
            let file = files.iter().find(|f| f.id == detail.media_file_id).unwrap();
            assert_eq!(
                std::fs::read(&file.path).unwrap(),
                episode_bytes(base, season, ep)
            );
        }
    }
    assert!(db.list_wanted_missing_tv_nodes().await.unwrap().is_empty());
    assert_eq!(
        mgr.run_tv_backlog_hunt(10, None)
            .await
            .unwrap()
            .grabbed_count,
        0
    );
}

#[cfg(feature = "media-tv")]
async fn qbit_season(
    source: &Arc<SwarmModule>,
    db: &Database,
    vault: &SecretVault,
    dir: &Path,
    base: &[u8],
) -> String {
    use monarr_db::rusqlite::params;
    let now = Utc::now().to_rfc3339();
    db.with_conn(move|c|{
        let err=|e:monarr_db::rusqlite::Error| MonarrError::Database(e.to_string());
        c.execute("INSERT INTO catalog_items(id,kind,title,monitored,quality_profile,root_path,status,metadata_json,created_at,updated_at)
          VALUES('north','tv','North Pass',1,'default','/private-canary','wanted','{}',?1,?1)",[&now]).map_err(err)?;
        c.execute("INSERT INTO external_ids VALUES('north-tvdb','north','tvdb','123456')",[]).map_err(err)?;
        for ep in 1..=3 {
            c.execute("INSERT INTO catalog_nodes(id,catalog_item_id,node_kind,index_number,secondary_index,title,monitored,status,created_at,updated_at)
             VALUES(?1,'north','episode',1,?2,'Episode',1,'available',?3,?3)",params![format!("north-{ep}"),ep,now]).map_err(err)?;
        }
        Ok(())
    }).await.unwrap();
    let mut hash = None;
    for letter in ["d", "e"] {
        let origin = letter.repeat(40);
        let folder = dir.join(format!("private-canary-{letter}"));
        std::fs::create_dir_all(&folder).unwrap();
        if letter == "d" {
            std::fs::write(folder.join("passkey.nfo"), b"secret-tag-canary").unwrap();
        } else {
            std::fs::hard_link(
                dir.join("private-canary-d/passkey.nfo"),
                folder.join("passkey.nfo"),
            )
            .unwrap();
        }
        let total: usize = (1..=3).map(|ep| episode_bytes(base, 1, ep).len()).sum();
        let key = origin.clone();
        db.with_conn(move|c|{
            c.execute("INSERT INTO transfers(info_hash,name,backend,state,is_private,tracker_domain,save_path,total_bytes,tags_json,added_at,updated_at)
                VALUES(?1,'private-canary.S01','qbittorrent','seeding',1,'private.example','/private-canary',?2,'[\"secret-tag-canary\"]','now','now')",params![key,total+16]).map_err(|e|MonarrError::Database(e.to_string()))?;
            Ok(())
        }).await.unwrap();
        for ep in [3, 1, 2] {
            let data = episode_bytes(base, 1, ep);
            let name = format!("private-canary-S01E{ep:02}.mkv");
            let file = folder.join(&name);
            if letter == "d" {
                std::fs::write(&file, &data).unwrap();
            } else {
                std::fs::hard_link(dir.join("private-canary-d").join(&name), &file).unwrap();
            }
            let id = format!("north-{letter}-{ep}");
            let key = origin.clone();
            let fid = id.clone();
            db.with_conn(move|c|{
                let err=|e:monarr_db::rusqlite::Error| MonarrError::Database(e.to_string());
                c.execute("INSERT INTO media_files(id,catalog_item_id,path,size_bytes,source_info_hash,imported_at,superseded) VALUES(?1,'north',?2,?3,?4,'now',0)",params![fid,file.to_string_lossy(),data.len(),key]).map_err(err)?;
                c.execute("INSERT INTO media_file_details(media_file_id,node_ids_json,updated_at) VALUES(?1,json_array(?2),'now')",params![fid,format!("north-{ep}")]).map_err(err)?;
                Ok(())
            }).await.unwrap();
            if letter == "d" {
                handle_imported_file(source, db, vault, &EventBus::default(), &id).await;
                if ep != 2 {
                    assert_eq!(source.seeded_imports().await.unwrap().len(), 2);
                }
            }
        }
        if letter == "e" {
            // With publishing off, a second matching source can only join the existing pack.
            source.dispatch("ingest_policy_set",json!({"auto_publish_enabled":false,"auto_backfill_enabled":true,"dry_run":false}),None,None).await.unwrap();
            let (jobs, rx) = backfill::Backfill::new();
            let stop = CancellationToken::new();
            let (w, s, d, v, c) = (
                jobs.clone(),
                source.clone(),
                db.clone(),
                vault.clone(),
                stop.clone(),
            );
            let worker =
                tokio::spawn(async move { w.worker(rx, s, d, v, c, || async { Ok(()) }).await });
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let status = jobs.status().await;
                    if status["state"] == "finished" {
                        assert_eq!(status["matched"], 1, "{status}");
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .unwrap();
            stop.cancel();
            worker.await.unwrap();
            source.dispatch("ingest_policy_set",json!({"auto_publish_enabled":true,"auto_backfill_enabled":false,"dry_run":false}),None,None).await.unwrap();
        }
        let staged = source.seeded_imports().await.unwrap();
        assert!(
            staged.contains(&format!("qb-season-{origin}")),
            "{staged:?}"
        );
        let backend = source.ensure_opened().await.unwrap();
        let rows = backend
            .catalog_db()
            .search_fts("North".to_string(), 10)
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        let h = rows[0].info_hash_v1.clone();
        if let Some(prior) = hash.as_ref() {
            assert_eq!(prior, &h);
        }
        hash = Some(h);
    }
    hash.unwrap()
}

#[cfg(feature = "media-tv")]
fn assert_pack_private(exported: &str) {
    for secret in [
        "private-canary",
        "private.example",
        "secret-tag-canary",
        "passkey",
        "announce",
        &"d".repeat(40),
        &"e".repeat(40),
    ] {
        assert!(!exported.contains(secret));
    }
}
