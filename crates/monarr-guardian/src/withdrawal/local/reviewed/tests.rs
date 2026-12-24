//! A season pack with two verified episodes and one unverified, plus a file
//! whose torrent is long gone. Uses the production qBittorrent client against
//! a loopback server, and receipts written by the real verification step.
use super::*;
use axum::{
    extract::State,
    routing::{get, post},
    Json, Router,
};
use monarr_clients::TransferRouter;
use monarr_core::{
    config::{ExternalClientsConfig, GuardianConfig, QbittorrentConfig},
    EventBus,
};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;

struct Permit;
impl ScheduledWriteGate for Permit {
    fn check_write_authority<'a>(
        &'a self,
        _: &'a str,
        _: Option<MediaKind>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>> {
        Box::pin(async { Ok(()) })
    }
}

#[derive(Clone)]
struct Client {
    row: Value,
    files: Value,
    seeders: Arc<AtomicUsize>,
    present: Arc<AtomicBool>,
    deletes: Arc<Mutex<Vec<String>>>,
}

impl Client {
    fn trackers(&self) -> Value {
        json!([{"url":"https://tracker.example/announce","status":2,"tier":0,"msg":"",
            "num_seeds":self.seeders.load(Ordering::SeqCst)}])
    }

    fn list(&self) -> Value {
        if !self.present.load(Ordering::SeqCst) {
            return json!([]);
        }
        let mut row = self.row.clone();
        row["num_complete"] = json!(self.seeders.load(Ordering::SeqCst));
        row["trackers"] = self.trackers();
        row["files"] = self.files.clone();
        json!([row])
    }

    async fn serve(self) -> Result<(String, tokio::task::JoinHandle<()>)> {
        let app = Router::new()
            .route("/api/v2/auth/login", post(|| async { "Ok." }))
            .route("/api/v2/app/version", get(|| async { "v5.1.2" }))
            .route("/api/v2/app/webapiVersion", get(|| async { "2.11.4" }))
            .route("/api/v2/app/buildInfo", get(|| async { Json(json!({})) }))
            .route(
                "/api/v2/torrents/info",
                get(|State(s): State<Client>| async move { Json(s.list()) }),
            )
            .route(
                "/api/v2/torrents/trackers",
                get(|State(s): State<Client>| async move { Json(s.trackers()) }),
            )
            .route(
                "/api/v2/torrents/files",
                get(|State(s): State<Client>| async move { Json(s.files) }),
            )
            .route(
                "/api/v2/torrents/properties",
                get(|| async { Json(json!({"is_private":true})) }),
            )
            .route(
                "/api/v2/torrents/webseeds",
                get(|| async { Json(json!([])) }),
            )
            .route(
                "/api/v2/sync/torrentPeers",
                get(|| async { Json(json!({"rid":1,"full_update":true,"peers":{}})) }),
            )
            .route(
                "/api/v2/torrents/delete",
                post(|State(s): State<Client>, body: String| async move {
                    s.deletes.lock().unwrap().push(body);
                    s.present.store(false, Ordering::SeqCst);
                    "Ok."
                }),
            )
            .with_state(self);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}", listener.local_addr()?);
        Ok((
            url,
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() }),
        ))
    }
}

struct Library {
    _tmp: tempfile::TempDir,
    base: PathBuf,
    probe: PathBuf,
}

impl Library {
    fn old(&self, n: u32) -> PathBuf {
        self.base
            .join(format!("library/Example.S01E0{n}.Title {n}.1080p.mkv"))
    }
    fn kept(&self, n: u32) -> PathBuf {
        self.base
            .join(format!("library/Example.S01E0{n}.Title {n}.720p.mkv"))
    }
    fn download(&self, n: u32) -> PathBuf {
        self.base
            .join(format!("downloads/Pack/Example.S01E0{n}.1080p.mkv"))
    }

    // Episodes 1 to 3 share data with the pack. Episode 4 stands alone.
    async fn build(db: &Database) -> Result<Self> {
        let tmp = tempfile::tempdir()?;
        let base = tmp.path().canonicalize()?;
        let lib = Self {
            probe: base.join("probe"),
            base,
            _tmp: tmp,
        };
        fs::create_dir_all(lib.base.join("library"))?;
        fs::create_dir_all(lib.base.join("downloads/Pack"))?;
        let report = |height: u32| {
            json!({"format":{"duration":"3600"},"streams":[
                {"codec_type":"video","height":height,"width":height*16/9},
                {"codec_type":"audio","tags":{"language":"eng"}}]})
        };
        fs::write(
            &lib.probe,
            format!(
                "#!/bin/sh\ncase \"$*\" in\n*720p.mkv) echo '{}' ;;\n*) echo '{}' ;;\nesac\n",
                report(720),
                report(1080)
            ),
        )?;
        fs::set_permissions(&lib.probe, fs::Permissions::from_mode(0o700))?;
        let root = lib.base.join("library");
        db.with_conn(move |c| {
            c.execute(
                "INSERT INTO catalog_items(id,kind,title,root_path,status,created_at,updated_at)
                VALUES('series','tv','Example',?1,'available','1','1')",
                [root.to_str()],
            )
            .unwrap();
            Ok(())
        })
        .await?;
        for n in 1..=4u32 {
            fs::write(lib.old(n), format!("original {n}"))?;
            fs::write(lib.kept(n), format!("copy {n}"))?;
            if n < 4 {
                fs::hard_link(lib.old(n), lib.download(n))?;
            }
            let (old, new) = (format!("sonarr:ef:{n}"), format!("new{n}"));
            for (id, path, label) in [(&old, lib.old(n), "1080p"), (&new, lib.kept(n), "720p")] {
                let st = StorageEngine::inspect_file(&path)?;
                let file = monarr_db::MediaFileEntry {
                    id: id.clone(),
                    catalog_item_id: "series".into(),
                    quality_label: label.into(),
                    imported_at: Utc::now(),
                    score: 0,
                    path,
                    size_bytes: st.size_bytes,
                    dev: st.dev,
                    ino: st.ino,
                    source_info_hash: None,
                };
                db.insert_media_file(&file).await?;
            }
            db.with_conn(move |c| {
                c.execute("INSERT INTO catalog_nodes(id,catalog_item_id,node_kind,index_number,secondary_index,
                    title,status,domain_meta_json,created_at,updated_at)
                    VALUES('ep'||?1,'series','episode',1,?1,'Title '||?1,'available',json_object('episode_file_id',?2),'1','1')",
                    params![n, old]).unwrap();
                for id in [&old, &new] {
                    c.execute("INSERT INTO media_file_details(media_file_id,node_ids_json,languages_json,updated_at)
                        VALUES(?1,json_array('ep'||?2),json_array('English'),'1')", params![id, n]).unwrap();
                }
                Ok(())
            }).await?;
        }
        Ok(lib)
    }
}

#[tokio::test]
async fn reviewed_pack_stops_once_and_deletes_only_verified_originals() -> Result<()> {
    let db = Database::open_in_memory()?;
    let lib = Library::build(&db).await?;
    let hash = "a".repeat(40);
    let size = |n| fs::metadata(lib.old(n)).unwrap().len();
    let client = Client {
        row: json!({"hash":hash,"name":"Pack","category":"tv","tags":"",
            "save_path":lib.base.join("downloads"),"content_path":lib.base.join("downloads/Pack"),
            "progress":1.0,"amount_left":0,"size":30,"total_size":30,"downloaded":30,"uploaded":60,
            "ratio":2.0,"state":"stalledUP","added_on":Utc::now().timestamp()-500000,
            "seeding_time":400000,"private":true,"tracker":"https://tracker.example/announce",
            "has_tracker_error":false}),
        files: json!((1..=3)
            .map(
                |n| json!({"name":format!("Pack/Example.S01E0{n}.1080p.mkv"),"index":n-1,
                "size":size(n),"progress":1.0,"priority":1})
            )
            .collect::<Vec<_>>()),
        seeders: Arc::new(AtomicUsize::new(3)),
        present: Arc::new(AtomicBool::new(true)),
        deletes: Default::default(),
    };
    let (seeders, present, deletes) = (
        client.seeders.clone(),
        client.present.clone(),
        client.deletes.clone(),
    );
    let (url, server) = client.serve().await?;
    let router = TransferRouter::new(ExternalClientsConfig::default());
    router
        .register_qbit_backend(Arc::new(QbittorrentBackend::new(QbittorrentConfig {
            id: Some("home".into()),
            url,
            ..Default::default()
        })?))
        .await;
    let playing = Arc::new(AtomicBool::new(false));
    let playback = playing.clone();
    let g = GuardianEngine::new(
        GuardianConfig {
            dry_run: false,
            auto_replace_unregistered: true,
            exhaustive_client_audit: true,
            ..Default::default()
        },
        vec![lib.base.join("downloads")],
        db.clone(),
        router,
        EventBus::default(),
    )
    .with_scheduled_write_gate(Some(Arc::new(Permit)))
    .with_playback_hold(Arc::new(move || playback.load(Ordering::SeqCst)))
    .with_active_reader_check(Arc::new(|_| false));
    // The settings on the library this was written for. Automation never stops
    // an active seed with `cleanup_replaced` on.
    let policy: StoragePolicy = serde_json::from_value(json!({
        "enabled":true,"cleanup_replaced":true,"permanent_delete":true,"rules":[{
            "tracker_domain":"tracker.example","min_seed_hours":72.0,"min_ratio":1.0,"mode":"both"}]}))
    .unwrap();
    db.set_kv(STORAGE_POLICY_KEY, &json!(policy)).await?;
    for n in [1, 2, 4] {
        assert!(
            g.prefer_episode_replacement(
                &policy,
                &format!("ep{n}"),
                &format!("sonarr:ef:{n}"),
                &format!("new{n}"),
                &lib.probe,
                Arc::new(|| false),
            )
            .await?
        );
    }
    db.with_conn(|c| {
        c.execute_batch("INSERT INTO import_effects(media_file_id,catalog_item_id,kind,revision,imported_at,state)
            SELECT m.id,m.catalog_item_id,'tv',r.sha256,m.imported_at,'done' FROM media_files m
            JOIN media_file_revisions r ON r.media_file_id=m.id WHERE m.id LIKE 'new%'
            ON CONFLICT DO NOTHING;").unwrap();
        Ok(())
    }).await?;
    let review = |n: u32| {
        let g = &g;
        async move {
            g.reviewed_originals(vec![(format!("sonarr:ef:{n}"), format!("new{n}"))])
                .await
                .map(|mut rows| rows.remove(0))
        }
    };
    let delete = |n: u32, review: String| {
        let (g, policy, probe) = (&g, &policy, &lib.probe);
        async move {
            g.delete_reviewed(
                policy,
                &format!("sonarr:ef:{n}"),
                &format!("new{n}"),
                probe,
                &review,
            )
            .await
        }
    };
    let intact = |n: u32| {
        assert_eq!(
            fs::read(lib.old(n)).unwrap(),
            format!("original {n}").as_bytes()
        );
        assert_eq!(
            fs::read(lib.kept(n)).unwrap(),
            format!("copy {n}").as_bytes()
        );
    };

    // Only verified copies count, and a subtitle beside the original holds it.
    let one = review(1).await?.unwrap();
    let two = review(2).await?.unwrap();
    let four = review(4).await?.unwrap();
    assert!(review(3).await?.is_err());
    assert_eq!((one.linked, one.released), (true, false));
    assert_eq!((four.linked, four.released), (false, false));
    let subtitle = lib.old(1).with_extension("en.srt");
    fs::write(&subtitle, "subtitle")?;
    assert!(review(1).await?.is_err());
    fs::remove_file(&subtitle)?;
    assert_eq!(review(1).await?.unwrap(), one);

    // Nothing in a torrent can go before that torrent has been stopped.
    assert!(delete(1, one.fingerprint.clone()).await.is_err());
    intact(1);
    let files = [(1, &one), (2, &two)].map(|(n, r)| {
        (
            format!("sonarr:ef:{n}"),
            format!("new{n}"),
            r.fingerprint.clone(),
        )
    });
    // Two others are too few. The floor is five.
    assert!(!g.release_allowed(&policy, &hash).await);
    assert!(g.release_reviewed(&policy, &hash, &files).await.is_err());
    seeders.store(7, Ordering::SeqCst);
    assert!(g.release_allowed(&policy, &hash).await);
    playing.store(true, Ordering::SeqCst);
    assert!(g.release_reviewed(&policy, &hash, &files).await.is_err());
    playing.store(false, Ordering::SeqCst);
    let mut drifted = files.clone();
    drifted[1].2 = one.fingerprint.clone();
    assert!(g.release_reviewed(&policy, &hash, &drifted).await.is_err());
    assert!(g.release_reviewed(&policy, &hash, &[]).await.is_err());
    assert!(deletes.lock().unwrap().is_empty());

    g.release_reviewed(&policy, &hash, &files).await?;
    let calls = deletes.lock().unwrap().clone();
    assert_eq!(calls.len(), 1);
    assert!(calls[0].contains(&hash) && calls[0].contains("deleteFiles=false"));
    for n in 1..=3 {
        intact(n);
        assert!(lib.download(n).exists());
    }
    // The review still stands, and the episode left behind can be found later.
    let released = review(1).await?.unwrap();
    assert_eq!(released.fingerprint, one.fingerprint);
    assert!(released.released);
    assert!(db
        .get_kv(&format!("{RELEASED}sonarr:ef:3"))
        .await?
        .is_some());

    // Someone added the torrent again.
    present.store(true, Ordering::SeqCst);
    assert!(delete(1, one.fingerprint.clone()).await.is_err());
    present.store(false, Ordering::SeqCst);
    playing.store(true, Ordering::SeqCst);
    assert!(delete(1, one.fingerprint.clone()).await.is_err());
    playing.store(false, Ordering::SeqCst);
    assert!(delete(1, two.fingerprint.clone()).await.is_err());
    intact(1);

    assert_eq!(delete(1, one.fingerprint.clone()).await?, 10);
    assert!(!lib.old(1).exists() && !lib.download(1).exists());
    assert_eq!(fs::read(lib.kept(1))?, b"copy 1");
    assert!(delete(1, one.fingerprint.clone()).await.is_err());
    let receipt = db.get_kv(&format!("{DELETED}sonarr:ef:1")).await?.unwrap();
    assert_eq!(receipt["state"], "deleted");
    assert_eq!(receipt["freed_bytes"], 10);
    assert!(db
        .get_kv(&format!("{RELEASED}sonarr:ef:1"))
        .await?
        .is_none());
    assert!(!db
        .list_media_files(Some("series".into()))
        .await?
        .iter()
        .any(|f| f.id == "sonarr:ef:1"));

    // Same size and time, different bytes. The kept copy is no longer good.
    let mtime = fs::metadata(lib.kept(2))?.modified()?;
    fs::write(lib.kept(2), b"cXpy 2")?;
    fs::File::options()
        .write(true)
        .open(lib.kept(2))?
        .set_modified(mtime)?;
    assert!(delete(2, two.fingerprint.clone()).await.is_err());
    assert!(lib.old(2).exists() && lib.download(2).exists());
    fs::write(lib.kept(2), b"copy 2")?;
    fs::File::options()
        .write(true)
        .open(lib.kept(2))?
        .set_modified(mtime)?;
    // Interrupted after the download name went: now an ordinary single file,
    // which needs a fresh review.
    fs::remove_file(lib.download(2))?;
    assert!(delete(2, two.fingerprint).await.is_err());
    let again = review(2).await?.unwrap();
    assert_eq!((again.linked, again.released), (false, false));
    assert_eq!(delete(2, again.fingerprint).await?, 10);

    assert_eq!(delete(4, four.fingerprint).await?, 10);
    assert!(!lib.old(4).exists() && lib.kept(4).exists());
    intact(3);
    assert!(lib.download(3).exists());
    assert_eq!(deletes.lock().unwrap().len(), 1);
    assert_eq!(
        g.replacement_removal_totals().await?["logical_removed_bytes"],
        30
    );
    server.abort();
    Ok(())
}
