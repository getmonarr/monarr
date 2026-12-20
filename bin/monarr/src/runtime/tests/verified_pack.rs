//! Real queue submissions and persisted handoffs, with the peer offline during import.
use super::*;
use monarr_arr::domains::sonarr::SonarrDomain;
use monarr_clients::UsenetQueueBackend;
use monarr_core::{
    config::{
        ExternalClientsConfig, MediaConfig, UsenetConfig, UsenetQueueConfig, UsenetQueueDriver::*,
    },
    CatalogNode, CatalogNodeKind, ImportMode, NodeStatus, TransferBackend, TransferBinding,
    TransferBindingState, TransferSource, TransferState,
};
use monarr_usenet::UsenetEngine;
use std::{fs, io::Write, path::Path, time::Duration};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

mod contending_seed;
#[cfg(all(
    feature = "mediaserver",
    feature = "media-movies",
    feature = "requests",
    feature = "notifications"
))]
mod first_library;
mod native_repair;
mod runtime_controls;

fn open_media_manager(
    root: &Path,
    db: &Database,
    router: TransferRouter,
    events: &EventBus,
    indexers: &[monarr_core::config::IndexerConfig],
) -> Result<MediaManager> {
    Ok(MediaManager::new(
        MediaConfig {
            tv_root: root.join("tv"),
            movie_root: root.join("movies"),
            ..Default::default()
        },
        ImportMode::Copy,
        db.clone(),
        StorageEngine::new(db.clone()),
        IndexerHub::from_configs(indexers, db.clone(), events.clone())?,
        router,
        events.clone(),
    ))
}

async fn importer(
    root: &Path,
    queue: &UsenetQueueConfig,
) -> Result<(Database, MediaManager, Arc<UsenetQueueBackend>, EventBus)> {
    let db = Database::open(&root.join("importer.db"))?;
    let events = EventBus::new(64);
    let router = TransferRouter::new(ExternalClientsConfig::default());
    let backend = Arc::new(UsenetQueueBackend::new(queue.clone(), db.clone())?);
    router.register_backend(backend.clone()).await;
    let manager = open_media_manager(root, &db, router, &events, &[])?;
    Ok((db, manager, backend, events))
}

async fn native_importer(
    root: &Path,
    usenet_cfg: &UsenetConfig,
) -> Result<(Database, MediaManager, Arc<UsenetEngine>, EventBus)> {
    native_importer_with_indexers(root, usenet_cfg, &[]).await
}

async fn native_importer_with_indexers(
    root: &Path,
    usenet_cfg: &UsenetConfig,
    indexers: &[monarr_core::config::IndexerConfig],
) -> Result<(Database, MediaManager, Arc<UsenetEngine>, EventBus)> {
    let db = Database::open(&root.join("native.db"))?;
    let events = EventBus::new(64);
    let router = TransferRouter::new(ExternalClientsConfig::default());
    let engine = Arc::new(
        UsenetEngine::new_with_db(usenet_cfg.clone(), db.clone()).with_events(events.clone()),
    );
    router.register_backend(engine.clone()).await;
    let manager = open_media_manager(root, &db, router, &events, indexers)?;
    Ok((db, manager, engine, events))
}

#[cfg(feature = "requests")]
async fn seed_season_requests(db: &Database, item_id: &str) -> Result<String> {
    use monarr_arr::ops::seerr::{upsert_full_media_request, RequestsEngine};
    let requests = RequestsEngine::new(Default::default(), db.clone(), EventBus::default());
    let pending = requests
        .submit_labeled_request(
            "waiting",
            serde_json::from_value(
                json!({"kind":"tv","title":"Night Ferry","year":2024,"season_numbers":[1]}),
            )
            .unwrap(),
        )
        .await?;
    assert_eq!(pending.status, "pending");
    assert_eq!(pending.catalog_item_id.as_deref(), Some(item_id));
    for (id, state) in [("approved-s1", "approved"), ("declined-s1", "declined")] {
        let mut row = pending.clone();
        row.id = id.to_owned();
        row.requested_by = id.to_owned();
        row.status = state.to_owned();
        row.media_status = if state == "approved" {
            "processing"
        } else {
            "declined"
        }
        .to_owned();
        row.approved_by = (state == "approved").then(|| "moderator".into());
        upsert_full_media_request(db, &row).await?;
    }
    Ok(pending.id)
}

#[cfg(feature = "requests")]
async fn check_season_requests(
    db: &Database,
    item_id: &str,
    pending: &str,
    expected: &str,
) -> Result<()> {
    use monarr_arr::ops::seerr::RequestsEngine;
    let requests = RequestsEngine::new(Default::default(), db.clone(), EventBus::default());
    // An isolated bus cannot replay the import. The request service must
    // recover from committed file mappings even if it starts last.
    let stop = CancellationToken::new();
    let observe = async {
        loop {
            let approved = requests.get_request("approved-s1").await.unwrap().unwrap();
            if approved.status == expected {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        stop.cancel();
    };
    let (outcome, ()) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(monarr_core::Module::run(&requests, stop.clone()), observe)
    })
    .await
    .expect("missed import did not reconcile after request service restart");
    outcome?;
    for _ in 0..2 {
        let outcome = requests.reconcile_availability(Some(item_id)).await?;
        assert_eq!(
            outcome.transitioned_available + outcome.transitioned_partial,
            0
        );
        let approved = requests.get_request("approved-s1").await?.unwrap();
        assert_eq!(approved.status, expected);
        assert_eq!(
            approved.seasons_available,
            if expected == "available" {
                vec![1]
            } else {
                vec![]
            }
        );
        for (id, state) in [(pending, "pending"), ("declined-s1", "declined")] {
            let other = requests.get_request(id).await?.unwrap();
            assert_eq!(other.status, state);
            assert!(other.approved_by.is_none());
            assert!(other.seasons_available.is_empty());
        }
    }
    Ok(())
}

#[cfg(feature = "notifications")]
async fn read_webhook_payload(input: &mut BufReader<tokio::net::TcpStream>) -> Value {
    use tokio::io::AsyncReadExt;
    let mut method = String::new();
    input.read_line(&mut method).await.unwrap();
    let mut length = None;
    loop {
        let mut line = String::new();
        assert_ne!(input.read_line(&mut line).await.unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        if let Some(n) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            length = n.trim().parse::<usize>().ok();
        }
    }
    let mut data = vec![0; length.filter(|n| *n < 65536).unwrap()];
    input.read_exact(&mut data).await.unwrap();
    let body: Value = serde_json::from_slice(&data).unwrap();
    let ch = body["channel"].as_str().unwrap();
    assert!(method.starts_with(&format!("POST /{ch} ")));
    body
}

#[cfg(feature = "notifications")]
async fn read_webhook(input: &mut BufReader<tokio::net::TcpStream>) -> Value {
    let body = read_webhook_payload(input).await;
    assert_eq!(body["message"], "Media file available");
    body
}

#[cfg(feature = "notifications")]
async fn deliver_after_restart(db: &Database, files: &[String]) -> Result<()> {
    use monarr_core::config::{NotificationChannelConfig, NotificationsModuleConfig};
    use std::collections::BTreeSet;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let names = ["library", "requests"];
    let expected_requests = if cfg!(feature = "requests") {
        names.len()
    } else {
        0
    };
    let expected_total = files.len() * names.len() + expected_requests;
    let cfg = NotificationsModuleConfig {
        dry_run: false,
        max_retries: 1,
        request_timeout_secs: 3,
        channels: names
            .into_iter()
            .map(|name| NotificationChannelConfig {
                name: name.into(),
                kind: "webhook".into(),
                enabled: true,
                allow_local: true,
                target: format!("http://{addr}/{name}"),
                webhook_secret: None,
            })
            .collect(),
        ..Default::default()
    };
    let mut events = Vec::new();
    for file in files {
        events.push(
            db.load_import_event(file)
                .await?
                .expect("missing committed effect"),
        );
    }
    let stop = CancellationToken::new();
    let engine = NotificationsEngine::new(cfg.clone(), db.clone(), EventBus::default());
    let receive = async {
        let mut posted = BTreeSet::new();
        let mut request_channels = BTreeSet::new();
        let mut ids = BTreeSet::new();
        for _ in 0..expected_total {
            let (stream, _) = listener.accept().await.unwrap();
            let mut input = BufReader::new(stream);
            let body = read_webhook_payload(&mut input).await;
            let ch = body["channel"].as_str().unwrap();
            assert!(names.contains(&ch), "unexpected channel {ch}");
            assert!(ids.insert(body["delivery_id"].as_str().unwrap().to_owned()));
            match body["event_kind"].as_str().unwrap() {
                "file_imported" => {
                    assert_eq!(body["message"], "Media file available");
                    let episode = body["fields"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .find(|f| f["name"] == "Episode")
                        .expect("missing episode")["value"]
                        .as_str()
                        .unwrap();
                    assert!(posted.insert((ch.to_owned(), episode.to_owned())));
                }
                "request_available" if cfg!(feature = "requests") => {
                    assert_eq!(body["title"], "Request available: Night Ferry");
                    assert_eq!(
                        body["message"],
                        "Request for Night Ferry (approved-s1) is now available"
                    );
                    let fields = body["fields"].as_array().unwrap();
                    assert_eq!(
                        fields
                            .iter()
                            .find(|f| f["name"] == "Status")
                            .map(|f| f["value"].as_str()),
                        Some(Some("available"))
                    );
                    assert_eq!(
                        fields
                            .iter()
                            .find(|f| f["name"] == "Actor")
                            .map(|f| f["value"].as_str()),
                        Some(Some("availability_sync"))
                    );
                    assert!(
                        request_channels.insert(ch.to_owned()),
                        "duplicate request_available notification for {ch}"
                    );
                }
                other => panic!("unexpected webhook event_kind {other}: {body}"),
            }
            input
                .get_mut()
                .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
        }
        for name in names {
            for episode in ["S01E01", "S01E02"] {
                assert!(posted.contains(&(name.to_owned(), episode.to_owned())));
            }
            if cfg!(feature = "requests") {
                assert!(
                    request_channels.contains(name),
                    "missing request_available notification for {name}"
                );
            }
        }
        while !db.due_import_effects().await.unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        #[cfg(feature = "requests")]
        loop {
            let pending: i64 = db
                .with_conn(|conn| {
                    conn.query_row(
                        "SELECT count(*) FROM request_availability_effects WHERE state = 'pending'",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(|e| monarr_core::MonarrError::Database(e.to_string()))
                })
                .await
                .unwrap();
            if pending == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        stop.cancel();
        ids
    };
    let (result, ids) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(monarr_core::Module::run(&engine, stop.clone()), receive)
    })
    .await
    .expect("two episodes did not reach both recipients");
    result?;
    drop(engine);
    for event in &events {
        db.record_import_event(event).await?;
    }
    let restarted = NotificationsEngine::new(cfg, db.clone(), EventBus::default());
    let replay_stop = CancellationToken::new();
    let replay_watch = async {
        tokio::select! {
            accepted = listener.accept() => {
                let (stream, _) = accepted.unwrap();
                let mut input = BufReader::new(stream);
                let body = read_webhook_payload(&mut input).await;
                panic!("unexpected webhook on replay: {body}");
            }
            _ = tokio::time::sleep(Duration::from_millis(150)) => {}
        }
        replay_stop.cancel();
    };
    let (replay_res, ()) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(
            monarr_core::Module::run(&restarted, replay_stop.clone()),
            replay_watch
        )
    })
    .await
    .expect("replay check timed out");
    replay_res?;
    let history = restarted.list_deliveries(None, 20).await?;
    assert_eq!(history.len(), expected_total);
    assert!(history
        .iter()
        .all(|h| h.status == "sent" && h.attempts == 1 && ids.contains(&h.id)));
    assert_eq!(
        history
            .iter()
            .filter(|h| h.event_kind == "file_imported")
            .count(),
        files.len() * names.len()
    );
    #[cfg(feature = "requests")]
    {
        assert_eq!(
            history
                .iter()
                .filter(|h| h.event_kind == "request_available")
                .count(),
            names.len()
        );
        let avail_effects: Vec<(String, String, String, Option<String>)> = db
            .with_conn(|conn| {
                let mut stmt = conn
                    .prepare(
                        "SELECT request_id, status, state, reason
                         FROM request_availability_effects
                         ORDER BY rowid ASC",
                    )
                    .map_err(|e| monarr_core::MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
                    .map_err(|e| monarr_core::MonarrError::Database(e.to_string()))?;
                rows.collect::<monarr_db::rusqlite::Result<Vec<_>>>()
                    .map_err(|e| monarr_core::MonarrError::Database(e.to_string()))
            })
            .await?;
        assert_eq!(
            avail_effects,
            vec![
                (
                    "approved-s1".to_owned(),
                    "partially_available".to_owned(),
                    "held".to_owned(),
                    Some("owner_changed".to_owned()),
                ),
                (
                    "approved-s1".to_owned(),
                    "available".to_owned(),
                    "done".to_owned(),
                    None,
                ),
            ]
        );
    }
    assert!(db.due_import_effects().await?.is_empty());
    Ok(())
}

// The parent owns the temporary directory. Each worker has its own live
// SQLite actor and cannot pass an in-memory handle to the recovery process.
const PACK_ROOT: &str = "MONARR_TEST_VERIFIED_PACK_ROOT";
const PACK_PORT: &str = "MONARR_TEST_VERIFIED_PACK_PORT";

async fn serve_night_ferry_nntp(nntp: tokio::net::TcpListener) {
    tokio::time::timeout(Duration::from_secs(15), async {
        let (socket, _) = nntp.accept().await.unwrap();
        let (reader, mut writer) = socket.into_split();
        let mut lines = BufReader::new(reader).lines();
        writer.write_all(b"200 ready\r\n").await.unwrap();
        // Supply the episodes in reverse filename order. The download
        // schedule must not become the identity of an import slot.
        for (id, episode) in [(1, 2), (2, 1)] {
            assert_eq!(
                lines.next_line().await.unwrap().unwrap(),
                format!("BODY <{id}@fixture>")
            );
            let text = format!("payload {episode}");
            let crc = monarr_usenet::yenc::crc32(text.as_bytes());
            let mut body = format!(
                "222 0 <{id}@fixture> body\r\n=ybegin line=128 size=9 name=Night.Ferry.S01E{episode:02}.1080p.WEB-DL.mkv\r\n"
            )
            .into_bytes();
            body.extend(text.bytes().map(|byte| byte + 42));
            body.extend_from_slice(format!("\r\n=yend size=9 crc32={crc:08x}\r\n.\r\n").as_bytes());
            writer.write_all(&body).await.unwrap();
        }
    })
    .await
    .expect("loopback NNTP article exchange");
}

async fn seed_night_ferry_fixture(
    db: &Database,
    manager: &MediaManager,
) -> Result<(CatalogItem, Vec<CatalogNode>, String, String)> {
    let item = manager
        .add_item(AddCatalogRequest {
            kind: MediaKind::Tv,
            title: "Night Ferry".into(),
            year: Some(2024),
            external_id: None,
            quality_profile: None,
            monitored: true,
            root_path: None,
        })
        .await?;
    let now = chrono::Utc::now();
    let mut doc = String::from("<nzb>");
    let mut episodes = Vec::new();
    for episode in 1..=2 {
        let node = CatalogNode {
            id: format!("episode-{episode}"),
            catalog_item_id: item.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(episode),
            title: format!("Episode {episode}"),
            monitored: true,
            air_or_release_at: Some(now),
            status: NodeStatus::Downloading,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_node(&node).await?;
        episodes.push(node);
        doc.push_str(&format!(r#"<file subject="part-{episode}" poster="fixture"><groups><group>alt.test</group></groups><segments><segment bytes="9" number="1">{episode}@fixture</segment></segments></file>"#));
    }
    doc.push_str("</nzb>");
    #[cfg(feature = "requests")]
    let pending = seed_season_requests(db, &item.id).await?;
    #[cfg(not(feature = "requests"))]
    let pending = String::new();
    Ok((item, episodes, doc, pending))
}

fn snatched_binding(item: &CatalogItem, episodes: &[CatalogNode], hash: &str) -> TransferBinding {
    let now = chrono::Utc::now();
    TransferBinding {
        id: format!("nzb-{hash}"),
        info_hash: hash.to_owned(),
        catalog_item_id: item.id.clone(),
        node_ids: episodes.iter().map(|node| node.id.clone()).collect(),
        indexer_id: Some("fixture".into()),
        release_title: "Night.Ferry.S01.1080p.WEB-DL".into(),
        grab_score: None,
        grab_cf_score: 0,
        grab_explanation: json!({}),
        state: TransferBindingState::Snatched,
        hnr_protected: false,
        blocklisted: false,
        blocklist_reason: None,
        created_at: now,
        updated_at: now,
    }
}

async fn pack_worker(root: &Path, route: &str) -> Result<()> {
    let mut cfg = native_queue_config_at(root);
    if route == "peer" {
        let nntp = queue_test_provider(&mut cfg).await;
        let peer = MonarrRuntime::build(cfg).await?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let (_base, cancel, _server) = serve_queue(&peer, listener);
        fs::write(root.join("peer.tmp"), port.to_string())?;
        fs::rename(root.join("peer.tmp"), root.join("peer.ready"))?;
        let usenet = peer.usenet.clone();
        let token = cancel.clone();
        let _worker =
            tokio::spawn(async move { monarr_core::Module::run(usenet.as_ref(), token).await });
        serve_night_ferry_nntp(nntp).await;
        return std::future::pending().await;
    }
    let driver = match route {
        "sabnzbd" => Sabnzbd,
        "nzbget" => Nzbget,
        _ => panic!("unknown test worker"),
    };
    let port: u16 = std::env::var(PACK_PORT).unwrap().parse().unwrap();
    let queue = peer_queue_config(&cfg, &format!("http://127.0.0.1:{port}"), driver, route);
    let (db, manager, backend, _) = importer(root, &queue).await?;
    let (item, episodes, doc, pending) = seed_night_ferry_fixture(&db, &manager).await?;
    let hash = monarr_core::usenet_job_id(&queue.id, doc.as_bytes());
    let native_hash = monarr_core::usenet_job_id("usenet", doc.as_bytes());
    let binding = snatched_binding(&item, &episodes, &hash);
    db.bind_usenet_intent(&queue.id, &binding).await?;
    let mut request = AddTransferRequest::from_source(TransferSource::NzbBytes(doc.into_bytes()));
    request.category = Some("tv".into());
    // An identical manual upload cannot claim the pending catalog grab.
    assert!(backend.add_transfer(request.clone()).await.is_err());
    request.usenet_binding_id = Some(binding.id.clone());
    assert_eq!(backend.add_transfer(request).await?.info_hash, hash);
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let completed = backend.poll_delta_completions().await.unwrap();
            if !completed.is_empty() {
                assert_eq!(completed.len(), 1);
                assert_eq!(completed[0].info_hash, hash);
                break;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .expect("two verified peer observations");
    assert!(db.list_media_files(None).await?.is_empty());
    // Save only the expected IDs and synthetic inputs for the parent assertions.
    let witness =
        serde_json::to_vec(&(item, episodes, hash, native_hash, binding.id, pending)).unwrap();
    fs::write(root.join("import.tmp"), witness)?;
    fs::rename(root.join("import.tmp"), root.join("import.ready"))?;
    std::future::pending().await
}

async fn start_pack_worker(root: &Path, role: &str, port: u16) -> Result<tokio::process::Child> {
    let test = format!(
        "{}::native_queue_verified_pack_recovers_with_peer_offline",
        module_path!().split_once("::").unwrap().1
    );
    let mut child = tokio::process::Command::new(std::env::current_exe()?)
        .args(["--exact", &test, "--nocapture"])
        .env(PACK_ROOT, root)
        .env("MONARR_TEST_VERIFIED_PACK_ROLE", role)
        .env(PACK_PORT, port.to_string())
        .stdout(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let ready = root.join(if role == "peer" {
        "peer.ready"
    } else {
        "import.ready"
    });
    tokio::time::timeout(Duration::from_secs(25), async {
        while !ready.exists() {
            assert!(
                child.try_wait().unwrap().is_none(),
                "{role} worker exited before checkpoint"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("worker did not reach handoff checkpoint");
    Ok(child)
}

#[tokio::test]
async fn native_queue_verified_pack_recovers_with_peer_offline() -> Result<()> {
    if let Some(root) = std::env::var_os(PACK_ROOT) {
        return pack_worker(
            Path::new(&root),
            &std::env::var("MONARR_TEST_VERIFIED_PACK_ROLE").unwrap(),
        )
        .await;
    }
    for (driver, route) in [(Sabnzbd, "sabnzbd"), (Nzbget, "nzbget")] {
        let tmp = TempDirGuard::new("monarr-verified-pack");
        let root = tmp.0.canonicalize()?;
        let mut peer = start_pack_worker(&root, "peer", 0).await?;
        let port: u16 = fs::read_to_string(root.join("peer.ready"))?
            .parse()
            .unwrap();
        let mut receiver = start_pack_worker(&root, route, port).await?;
        let (item, episodes, hash, native_hash, binding_id, pending): (
            CatalogItem,
            Vec<CatalogNode>,
            String,
            String,
            String,
            String,
        ) = serde_json::from_slice(&fs::read(root.join("import.ready"))?).unwrap();
        #[cfg(not(feature = "requests"))]
        drop(pending);
        // Stop both live processes without Rust cleanup. The ready files
        // carry expected results only and are never consulted by the runtime.
        assert!(peer.try_wait()?.is_none() && receiver.try_wait()?.is_none());
        receiver.kill().await?;
        peer.kill().await?;
        assert!(!receiver.wait().await?.success() && !peer.wait().await?.success());
        let mut cfg = native_queue_config_at(&root);
        drop(queue_test_provider(&mut cfg).await);
        let queue = peer_queue_config(&cfg, &format!("http://127.0.0.1:{port}"), driver, route);
        // Reopen the producer without a listener or a running provider. One
        // native checkpoint must survive even though the event was lost.
        let producer = MonarrRuntime::build(cfg.clone()).await?;
        let persisted = producer.usenet.native_queue()?.list_transfers().await?;
        assert_eq!(persisted.len(), 1);
        assert_eq!(persisted[0].info_hash, native_hash);
        assert_eq!(persisted[0].state, monarr_core::TransferState::Completed);
        assert_eq!(persisted[0].client_state.as_deref(), Some("verified"));
        assert!(persisted[0].save_path.starts_with(&cfg.usenet.download_dir));
        assert_eq!(persisted[0].files.len(), 2);
        for (file, (episode, payload)) in persisted[0].files.iter().zip([
            (2u8, b"payload 2".as_slice()),
            (1u8, b"payload 1".as_slice()),
        ]) {
            assert!(file.path.starts_with(&persisted[0].save_path));
            assert_eq!(
                file.path.file_name().and_then(|s| s.to_str()),
                Some(format!("Night.Ferry.S01E{episode:02}.1080p.WEB-DL.mkv").as_str())
            );
            assert_eq!(file.size_bytes, payload.len() as u64);
            assert_eq!(fs::read(&file.path)?, payload);
        }
        assert!(producer
            .usenet
            .native_queue()?
            .poll_delta_completions()
            .await?
            .is_empty());
        producer.shutdown(Duration::from_secs(5)).await;
        drop(producer);

        // A second restart of the native producer with the provider still offline
        // preserves the same single verified checkpoint and exact file bytes.
        let producer = MonarrRuntime::build(cfg).await?;
        let persisted_again = producer.usenet.native_queue()?.list_transfers().await?;
        assert_eq!(persisted_again.len(), 1);
        assert_eq!(persisted_again[0].info_hash, native_hash);
        assert_eq!(
            persisted_again[0].state,
            monarr_core::TransferState::Completed
        );
        assert_eq!(persisted_again[0].client_state.as_deref(), Some("verified"));
        assert_eq!(persisted_again[0].save_path, persisted[0].save_path);
        assert_eq!(persisted_again[0].files.len(), 2);
        for (file, expected) in persisted_again[0].files.iter().zip(&persisted[0].files) {
            assert_eq!(file.path, expected.path);
            assert_eq!(fs::read(&file.path)?, fs::read(&expected.path)?);
        }
        producer.shutdown(Duration::from_secs(5)).await;
        drop(producer);

        let (db, manager, backend, _) = importer(&root, &queue).await?;
        assert!(backend.poll_delta_completions().await?.is_empty());
        let monarr_db::UsenetImport::Ready(info) = db.usenet_import(&hash).await? else {
            panic!("missing {route} handoff");
        };
        assert_eq!(info.files.len(), 2);
        assert_eq!(fs::read(&info.files[0].path)?, b"payload 1");
        assert_eq!(fs::read(&info.files[1].path)?, b"payload 2");
        let second = &info.files[1].path;
        let dest = SonarrDomain::plan_sonarr_import_path(
            &item,
            &episodes[1..],
            second,
            &manager.load_sonarr_naming().await,
            second.file_stem().unwrap().to_str().unwrap(),
            &[],
        );
        assert!(dest.starts_with(&root));
        fs::create_dir_all(dest.parent().unwrap())?;
        fs::write(&dest, b"payload X")?;
        // No manual wakeup. Let the production startup tick find the
        // offline pack. Its first event becomes runnable after E01 maps.
        let stop = CancellationToken::new();
        let watch = async {
            loop {
                if !db.due_import_effects().await.unwrap().is_empty() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
            stop.cancel();
        };
        tokio::time::timeout(Duration::from_secs(15), async {
            tokio::join!(manager.handle_event_loop(stop.clone()), watch);
        })
        .await
        .expect("startup recovery did not publish E01");
        #[cfg(feature = "requests")]
        check_season_requests(&db, &item.id, &pending, "partially_available").await?;
        assert_eq!(fs::read(&dest)?, b"payload X");
        let mut initial = db.list_media_files(None).await?;
        assert_eq!(initial.len(), 1);
        let first = initial.remove(0);
        assert_eq!(db.due_import_effects().await?, vec![first.id.clone()]);
        let first_identity = StorageEngine::inspect_file(&first.path)?;
        assert_eq!(fs::read(&first.path)?, b"payload 1");
        assert_eq!(
            db.pending_transfer_import_hashes().await?.as_slice(),
            std::slice::from_ref(&hash)
        );
        drop((manager, db, backend));

        fs::remove_file(&dest)?;
        let (db, manager, backend, events) = importer(&root, &queue).await?;
        let stamp = second.metadata()?.modified()?;
        let original = StorageEngine::inspect_file(second)?;
        let overwrite = |bytes: &[u8]| -> Result<()> {
            let mut file = fs::OpenOptions::new().write(true).open(second)?;
            assert_eq!(file.metadata()?.len(), bytes.len() as u64);
            file.write_all(bytes)?;
            file.set_modified(stamp)?;
            drop(file);
            assert_eq!(second.metadata()?.modified()?, stamp);
            assert_eq!(StorageEngine::inspect_file(second)?, original);
            assert_eq!(fs::read(second)?, bytes);
            Ok(())
        };
        overwrite(b"payload 1")?;
        assert_eq!(manager.reconcile_pending_imports(None).await?, 0);
        assert!(!dest.exists());
        assert_eq!(StorageEngine::inspect_file(&first.path)?, first_identity);
        let rows = db.list_media_files_including_superseded(None).await?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, first.id);
        let held = db.find_transfer_bindings_by_hash(&hash).await?;
        assert_eq!(held.len(), 1);
        assert_eq!(held[0].id, binding_id);
        assert_eq!(held[0].state, TransferBindingState::ReadyToImport);
        let slots = db.list_transfer_file_bindings_by_hash(&hash).await?;
        assert_eq!(slots.len(), 2);
        assert_eq!(slots[0].media_file_id.as_ref(), Some(&first.id));
        assert!(slots[1].media_file_id.is_none());
        assert_eq!(db.due_import_effects().await?, vec![first.id.clone()]);
        #[cfg(feature = "requests")]
        check_season_requests(&db, &item.id, &pending, "partially_available").await?;
        overwrite(b"payload 2")?;
        // The stored delay is still in force. Drop a burst of unrelated
        // events on a full channel and require the lag sweep to recover E02.
        assert!(db.transfer_work(false).await?.is_empty());
        let stop = CancellationToken::new();
        let mut witness = events.subscribe();
        let flood = async {
            for _ in 0..65 {
                events.publish(monarr_core::MonarrEvent::IndexerRssPolled {
                    indexer_id: "unrelated".into(),
                    new_items: 0,
                });
            }
            assert!(matches!(
                witness.try_recv(),
                Err(tokio::sync::broadcast::error::TryRecvError::Lagged(1))
            ));
            while !db
                .pending_transfer_import_hashes()
                .await
                .unwrap()
                .is_empty()
            {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            stop.cancel();
        };
        tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(biased; manager.handle_event_loop(stop.clone()), flood);
        })
        .await
        .expect("lag recovery did not finish the restored pack");
        drop((manager, db, backend));

        let (db, manager, backend, _) = importer(&root, &queue).await?;
        assert!(backend.poll_delta_completions().await?.is_empty());
        assert_eq!(manager.reconcile_pending_imports(None).await?, 0);
        let grabs = db.list_grab_history_for_item(&item.id).await?;
        assert_eq!(grabs.len(), 1);
        assert_eq!(grabs[0].id, format!("usenet:{binding_id}"));
        assert_eq!(grabs[0].outcome, "snatched");
        assert_eq!(grabs[0].info_hash.as_ref(), Some(&hash));
        let imported = db.find_transfer_bindings_by_hash(&hash).await?;
        assert_eq!(imported.len(), 1);
        assert_eq!(imported[0].id, binding_id);
        assert_eq!(imported[0].state, TransferBindingState::Imported);
        let slots = db.list_transfer_file_bindings_by_hash(&hash).await?;
        assert_eq!(slots.len(), 2);
        #[cfg(feature = "requests")]
        check_season_requests(&db, &item.id, &pending, "available").await?;
        let effects = db.due_import_effects().await?;
        assert_eq!(effects.len(), 2);
        for (idx, (slot, episode)) in slots.iter().zip(&episodes).enumerate() {
            assert_eq!(slot.file_index, idx);
            assert_eq!(slot.catalog_node_id.as_ref(), Some(&episode.id));
            let file = db
                .get_media_file(slot.media_file_id.as_ref().unwrap())
                .await?
                .unwrap();
            assert_eq!(file.catalog_item_id, item.id);
            assert!(effects.contains(&file.id));
            assert_eq!(file.path, [&first.path, &dest][slot.file_index].as_path());
            assert_eq!((slot.dev, slot.ino), (Some(file.dev), Some(file.ino)));
            assert_eq!(
                fs::read(&file.path)?,
                format!("payload {}", idx + 1).as_bytes()
            );
        }
        assert_ne!(first.path, dest);
        assert_eq!(db.list_media_files(Some(item.id.clone())).await?.len(), 2);
        assert_eq!(StorageEngine::inspect_file(&first.path)?, first_identity);
        assert_eq!(fs::read(&dest)?, b"payload 2");
        assert_eq!(fs::read(&first.path)?, b"payload 1");
        assert_eq!(
            db.list_media_files_including_superseded(None).await?.len(),
            2
        );
        assert_eq!(db.get_media_file(&first.id).await?.unwrap().ino, first.ino);
        assert_eq!(
            db.get_catalog_item(&item.id).await?.unwrap().status,
            "available"
        );
        assert!(db.pending_transfer_import_hashes().await?.is_empty());
        #[cfg(feature = "notifications")]
        deliver_after_restart(&db, &effects).await?;
        drop((manager, db, backend));

        let (db, manager, backend, _) = importer(&root, &queue).await?;
        assert!(backend.poll_delta_completions().await?.is_empty());
        assert_eq!(manager.reconcile_pending_imports(None).await?, 0);
        assert_eq!(db.list_media_files(Some(item.id.clone())).await?.len(), 2);
        assert_eq!(
            db.list_media_files_including_superseded(None).await?.len(),
            2
        );
        assert_eq!(fs::read(&first.path)?, b"payload 1");
        assert_eq!(fs::read(&dest)?, b"payload 2");
    }
    Ok(())
}

#[tokio::test]
async fn native_nntp_verified_pack_recovers_and_imports_in_process() -> Result<()> {
    let tmp = TempDirGuard::new("monarr-native-nntp-pack");
    let root = tmp.0.canonicalize()?;
    let mut cfg = native_queue_config_at(&root);
    let nntp = queue_test_provider(&mut cfg).await;
    let (db, manager, engine, _) = native_importer(&root, &cfg.usenet).await?;
    let (item, episodes, doc, pending) = seed_night_ferry_fixture(&db, &manager).await?;
    #[cfg(not(feature = "requests"))]
    drop(pending);
    let hash = monarr_core::usenet_job_id("usenet", doc.as_bytes());
    let binding = snatched_binding(&item, &episodes, &hash);
    db.bind_usenet_intent("usenet", &binding).await?;
    let mut request = AddTransferRequest::from_source(TransferSource::NzbBytes(doc.into_bytes()));
    request.category = Some("tv".into());
    // An identical manual upload cannot claim the pending catalog grab.
    assert!(engine.add_transfer(request.clone()).await.is_err());
    request.usenet_binding_id = Some(binding.id.clone());
    assert_eq!(engine.add_transfer(request).await?.info_hash, hash);

    let usenet_stop = CancellationToken::new();
    let run_engine = engine.clone();
    let run_stop = usenet_stop.clone();
    let worker =
        tokio::spawn(async move { monarr_core::Module::run(run_engine.as_ref(), run_stop).await });
    serve_night_ferry_nntp(nntp).await;
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if let Some(info) = engine.get_transfer(&hash).await.unwrap() {
                if info.state == TransferState::Completed
                    && info.client_state.as_deref() == Some("verified")
                {
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("native NNTP engine did not verify pack");
    usenet_stop.cancel();
    worker.await.unwrap()?;
    assert!(db.list_media_files(None).await?.is_empty());
    drop((manager, db, engine));

    // Restart with the NNTP provider offline: the verified checkpoint and exact
    // per-episode bytes must survive without re-fetching or duplicating deltas.
    let (db, manager, engine, _) = native_importer(&root, &cfg.usenet).await?;
    let persisted = engine.list_transfers().await?;
    assert_eq!(persisted.len(), 1);
    assert_eq!(persisted[0].info_hash, hash);
    assert_eq!(persisted[0].state, TransferState::Completed);
    assert_eq!(persisted[0].client_state.as_deref(), Some("verified"));
    assert!(persisted[0].save_path.starts_with(&cfg.usenet.download_dir));
    assert_eq!(persisted[0].files.len(), 2);
    for (file, (episode, payload)) in persisted[0].files.iter().zip([
        (2u8, b"payload 2".as_slice()),
        (1u8, b"payload 1".as_slice()),
    ]) {
        assert!(file.path.starts_with(&persisted[0].save_path));
        assert_eq!(
            file.path.file_name().and_then(|s| s.to_str()),
            Some(format!("Night.Ferry.S01E{episode:02}.1080p.WEB-DL.mkv").as_str())
        );
        assert_eq!(file.size_bytes, payload.len() as u64);
        assert_eq!(fs::read(&file.path)?, payload);
    }
    assert!(engine.poll_delta_completions().await?.is_empty());
    let monarr_db::UsenetImport::Ready(info) = db.usenet_import(&hash).await? else {
        panic!("missing native NNTP handoff");
    };
    assert_eq!(info.files.len(), 2);
    let e02_src = &info
        .files
        .iter()
        .find(|f| {
            f.path.file_name().and_then(|s| s.to_str())
                == Some("Night.Ferry.S01E02.1080p.WEB-DL.mkv")
        })
        .expect("missing E02 source")
        .path;
    let dest = SonarrDomain::plan_sonarr_import_path(
        &item,
        &episodes[1..],
        e02_src,
        &manager.load_sonarr_naming().await,
        e02_src.file_stem().unwrap().to_str().unwrap(),
        &[],
    );
    assert!(dest.starts_with(&root));
    fs::create_dir_all(dest.parent().unwrap())?;
    fs::write(&dest, b"payload X")?;

    let stop = CancellationToken::new();
    let watch = async {
        loop {
            if !db.due_import_effects().await.unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        stop.cancel();
    };
    tokio::time::timeout(Duration::from_secs(15), async {
        tokio::join!(manager.handle_event_loop(stop.clone()), watch);
    })
    .await
    .expect("native NNTP startup recovery did not publish E01");
    #[cfg(feature = "requests")]
    check_season_requests(&db, &item.id, &pending, "partially_available").await?;
    assert_eq!(fs::read(&dest)?, b"payload X");
    let mut initial = db.list_media_files(None).await?;
    assert_eq!(initial.len(), 1);
    let first = initial.remove(0);
    assert_eq!(db.due_import_effects().await?, vec![first.id.clone()]);
    let first_identity = StorageEngine::inspect_file(&first.path)?;
    assert_eq!(fs::read(&first.path)?, b"payload 1");
    assert_eq!(
        db.pending_transfer_import_hashes().await?.as_slice(),
        std::slice::from_ref(&hash)
    );
    drop((manager, db, engine));

    // Unblock E02, restart, and replay the remaining slot after E01 commit.
    fs::remove_file(&dest)?;
    let (db, manager, engine, _) = native_importer(&root, &cfg.usenet).await?;
    let held = db.find_transfer_bindings_by_hash(&hash).await?;
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].id, binding.id);
    assert_eq!(held[0].state, TransferBindingState::ReadyToImport);
    assert_eq!(manager.reconcile_pending_imports(None).await?, 1);
    drop((manager, db, engine));

    let (db, manager, engine, _) = native_importer(&root, &cfg.usenet).await?;
    assert!(engine.poll_delta_completions().await?.is_empty());
    assert_eq!(manager.reconcile_pending_imports(None).await?, 0);
    let grabs = db.list_grab_history_for_item(&item.id).await?;
    assert_eq!(grabs.len(), 1);
    assert_eq!(grabs[0].id, format!("usenet:{}", binding.id));
    assert_eq!(grabs[0].outcome, "snatched");
    assert_eq!(grabs[0].info_hash.as_ref(), Some(&hash));
    let imported = db.find_transfer_bindings_by_hash(&hash).await?;
    assert_eq!(imported.len(), 1);
    assert_eq!(imported[0].id, binding.id);
    assert_eq!(imported[0].state, TransferBindingState::Imported);
    let slots = db.list_transfer_file_bindings_by_hash(&hash).await?;
    assert_eq!(slots.len(), 2);
    #[cfg(feature = "requests")]
    check_season_requests(&db, &item.id, &pending, "available").await?;
    let effects = db.due_import_effects().await?;
    assert_eq!(effects.len(), 2);
    let mut mapped_episodes = std::collections::BTreeSet::new();
    for slot in &slots {
        let ep_id = slot.catalog_node_id.as_ref().unwrap();
        assert!(mapped_episodes.insert(ep_id.clone()));
        let file = db
            .get_media_file(slot.media_file_id.as_ref().unwrap())
            .await?
            .unwrap();
        assert_eq!(file.catalog_item_id, item.id);
        assert!(effects.contains(&file.id));
        assert_eq!((slot.dev, slot.ino), (Some(file.dev), Some(file.ino)));
        let (expected_path, expected_bytes) = if ep_id == &episodes[0].id {
            (&first.path, b"payload 1".as_slice())
        } else {
            assert_eq!(ep_id, &episodes[1].id);
            (&dest, b"payload 2".as_slice())
        };
        assert_eq!(file.path, expected_path.as_path());
        assert_eq!(fs::read(&file.path)?, expected_bytes);
    }
    assert_ne!(first.path, dest);
    assert_eq!(db.list_media_files(Some(item.id.clone())).await?.len(), 2);
    assert_eq!(StorageEngine::inspect_file(&first.path)?, first_identity);
    assert_eq!(
        db.list_media_files_including_superseded(None).await?.len(),
        2
    );
    assert_eq!(db.get_media_file(&first.id).await?.unwrap().ino, first.ino);
    assert_eq!(
        db.get_catalog_item(&item.id).await?.unwrap().status,
        "available"
    );
    assert!(db.pending_transfer_import_hashes().await?.is_empty());
    #[cfg(feature = "notifications")]
    deliver_after_restart(&db, &effects).await?;
    Ok(())
}

#[cfg(feature = "media-movies")]
async fn serve_movie_tiers_nntp(nntp: tokio::net::TcpListener, articles: &[(&str, &str, &[u8])]) {
    tokio::time::timeout(Duration::from_secs(15), async {
        let (socket, _) = nntp.accept().await.unwrap();
        let (reader, mut writer) = socket.into_split();
        let mut lines = BufReader::new(reader).lines();
        writer.write_all(b"200 ready\r\n").await.unwrap();
        let mut served = std::collections::BTreeSet::new();
        for _ in 0..articles.len() {
            let line = lines.next_line().await.unwrap().unwrap();
            let msg_id = line
                .strip_prefix("BODY <")
                .and_then(|s| s.strip_suffix('>'))
                .unwrap_or_else(|| panic!("unexpected NNTP command: {line}"));
            assert!(
                served.insert(msg_id.to_owned()),
                "repeated article fetch for <{msg_id}>"
            );
            let (_, filename, payload) = articles
                .iter()
                .find(|(id, _, _)| *id == msg_id)
                .unwrap_or_else(|| panic!("unexpected article id <{msg_id}>"));
            let crc = monarr_usenet::yenc::crc32(payload);
            let mut body = format!(
                "222 0 <{msg_id}> body\r\n=ybegin line=128 size={} name={filename}\r\n",
                payload.len()
            )
            .into_bytes();
            body.extend(payload.iter().map(|byte| byte + 42));
            body.extend_from_slice(
                format!("\r\n=yend size={} crc32={crc:08x}\r\n.\r\n", payload.len()).as_bytes(),
            );
            writer.write_all(&body).await.unwrap();
        }
    })
    .await
    .expect("loopback movie NNTP article exchange");
}

#[cfg(feature = "media-movies")]
#[tokio::test]
async fn native_nntp_two_movie_tiers_recover_and_import_in_process() -> Result<()> {
    let tmp = TempDirGuard::new("monarr-native-nntp-movies");
    let root = tmp.0.canonicalize()?;
    let mut cfg = native_queue_config_at(&root);
    let nntp = queue_test_provider(&mut cfg).await;
    let (db, manager, engine, _) = native_importer(&root, &cfg.usenet).await?;

    let specs = [
        (
            "Glass.Harbor.2023.1080p.WEB-DL-GRP",
            "Glass.Harbor.2023.1080p.WEB-DL.mkv",
            "movie-1080p@fixture",
            b"glass harbor 1080p payload".as_slice(),
            "1080p",
        ),
        (
            "Glass.Harbor.2023.2160p.UHD.BluRay.REMUX-GRP",
            "Glass.Harbor.2023.2160p.UHD.BluRay.REMUX.mkv",
            "movie-2160p@fixture",
            b"glass harbor 2160p remux payload".as_slice(),
            "2160p",
        ),
    ];

    let now = chrono::Utc::now();
    let mut seeded = Vec::new();
    let mut articles = Vec::new();
    let mut item = manager
        .add_item(AddCatalogRequest {
            kind: MediaKind::Movie,
            title: "Glass Harbor".into(),
            year: Some(2023),
            external_id: None,
            quality_profile: Some("uhd-remux".into()),
            monitored: true,
            root_path: None,
        })
        .await?;
    item.metadata_json["allow_dual_version"] = json!(true);
    db.upsert_catalog_item(&item).await?;
    let profile = monarr_scoring::QualityProfile::preset("uhd-remux");
    for (release_title, filename, msg_id, payload, tier_token) in specs {
        let doc = format!(
            r#"<nzb><file subject="{release_title}" poster="fixture"><groups><group>alt.test</group></groups><segments><segment bytes="{}" number="1">{msg_id}</segment></segments></file></nzb>"#,
            payload.len()
        );
        let hash = monarr_core::usenet_job_id("usenet", doc.as_bytes());
        let explanation = monarr_scoring::evaluate_release(release_title, &profile);
        let binding = TransferBinding {
            id: format!("nzb-{hash}"),
            info_hash: hash.clone(),
            catalog_item_id: item.id.clone(),
            node_ids: Vec::new(),
            indexer_id: Some("fixture".into()),
            release_title: release_title.into(),
            grab_score: None,
            grab_cf_score: 0,
            grab_explanation: serde_json::to_value(&explanation)
                .expect("serialize grab explanation"),
            state: TransferBindingState::Snatched,
            hnr_protected: false,
            blocklisted: false,
            blocklist_reason: None,
            created_at: now,
            updated_at: now,
        };
        db.bind_usenet_intent("usenet", &binding).await?;
        let mut request =
            AddTransferRequest::from_source(TransferSource::NzbBytes(doc.into_bytes()));
        request.category = Some("movies".into());
        // An identical manual upload cannot claim the pending catalog grab.
        assert!(engine.add_transfer(request.clone()).await.is_err());
        request.usenet_binding_id = Some(binding.id.clone());
        assert_eq!(engine.add_transfer(request).await?.info_hash, hash);
        articles.push((msg_id, filename, payload));
        seeded.push((binding, hash, filename, payload, tier_token));
    }

    // Dual-version allows one HD + one UHD standard reservation, but rejects a second HD tier.
    let dup_hd_title = "Glass.Harbor.2023.1080p.BluRay-ALT";
    let dup_hd_doc = format!(
        r#"<nzb><file subject="{dup_hd_title}" poster="fixture"><groups><group>alt.test</group></groups><segments><segment bytes="1" number="1">dup-1080p@fixture</segment></segments></file></nzb>"#
    );
    let dup_hd_hash = monarr_core::usenet_job_id("usenet", dup_hd_doc.as_bytes());
    let dup_hd_binding = TransferBinding {
        id: format!("nzb-{dup_hd_hash}"),
        info_hash: dup_hd_hash,
        catalog_item_id: item.id.clone(),
        node_ids: Vec::new(),
        indexer_id: Some("fixture".into()),
        release_title: dup_hd_title.into(),
        grab_score: None,
        grab_cf_score: 0,
        grab_explanation: serde_json::to_value(monarr_scoring::evaluate_release(
            dup_hd_title,
            &profile,
        ))
        .expect("serialize duplicate HD grab explanation"),
        state: TransferBindingState::Snatched,
        hnr_protected: false,
        blocklisted: false,
        blocklist_reason: None,
        created_at: now,
        updated_at: now,
    };
    assert!(matches!(
        db.bind_usenet_intent("usenet", &dup_hd_binding).await,
        Err(MonarrError::Policy(_))
    ));

    let usenet_stop = CancellationToken::new();
    let run_engine = engine.clone();
    let run_stop = usenet_stop.clone();
    let worker =
        tokio::spawn(async move { monarr_core::Module::run(run_engine.as_ref(), run_stop).await });
    serve_movie_tiers_nntp(nntp, &articles).await;
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let mut all_verified = true;
            for (_, hash, _, _, _) in &seeded {
                match engine.get_transfer(hash).await.unwrap() {
                    Some(info)
                        if info.state == TransferState::Completed
                            && info.client_state.as_deref() == Some("verified") => {}
                    _ => {
                        all_verified = false;
                        break;
                    }
                }
            }
            if all_verified {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("native NNTP engine did not verify both movie jobs");
    usenet_stop.cancel();
    worker.await.unwrap()?;
    assert!(db.list_media_files(None).await?.is_empty());
    drop((manager, db, engine));

    // Reopen with NNTP offline before import: both verified manifests and real
    // payload bytes must survive without re-fetching or duplicating deltas.
    let (db, manager, engine, _) = native_importer(&root, &cfg.usenet).await?;
    let persisted = engine.list_transfers().await?;
    assert_eq!(persisted.len(), 2);
    for (_, hash, filename, payload, _) in &seeded {
        let transfer = persisted
            .iter()
            .find(|t| t.info_hash == *hash)
            .expect("missing persisted movie transfer");
        assert_eq!(transfer.state, TransferState::Completed);
        assert_eq!(transfer.client_state.as_deref(), Some("verified"));
        assert!(transfer.save_path.starts_with(&cfg.usenet.download_dir));
        assert_eq!(transfer.files.len(), 1);
        let file = &transfer.files[0];
        assert!(file.path.starts_with(&transfer.save_path));
        assert_eq!(
            file.path.file_name().and_then(|s| s.to_str()),
            Some(*filename)
        );
        assert_eq!(file.size_bytes, payload.len() as u64);
        assert_eq!(fs::read(&file.path)?, *payload);

        let monarr_db::UsenetImport::Ready(info) = db.usenet_import(hash).await? else {
            panic!("missing native NNTP movie handoff for {hash}");
        };
        assert_eq!(info.files.len(), 1);
        assert_eq!(fs::read(&info.files[0].path)?, *payload);
    }
    assert!(engine.poll_delta_completions().await?.is_empty());
    assert!(db.list_media_files(None).await?.is_empty());

    let stop = CancellationToken::new();
    let watch = async {
        loop {
            if db
                .pending_transfer_import_hashes()
                .await
                .unwrap()
                .is_empty()
                && db.list_media_files(None).await.unwrap().len() == 2
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        stop.cancel();
    };
    tokio::time::timeout(Duration::from_secs(15), async {
        tokio::join!(manager.handle_event_loop(stop.clone()), watch);
    })
    .await
    .expect("native NNTP movie startup recovery did not import both tiers");

    let mut quality_labels = std::collections::BTreeSet::new();
    let mut dest_paths = std::collections::BTreeSet::new();
    let movie_root = root.join("movies");
    let grabs = db.list_grab_history_for_item(&item.id).await?;
    assert_eq!(grabs.len(), 2);
    for (binding, hash, _, payload, tier_token) in &seeded {
        let grab = grabs
            .iter()
            .find(|grab| grab.id == format!("usenet:{}", binding.id))
            .expect("each tier has a grab");
        assert_eq!(grab.outcome, "snatched");
        assert_eq!(grab.info_hash.as_ref(), Some(hash));

        let imported = db.find_transfer_bindings_by_hash(hash).await?;
        assert_eq!(imported.len(), 1);
        assert_eq!(imported[0].id, binding.id);
        assert_eq!(imported[0].state, TransferBindingState::Imported);

        let slots = db.list_transfer_file_bindings_by_hash(hash).await?;
        assert_eq!(slots.len(), 1);
        assert!(slots[0].catalog_node_id.is_none());
        let file = db
            .get_media_file(slots[0].media_file_id.as_ref().unwrap())
            .await?
            .unwrap();
        assert_eq!(file.catalog_item_id, item.id);
        assert_eq!(
            (slots[0].dev, slots[0].ino),
            (Some(file.dev), Some(file.ino))
        );
        assert!(file.path.starts_with(&movie_root));
        assert_eq!(fs::read(&file.path)?, *payload);
        assert!(
            file.quality_label.contains(tier_token),
            "expected {tier_token} in quality_label {}",
            file.quality_label
        );
        assert!(quality_labels.insert(file.quality_label.clone()));
        assert_eq!(
            file.score, 0,
            "format points are independent of the resolution"
        );
        assert!(dest_paths.insert(file.path.clone()));
        assert_eq!(
            db.get_catalog_item(&item.id).await?.unwrap().status,
            "available"
        );
    }
    assert_eq!(quality_labels.len(), 2);
    assert_eq!(dest_paths.len(), 2);
    assert_eq!(db.list_media_files(None).await?.len(), 2);
    assert!(db.pending_transfer_import_hashes().await?.is_empty());
    drop((manager, db, engine));

    // Reopen again after import: replay must be idempotent with real bytes intact.
    let (db, manager, engine, _) = native_importer(&root, &cfg.usenet).await?;
    assert!(engine.poll_delta_completions().await?.is_empty());
    assert_eq!(manager.reconcile_pending_imports(None).await?, 0);
    assert_eq!(db.list_media_files(None).await?.len(), 2);
    let files = db.list_media_files(Some(item.id.clone())).await?;
    assert_eq!(files.len(), 2);
    for (_, _, _, payload, tier) in &seeded {
        let file = files
            .iter()
            .find(|f| f.quality_label.contains(*tier))
            .expect("missing film tier after restart");
        assert!(dest_paths.contains(&file.path));
        assert_eq!(fs::read(&file.path)?, *payload);
    }
    Ok(())
}

#[derive(Clone)]
struct TxPeerTorrent {
    id: u64,
    hash: String,
    name: String,
    status: u64,
    download_dir: String,
    added_date: i64,
    labels: Vec<String>,
    percent_done: f64,
    uploaded_ever: u64,
    upload_ratio: f64,
    seconds_seeding: u64,
    is_private: bool,
    tracker_announce: String,
    files: Vec<(String, u64)>,
}

#[derive(Default)]
struct TxPeerState {
    seeded: Vec<TxPeerTorrent>,
    torrents: Vec<TxPeerTorrent>,
    removed_hashes: Vec<String>,
    session_token: u64,
}

async fn spawn_tx_peer(
    state: Arc<std::sync::Mutex<TxPeerState>>,
) -> Result<(String, tokio::task::JoinHandle<()>)> {
    use tokio::io::AsyncReadExt;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let handle = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let state = Arc::clone(&state);
            tokio::spawn(async move {
                let mut reader = BufReader::new(stream);
                let mut request_line = String::new();
                if reader.read_line(&mut request_line).await.unwrap_or(0) == 0 {
                    return;
                }
                let mut content_length = 0usize;
                let mut session_id = None;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    let lower = line.to_ascii_lowercase();
                    if let Some(len) = lower.strip_prefix("content-length:") {
                        content_length = len.trim().parse().unwrap_or(0);
                    } else if let Some(sid) = lower.strip_prefix("x-transmission-session-id:") {
                        let _ = sid;
                        session_id = line.split_once(':').map(|(_, v)| v.trim().to_owned());
                    }
                }
                let mut body = vec![0u8; content_length];
                if reader.read_exact(&mut body).await.is_err() {
                    return;
                }
                let req: Value = serde_json::from_slice(&body).unwrap_or_default();
                let (status_line, extra_header, resp_body) = {
                    let mut guard = state.lock().unwrap();
                    let expected_sid = format!("tx-sid-{}", guard.session_token.max(1));
                    if session_id.as_deref() != Some(expected_sid.as_str()) {
                        if guard.session_token == 0 {
                            guard.session_token = 1;
                        }
                        let sid = format!("tx-sid-{}", guard.session_token);
                        (
                            "409 Conflict",
                            format!("X-Transmission-Session-Id: {sid}\r\n"),
                            String::new(),
                        )
                    } else {
                        let method = req["method"].as_str().unwrap_or("");
                        let args = &req["arguments"];
                        let result = match method {
                            "session-get" => {
                                json!({"version": "4.0.6", "rpc-version": 17})
                            }
                            "torrent-add" => {
                                let filename = args["filename"].as_str().unwrap_or("");
                                let hash = filename
                                    .split("btih:")
                                    .nth(1)
                                    .and_then(|s| s.split('&').next())
                                    .unwrap_or("")
                                    .to_ascii_lowercase();
                                let labels: Vec<String> =
                                    serde_json::from_value(args["labels"].clone())
                                        .unwrap_or_default();
                                if let Some(existing) = guard
                                    .torrents
                                    .iter()
                                    .find(|t| t.hash.eq_ignore_ascii_case(&hash))
                                {
                                    json!({
                                        "torrent-duplicate": {
                                            "id": existing.id,
                                            "hashString": existing.hash,
                                            "name": existing.name
                                        }
                                    })
                                } else if let Some(mut added) = guard
                                    .seeded
                                    .iter()
                                    .find(|t| t.hash.eq_ignore_ascii_case(&hash))
                                    .cloned()
                                {
                                    added.labels = labels;
                                    let reply = json!({
                                        "torrent-added": {
                                            "id": added.id,
                                            "hashString": added.hash,
                                            "name": added.name
                                        }
                                    });
                                    guard.torrents.push(added);
                                    reply
                                } else {
                                    json!({})
                                }
                            }
                            "torrent-get" => {
                                let filter_ids: Option<Vec<String>> =
                                    args["ids"].as_array().map(|arr| {
                                        arr.iter()
                                            .filter_map(|v| v.as_str().map(str::to_ascii_lowercase))
                                            .collect()
                                    });
                                let torrents: Vec<Value> = guard
                                    .torrents
                                    .iter()
                                    .filter(|t| {
                                        filter_ids
                                            .as_ref()
                                            .is_none_or(|ids| ids.iter().any(|id| id == &t.hash))
                                    })
                                    .map(|t| {
                                        let total: u64 = t.files.iter().map(|(_, sz)| *sz).sum();
                                        let left =
                                            if t.percent_done >= 1.0 { 0 } else { total / 2 };
                                        let files: Vec<Value> = t
                                            .files
                                            .iter()
                                            .map(|(name, sz)| {
                                                let done = if t.percent_done >= 1.0 {
                                                    *sz
                                                } else {
                                                    *sz / 2
                                                };
                                                json!({
                                                    "name": name,
                                                    "length": sz,
                                                    "bytesCompleted": done
                                                })
                                            })
                                            .collect();
                                        let file_stats: Vec<Value> = t
                                            .files
                                            .iter()
                                            .map(|(_, sz)| {
                                                let done = if t.percent_done >= 1.0 {
                                                    *sz
                                                } else {
                                                    *sz / 2
                                                };
                                                json!({
                                                    "bytesCompleted": done,
                                                    "wanted": true,
                                                    "priority": 0
                                                })
                                            })
                                            .collect();
                                        json!({
                                            "id": t.id,
                                            "hashString": t.hash,
                                            "name": t.name,
                                            "status": t.status,
                                            "downloadDir": t.download_dir,
                                            "addedDate": t.added_date,
                                            "error": 0,
                                            "labels": t.labels,
                                            "metadataPercentComplete": 1.0,
                                            "totalSize": total,
                                            "leftUntilDone": left,
                                            "haveUnchecked": 0,
                                            "haveValid": total - left,
                                            "percentDone": t.percent_done,
                                            "uploadedEver": t.uploaded_ever,
                                            "uploadRatio": t.upload_ratio,
                                            "secondsSeeding": t.seconds_seeding,
                                            "isPrivate": t.is_private,
                                            "trackers": [{"announce": t.tracker_announce}],
                                            "trackerStats": [{"lastAnnounceResult": "success"}],
                                            "files": files,
                                            "fileStats": file_stats
                                        })
                                    })
                                    .collect();
                                json!({"torrents": torrents})
                            }
                            "torrent-remove" => {
                                if let Some(ids) = args["ids"].as_array() {
                                    for id in ids {
                                        if let Some(h) = id.as_str() {
                                            let h_lower = h.to_ascii_lowercase();
                                            guard
                                                .torrents
                                                .retain(|t| !t.hash.eq_ignore_ascii_case(&h_lower));
                                            guard.removed_hashes.push(h_lower);
                                        }
                                    }
                                }
                                json!({})
                            }
                            _ => json!({}),
                        };
                        (
                            "200 OK",
                            String::new(),
                            json!({"result": "success", "arguments": result}).to_string(),
                        )
                    }
                };
                let reply = format!(
                    "HTTP/1.1 {status_line}\r\n{extra_header}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                    resp_body.len()
                );
                let _ = reader.get_mut().write_all(reply.as_bytes()).await;
            });
        }
    });
    Ok((format!("http://{addr}/transmission/rpc"), handle))
}

#[allow(dead_code)]
pub(super) fn build_bencoded_v1_torrent(
    announce: &str,
    dir_name: &str,
    files: &[(&str, &[u8])],
) -> Vec<u8> {
    let mut all_bytes = Vec::new();
    for (_, data) in files {
        all_bytes.extend_from_slice(data);
    }
    let piece_hash = ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, &all_bytes);
    let mut out = Vec::new();
    out.extend_from_slice(b"d8:announce");
    out.extend_from_slice(format!("{}:{}", announce.len(), announce).as_bytes());
    out.extend_from_slice(b"4:infod5:filesl");
    for (name, data) in files {
        out.extend_from_slice(b"d6:lengthi");
        out.extend_from_slice(data.len().to_string().as_bytes());
        out.extend_from_slice(b"e4:pathl");
        out.extend_from_slice(format!("{}:{}", name.len(), name).as_bytes());
        out.extend_from_slice(b"ee");
    }
    out.extend_from_slice(b"e4:name");
    out.extend_from_slice(format!("{}:{}", dir_name.len(), dir_name).as_bytes());
    out.extend_from_slice(b"12:piece lengthi16384e6:pieces20:");
    out.extend_from_slice(piece_hash.as_ref());
    out.extend_from_slice(b"ee");
    out
}

#[tokio::test]
async fn torrent_verified_pack_mirrored_hash_paused_sibling_and_obsolete_attempt_replay(
) -> Result<()> {
    use monarr_clients::TransmissionBackend;
    use monarr_core::config::TransmissionConfig;
    use monarr_core::{DeletePolicy, TransferAction, TransferAttemptRef, TransferBackendKind};

    let tmp = TempDirGuard::new("monarr-p04d-verified-pack");
    let root = tmp.0.canonicalize()?;
    let dl_primary = root.join("dl-primary");
    let dl_mirror = root.join("dl-mirror");
    let pack_dir_primary = dl_primary.join("Night.Ferry.S01");
    let pack_dir_mirror = dl_mirror.join("Night.Ferry.S01");
    fs::create_dir_all(&pack_dir_primary)?;
    fs::create_dir_all(&pack_dir_mirror)?;

    let e01_name = "Night.Ferry.S01E01.1080p.WEB-DL.mkv";
    let e02_name = "Night.Ferry.S01E02.1080p.WEB-DL.mkv";
    let sibling_name = "Night.Ferry.S01E03.1080p.WEB-DL.mkv";
    let e01_bytes = b"pack payload e01";
    let e02_bytes = b"pack payload e02";
    let sibling_bytes = b"paused sibling payload";

    let e01_src = pack_dir_primary.join(e01_name);
    let e02_src = pack_dir_primary.join(e02_name);
    let sibling_src = dl_primary.join(sibling_name);
    fs::write(&e01_src, e01_bytes)?;
    fs::write(&e02_src, e02_bytes)?;
    fs::write(&sibling_src, sibling_bytes)?;
    let mirror_e01_src = pack_dir_mirror.join(e01_name);
    let mirror_e02_src = pack_dir_mirror.join(e02_name);
    fs::write(&mirror_e01_src, e01_bytes)?;
    fs::write(&mirror_e02_src, e02_bytes)?;

    let e01_src_id = StorageEngine::inspect_file(&e01_src)?;
    let e02_src_id = StorageEngine::inspect_file(&e02_src)?;
    let mirror_e01_src_id = StorageEngine::inspect_file(&mirror_e01_src)?;
    let mirror_e02_src_id = StorageEngine::inspect_file(&mirror_e02_src)?;
    let sibling_src_id = StorageEngine::inspect_file(&sibling_src)?;

    const PACK_HASH: &str = "1111222233334444555566667777888899990000";
    const SIBLING_HASH: &str = "aaaa22223333444455556666777788889999bbbb";

    let primary_state = Arc::new(std::sync::Mutex::new(TxPeerState {
        seeded: vec![
            TxPeerTorrent {
                id: 101,
                hash: PACK_HASH.into(),
                name: "Night.Ferry.S01.1080p.WEB-DL".into(),
                status: 6,
                download_dir: dl_primary.to_string_lossy().into_owned(),
                added_date: 1_700_000_000,
                labels: Vec::new(),
                percent_done: 1.0,
                uploaded_ever: 2048,
                upload_ratio: 1.5,
                seconds_seeding: 3600,
                is_private: true,
                tracker_announce: "https://tracker-a.example/announce".into(),
                files: vec![
                    (
                        format!("Night.Ferry.S01/{e01_name}"),
                        e01_bytes.len() as u64,
                    ),
                    (
                        format!("Night.Ferry.S01/{e02_name}"),
                        e02_bytes.len() as u64,
                    ),
                ],
            },
            TxPeerTorrent {
                id: 102,
                hash: SIBLING_HASH.into(),
                name: "Night.Ferry.S01E03.1080p.WEB-DL".into(),
                status: 0,
                download_dir: dl_primary.to_string_lossy().into_owned(),
                added_date: 1_700_000_100,
                labels: Vec::new(),
                percent_done: 0.5,
                uploaded_ever: 512,
                upload_ratio: 0.25,
                seconds_seeding: 120,
                is_private: true,
                tracker_announce: "https://tracker-a.example/announce".into(),
                files: vec![(sibling_name.into(), sibling_bytes.len() as u64)],
            },
        ],
        ..Default::default()
    }));
    let mirror_state = Arc::new(std::sync::Mutex::new(TxPeerState {
        seeded: vec![TxPeerTorrent {
            id: 201,
            hash: PACK_HASH.into(),
            name: "Night.Ferry.S01.1080p.WEB-DL".into(),
            status: 6,
            download_dir: dl_mirror.to_string_lossy().into_owned(),
            added_date: 1_700_000_200,
            labels: Vec::new(),
            percent_done: 1.0,
            uploaded_ever: 4096,
            upload_ratio: 2.5,
            seconds_seeding: 7200,
            is_private: true,
            tracker_announce: "https://tracker-b.example/announce".into(),
            files: vec![
                (
                    format!("Night.Ferry.S01/{e01_name}"),
                    e01_bytes.len() as u64,
                ),
                (
                    format!("Night.Ferry.S01/{e02_name}"),
                    e02_bytes.len() as u64,
                ),
            ],
        }],
        ..Default::default()
    }));

    let (primary_url, primary_peer) = spawn_tx_peer(Arc::clone(&primary_state)).await?;
    let (mirror_url, mirror_peer) = spawn_tx_peer(Arc::clone(&mirror_state)).await?;

    let db_path = root.join("p04d.db");
    let open_stack = || -> Result<(Database, TransferRouter, MediaManager, EventBus)> {
        let db = Database::open(&db_path)?;
        let events = EventBus::new(64);
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let manager = MediaManager::new(
            MediaConfig {
                tv_root: root.join("tv"),
                movie_root: root.join("movies"),
                ..Default::default()
            },
            ImportMode::Hardlink,
            db.clone(),
            StorageEngine::new(db.clone()),
            IndexerHub::from_configs(&[], db.clone(), events.clone())?,
            router.clone(),
            events.clone(),
        );
        Ok((db, router, manager, events))
    };

    let (db, router, manager, events) = open_stack()?;
    let primary_backend = Arc::new(TransmissionBackend::new_named(
        "tx-primary",
        TransmissionConfig {
            url: primary_url.clone(),
            username: None,
            password: None,
            read_only: false,
            path_mappings: Vec::new(),
        },
    )?);
    let mirror_backend = Arc::new(TransmissionBackend::new_named(
        "tx-mirror",
        TransmissionConfig {
            url: mirror_url.clone(),
            username: None,
            password: None,
            read_only: false,
            path_mappings: Vec::new(),
        },
    )?);
    router.register_backend(primary_backend.clone()).await;
    router.register_backend(mirror_backend.clone()).await;

    let (item, episodes, _, _) = seed_night_ferry_fixture(&db, &manager).await?;
    let now = chrono::Utc::now();
    let e03 = CatalogNode {
        id: "episode-3".into(),
        catalog_item_id: item.id.clone(),
        parent_node_id: None,
        node_kind: CatalogNodeKind::Episode,
        index_number: Some(1),
        secondary_index: Some(3),
        title: "Episode 3".into(),
        monitored: true,
        air_or_release_at: Some(now),
        status: NodeStatus::Downloading,
        cutoff_met: false,
        domain_meta: json!({}),
        created_at: now,
        updated_at: now,
    };
    db.upsert_catalog_node(&e03).await?;

    // Reserve and accept gen 1 on primary, mirror gen 1 on mirror, and paused sibling on primary.
    let mut gen1_binding = snatched_binding(&item, &episodes, PACK_HASH);
    gen1_binding.id = format!("tx-gen1-{PACK_HASH}");
    let gen1_attempt = db
        .reserve_torrent_target(
            TransferBackendKind::Transmission,
            "tx-primary",
            Some("tv".into()),
            &gen1_binding,
            true,
        )
        .await?;
    assert_eq!(gen1_attempt.generation, 1);
    let gen1_ref: TransferAttemptRef = gen1_attempt.reference()?;

    let mut mirror_binding = snatched_binding(&item, &episodes, PACK_HASH);
    mirror_binding.id = format!("tx-mirror-{PACK_HASH}");
    let mirror_attempt = db
        .reserve_torrent_target(
            TransferBackendKind::Transmission,
            "tx-mirror",
            Some("tv".into()),
            &mirror_binding,
            true,
        )
        .await?;
    assert_eq!(mirror_attempt.generation, 1);

    let mut sibling_binding = snatched_binding(&item, std::slice::from_ref(&e03), SIBLING_HASH);
    sibling_binding.id = format!("tx-sibling-{SIBLING_HASH}");
    sibling_binding.release_title = "Night.Ferry.S01E03.1080p.WEB-DL".into();
    let sibling_attempt = db
        .reserve_torrent_target(
            TransferBackendKind::Transmission,
            "tx-primary",
            Some("tv".into()),
            &sibling_binding,
            true,
        )
        .await?;
    assert_eq!(sibling_attempt.generation, 1);

    let add_bound = |instance: &str, hash: &str, marker: &str, dir: &Path| {
        let mut req = AddTransferRequest::from_source(TransferSource::Magnet(format!(
            "magnet:?xt=urn:btih:{hash}"
        )));
        req.instance_id = Some(instance.into());
        req.preferred_backend = Some(TransferBackendKind::Transmission);
        req.category = Some("tv".into());
        req.save_path = Some(dir.to_path_buf());
        req.tags = vec![marker.to_owned()];
        req
    };

    // Pre-seeded peers must not report any torrent until explicitly added.
    assert!(router.list_transfers().await?.is_empty());

    let gen1_info = router
        .add_bound_transfer(add_bound(
            "tx-primary",
            PACK_HASH,
            &gen1_attempt.marker(),
            &dl_primary,
        ))
        .await
        .map_err(|e| e.into_inner())?;
    db.accept_torrent(&gen1_attempt.job_id, &gen1_info).await?;

    // CLI-04: router unconditionally refuses duplicate infohash across clients.
    assert!(router
        .add_bound_transfer(add_bound(
            "tx-mirror",
            PACK_HASH,
            &mirror_attempt.marker(),
            &dl_mirror,
        ))
        .await
        .is_err());
    let mirror_info = mirror_backend
        .add_bound_transfer(add_bound(
            "tx-mirror",
            PACK_HASH,
            &mirror_attempt.marker(),
            &dl_mirror,
        ))
        .await
        .map_err(|e| e.into_inner())?;
    db.accept_torrent(&mirror_attempt.job_id, &mirror_info)
        .await?;

    let sibling_info = router
        .add_bound_transfer(add_bound(
            "tx-primary",
            SIBLING_HASH,
            &sibling_attempt.marker(),
            &dl_primary,
        ))
        .await
        .map_err(|e| e.into_inner())?;
    db.accept_torrent(&sibling_attempt.job_id, &sibling_info)
        .await?;

    // Real duplicate rejection: router pre-check and Transmission torrent-duplicate receipt.
    assert!(router
        .add_bound_transfer(add_bound(
            "tx-primary",
            PACK_HASH,
            "monarr-dup-router",
            &dl_primary,
        ))
        .await
        .is_err());
    assert!(primary_backend
        .add_bound_transfer(add_bound(
            "tx-primary",
            PACK_HASH,
            "monarr-dup-direct",
            &dl_primary,
        ))
        .await
        .is_err());
    let live_gen1 = primary_backend.get_transfer(PACK_HASH).await?.unwrap();
    assert!(live_gen1.tags.contains(&gen1_attempt.marker()));
    assert!(!live_gen1.tags.iter().any(|t| t == "monarr-dup-direct"));

    // Import E01 and E02 from gen 1 using real hardlinks.
    let imported = manager.complete_transfer_attempt(&gen1_ref).await?;
    assert_eq!(imported.len(), 2);
    assert!(imported.iter().all(|r| r.hardlinked));
    let media_files = db.list_media_files(Some(item.id.clone())).await?;
    assert_eq!(media_files.len(), 2);
    let mut gen1_media_ids: Vec<String> = media_files.iter().map(|f| f.id.clone()).collect();
    gen1_media_ids.sort_unstable();
    assert_eq!(db.due_import_effects().await?.len(), 2);
    let e01_dest_id = StorageEngine::inspect_file(&imported[0].dest_path)?;
    let e02_dest_id = StorageEngine::inspect_file(&imported[1].dest_path)?;
    assert_eq!(
        (e01_dest_id.dev, e01_dest_id.ino),
        (e01_src_id.dev, e01_src_id.ino)
    );
    assert_eq!(
        (e02_dest_id.dev, e02_dest_id.ino),
        (e02_src_id.dev, e02_src_id.ino)
    );
    assert!(e01_dest_id.nlink >= 2 && e02_dest_id.nlink >= 2);

    // Replace primary attempt: remove gen 1 through the adapter, confirm retirement,
    // then reserve & explicitly re-add gen 2 on primary.
    primary_backend
        .control_transfer(
            PACK_HASH,
            TransferAction::Remove,
            DeletePolicy::SafeHardlink,
        )
        .await?;
    assert!(primary_backend.get_transfer(PACK_HASH).await?.is_none());
    assert!(mirror_backend.get_transfer(PACK_HASH).await?.is_some());
    assert!(primary_backend.get_transfer(SIBLING_HASH).await?.is_some());
    db.confirm_torrent_removal(&gen1_ref).await?;
    assert!(db.active_attempt(&gen1_ref).await.is_err());
    let mut gen2_binding = snatched_binding(&item, &episodes, PACK_HASH);
    gen2_binding.id = format!("tx-gen2-{PACK_HASH}");
    let gen2_attempt = db
        .reserve_torrent_target(
            TransferBackendKind::Transmission,
            "tx-primary",
            Some("tv".into()),
            &gen2_binding,
            true,
        )
        .await?;
    assert_eq!(gen2_attempt.generation, 2);
    {
        let mut guard = primary_state.lock().unwrap();
        let t = guard
            .seeded
            .iter_mut()
            .find(|t| t.hash == PACK_HASH)
            .unwrap();
        t.uploaded_ever = 8192;
        t.upload_ratio = 3.0;
        t.seconds_seeding = 14400;
    }
    assert!(router
        .add_bound_transfer(add_bound(
            "tx-primary",
            PACK_HASH,
            &gen2_attempt.marker(),
            &dl_primary,
        ))
        .await
        .is_err());
    let gen2_info = primary_backend
        .add_bound_transfer(add_bound(
            "tx-primary",
            PACK_HASH,
            &gen2_attempt.marker(),
            &dl_primary,
        ))
        .await
        .map_err(|e| e.into_inner())?;
    db.accept_torrent(&gen2_attempt.job_id, &gen2_info).await?;

    // Race Guardian/Cleanuperr/Cross-seed dry-run observations and obsolete gen 1
    // late removal/completion concurrently under shared R01 pressure with a
    // verified R09 range read held live.
    contending_seed::race_contending_observations_and_late_removal(
        contending_seed::ContendingSeedSpec {
            db: db.clone(),
            manager: manager.clone(),
            router: router.clone(),
            events: events.clone(),
            root: root.clone(),
            dl_primary: dl_primary.clone(),
            dl_mirror: dl_mirror.clone(),
            pack_hash: PACK_HASH,
            sibling_hash: SIBLING_HASH,
            gen1_ref: gen1_ref.clone(),
            gen1_job_id: gen1_attempt.job_id.clone(),
            gen1_info: gen1_info.clone(),
            e01_media_id: imported[0].media_file_id.clone(),
            e01_name,
            e02_name,
            e01_bytes,
            e02_bytes,
            e01_expected_dev_ino: (e01_src_id.dev, e01_src_id.ino),
        },
    )
    .await?;

    // Replay obsolete attempt readiness and ambiguous completion events through the event loop.
    let stop = CancellationToken::new();
    let loop_task = tokio::spawn({
        let manager = manager.clone();
        let stop = stop.clone();
        async move {
            manager.handle_event_loop(stop).await;
        }
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        while manager.active_shared_loop_count() == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("obsolete event replay subscription timed out");
    events.publish(monarr_core::MonarrEvent::TransferAttemptReady {
        attempt: gen1_ref.clone(),
        at: chrono::Utc::now(),
    });
    events.publish(monarr_core::MonarrEvent::TransferCompleted {
        info_hash: PACK_HASH.into(),
        name: "Night.Ferry.S01.1080p.WEB-DL".into(),
        backend: TransferBackendKind::Transmission,
        save_path: dl_primary.clone(),
        at: chrono::Utc::now(),
    });
    tokio::time::sleep(Duration::from_millis(120)).await;
    stop.cancel();
    tokio::time::timeout(Duration::from_secs(5), loop_task)
        .await
        .expect("obsolete event replay timed out")
        .expect("obsolete event replay task panicked");

    // Reopen database & manager and verify active generations, tracker counters, slots, hardlinks, sibling & zero retirement.
    drop((manager, db, router, events));
    let (db, router, manager, _) = open_stack()?;
    router.register_backend(primary_backend).await;
    router.register_backend(mirror_backend).await;
    assert_eq!(manager.reconcile_pending_imports(None).await?, 0);

    let pack_attempts = db.torrent_attempts_for_hash(PACK_HASH).await?;
    assert_eq!(pack_attempts.len(), 2);
    let primary_active = pack_attempts
        .iter()
        .find(|a| a.instance_id == "tx-primary")
        .expect("missing active primary attempt");
    let mirror_active = pack_attempts
        .iter()
        .find(|a| a.instance_id == "tx-mirror")
        .expect("missing active mirror attempt");
    assert_eq!(primary_active.generation, 2);
    assert_eq!(mirror_active.generation, 1);
    assert!(db.active_attempt(&gen1_attempt.reference()?).await.is_err());

    let sibling_attempts = db.torrent_attempts_for_hash(SIBLING_HASH).await?;
    assert_eq!(sibling_attempts.len(), 1);
    assert_eq!(sibling_attempts[0].generation, 1);

    let mut live_rows = router.list_transfers().await?;
    router.hydrate_transfers(&mut live_rows).await?;
    assert_eq!(live_rows.len(), 3);
    let primary_row = live_rows
        .iter()
        .find(|r| r.instance_id == "tx-primary" && r.info_hash == PACK_HASH)
        .unwrap();
    assert_eq!(primary_row.state, TransferState::Seeding);
    assert_eq!(
        primary_row.tracker_domain.as_deref(),
        Some("tracker-a.example")
    );
    assert!(primary_row.tags.contains(&gen2_attempt.marker()));
    assert_eq!(primary_row.uploaded_bytes, 8192);
    assert!((primary_row.ratio - 3.0).abs() < 1e-6);
    assert_eq!(primary_row.seed_time_secs, 14400);

    let mirror_row = live_rows
        .iter()
        .find(|r| r.instance_id == "tx-mirror" && r.info_hash == PACK_HASH)
        .unwrap();
    assert_eq!(mirror_row.state, TransferState::Seeding);
    assert_eq!(
        mirror_row.tracker_domain.as_deref(),
        Some("tracker-b.example")
    );
    assert!(mirror_row.tags.contains(&mirror_attempt.marker()));
    assert_eq!(mirror_row.uploaded_bytes, 4096);
    assert!((mirror_row.ratio - 2.5).abs() < 1e-6);
    assert_eq!(mirror_row.seed_time_secs, 7200);

    let sibling_row = live_rows
        .iter()
        .find(|r| r.instance_id == "tx-primary" && r.info_hash == SIBLING_HASH)
        .unwrap();
    assert_eq!(sibling_row.state, TransferState::Paused);
    assert_eq!(
        sibling_row.tracker_domain.as_deref(),
        Some("tracker-a.example")
    );
    assert!(sibling_row.tags.contains(&sibling_attempt.marker()));
    assert_eq!(sibling_row.uploaded_bytes, 512);
    assert!((sibling_row.ratio - 0.25).abs() < 1e-6);
    assert_eq!(sibling_row.seed_time_secs, 120);

    // Retired generation slots are hidden from active target_slots; verify the
    // tombstoned held binding and generation-1 primary receipts directly, verify
    // exact active source inventories for gen 2 primary and the mirror, and
    // prove no file receipts were misattributed to gen 2 or the mirror.
    let slot_debug = |slots: &[monarr_core::TransferFileBinding]| -> String {
        slots
            .iter()
            .map(|s| {
                format!(
                    "idx={} path={} item={} node={:?} mf={:?} dev={:?} ino={:?} imported={}",
                    s.file_index,
                    s.relative_path,
                    s.catalog_item_id,
                    s.catalog_node_id,
                    s.media_file_id,
                    s.dev,
                    s.ino,
                    s.imported_at.is_some()
                )
            })
            .collect::<Vec<_>>()
            .join("; ")
    };
    let gen1_active_slots = db.target_slots(PACK_HASH, Some(&gen1_binding.id)).await?;
    assert!(
        gen1_active_slots.is_empty(),
        "retired gen1 binding should have no active target_slots: [{}]",
        slot_debug(&gen1_active_slots)
    );

    let mut gen2_slots = db.target_slots(PACK_HASH, Some(&gen2_binding.id)).await?;
    gen2_slots.sort_by_key(|s| s.file_index);
    let gen2_debug = slot_debug(&gen2_slots);
    assert_eq!(
        gen2_slots.len(),
        2,
        "expected 2 active target_slots for gen2 primary: [{gen2_debug}]"
    );
    for (expected_idx, (slot, (ep, src_id, dest_id, exp_name))) in gen2_slots
        .iter()
        .zip([
            (&episodes[0], &e01_src_id, &e01_dest_id, e01_name),
            (&episodes[1], &e02_src_id, &e02_dest_id, e02_name),
        ])
        .enumerate()
    {
        assert_eq!(
            slot.info_hash, PACK_HASH,
            "gen2 slot hash mismatch: [{gen2_debug}]"
        );
        assert_eq!(
            slot.file_index, expected_idx,
            "gen2 slot index mismatch: [{gen2_debug}]"
        );
        assert_eq!(
            slot.relative_path, exp_name,
            "gen2 slot path mismatch: [{gen2_debug}]"
        );
        assert_eq!(
            slot.catalog_item_id, item.id,
            "gen2 slot item mismatch: [{gen2_debug}]"
        );
        assert_eq!(
            slot.catalog_node_id.as_deref(),
            Some(ep.id.as_str()),
            "gen2 slot node mismatch: [{gen2_debug}]"
        );
        assert_eq!(
            (slot.dev, slot.ino),
            (Some(src_id.dev), Some(src_id.ino)),
            "gen2 slot source dev/ino mismatch: [{gen2_debug}]"
        );
        assert_eq!(
            (slot.dev, slot.ino),
            (Some(dest_id.dev), Some(dest_id.ino)),
            "gen2 slot expected hardlink dev/ino mismatch: [{gen2_debug}]"
        );
        assert!(
            slot.media_file_id.is_none() && slot.imported_at.is_none(),
            "gen2 active inventory slot must not carry gen1 import receipt: [{gen2_debug}]"
        );
    }

    let mut mirror_slots = db.target_slots(PACK_HASH, Some(&mirror_binding.id)).await?;
    mirror_slots.sort_by_key(|s| s.file_index);
    let mirror_debug = slot_debug(&mirror_slots);
    assert_eq!(
        mirror_slots.len(),
        2,
        "expected 2 active target_slots for mirror: [{mirror_debug}]"
    );
    for (expected_idx, (slot, (ep, mirror_src_id, primary_src_id, exp_name))) in mirror_slots
        .iter()
        .zip([
            (&episodes[0], &mirror_e01_src_id, &e01_src_id, e01_name),
            (&episodes[1], &mirror_e02_src_id, &e02_src_id, e02_name),
        ])
        .enumerate()
    {
        assert_eq!(
            slot.info_hash, PACK_HASH,
            "mirror slot hash mismatch: [{mirror_debug}]"
        );
        assert_eq!(
            slot.file_index, expected_idx,
            "mirror slot index mismatch: [{mirror_debug}]"
        );
        assert_eq!(
            slot.relative_path, exp_name,
            "mirror slot path mismatch: [{mirror_debug}]"
        );
        assert_eq!(
            slot.catalog_item_id, item.id,
            "mirror slot item mismatch: [{mirror_debug}]"
        );
        assert_eq!(
            slot.catalog_node_id.as_deref(),
            Some(ep.id.as_str()),
            "mirror slot node mismatch: [{mirror_debug}]"
        );
        assert!(
            slot.media_file_id.is_none() && slot.imported_at.is_none(),
            "mirror active inventory slot must have no imported media_file_id or imported_at: [{mirror_debug}]"
        );
        assert_eq!(
            (slot.dev, slot.ino),
            (Some(mirror_src_id.dev), Some(mirror_src_id.ino)),
            "mirror slot source dev/ino mismatch: [{mirror_debug}]"
        );
        assert_ne!(
            (slot.dev, slot.ino),
            (Some(primary_src_id.dev), Some(primary_src_id.ino)),
            "mirror slot must not alias primary source dev/ino: [{mirror_debug}]"
        );
    }

    type Gen1ReceiptRow = (
        usize,
        String,
        Option<String>,
        Option<u64>,
        Option<u64>,
        Option<String>,
        String,
        i64,
        String,
        Option<String>,
    );
    let gen1_binding_id = gen1_binding.id.clone();
    let (gen1_receipts, other_pack_receipts): (Vec<Gen1ReceiptRow>, i64) = db
        .with_conn(move |conn| {
            let err = |e: monarr_db::rusqlite::Error| MonarrError::Database(e.to_string());
            let mut stmt = conn
                .prepare(
                    "SELECT f.file_index, f.binding_id, f.media_file_id, f.dev, f.ino, f.imported_at,
                            b.state, a.generation, a.instance_id, a.end_reason
                     FROM transfer_file_bindings f
                     INNER JOIN transfer_bindings b ON b.id = f.binding_id
                     INNER JOIN torrent_attempts a ON a.job_id = b.attempt_id
                     WHERE f.info_hash = ?1
                       AND b.id = ?2
                       AND b.state = 'held'
                       AND a.generation = 1
                       AND a.instance_id = 'tx-primary'
                       AND a.ended_at IS NOT NULL
                     ORDER BY f.file_index ASC",
                )
                .map_err(err)?;
            let rows = stmt
                .query_map(monarr_db::rusqlite::params![PACK_HASH, gen1_binding_id], |row| {
                    Ok((
                        row.get::<_, i64>(0)?.max(0) as usize,
                        row.get::<_, String>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, Option<i64>>(3)?.map(|v| v.max(0) as u64),
                        row.get::<_, Option<i64>>(4)?.map(|v| v.max(0) as u64),
                        row.get::<_, Option<String>>(5)?,
                        row.get::<_, String>(6)?,
                        row.get::<_, i64>(7)?,
                        row.get::<_, String>(8)?,
                        row.get::<_, Option<String>>(9)?,
                    ))
                })
                .map_err(err)?;
            let mut receipts = Vec::new();
            for row in rows {
                receipts.push(row.map_err(err)?);
            }
            let other_count: i64 = conn
                .query_row(
                    "SELECT count(*) FROM transfer_file_bindings
                     WHERE info_hash = ?1
                       AND binding_id != ?2
                       AND (media_file_id IS NOT NULL OR imported_at IS NOT NULL)",
                    monarr_db::rusqlite::params![PACK_HASH, gen1_binding_id],
                    |row| row.get(0),
                )
                .map_err(err)?;
            Ok((receipts, other_count))
        })
        .await?;
    assert_eq!(other_pack_receipts, 0);
    assert_eq!(gen1_receipts.len(), 2);
    for (expected_idx, (receipt, (dest_path, orig_id, payload))) in gen1_receipts
        .iter()
        .zip([
            (
                &imported[0].dest_path,
                e01_dest_id.clone(),
                e01_bytes.as_slice(),
            ),
            (
                &imported[1].dest_path,
                e02_dest_id.clone(),
                e02_bytes.as_slice(),
            ),
        ])
        .enumerate()
    {
        let (
            file_index,
            binding_id,
            media_file_id,
            dev,
            ino,
            imported_at,
            state,
            generation,
            instance_id,
            end_reason,
        ) = receipt;
        assert_eq!(*file_index, expected_idx);
        assert_eq!(binding_id, &gen1_binding.id);
        assert!(media_file_id
            .as_ref()
            .is_some_and(|id| gen1_media_ids.contains(id)));
        assert!(imported_at.is_some());
        assert_eq!(state, "held");
        assert_eq!(*generation, 1);
        assert_eq!(instance_id, "tx-primary");
        assert_eq!(end_reason.as_deref(), Some("removed"));
        assert_eq!((*dev, *ino), (Some(orig_id.dev), Some(orig_id.ino)));
        let current_id = StorageEngine::inspect_file(dest_path)?;
        assert_eq!(current_id, orig_id);
        assert!(current_id.nlink >= 2);
        assert_eq!(fs::read(dest_path)?, payload);
    }

    assert_eq!(StorageEngine::inspect_file(&sibling_src)?, sibling_src_id);
    assert_eq!(fs::read(&sibling_src)?, sibling_bytes);
    assert_eq!(
        db.list_catalog_nodes(&item.id)
            .await?
            .into_iter()
            .find(|n| n.id == e03.id)
            .unwrap()
            .status,
        NodeStatus::Downloading
    );

    let active_files = db.list_media_files(None).await?;
    let all_files = db.list_media_files_including_superseded(None).await?;
    assert_eq!(active_files.len(), 2);
    assert_eq!(all_files.len(), 2);
    let mut active_ids: Vec<String> = active_files.iter().map(|f| f.id.clone()).collect();
    let mut all_ids: Vec<String> = all_files.iter().map(|f| f.id.clone()).collect();
    active_ids.sort_unstable();
    all_ids.sort_unstable();
    assert_eq!(active_ids, all_ids);
    assert_eq!(active_ids, gen1_media_ids);
    assert_eq!(db.due_import_effects().await?.len(), 2);
    let import_effects_total: i64 = db
        .with_conn(|conn| {
            conn.query_row("SELECT count(*) FROM import_effects", [], |row| row.get(0))
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await?;
    assert_eq!(import_effects_total, 2);
    for (dest_path, orig_id) in [
        (&imported[0].dest_path, e01_dest_id),
        (&imported[1].dest_path, e02_dest_id),
    ] {
        assert!(active_files
            .iter()
            .any(|f| &f.path == dest_path && (f.dev, f.ino) == (orig_id.dev, orig_id.ino)));
    }
    let mirror_e01_after = StorageEngine::inspect_file(&mirror_e01_src)?;
    let mirror_e02_after = StorageEngine::inspect_file(&mirror_e02_src)?;
    assert_eq!(mirror_e01_after, mirror_e01_src_id);
    assert_eq!(mirror_e02_after, mirror_e02_src_id);
    assert_eq!(mirror_e01_after.nlink, 1);
    assert_eq!(mirror_e02_after.nlink, 1);

    assert_eq!(
        primary_state.lock().unwrap().removed_hashes,
        vec![PACK_HASH.to_string()]
    );
    assert!(mirror_state.lock().unwrap().removed_hashes.is_empty());

    primary_peer.abort();
    mirror_peer.abort();
    Ok(())
}
