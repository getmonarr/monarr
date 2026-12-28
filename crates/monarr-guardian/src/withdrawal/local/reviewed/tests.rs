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

/// The pack is seeding, and episodes 1, 2 and 4 have a verified copy.
struct Fixture {
    db: Database,
    lib: Library,
    g: GuardianEngine,
    policy: StoragePolicy,
    client: Client,
    playing: Arc<AtomicBool>,
    server: tokio::task::JoinHandle<()>,
}

impl Fixture {
    async fn new() -> Result<Self> {
        Self::with_db(Database::open_in_memory()?).await
    }

    async fn with_db(db: Database) -> Result<Self> {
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
        let (url, server) = client.clone().serve().await?;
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

        Ok(Self {
            db,
            lib,
            g,
            policy,
            client,
            playing,
            server,
        })
    }

    async fn review(&self, n: u32) -> Result<std::result::Result<ReviewedOriginal, Held>> {
        self.g
            .reviewed_originals(vec![(format!("sonarr:ef:{n}"), format!("new{n}"))])
            .await
            .map(|mut rows| rows.remove(0))
    }

    async fn delete(&self, n: u32, review: &str) -> Result<u64> {
        self.g
            .delete_reviewed(
                &self.policy,
                &format!("sonarr:ef:{n}"),
                &format!("new{n}"),
                &self.lib.probe,
                review,
            )
            .await
    }

    /// A subtitle file with its catalog row, as the subtitle worker leaves it.
    async fn subtitle(&self, id: &str, video: &Path, language: &str, text: &str) -> PathBuf {
        let path = video.with_extension(format!("{language}.srt"));
        fs::write(&path, text).unwrap();
        let sha = StorageEngine::catalog_source_sha256(&path, &[]).unwrap();
        let (id, name, language) = (
            id.to_owned(),
            path.display().to_string(),
            language.to_owned(),
        );
        let size = text.len() as i64;
        self.db
            .with_conn(move |c| {
                c.execute(
                    "INSERT INTO subtitle_tracks(id,media_file_id,catalog_item_id,path,language,
                format,provider,size_bytes,sha256,created_at,updated_at)
                VALUES(?2,?1,'series',?2,?3,'srt','opensubtitles',?4,?5,'1','1')",
                    params![id, name, language, size, sha],
                )
                .unwrap();
                Ok(())
            })
            .await
            .unwrap();
        path
    }
}

#[tokio::test]
async fn reviewed_pack_stops_once_and_deletes_only_verified_originals() -> Result<()> {
    let fixture = Fixture::new().await?;
    let Fixture {
        db,
        lib,
        g,
        policy,
        client,
        playing,
        server,
    } = &fixture;
    let (seeders, present, deletes) = (&client.seeders, &client.present, &client.deletes);
    let hash = "a".repeat(40);
    let review = |n: u32| fixture.review(n);
    let delete = |n: u32, review: String| {
        let fixture = &fixture;
        async move { fixture.delete(n, &review).await }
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
    assert!(!g.release_allowed(policy, &hash).await);
    assert!(g.release_reviewed(policy, &hash, &files).await.is_err());
    seeders.store(7, Ordering::SeqCst);
    assert!(g.release_allowed(policy, &hash).await);
    playing.store(true, Ordering::SeqCst);
    assert!(g.release_reviewed(policy, &hash, &files).await.is_err());
    playing.store(false, Ordering::SeqCst);
    let mut drifted = files.clone();
    drifted[1].2 = one.fingerprint.clone();
    assert!(g.release_reviewed(policy, &hash, &drifted).await.is_err());
    assert!(g.release_reviewed(policy, &hash, &[]).await.is_err());
    assert!(deletes.lock().unwrap().is_empty());

    g.release_reviewed(policy, &hash, &files).await?;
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

/// Episode 4 has no torrent, so only its subtitles decide.
#[tokio::test]
async fn subtitles_go_with_the_original_only_when_the_kept_copy_has_them() -> Result<()> {
    let f = Fixture::new().await?;
    f.client.present.store(false, Ordering::SeqCst);
    let (old, kept) = (f.lib.old(4), f.lib.kept(4));
    let (id, new) = ("sonarr:ef:4", "new4");
    let held = |r: std::result::Result<ReviewedOriginal, Held>| r.unwrap_err();
    let tracks = |raw: Value| {
        f.db.with_conn(move |c| {
            c.execute(
                "UPDATE media_file_details SET mediainfo_json=?1 WHERE media_file_id='new4'",
                [json!({"probe_source":"ffprobe","subtitle_tracks":raw}).to_string()],
            )
            .unwrap();
            Ok(())
        })
    };

    let es = f.subtitle(id, &old, "es", "hola").await;
    let fr = f.subtitle(id, &old, "fr", "salut").await;
    assert_eq!(held(f.review(4).await?), subtitles::UNMATCHED);
    let kept_es = f.subtitle(new, &kept, "es", "hola, otra vez").await;
    assert_eq!(held(f.review(4).await?), subtitles::UNMATCHED);
    // A picture track, a partial track and another language are no substitute.
    for track in [
        json!({"codec":"hdmv_pgs_subtitle","language":"fre"}),
        json!({"codec":"subrip","language":"fre","forced":true}),
        json!({"codec":"subrip","language":"fre","title":"Signs & Songs"}),
        json!({"codec":"subrip","language":"ger"}),
        json!({"codec":"subrip"}),
    ] {
        tracks(json!([track])).await?;
        assert_eq!(held(f.review(4).await?), subtitles::UNMATCHED);
    }
    tracks(json!([{"codec":"subrip","language":"fre"}])).await?;
    let first = f.review(4).await?.unwrap();
    assert_eq!(first.subtitles, [es.clone(), fr.clone()]);

    // A path and size without a trusted digest identify neither the file to
    // delete nor a valid replacement. Hold both before detaching a torrent.
    let checksum = |media: &'static str, sha: Option<String>| {
        f.db.with_conn(move |c| {
            let count = c
                .execute(
                    "UPDATE subtitle_tracks SET sha256=?1
                     WHERE media_file_id=?2 AND language='es'",
                    params![sha, media],
                )
                .map_err(db_error)?;
            assert_eq!(count, 1);
            Ok(())
        })
    };
    let original_sha = StorageEngine::catalog_source_sha256(&es, &[])?;
    let kept_sha = StorageEngine::catalog_source_sha256(&kept_es, &[])?;
    for invalid in [None, Some("1234".into()), Some("z".repeat(64))] {
        checksum(id, invalid.clone()).await?;
        assert_eq!(held(f.review(4).await?), subtitles::UNVERIFIED);
        assert!(f.delete(4, &first.fingerprint).await.is_err());
        checksum(id, Some(original_sha.clone())).await?;

        checksum(new, invalid).await?;
        assert_eq!(held(f.review(4).await?), subtitles::UNMATCHED);
        assert!(f.delete(4, &first.fingerprint).await.is_err());
    }
    // A verified embedded equivalent still covers the language, even when
    // a separate keeper subtitle cannot be verified.
    tracks(json!([{"codec":"subrip","language":"fre"},{"codec":"subrip","language":"spa"}]))
        .await?;
    assert!(f.review(4).await?.is_ok());
    tracks(json!([{"codec":"subrip","language":"fre"}])).await?;
    checksum(new, Some("0".repeat(64))).await?;
    assert!(f.delete(4, &first.fingerprint).await.is_err());
    assert!([&old, &kept, &es, &fr, &kept_es].iter().all(|p| p.exists()));
    checksum(new, Some(kept_sha)).await?;
    assert_eq!(f.review(4).await?.unwrap(), first);

    // A file Monarr did not add, or a second name for one it did.
    let notes = old.with_extension("nfo");
    fs::write(&notes, "notes")?;
    assert_eq!(held(f.review(4).await?), subtitles::FOREIGN);
    fs::remove_file(&notes)?;
    let link = f.lib.base.join("downloads/linked.srt");
    fs::hard_link(&es, &link)?;
    assert_eq!(held(f.review(4).await?), subtitles::CHANGED);
    fs::remove_file(&link)?;
    // The copy's own subtitle has to be there, not only in the catalog.
    fs::rename(&kept_es, &link)?;
    assert_eq!(held(f.review(4).await?), subtitles::UNMATCHED);
    fs::rename(&link, &kept_es)?;
    assert_eq!(f.review(4).await?.unwrap(), first);

    // Same size and time, different words: only the checksum can tell.
    let mtime = fs::metadata(&es)?.modified()?;
    let write = |text: &str| -> Result<()> {
        fs::write(&es, text)?;
        fs::File::options()
            .write(true)
            .open(&es)?
            .set_modified(mtime)?;
        Ok(())
    };
    write("HOLA")?;
    assert_eq!(f.review(4).await?.unwrap(), first);
    assert!(f.delete(4, &first.fingerprint).await.is_err());
    write("hola")?;
    // One more subtitle since the review.
    let ru = f.subtitle(id, &old, "ru", "privet").await;
    f.subtitle(new, &kept, "ru", "privet").await;
    assert!(f.delete(4, &first.fingerprint).await.is_err());
    assert!([&old, &es, &fr, &ru].iter().all(|p| p.exists()));

    let last = f.review(4).await?.unwrap();
    assert_eq!(f.delete(4, &last.fingerprint).await?, 10);
    assert!(![&old, &es, &fr, &ru].iter().any(|p| p.exists()));
    assert_eq!(fs::read(&kept)?, b"copy 4");
    assert_eq!(fs::read(&kept_es)?, b"hola, otra vez");
    let receipt = f.db.get_kv(&format!("{DELETED}{id}")).await?.unwrap();
    assert_eq!(receipt["subtitles"].as_array().map(Vec::len), Some(3));
    let rows: [i64; 3] =
        f.db.with_conn(|c| {
            Ok(c.query_row(
                "SELECT (SELECT count(*) FROM subtitle_tracks WHERE media_file_id='sonarr:ef:4'),
            (SELECT count(*) FROM subtitle_tracks WHERE media_file_id='new4'),
            (SELECT count(*) FROM subtitle_history WHERE action='deleted')",
                [],
                |r| Ok([r.get(0)?, r.get(1)?, r.get(2)?]),
            )
            .unwrap())
        })
        .await?;
    assert_eq!(rows, [0, 2, 3]);
    f.server.abort();
    Ok(())
}

/// Change a verified subtitle during the real retirement transaction, either
/// before the video unlink or between the two separate subtitle unlinks.
#[tokio::test]
async fn reviewed_cleanup_rechecks_each_subtitle_after_the_byte_pass() -> Result<()> {
    use monarr_db::rusqlite::functions::FunctionFlags;
    for after_first in [false, true] {
        let f = Fixture::new().await?;
        f.client.present.store(false, Ordering::SeqCst);
        let (old, kept) = (f.lib.old(4), f.lib.kept(4));
        let id = "sonarr:ef:4";
        let es = f.subtitle(id, &old, "es", "text").await;
        let fr = f.subtitle(id, &old, "fr", "text").await;
        let kept_es = f.subtitle("new4", &kept, "es", "text").await;
        let kept_fr = f.subtitle("new4", &kept, "fr", "text").await;
        let review = f.review(4).await?.unwrap();
        let change = if after_first {
            fr.clone()
        } else {
            kept_es.clone()
        };
        let modified = fs::metadata(&change)?.modified()?;
        let edited = change.clone();
        f.db.with_conn(move |c| {
            c.create_scalar_function("edit_subtitle", 0, FunctionFlags::SQLITE_UTF8, move |_| {
                fs::write(&change, "edit").unwrap();
                fs::File::options()
                    .write(true)
                    .open(&change)
                    .unwrap()
                    .set_modified(modified)
                    .unwrap();
                Ok(0_i64)
            })
            .map_err(db_error)?;
            c.execute_batch(if after_first {
                "CREATE TEMP TRIGGER change_sub AFTER INSERT ON subtitle_history
                 WHEN NEW.media_file_id='sonarr:ef:4'
                 BEGIN SELECT edit_subtitle(); END;"
            } else {
                "CREATE TEMP TRIGGER change_sub AFTER UPDATE OF superseded ON media_files
                 WHEN NEW.id='sonarr:ef:4' AND NEW.superseded=1
                 BEGIN SELECT edit_subtitle(); END;"
            })
            .map_err(db_error)?;
            Ok(())
        })
        .await?;

        let err = f.delete(4, &review.fingerprint).await.unwrap_err();
        assert!(err.to_string().contains("interrupted"), "{err}");
        assert_eq!(fs::read(&edited)?, b"edit");
        assert_eq!(fs::metadata(&edited)?.modified()?, modified);
        assert_eq!(old.exists(), !after_first);
        assert_eq!(es.exists(), !after_first);
        assert!(fr.exists() && kept.exists() && kept_fr.exists() && kept_es.exists());
        let key = format!("{DELETED}{id}");
        assert_eq!(f.db.get_kv(&key).await?.unwrap()["state"], "pending");
        let _ = f.g.reconcile_reviewed_cleanup().await?;
        let expected = if after_first { "deleted" } else { "retained" };
        assert_eq!(f.db.get_kv(&key).await?.unwrap()["state"], expected);
        assert_eq!(fs::read(edited)?, b"edit");
        f.server.abort();
    }
    Ok(())
}

/// Deleting stays possible for every episode that an unmatched video is not.
#[tokio::test]
async fn an_unmatched_video_holds_only_the_episodes_it_could_be() -> Result<()> {
    let f = Fixture::new().await?;
    f.client.present.store(false, Ordering::SeqCst);
    // Season 2 exists in the show's catalog, whereas Season 3 does not (split-cour / unmapped season).
    f.db.with_conn(|c| {
        for ep in [1i64, 2i64] {
            c.execute(
                "INSERT INTO catalog_nodes(id,catalog_item_id,node_kind,index_number,secondary_index,title,status,domain_meta_json,created_at,updated_at)
                 VALUES('s2ep'||?1,'series','episode',2,?1,'S2 Title '||?1,'missing','{}','1','1')",
                params![ep],
            )
            .unwrap();
        }
        Ok(())
    })
    .await?;
    let name = |id: &'static str, name: &'static str| {
        f.db.with_conn(move |c| {
            c.execute(
                "INSERT INTO media_files(id,catalog_item_id,path,quality_label,size_bytes,dev,ino,score,imported_at)
                 VALUES(?1,'series','/shows/'||?2,'720p',1,1,length(?1),0,'1')
                 ON CONFLICT(id) DO UPDATE SET path=excluded.path",
                params![id, name],
            )
            .unwrap();
            Ok(())
        })
    };
    let archive = || archive_pair(&f.db, "sonarr:ef:4", "new4", false);
    assert!(archive().await?.is_some());

    for (file, holds_1, holds_4) in [
        ("grp-examples01e04720p.mkv", false, true),
        ("grp-example-0104-720-web.mkv", false, true),
        ("Example.S01E02-E04.720p.mkv", false, true),
        ("Example.S00E04.Extra.720p.mkv", false, false),
        ("Example.S02E01.720p.mkv", false, false),
        // Split-cour / unmapped season absent from catalog_nodes MUST hold fail-closed.
        ("Example.S03E01.720p.mkv", true, true),
        // Another order of the same stories.
        ("Example.S01E03.Title.1.720p.mkv", true, false),
        // Nothing here says for certain which episode it is.
        ("Example.Bonus.720p.mkv", true, true),
        ("Example.S02.720p.mkv", true, true),
        ("Example.S02E01.S02E03.720p.mkv", true, true),
        ("Example.Extra.16x9.720p.mkv", true, true),
    ] {
        name("x", file).await?;
        for (n, held) in [(1, holds_1), (4, holds_4)] {
            let review = f.review(n).await?;
            assert_eq!(review.is_err(), held, "{file} {n}");
            if let Err(reason) = review {
                assert!(reason.ends_with(file), "{reason}");
            }
        }
        // Without a person's review, any unmatched video holds the show.
        assert!(archive().await?.is_none(), "{file}");
    }

    // An empty episode list says as little as a missing one.
    f.db.with_conn(|c| {
        c.execute(
            "INSERT INTO media_file_details(media_file_id,node_ids_json,languages_json,updated_at)
             VALUES('x','[]','[]','1')",
            [],
        )
        .unwrap();
        Ok(())
    })
    .await?;
    name("xx", "Example.Another.720p.mkv").await?;
    let reason = f.review(4).await?.unwrap_err();
    assert!(
        reason.ends_with("Example.Another.720p.mkv and 1 more"),
        "{reason}"
    );

    // The deletion asks again: a video that turned up since the review counts.
    name("x", "Example.S02E01.720p.mkv").await?;
    name("xx", "Example.S02E02.720p.mkv").await?;
    let review = f.review(4).await?.unwrap().fingerprint;
    name("xx", "Example.S01E04.720p.mkv").await?;
    assert!(f.delete(4, &review).await.is_err());
    assert!(f.lib.old(4).exists());
    name("xx", "Example.S02E02.720p.mkv").await?;
    assert_eq!(f.delete(4, &review).await?, 10);
    assert!(!f.lib.old(4).exists() && f.lib.kept(4).exists());
    f.server.abort();
    Ok(())
}

struct DenyMoviePermit;
impl ScheduledWriteGate for DenyMoviePermit {
    fn check_write_authority<'a>(
        &'a self,
        _: &'a str,
        kind: Option<MediaKind>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>> {
        Box::pin(async move {
            if kind == Some(MediaKind::Movie) {
                Err(MonarrError::Policy("movie write gate busy".into()))
            } else {
                Ok(())
            }
        })
    }
}

#[tokio::test]
async fn p1_02_two_qbits_with_path_mappings_and_movie_write_gate_enforced() -> Result<()> {
    let f = Fixture::new().await?;
    f.client.seeders.store(7, Ordering::SeqCst);
    // Remap the seeding client's remote `/remote/dl` prefix to `f.lib.base.join("downloads")`
    // AND register a 2nd idle qBittorrent instance to prove multi-instance + path_mappings work.
    let remote_save = PathBuf::from("/remote/dl");
    let mut mapped_client = f.client.clone();
    mapped_client.row["save_path"] = json!(remote_save);
    mapped_client.row["content_path"] = json!(remote_save.join("Pack"));
    let (mapped_url, mapped_srv) = mapped_client.serve().await?;

    let mut idle_client = f.client.clone();
    idle_client.present = Arc::new(AtomicBool::new(false));
    let (idle_url, idle_srv) = idle_client.serve().await?;

    f.g.transfers
        .replace_qbit_instances(vec![
            QbittorrentConfig {
                id: Some("home-mapped".into()),
                url: mapped_url,
                path_mappings: vec![monarr_core::RemotePathMapping {
                    remote_prefix: "/remote/dl".into(),
                    local_prefix: f.lib.base.join("downloads").to_string_lossy().into_owned(),
                }],
                ..Default::default()
            },
            QbittorrentConfig {
                id: Some("secondary-qbit".into()),
                url: idle_url,
                ..Default::default()
            },
        ])
        .await?;

    let hash = "a".repeat(40);
    assert!(f.g.release_allowed(&f.policy, &hash).await);
    let r1 = f.review(1).await?.unwrap();
    let r2 = f.review(2).await?.unwrap();
    f.g.release_reviewed(
        &f.policy,
        &hash,
        &[
            ("sonarr:ef:1".into(), "new1".into(), r1.fingerprint),
            ("sonarr:ef:2".into(), "new2".into(), r2.fingerprint),
        ],
    )
    .await?;
    let r1_after = f.review(1).await?.unwrap();
    assert!(r1_after.released);
    assert_eq!(f.delete(1, &r1_after.fingerprint).await?, 10);
    assert!(!f.lib.old(1).exists() && f.lib.kept(1).exists());

    // Movie write-gate check: when Movie writes are blocked while TV writes are open,
    // Guardian recycling on a movie pair MUST fail closed on `MediaKind::Movie`.
    let movie_root = f.lib.base.canonicalize()?.join("movies");
    fs::create_dir_all(&movie_root)?;
    let m_old = movie_root.join("Heat.1995.1080p.mkv");
    let m_new = movie_root.join("Heat.1995.720p.mkv");
    fs::write(&m_old, b"movie-orig")?;
    fs::write(&m_new, b"movie-kept")?;
    let m_root_str = movie_root.to_string_lossy().into_owned();
    f.db.with_conn(move |c| {
        c.execute(
            "INSERT INTO catalog_items(id,kind,title,root_path,monitored,status,metadata_json,created_at,updated_at)
             VALUES('mov1','movie','Heat',?1,1,'available','{}','1','1')",
            [&m_root_str],
        )
        .unwrap();
        Ok(())
    })
    .await?;
    for (id, path, label) in [("m_old", &m_old, "1080p"), ("m_new", &m_new, "720p")] {
        let st = StorageEngine::inspect_file(path)?;
        let entry = monarr_db::MediaFileEntry {
            id: id.into(),
            catalog_item_id: "mov1".into(),
            quality_label: label.into(),
            imported_at: Utc::now(),
            score: 0,
            path: path.clone(),
            size_bytes: st.size_bytes,
            dev: st.dev,
            ino: st.ino,
            source_info_hash: None,
        };
        f.db.insert_media_file(&entry).await?;
        f.db.capture_file_revision(&entry).await?;
        let id_s = id.to_string();
        f.db.with_conn(move |c| {
            c.execute(
                "INSERT INTO media_file_details(media_file_id,node_ids_json,languages_json,updated_at)
                 VALUES(?1,'[]','[\"English\"]','1')",
                [&id_s],
            )
            .unwrap();
            c.execute(
                "INSERT INTO import_effects(media_file_id,catalog_item_id,kind,revision,imported_at,hardlinked,is_upgrade,state)
                 SELECT m.id,m.catalog_item_id,'movie',r.sha256,m.imported_at,0,1,'done'
                 FROM media_files m JOIN media_file_revisions r ON r.media_file_id=m.id WHERE m.id=?1",
                [&id_s],
            )
            .unwrap();
            Ok(())
        })
        .await?;
    }

    let mov_fp =
        f.g.local_duplicate_review("m_old", "m_new")
            .await?
            .expect("movie pair eligible for manual review");
    let g_movie_denied =
        f.g.clone()
            .with_scheduled_write_gate(Some(Arc::new(DenyMoviePermit)));
    let err = g_movie_denied
        .recycle_duplicate(&f.policy, "m_old", "m_new", &f.lib.probe, &mov_fp)
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("movie write gate busy"),
        "expected Movie write gate rejection, got: {err}"
    );
    assert!(m_old.exists());

    mapped_srv.abort();
    idle_srv.abort();
    f.server.abort();
    Ok(())
}

#[tokio::test]
async fn low_sys_2_eponymous_empty_and_numeric_episode_titles_do_not_false_hold_other_episodes(
) -> Result<()> {
    let f = Fixture::new().await?;
    f.client.present.store(false, Ordering::SeqCst);

    // Rename ep1 and ep4 files on disk + DB to number-only scene names (`Example.S01E01.{1080,720}p.mkv`)
    // so `Episode::can_retire` accepts any non-empty catalog episode title ("Example", "720").
    for n in [1u32, 4u32] {
        let plain_old = f
            .lib
            .base
            .join(format!("library/Example.S01E0{n}.1080p.mkv"));
        let plain_kept = f
            .lib
            .base
            .join(format!("library/Example.S01E0{n}.720p.mkv"));
        fs::rename(f.lib.old(n), &plain_old)?;
        fs::rename(f.lib.kept(n), &plain_kept)?;
        let old_id = format!("sonarr:ef:{n}");
        let new_id = format!("new{n}");
        let po = plain_old.to_string_lossy().into_owned();
        let pk = plain_kept.to_string_lossy().into_owned();
        f.db.with_conn(move |c| {
            c.execute(
                "UPDATE media_files SET path=?2 WHERE id=?1",
                params![old_id, po],
            )
            .unwrap();
            c.execute(
                "UPDATE media_files SET path=?2 WHERE id=?1",
                params![new_id, pk],
            )
            .unwrap();
            Ok(())
        })
        .await?;
    }

    // Episode 1 title matches series name ("Example"), Episode 2 title is empty (""),
    // Episode 4 title is a bare number ("720"). Register S02E03 in `catalog_nodes` so
    // Season 2 is a mapped catalog season (unmapped seasons fail closed by design).
    f.db.with_conn(|c| {
        c.execute(
            "INSERT INTO catalog_nodes(id,catalog_item_id,node_kind,index_number,secondary_index,title,status,domain_meta_json,created_at,updated_at)
             VALUES('s2ep3','series','episode',2,3,'S2 Title 3','missing','{}','1','1')",
            [],
        )
        .unwrap();
        for (ep, new_title) in [("ep1", "Example"), ("ep2", ""), ("ep4", "720")] {
            c.execute(
                "UPDATE catalog_nodes SET title=?2 WHERE id=?1",
                params![ep, new_title],
            )
            .unwrap();
            c.execute(
                "UPDATE kv_settings
                 SET value_json = json_set(value_json, '$.episode_title', ?2)
                 WHERE key = 'library.storage.episode_preference.v1.' || ?1",
                params![ep, new_title],
            )
            .unwrap();
        }
        c.execute(
            "INSERT INTO media_files(id,catalog_item_id,path,quality_label,size_bytes,dev,ino,score,imported_at)
             VALUES('unmatched-s02e03','series','/shows/Example.S02E03.720p.mkv','720p',1,1,999,0,'1')",
            [],
        )
        .unwrap();
        assert!(
            unmatched_videos(c, "sonarr:ef:1", "new1").unwrap().is_empty(),
            "eponymous title 'Example' must not match series prefix on Example.S02E03.720p.mkv"
        );
        assert!(
            unmatched_videos(c, "sonarr:ef:2", "new2").unwrap().is_empty(),
            "empty episode title '' must not match Example.S02E03.720p.mkv"
        );
        assert!(
            unmatched_videos(c, "sonarr:ef:4", "new4").unwrap().is_empty(),
            "numeric episode title '720' must not match 720p tag on Example.S02E03.720p.mkv"
        );
        Ok(())
    })
    .await?;

    // Full end-to-end review passes for eponymous S01E01 ("Example") and numeric S01E04 ("720").
    assert!(
        f.review(1).await?.is_ok(),
        "eponymous episode title must not hold S01E01 review when S02E03 is unmatched"
    );
    assert!(
        f.review(4).await?.is_ok(),
        "numeric episode title '720' must not hold S01E04 review when S02E03 is unmatched"
    );

    // However, if another episode carries "Example" in the post-episode story-title suffix,
    // it genuinely could be the eponymous story in another release order and MUST hold Episode 1.
    f.db.with_conn(|c| {
        c.execute(
            "UPDATE media_files SET path='/shows/Example.S02E03.Example.720p.mkv' WHERE id='unmatched-s02e03'",
            [],
        )
        .unwrap();
        Ok(())
    })
    .await?;
    assert!(f.review(1).await?.is_err());
    assert!(f.review(4).await?.is_ok());

    f.server.abort();
    Ok(())
}

#[tokio::test]
async fn high_sys_8_transmission_seed_details_map_paths_into_guardian_seed_inventory_and_local_cleanup(
) -> Result<()> {
    use monarr_clients::TransmissionBackend;
    use monarr_core::{config::TransmissionConfig, RemotePathMapping};

    let f = Fixture::new().await?;
    f.server.abort();

    let ep4_path = f.lib.old(4);
    let ep4_stat = StorageEngine::inspect_file(&ep4_path)?;
    let local_library_dir = f.lib.base.join("library");
    let tr_hash = "c4c4c4c4c4c4c4c4c4c4c4c4c4c4c4c4c4c4c4c4";
    let tr_seeding = Arc::new(AtomicBool::new(true));
    let tr_seeding_srv = Arc::clone(&tr_seeding);
    let ep4_len = ep4_stat.size_bytes;

    let tr_app = Router::new().route(
        "/transmission/rpc",
        post(move || {
            let active = tr_seeding_srv.load(Ordering::SeqCst);
            async move {
                let torrents = if active {
                    json!([{
                        "hashString": tr_hash,
                        "name": "Example.S01E04.Title 4.1080p.mkv",
                        "status": 6,
                        "error": 0,
                        "downloadDir": "/remote-library",
                        "totalSize": ep4_len,
                        "downloadedEver": ep4_len,
                        "uploadedEver": ep4_len * 3,
                        "percentDone": 1.0,
                        "uploadRatio": 3.0,
                        "secondsSeeding": 400_000,
                        "addedDate": 1_700_000_000,
                        "isPrivate": true,
                        "labels": [],
                        "metadataPercentComplete": 1.0,
                        "haveUnchecked": 0,
                        "haveValid": ep4_len,
                        "leftUntilDone": 0,
                        "files": [{
                            "name": "Example.S01E04.Title 4.1080p.mkv",
                            "length": ep4_len,
                            "bytesCompleted": ep4_len
                        }],
                        "fileStats": [{
                            "bytesCompleted": ep4_len,
                            "wanted": true,
                            "priority": 0
                        }],
                        "trackers": [{
                            "announce": "https://tracker.example/announce?passkey=topsecret",
                            "tier": 0
                        }],
                        "trackerStats": [{
                            "announce": "https://tracker.example/announce?passkey=topsecret",
                            "tier": 0,
                            "hasAnnounced": true,
                            "lastAnnounceSucceeded": true,
                            "lastAnnounceResult": "Success",
                            "seederCount": 8,
                            "leecherCount": 1
                        }]
                    }])
                } else {
                    json!([])
                };
                Json(json!({
                    "result": "success",
                    "arguments": { "torrents": torrents }
                }))
            }
        }),
    );
    let tr_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let tr_url = format!("http://{}/transmission/rpc", tr_listener.local_addr()?);
    let tr_srv = tokio::spawn(async move { axum::serve(tr_listener, tr_app).await.unwrap() });

    // Transmission-only fleet (`qbit_backends` is empty, `bt_backends` has 1 Transmission client)
    // with `path_mappings` translating `/remote-library` -> `local_library_dir`.
    let tr_router = TransferRouter::new(ExternalClientsConfig::default());
    let tr_client = Arc::new(TransmissionBackend::new_named(
        "tr-home",
        TransmissionConfig {
            url: tr_url,
            path_mappings: vec![RemotePathMapping {
                remote_prefix: "/remote-library".into(),
                local_prefix: local_library_dir.to_string_lossy().into_owned(),
            }],
            ..Default::default()
        },
    )?);
    tr_router.replace_transmission_instances(&[tr_client]).await;

    let details = tr_router.list_seed_details().await?;
    assert_eq!(details.len(), 1);
    assert_eq!(details[0].info.files.len(), 1);
    assert_eq!(details[0].info.files[0].path, ep4_path);
    assert_eq!(details[0].trackers.len(), 1);
    assert_eq!(details[0].trackers[0].status, "working");
    assert_eq!(details[0].trackers[0].num_seeds, Some(8));
    assert!(!details[0].trackers[0].url.contains("topsecret"));

    let g_tr = GuardianEngine::new(
        GuardianConfig {
            dry_run: false,
            auto_replace_unregistered: true,
            exhaustive_client_audit: true,
            ..Default::default()
        },
        vec![local_library_dir, f.lib.base.join("downloads")],
        f.db.clone(),
        tr_router,
        EventBus::default(),
    )
    .with_scheduled_write_gate(Some(Arc::new(Permit)))
    .with_playback_hold(Arc::new(|| false))
    .with_active_reader_check(Arc::new(|_| false));

    // Standalone Episode 4 (`source_info_hash = None`) seeded in Transmission MUST appear in
    // `storage_seed_inventory().for_identity(dev, ino)` and MUST block `delete_reviewed` while seeded.
    let inv = g_tr.storage_seed_inventory(&f.policy).await?;
    let ep4_seeds = inv.for_identity(ep4_stat.dev, ep4_stat.ino);
    assert_eq!(
        ep4_seeds.len(),
        1,
        "Transmission-seeded standalone file must be indexed by (dev, ino)"
    );
    assert_eq!(ep4_seeds[0].other_seeders, Some(7));
    assert!(ep4_seeds[0].satisfied);

    let rev4 = g_tr
        .reviewed_originals(vec![("sonarr:ef:4".into(), "new4".into())])
        .await?
        .remove(0)
        .unwrap();
    assert!(
        g_tr.delete_reviewed(
            &f.policy,
            "sonarr:ef:4",
            "new4",
            &f.lib.probe,
            &rev4.fingerprint
        )
        .await
        .is_err(),
        "delete_reviewed must fail closed while Transmission actively seeds the file"
    );
    assert!(ep4_path.exists());

    // Once Transmission no longer seeds Episode 4, Transmission-only fleet allows verified local cleanup!
    tr_seeding.store(false, Ordering::SeqCst);
    let freed = g_tr
        .delete_reviewed(
            &f.policy,
            "sonarr:ef:4",
            "new4",
            &f.lib.probe,
            &rev4.fingerprint,
        )
        .await?;
    assert_eq!(freed, ep4_len);
    assert!(!ep4_path.exists() && f.lib.kept(4).exists());

    tr_srv.abort();
    Ok(())
}

#[tokio::test]
async fn same_resolution_cleanup_keeps_smaller_repoints_episode_and_fails_closed() -> Result<()> {
    let f = Fixture::new().await?;
    let lib_dir = f.lib.base.join("library");
    let dl_dir = f.lib.base.join("downloads/SameRes");
    fs::create_dir_all(&dl_dir)?;

    // Override probe so any 720p file returns 720p / 3600s / eng audio, and *jpn* returns jpn audio.
    let probe_script = json!({"format":{"duration":"3600"},"streams":[
        {"codec_type":"video","height":720,"width":1280},
        {"codec_type":"audio","tags":{"language":"eng"}}]});
    let probe_jpn = json!({"format":{"duration":"3600"},"streams":[
        {"codec_type":"video","height":720,"width":1280},
        {"codec_type":"audio","tags":{"language":"jpn"}}]});
    fs::write(
        &f.lib.probe,
        format!(
            "#!/bin/sh\ncase \"$*\" in\n*jpn*) echo '{}' ;;\n*) echo '{}' ;;\nesac\n",
            probe_jpn, probe_script
        ),
    )?;
    fs::set_permissions(&f.lib.probe, fs::Permissions::from_mode(0o700))?;

    let add_ep = |ep_num: u32,
                  old_id: &'static str,
                  old_name: &'static str,
                  old_bytes: &'static [u8],
                  old_hash: Option<&'static str>,
                  old_lang: &'static str,
                  new_id: &'static str,
                  new_name: &'static str,
                  new_bytes: &'static [u8],
                  new_hash: Option<&'static str>,
                  new_lang: &'static str| {
        let db = f.db.clone();
        let old_p = lib_dir.join(old_name);
        let new_p = lib_dir.join(new_name);
        async move {
            fs::write(&old_p, old_bytes)?;
            fs::write(&new_p, new_bytes)?;
            for (id, path, hash, lang) in [
                (old_id, &old_p, old_hash, old_lang),
                (new_id, &new_p, new_hash, new_lang),
            ] {
                let st = StorageEngine::inspect_file(path)?;
                let entry = monarr_db::MediaFileEntry {
                    id: id.into(),
                    catalog_item_id: "series".into(),
                    quality_label: "720p".into(),
                    imported_at: Utc::now(),
                    score: 0,
                    path: path.clone(),
                    size_bytes: st.size_bytes,
                    dev: st.dev,
                    ino: st.ino,
                    source_info_hash: hash.map(str::to_owned),
                };
                db.insert_media_file(&entry).await?;
                db.capture_file_revision(&entry).await?;
                let (id_s, lang_s) = (id.to_owned(), lang.to_owned());
                db.with_conn(move |c| {
                    c.execute(
                        "INSERT INTO media_file_details(media_file_id,node_ids_json,languages_json,updated_at)
                         VALUES(?1,json_array('ep'||?2),json_array(?3),'1')",
                        params![id_s, ep_num, lang_s],
                    )
                    .unwrap();
                    Ok(())
                })
                .await?;
            }
            let old_s = old_id.to_owned();
            db.with_conn(move |c| {
                c.execute(
                    "INSERT INTO catalog_nodes(id,catalog_item_id,node_kind,index_number,secondary_index,
                        title,status,domain_meta_json,created_at,updated_at)
                     VALUES('ep'||?1,'series','episode',1,?1,'Title '||?1,'available',json_object('episode_file_id',?2),'1','1')",
                    params![ep_num, old_s],
                )
                .unwrap();
                Ok(())
            })
            .await?;
            Ok::<_, MonarrError>((old_p, new_p))
        }
    };

    // Ep 5: standalone 720p+720p (larger holds episode_file_id).
    let (old5, new5) = add_ep(
        5,
        "sonarr:ef:5",
        "Example.S01E05.Title 5.720p.BluRay.mkv",
        &[b'A'; 120],
        None,
        "English",
        "small5",
        "Example.S01E05.Title 5.720p.WEB-DL.mkv",
        &[b'B'; 60],
        None,
        "English",
    )
    .await?;

    // Ep 6: native Monarr seeding hardlink (larger seeded by a cleared torrent).
    let hash6 = "b".repeat(40);
    let old6_name = "Example.S01E06.Title 6.720p.BluRay.mkv";
    let old6_dl = dl_dir.join(old6_name);
    let (old6, new6) = add_ep(
        6,
        "native6",
        old6_name,
        &[b'C'; 140],
        Some(Box::leak(hash6.clone().into_boxed_str())),
        "English",
        "small6",
        "Example.S01E06.Title 6.720p.WEB-DL.mkv",
        &[b'D'; 70],
        None,
        "English",
    )
    .await?;
    fs::hard_link(&old6, &old6_dl)?;

    // Negative fixtures:
    // Ep 7: equal bytes, different SHA-256.
    add_ep(
        7,
        "eq7a",
        "Example.S01E07.Title 7.720p.BluRay.mkv",
        &[b'E'; 80],
        None,
        "English",
        "eq7b",
        "Example.S01E07.Title 7.720p.WEB-DL.mkv",
        &[b'F'; 80],
        None,
        "English",
    )
    .await?;
    // Ep 8: same source_info_hash on both copies.
    let hash8 = "d".repeat(40);
    let hash8_s: &'static str = Box::leak(hash8.into_boxed_str());
    add_ep(
        8,
        "sameh8a",
        "Example.S01E08.Title 8.720p.BluRay.mkv",
        &[b'G'; 100],
        Some(hash8_s),
        "English",
        "sameh8b",
        "Example.S01E08.Title 8.720p.WEB-DL.mkv",
        &[b'H'; 50],
        Some(hash8_s),
        "English",
    )
    .await?;
    // Ep 9: audio language mismatch (live ffprobe returns jpn on smaller copy).
    add_ep(
        9,
        "lang9a",
        "Example.S01E09.Title 9.720p.BluRay.mkv",
        &[b'I'; 100],
        None,
        "English",
        "lang9b",
        "Example.S01E09.Title 9.720p.jpn.WEB-DL.mkv",
        &[b'J'; 50],
        None,
        "English",
    )
    .await?;

    let reqs = vec![
        ReviewedRequest {
            old: "sonarr:ef:5".into(),
            keep: "small5".into(),
            same_resolution: true,
        },
        ReviewedRequest {
            old: "small5".into(),
            keep: "sonarr:ef:5".into(),
            same_resolution: true,
        },
        ReviewedRequest {
            old: "eq7a".into(),
            keep: "eq7b".into(),
            same_resolution: true,
        },
        ReviewedRequest {
            old: "sameh8a".into(),
            keep: "sameh8b".into(),
            same_resolution: true,
        },
        ReviewedRequest {
            old: "lang9a".into(),
            keep: "lang9b".into(),
            same_resolution: true,
        },
    ];
    let results = f.g.reviewed_originals_mixed(reqs).await?;
    let rev5 = results[0].as_ref().unwrap().clone();
    assert!(results[1].is_err(), "swapped smaller-as-delete must fail");
    assert!(
        results[2].as_ref().unwrap_err().contains("Same size"),
        "equal-size diff-sha must fail: {:?}",
        results[2]
    );
    assert!(
        results[3].as_ref().unwrap_err().contains("same torrent"),
        "same source_info_hash must fail: {:?}",
        results[3]
    );
    let rev9 = results[4].as_ref().unwrap().clone();

    // Cross-mode fingerprint rejection: same_resolution fingerprint cannot authorize off-target delete.
    assert!(f
        .g
        .delete_reviewed_mixed(
            &f.policy,
            "sonarr:ef:5",
            "small5",
            &f.lib.probe,
            &rev5.fingerprint,
            false
        )
        .await
        .is_err());

    // Live audio mismatch must fail at delete time.
    assert!(f
        .g
        .delete_reviewed_mixed(
            &f.policy,
            "lang9a",
            "lang9b",
            &f.lib.probe,
            &rev9.fingerprint,
            true
        )
        .await
        .is_err());

    // The same language and duration do not guarantee equivalent tracks.
    // Keep both files when the larger copy alone carries these extras.
    for extra in [
        json!({"codec_type":"audio","tags":{"language":"eng"},"disposition":{"comment":1}}),
        json!({"codec_type":"subtitle","tags":{"language":"eng"},"disposition":{"hearing_impaired":1}}),
        json!({"codec_type":"audio","tags":{"language":"eng"}}),
    ] {
        let mut richer = probe_script.clone();
        richer["streams"].as_array_mut().unwrap().push(extra);
        fs::write(
            &f.lib.probe,
            format!(
                "#!/bin/sh\ncase \"$*\" in\n*BluRay*) echo '{}' ;;\n*) echo '{}' ;;\nesac\n",
                richer, probe_script
            ),
        )?;
        let err =
            f.g.delete_reviewed_mixed(
                &f.policy,
                "sonarr:ef:5",
                "small5",
                &f.lib.probe,
                &rev5.fingerprint,
                true,
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("subtitle tracks"), "{err}");
        assert!(old5.exists() && new5.exists());
    }
    fs::write(
        &f.lib.probe,
        format!("#!/bin/sh\necho '{}'\n", probe_script),
    )?;

    // Standalone happy path deletes larger and atomically repoints episode_file_id to smaller.
    let freed5 =
        f.g.delete_reviewed_mixed(
            &f.policy,
            "sonarr:ef:5",
            "small5",
            &f.lib.probe,
            &rev5.fingerprint,
            true,
        )
        .await?;
    assert_eq!(freed5, 120);
    assert!(!old5.exists() && new5.exists());
    let ptr5: String = f
        .db
        .with_conn(|c| {
            Ok(c.query_row(
                "SELECT json_extract(domain_meta_json,'$.episode_file_id') FROM catalog_nodes WHERE id='ep5'",
                [],
                |r| r.get(0),
            )
            .unwrap())
        })
        .await?;
    assert_eq!(ptr5, "small5");

    // Native seeding hardlink pair: hold while seeders < 5, release & delete once seeders >= 5.
    let client6 = Client {
        row: json!({"hash":hash6,"name":"SameRes","category":"tv","tags":"",
            "save_path":f.lib.base.join("downloads"),"content_path":dl_dir,
            "progress":1.0,"amount_left":0,"size":140,"total_size":140,"downloaded":140,"uploaded":280,
            "ratio":2.0,"state":"stalledUP","added_on":Utc::now().timestamp()-500000,
            "seeding_time":400000,"private":true,"tracker":"https://tracker.example/announce",
            "has_tracker_error":false}),
        files: json!([{"name":format!("SameRes/{old6_name}"),"index":0,"size":140,"progress":1.0,"priority":1}]),
        seeders: Arc::new(AtomicUsize::new(3)),
        present: Arc::new(AtomicBool::new(true)),
        deletes: Default::default(),
    };
    let (url6, srv6) = client6.clone().serve().await?;
    f.g.transfers
        .replace_qbit_instances(vec![QbittorrentConfig {
            id: Some("home6".into()),
            url: url6,
            ..Default::default()
        }])
        .await?;
    let rev6 =
        f.g.reviewed_originals_mixed(vec![ReviewedRequest {
            old: "native6".into(),
            keep: "small6".into(),
            same_resolution: true,
        }])
        .await?
        .remove(0)
        .unwrap();
    assert!(rev6.linked && !rev6.released);
    assert!(!f.g.release_allowed(&f.policy, &hash6).await);
    assert!(f
        .g
        .release_reviewed_mixed(
            &f.policy,
            &hash6,
            &[(
                "native6".into(),
                "small6".into(),
                rev6.fingerprint.clone(),
                true
            )],
        )
        .await
        .is_err());

    client6.seeders.store(7, Ordering::SeqCst);
    assert!(f.g.release_allowed(&f.policy, &hash6).await);
    f.g.release_reviewed_mixed(
        &f.policy,
        &hash6,
        &[("native6".into(), "small6".into(), rev6.fingerprint, true)],
    )
    .await?;
    client6.present.store(false, Ordering::SeqCst);
    let rev6_after =
        f.g.reviewed_originals_mixed(vec![ReviewedRequest {
            old: "native6".into(),
            keep: "small6".into(),
            same_resolution: true,
        }])
        .await?
        .remove(0)
        .unwrap();
    assert!(rev6_after.released);
    let freed6 =
        f.g.delete_reviewed_mixed(
            &f.policy,
            "native6",
            "small6",
            &f.lib.probe,
            &rev6_after.fingerprint,
            true,
        )
        .await?;
    assert_eq!(freed6, 140);
    assert!(!old6.exists() && !old6_dl.exists() && new6.exists());
    let ptr6: String = f
        .db
        .with_conn(|c| {
            Ok(c.query_row(
                "SELECT json_extract(domain_meta_json,'$.episode_file_id') FROM catalog_nodes WHERE id='ep6'",
                [],
                |r| r.get(0),
            )
            .unwrap())
        })
        .await?;
    assert_eq!(ptr6, "small6");

    srv6.abort();
    f.server.abort();
    Ok(())
}

#[tokio::test]
async fn cleanup_session_deletes_concurrently_propagates_fleet_blocker_and_explains_holds(
) -> Result<()> {
    let f = Fixture::new().await?;
    f.client.present.store(false, Ordering::SeqCst);

    // Add a second standalone episode (ep5) sharing no torrent.
    let old5 = f.lib.base.join("library/Example.S01E05.Title 5.1080p.mkv");
    let kept5 = f.lib.base.join("library/Example.S01E05.Title 5.720p.mkv");
    fs::write(&old5, b"original 5")?;
    fs::write(&kept5, b"copy 5")?;
    for (id, path, label) in [("sonarr:ef:5", &old5, "1080p"), ("new5", &kept5, "720p")] {
        let st = StorageEngine::inspect_file(path)?;
        let entry = monarr_db::MediaFileEntry {
            id: id.into(),
            catalog_item_id: "series".into(),
            quality_label: label.into(),
            imported_at: Utc::now(),
            score: 0,
            path: path.clone(),
            size_bytes: st.size_bytes,
            dev: st.dev,
            ino: st.ino,
            source_info_hash: None,
        };
        f.db.insert_media_file(&entry).await?;
    }
    f.db.with_conn(|c| {
        c.execute(
            "INSERT INTO catalog_nodes(id,catalog_item_id,node_kind,index_number,secondary_index,
                title,status,domain_meta_json,created_at,updated_at)
             VALUES('ep5','series','episode',1,5,'Title 5','available',json_object('episode_file_id','sonarr:ef:5'),'1','1')",
            [],
        )
        .unwrap();
        for id in ["sonarr:ef:5", "new5"] {
            c.execute(
                "INSERT INTO media_file_details(media_file_id,node_ids_json,languages_json,updated_at)
                 VALUES(?1,json_array('ep5'),json_array('English'),'1')",
                [id],
            )
            .unwrap();
        }
        Ok(())
    })
    .await?;
    assert!(
        f.g.prefer_episode_replacement(
            &f.policy,
            "ep5",
            "sonarr:ef:5",
            "new5",
            &f.lib.probe,
            Arc::new(|| false),
        )
        .await?
    );
    f.db.with_conn(|c| {
        c.execute_batch(
            "INSERT INTO import_effects(media_file_id,catalog_item_id,kind,revision,imported_at,state)
             SELECT m.id,m.catalog_item_id,'tv',r.sha256,m.imported_at,'done' FROM media_files m
             JOIN media_file_revisions r ON r.media_file_id=m.id WHERE m.id='new5'
             ON CONFLICT DO NOTHING;",
        )
        .unwrap();
        Ok(())
    })
    .await?;

    // Review both standalone episodes (4 and 5) and delete concurrently via CleanupSession.
    let reviews =
        f.g.reviewed_originals(vec![
            ("sonarr:ef:4".into(), "new4".into()),
            ("sonarr:ef:5".into(), "new5".into()),
        ])
        .await?;
    let fp4 = reviews[0].as_ref().unwrap().fingerprint.clone();
    let fp5 = reviews[1].as_ref().unwrap().fingerprint.clone();
    let session = CleanupSession::default();
    let (r4, r5) = tokio::join!(
        f.g.delete_reviewed_mixed_with_session(
            &session,
            &f.policy,
            "sonarr:ef:4",
            "new4",
            &f.lib.probe,
            &fp4,
            false
        ),
        f.g.delete_reviewed_mixed_with_session(
            &session,
            &f.policy,
            "sonarr:ef:5",
            "new5",
            &f.lib.probe,
            &fp5,
            false
        ),
    );
    assert_eq!(r4.unwrap(), 10);
    assert_eq!(r5.unwrap(), 10);
    assert!(!f.lib.old(4).exists() && !old5.exists());

    // Specific hold diagnostics: unmonitored show and dual-version keep metadata.
    f.db.with_conn(|c| {
        c.execute("UPDATE catalog_items SET monitored=0 WHERE id='series'", [])
            .unwrap();
        let reason = hold_reason(c, "sonarr:ef:1", "new1")?;
        assert!(reason.contains("unmonitored"), "unexpected reason: {reason}");
        c.execute(
            "UPDATE catalog_items SET monitored=1, metadata_json='{\"allow_dual_version\":true}' WHERE id='series'",
            [],
        )
        .unwrap();
        let reason2 = hold_reason(c, "sonarr:ef:1", "new1")?;
        assert!(
            reason2.contains("multiple versions"),
            "unexpected reason: {reason2}"
        );
        Ok(())
    })
    .await?;

    // FleetBlocker propagates distinctly when a completed torrent file disappears.
    f.db.with_conn(|c| {
        c.execute(
            "UPDATE catalog_items SET monitored=1, metadata_json='{}' WHERE id='series'",
            [],
        )
        .unwrap();
        Ok(())
    })
    .await?;
    // Unlink ep1's download name so ep1 is standalone (nlink == 1) and reaches
    // fleet payload verification, where missing download(2) must raise FleetBlocker.
    fs::remove_file(f.lib.download(1))?;
    let rev1 = f.review(1).await?.unwrap();
    f.client.present.store(true, Ordering::SeqCst);
    fs::remove_file(f.lib.download(2))?;
    let blocker =
        f.g.preflight_cleanup_fleet()
            .await?
            .expect("missing torrent file must produce FleetBlocker");
    assert_eq!(blocker.code, "missing_file");
    assert_eq!(blocker.torrent_name, "Pack");
    let err =
        f.g.delete_reviewed_mixed_with_session(
            &CleanupSession::default(),
            &f.policy,
            "sonarr:ef:1",
            "new1",
            &f.lib.probe,
            &rev1.fingerprint,
            false,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, ReviewedDeleteError::FleetBlocker(ref b) if b.torrent_name == "Pack"),
        "expected FleetBlocker, got {err:?}"
    );
    f.server.abort();
    Ok(())
}

#[tokio::test]
async fn interrupted_delete_repairs_only_proven_absences_after_two_reopens() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let db_path = tmp.path().join("catalog.db");
    let f = Fixture::with_db(Database::open(&db_path)?).await?;
    let old = "sonarr:ef:4";
    let key = format!("{DELETED}{old}");
    let removed = f.subtitle(old, &f.lib.old(4), "es", "hola").await;
    let still_here = f.subtitle(old, &f.lib.old(4), "fr", "salut").await;
    f.subtitle("new4", &f.lib.kept(4), "es", "hola").await;
    f.subtitle("new4", &f.lib.kept(4), "fr", "salut").await;
    let review = f.review(4).await?.unwrap();
    // Abort after the video and first sidecar have been unlinked, before
    // SQLite can commit the receipt or forget that sidecar.
    f.db.with_conn(|c| {
        c.execute_batch(
            "CREATE TEMP TRIGGER stop_after_unlink BEFORE INSERT ON subtitle_history
           BEGIN SELECT RAISE(ABORT,'simulated interruption'); END;",
        )
        .unwrap();
        Ok(())
    })
    .await?;
    let err = f.delete(4, &review.fingerprint).await.unwrap_err();
    assert!(err.to_string().contains("interrupted"), "{err}");
    assert!(!f.lib.old(4).exists() && !removed.exists() && still_here.exists());
    assert_eq!(f.db.get_kv(&key).await?.unwrap()["state"], "pending");
    assert_eq!(f.g.replacement_removal_totals().await?["files"], 0);
    assert!(f.review(4).await?.unwrap_err().contains("interrupted"));
    f.server.abort();
    // Keep only the library and the database file across a real actor shutdown.
    let lib = f.lib;
    drop(f.g);
    drop(f.db);
    let reopen = || -> Result<GuardianEngine> {
        Ok(GuardianEngine::new(
            GuardianConfig {
                dry_run: false,
                auto_replace_unregistered: true,
                exhaustive_client_audit: true,
                ..Default::default()
            },
            vec![lib.base.join("downloads")],
            Database::open(&db_path)?,
            TransferRouter::new(ExternalClientsConfig::default()),
            EventBus::default(),
        )
        .with_scheduled_write_gate(Some(Arc::new(Permit)))
        .with_playback_hold(Arc::new(|| false)))
    };
    let g = reopen()?;
    let root = lib.base.join("library");
    let detached = lib.base.join("offline");
    fs::rename(&root, &detached)?;
    let offline = g.reconcile_reviewed_cleanup().await?;
    assert_eq!(offline["uncertain"], 1);
    assert!(offline["checks"]
        .as_object()
        .unwrap()
        .values()
        .any(|stage| stage == "paths"));
    assert!(!offline
        .to_string()
        .contains(&lib.base.to_string_lossy().to_string()));
    std::os::unix::fs::symlink(&detached, &root)?;
    assert_eq!(g.reconcile_reviewed_cleanup().await?["uncertain"], 1);
    fs::remove_file(&root)?;
    fs::rename(&detached, &root)?;

    // No catalog repair for a reused name or a damaged replacement.
    fs::write(lib.old(4), "another file")?;
    assert_eq!(g.reconcile_reviewed_cleanup().await?["uncertain"], 1);
    assert_eq!(fs::read(lib.old(4))?, b"another file");
    fs::remove_file(lib.old(4))?;
    let time = fs::metadata(lib.kept(4))?.modified()?;
    for text in ["oops 4", "copy 4"] {
        fs::write(lib.kept(4), text)?;
        fs::File::options()
            .write(true)
            .open(lib.kept(4))?
            .set_modified(time)?;
        if text == "oops 4" {
            assert_eq!(g.reconcile_reviewed_cleanup().await?["uncertain"], 1);
        }
    }
    assert_eq!(g.db.get_kv(&key).await?.unwrap()["state"], "pending");
    let out = g.reconcile_reviewed_cleanup().await?;
    assert_eq!(out["repaired"], 1, "{out}");
    assert_eq!(out["remaining_subtitles"], 1);
    assert_eq!(g.db.get_kv(&key).await?.unwrap()["state"], "deleted");
    drop(g);
    let g = reopen()?;
    assert_eq!(g.reconcile_reviewed_cleanup().await?["repaired"], 0);
    assert!(g.interrupted_cleanup_files().await?.is_empty());
    assert_eq!(g.replacement_removal_totals().await?["files"], 1);
    assert_eq!(fs::read(&still_here)?, b"salut");
    assert_eq!(fs::read(lib.kept(4))?, b"copy 4");
    let rows: [i64; 3] =
        g.db.with_conn(|c| {
            Ok(c.query_row(
                "SELECT (SELECT superseded FROM media_files WHERE id='sonarr:ef:4'),
             (SELECT count(*) FROM subtitle_tracks WHERE media_file_id='sonarr:ef:4'),
             (SELECT count(*) FROM subtitle_history WHERE action='deleted')",
                [],
                |r| Ok([r.get(0)?, r.get(1)?, r.get(2)?]),
            )
            .unwrap())
        })
        .await?;
    assert_eq!(rows, [1, 1, 1]);
    Ok(())
}

#[tokio::test]
async fn interrupted_delete_protects_the_survivor_from_a_later_cleanup() -> Result<()> {
    let f = Fixture::new().await?;
    let archive = || archive_pair(&f.db, "sonarr:ef:4", "new4", false);
    let earlier = format!("{DELETED}previous-four");
    assert!(f.review(4).await?.is_ok());
    assert!(archive().await?.is_some());
    for protected in ["sonarr:ef:4", "new4"] {
        // Simulate a previous cleanup that kept one of the files under review.
        f.db.set_kv(
            &earlier,
            &json!({
                "state":"pending","old":"previous-four","replacement":protected
            }),
        )
        .await?;
        assert!(f.review(4).await?.unwrap_err().contains("interrupted"));
        assert!(archive().await?.is_none());
        assert!(interrupted::begin(
            &f.db,
            json!({
                "state":"pending", "old":"sonarr:ef:4","replacement":"new4"
            })
        )
        .await
        .is_err());
        assert!(f.review(1).await?.is_ok(), "other episodes stay available");
        assert!(f
            .db
            .get_kv(&format!("{DELETED}sonarr:ef:4"))
            .await?
            .is_none());
        f.db.set_kv(
            &earlier,
            &json!({
                "state":"retained","old":"previous-four","replacement":protected
            }),
        )
        .await?;
        assert!(archive().await?.is_some());
        assert!(f.review(4).await?.is_ok());
    }
    assert!(f.client.deletes.lock().unwrap().is_empty());
    assert_eq!(fs::read(f.lib.old(4))?, b"original 4");
    f.server.abort();
    Ok(())
}

#[tokio::test]
async fn interrupted_delete_keeps_damaged_records_visible_and_preserves_other_results() -> Result<()>
{
    let f = Fixture::new().await?;
    let review = f.review(4).await?.unwrap();
    f.db.with_conn(|c| {
        c.execute_batch(
            "CREATE TEMP TRIGGER stop_before_unlink BEFORE UPDATE OF superseded ON media_files
             BEGIN SELECT RAISE(ABORT,'simulated interruption'); END;",
        )
        .unwrap();
        Ok(())
    })
    .await?;
    assert!(f.delete(4, &review.fingerprint).await.is_err());
    f.db.with_conn(|c| {
        c.execute_batch(
            r#"INSERT INTO kv_settings (key, value_json, updated_at) VALUES
               ('library.storage.reviewed.v1.bad','{"original":"/private/path"', '0'),
               ('library.storage.reviewed.v1.empty','{"old":"empty","replacement":"new2"}', '1'),
               ('library.storage.reviewed.v1.unknown','{"state":"unexpected"}', '2');"#,
        )
        .unwrap();
        Ok(())
    })
    .await?;
    // A broken record before a valid intent must not swallow the whole result.
    let files = f.g.interrupted_cleanup_files().await?;
    assert_eq!(files.len(), 4);
    assert_eq!(files[3]["keep_id"], "new4");
    assert_eq!(files[0], json!({"unreadable":true, "check":"receipt"}));
    assert!(!json!(files).to_string().contains("/private/path"));
    let result = f.g.reconcile_reviewed_cleanup().await?;
    assert_eq!(result["retained"], 1);
    assert_eq!(result["uncertain"], 3);
    assert_eq!(f.g.interrupted_cleanup_files().await?.len(), 3);
    assert_eq!(f.g.reconcile_reviewed_cleanup().await?["retained"], 0);
    assert!(f.review(1).await?.unwrap_err().contains("interrupted"));
    assert!(f.review(4).await?.unwrap_err().contains("interrupted"));
    assert!(archive_pair(&f.db, "sonarr:ef:4", "new4", false)
        .await?
        .is_none());
    assert!(f.client.deletes.lock().unwrap().is_empty());
    assert_eq!(fs::read(f.lib.old(4))?, b"original 4");
    f.server.abort();
    Ok(())
}

#[tokio::test]
async fn interrupted_delete_before_unlink_keeps_file_and_requires_new_review() -> Result<()> {
    let f = Fixture::new().await?;
    let review = f.review(4).await?.unwrap();
    f.db.with_conn(|c| {
        c.execute_batch(
            "CREATE TEMP TRIGGER stop_before_unlink BEFORE UPDATE OF superseded ON media_files
           BEGIN SELECT RAISE(ABORT,'simulated interruption'); END;",
        )
        .unwrap();
        Ok(())
    })
    .await?;
    assert!(f.delete(4, &review.fingerprint).await.is_err());
    assert!(f.review(4).await?.unwrap_err().contains("interrupted"));
    f.playing.store(true, Ordering::SeqCst);
    let held = f.g.reconcile_reviewed_cleanup().await?;
    assert_eq!(held["uncertain"], 1);
    let files = f.g.interrupted_cleanup_files().await?;
    assert_eq!(files[0]["keep_id"], "new4");
    assert_eq!(
        held["checks"][files[0]["operation"].as_str().unwrap()],
        "playback"
    );
    f.playing.store(false, Ordering::SeqCst);
    assert_eq!(f.g.reconcile_reviewed_cleanup().await?["retained"], 1);
    assert_eq!(f.g.reconcile_reviewed_cleanup().await?["retained"], 0);
    assert_eq!(f.g.replacement_removal_totals().await?["files"], 0);
    assert_eq!(fs::read(f.lib.old(4))?, b"original 4");
    assert!(f.review(4).await?.is_ok());
    // Old-format intents cannot prove absence or mount identity.
    f.db.set_kv(
        &format!("{DELETED}sonarr:ef:4"),
        &json!({
            "state":"pending", "old":"sonarr:ef:4", "replacement":"new4", "original":f.lib.old(4)
        }),
    )
    .await?;
    assert_eq!(f.g.reconcile_reviewed_cleanup().await?["uncertain"], 1);
    assert!(f.review(4).await?.is_err());
    assert!(f.client.deletes.lock().unwrap().is_empty());
    f.server.abort();
    Ok(())
}

#[tokio::test]
async fn interrupted_delete_between_hardlinks_does_not_replay_detach_or_unlink() -> Result<()> {
    let f = Fixture::new().await?;
    f.client.seeders.store(7, Ordering::SeqCst);
    let one = f.review(1).await?.unwrap();
    let files = [("sonarr:ef:1".into(), "new1".into(), one.fingerprint.clone())];
    f.g.release_reviewed(&f.policy, &"a".repeat(40), &files)
        .await?;
    f.db.with_conn(|c| {
        c.execute_batch(
            "CREATE TEMP TRIGGER stop_before_unlink BEFORE UPDATE OF superseded ON media_files
           BEGIN SELECT RAISE(ABORT,'simulated interruption'); END;",
        )
        .unwrap();
        Ok(())
    })
    .await?;
    assert!(f.delete(1, &one.fingerprint).await.is_err());
    // Recreate the state after the first unlink of the reviewed pair.
    fs::remove_file(f.lib.download(1))?;
    let recovered = f.g.reconcile_reviewed_cleanup().await?;
    assert_eq!(recovered["retained"], 1);
    assert_eq!(recovered["detached_transfers"], 1);
    assert_eq!(recovered["remaining_download_files"], 0);
    assert_eq!(f.g.reconcile_reviewed_cleanup().await?["retained"], 0);
    assert!(f
        .db
        .get_kv(&format!("{RELEASED}sonarr:ef:1"))
        .await?
        .is_none());
    assert_eq!(fs::read(f.lib.old(1))?, b"original 1");
    assert!(f.lib.download(2).exists());
    assert!(!f.review(1).await?.unwrap().linked);
    assert_eq!(f.client.deletes.lock().unwrap().len(), 1);
    f.server.abort();
    Ok(())
}
