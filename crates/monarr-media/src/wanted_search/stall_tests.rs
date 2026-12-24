use super::repair_tests::seed_tv_show_and_episodes;
use super::*;
use axum::{http::StatusCode, response::IntoResponse};
use monarr_core::{TransferBinding, TransferBindingState, TransferFile, TransferSource};
use std::sync::atomic::AtomicBool;

const ORIGINAL: &str = "Show.Alpha.S01.720p.WEB-DL-ORIG";
const PACK: &str = "Show.Alpha.S01.720p.WEB-DL-NEW";
const EP1: &str = "Show.Alpha.S01E01.720p.WEB-DL-NEW";
const EP2: &str = "Show.Alpha.S01E02.720p.WEB-DL-NEW";
const EP_BYTES: u64 = 6 * 1024 * 1024;

struct Recheck {
    stalled: bool,
    calls: AtomicUsize,
}

#[async_trait]
impl crate::StallRecheck for Recheck {
    async fn still_stalled(&self, source: &TransferInfo) -> Result<bool> {
        assert_eq!(source.name, ORIGINAL);
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(self.stalled)
    }

    async fn allows_private_tracker(&self, host: &str) -> Result<bool> {
        Ok(host == "127.0.0.1")
    }
}

// Use real private metainfo so that the download, hash verification and
// duplicate guards run. The mock client never contacts the announce URL.
fn metainfo(title: &str, announce: &str) -> Vec<u8> {
    let name = if title.contains("S01E") {
        format!("{title}.mkv")
    } else {
        title.to_owned()
    };
    let mut torrent = format!("d8:announce{}:{announce}4:infod", announce.len());
    if title.contains("S01E") {
        torrent.push_str(&format!("6:lengthi{EP_BYTES}e"));
    } else {
        torrent.push_str("5:filesl");
        for ep in [1, 2] {
            let filename = format!("{}.mkv", title.replace("S01.", &format!("S01E{ep:02}.")));
            torrent.push_str(&format!(
                "d6:lengthi{EP_BYTES}e4:pathl{}:{filename}ee",
                filename.len()
            ));
        }
        torrent.push('e');
    }
    torrent.push_str(&format!(
        "4:name{}:{name}12:piece lengthi16777216e6:pieces20:012345678901234567897:privatei1eee",
        name.len()
    ));
    torrent.into_bytes()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scenario {
    Pack,
    Throttled,
    Episodes,
    Profile,
    Resumed,
}

fn finish_download(
    backend: &MockTransferBackend,
    binding: &TransferBinding,
) -> Result<std::path::PathBuf> {
    use monarr_metainfo::metainfo::TorrentMetainfo;
    use std::io::Write;

    let meta = TorrentMetainfo::from_bytes(&metainfo(
        &binding.release_title,
        "http://127.0.0.1/announce",
    ))?;
    assert_eq!(meta.info_hash_v1_hex, binding.info_hash);
    let mut transfers = backend.transfers.lock().unwrap();
    let live = transfers
        .iter_mut()
        .find(|t| t.info_hash == binding.info_hash)
        .unwrap();
    assert!(live.save_path.is_absolute());
    live.files.clear();
    for (index, (path, size_bytes)) in meta
        .resolved_file_paths(&live.save_path)
        .into_iter()
        .enumerate()
    {
        std::fs::create_dir_all(path.parent().unwrap())?;
        let mut file = std::fs::File::create_new(&path)?;
        file.write_all(path.file_name().unwrap().as_encoded_bytes())?;
        file.set_len(size_bytes)?;
        live.files.push(TransferFile {
            index,
            path,
            size_bytes,
            verified_bytes: size_bytes,
            progress: 1.0,
            ..Default::default()
        });
    }
    live.content_path = Some(live.save_path.join(&meta.name));
    live.name = meta.name;
    live.is_private = meta.is_private;
    live.state = TransferState::Seeding;
    live.client_state = Some("stalledUP".into());
    live.progress = 1.0;
    live.completed_at = Some(Utc::now());
    live.total_bytes = meta.total_size;
    live.downloaded_bytes = meta.total_size;
    live.amount_left = Some(0);
    live.pieces_have = Some(1);
    Ok(live.save_path.clone())
}

async fn exercise_recovery(scenario: Scenario) -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let origin = format!("http://{}", listener.local_addr()?);
    let mut xml = String::from(
        r#"<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed"><channel>"#,
    );
    let mut routes = Router::new();
    let mut source_hash = String::new();
    let downloaded = Arc::new(Mutex::new(Vec::new()));
    for (title, seeders) in [
        (ORIGINAL, 100),
        ("Show.Alpha.S01.1080p.WEB-DL-HD", 90),
        (EP1, 80),
        (EP2, 70),
        (PACK, if scenario == Scenario::Episodes { 0 } else { 5 }),
    ] {
        let bytes = metainfo(title, &format!("{origin}/announce"));
        let req = AddTransferRequest::from_source(TransferSource::TorrentBytes(bytes.clone()));
        let hash = TransferRouter::verified_release_hash(&req, None)?;
        if title == ORIGINAL {
            source_hash = hash.clone();
        }
        let size = if title.contains("S01E") {
            EP_BYTES
        } else {
            2 * EP_BYTES
        };
        xml.push_str(&format!(
            r#"<item><title>{title}</title><guid>{hash}</guid>
                <link>{origin}/{hash}.torrent</link><size>{size}</size>
                <torznab:attr name="infohash" value="{hash}" />
                <torznab:attr name="seeders" value="{seeders}" /></item>"#
        ));
        let downloads = downloaded.clone();
        let refuse_once = Arc::new(AtomicBool::new(
            scenario == Scenario::Throttled && title == PACK,
        ));
        routes = routes.route(
            &format!("/{hash}.torrent"),
            get(move || {
                if refuse_once.swap(false, Ordering::SeqCst) {
                    return std::future::ready(
                        (StatusCode::TOO_MANY_REQUESTS, [("retry-after", "30")]).into_response(),
                    );
                }
                downloads.lock().unwrap().push(title);
                std::future::ready(bytes.clone().into_response())
            }),
        );
    }
    xml.push_str("</channel></rss>");
    let routes = routes.route("/api", get(move || std::future::ready(xml.clone())));
    let server = tokio::spawn(async move {
        axum::serve(listener, routes).await.unwrap();
    });

    let dir = tempdir()?;
    let tv = dir.path().join("tv");
    let save_path = dir.path().join("downloads");
    std::fs::create_dir_all(&save_path)?;
    let (mut mgr, db, backend) = setup_manager(
        MediaConfig {
            tv_root: tv.clone(),
            tv_automation_enabled: true,
            tv_automation_dry_run: false,
            tv_download_category: "tv-sonarr".into(),
            tv_torrent_instance: Some("mock-qb".into()),
            ..Default::default()
        },
        Some(format!("{origin}/api")),
    )
    .await;
    mgr.set_storage_media_roots(vec![tv.clone()]);
    mgr.set_storage_download_roots(vec![save_path.clone()]);
    seed_tv_show_and_episodes(&db, &tv, true, "alpha", &[("ep1", 1), ("ep2", 2)]).await;
    let mut show = db.get_catalog_item("alpha").await?.unwrap();
    show.metadata_json = json!({"runtime":1});
    db.upsert_catalog_item(&show).await?;
    let mut nodes = db.list_catalog_nodes("alpha").await?;
    let season = CatalogNode {
        id: "season1".into(),
        title: "Season 1".into(),
        node_kind: CatalogNodeKind::Season,
        secondary_index: None,
        status: NodeStatus::Available,
        ..nodes[0].clone()
    };
    db.upsert_catalog_node(&season).await?;
    let mut eligible = HashSet::new();
    let mut saved_paths = Vec::new();
    for node in &mut nodes {
        node.parent_node_id = Some(season.id.clone());
        db.upsert_catalog_node(node).await?;
        let ep = node.secondary_index.unwrap();
        let title = format!("Show.Alpha.S01E{ep:02}.1080p.WEB-DL-HD");
        let path = save_path.join(format!("{title}.mkv"));
        std::fs::File::create(&path)?.set_len(8 * 1024 * 1024)?;
        let old = mgr
            .import_file_for_item("alpha", &path, &title, None)
            .await?;
        eligible.insert(old.media_file_id);
        saved_paths.push(old.dest_path);
    }
    if scenario == Scenario::Profile {
        // Already preferred by the user's TV profile. No storage override.
        let mut profile = monarr_scoring::ArrQualityProfile::preset("HD-1080p", MediaKind::Tv);
        let mut preferred = profile.clone();
        storage::require_resolution(&mut preferred, StorageResolution::default());
        storage::require_resolution(&mut profile, StorageResolution::try_from(1080).unwrap());
        profile.items.extend(preferred.items);
        profile.cutoff_id = preferred.cutoff_id;
        profile.name = "720p First TV".into();
        profile.upgrade_allowed = true;
        profile.cutoff_format_score = 5000;
        profile.min_upgrade_format_score = 2000;
        profile.format_scores.insert("Season Pack".into(), 5000);
        db.upsert_quality_profile(&monarr_db::QualityProfileRow {
            compat_id: 0,
            id: profile.id.clone(),
            name: profile.name.clone(),
            kind: MediaKind::Tv,
            source_app: None,
            profile_json: json!(profile),
            updated_at: Utc::now(),
        })
        .await?;
        show.quality_profile = profile.name;
        db.upsert_catalog_item(&show).await?;
        eligible.clear();
        // A seeded pack with an old BTN receipt under a tracker alias must
        // never be fetched, even when another indexer supplies the hash.
        let raw = metainfo(PACK, &format!("{origin}/announce"));
        let hash = TransferRouter::verified_release_hash(
            &AddTransferRequest::from_source(TransferSource::TorrentBytes(raw)),
            None,
        )?;
        db.upsert_tracker_snatch(&monarr_db::TrackerSnatchRecord {
            tracker_domain: "landof.tv".into(),
            torrent_id: Some("42".into()),
            info_hash: hash,
            release_title: PACK.into(),
            size_bytes: 2 * EP_BYTES,
            release_kind: "season".into(),
            origin: "test".into(),
            snatched_at: Utc::now(),
            seed_time_secs: 0,
            uploaded_bytes: 0,
            downloaded_bytes: 0,
            hnr_active: false,
            satisfied: false,
        })
        .await?;
    } else {
        db.set_kv("library.storage.v1", &json!({"enabled":true}))
            .await?;
    }
    let then = Utc::now() - ChronoDuration::days(3);
    let source = TransferBinding {
        id: "source-pack".into(),
        catalog_item_id: show.id,
        info_hash: source_hash.clone(),
        release_title: ORIGINAL.into(),
        node_ids: vec!["ep1".into(), "ep2".into()],
        indexer_id: Some("btn-rpc".into()),
        state: TransferBindingState::Snatched,
        grab_score: Some(1700),
        grab_cf_score: 0,
        grab_explanation: json!({"parsed":{"resolution":"720p","quality_label":"WEBDL-720p"}}),
        hnr_protected: true,
        blocklisted: false,
        blocklist_reason: None,
        created_at: then,
        updated_at: then,
    };
    let category = Some("tv-sonarr".to_owned());
    let attempt = db
        .reserve_torrent(
            backend.kind(),
            backend.instance_id(),
            category.clone(),
            &source,
        )
        .await?;
    let transfer = TransferInfo {
        id: source_hash.clone(),
        info_hash: source_hash.clone(),
        name: ORIGINAL.into(),
        backend: backend.kind(),
        instance_id: backend.instance_id().into(),
        state: TransferState::Downloading,
        client_state: Some("stalledDL".into()),
        is_private: true,
        tracker_domain: Some("landof.tv".into()),
        tags: vec!["btn-rpc".into(), attempt.marker()],
        category,
        total_bytes: 2 * EP_BYTES,
        amount_left: Some(2 * EP_BYTES),
        has_metadata: Some(true),
        pieces_have: Some(0),
        added_at: then,
        last_activity_at: Some(then),
        content_path: Some(save_path.join(ORIGINAL)),
        files: (0..2)
            .map(|index| TransferFile {
                index,
                path: save_path.join(ORIGINAL).join(format!(
                    "Show.Alpha.S01E0{}.720p.WEB-DL-ORIG.mkv",
                    index + 1
                )),
                size_bytes: EP_BYTES,
                ..Default::default()
            })
            .collect(),
        save_path,
        ..Default::default()
    };
    db.accept_torrent(&attempt.job_id, &transfer).await?;
    backend.transfers.lock().unwrap().push(transfer.clone());

    let stalled = Recheck {
        stalled: scenario != Scenario::Resumed,
        calls: AtomicUsize::new(0),
    };
    if scenario == Scenario::Profile {
        // Some legacy packs have an exact file receipt but no episode ID
        // per file. Until its import is proven, it could cover this season.
        use monarr_core::TransferFileBinding;
        let other = CatalogNode {
            id: "s2e1".into(),
            index_number: Some(2),
            parent_node_id: None,
            ..nodes[0].clone()
        };
        db.upsert_catalog_node(&other).await?;
        let old = TransferBinding {
            id: "other-pack".into(),
            node_ids: vec![other.id],
            release_title: "Show.Alpha.S02.720p.WEB-DL-OLD".into(),
            info_hash: "d".repeat(40),
            state: TransferBindingState::Seeding,
            ..source.clone()
        };
        db.upsert_transfer_binding(&old).await?;
        let mut file = db.list_media_files(Some("alpha".into())).await?.remove(0);
        let mut details = db.get_media_file_details(&file.id).await?.unwrap();
        file.id = "legacy-slot".into();
        file.path = tv.join("unmapped.mkv");
        std::fs::File::create(&file.path)?.set_len(EP_BYTES)?;
        let stat = monarr_storage::StorageEngine::inspect_file(&file.path)?;
        file.dev = stat.dev;
        file.ino = stat.ino;
        file.size_bytes = stat.size_bytes;
        file.source_info_hash = Some(old.info_hash.clone());
        details.media_file_id = db.insert_media_file(&file).await?;
        details.node_ids.clear();
        db.upsert_media_file_details(&details).await?;
        assert!(
            !mgr.recover_stalled_tv(&transfer, &eligible, &stalled)
                .await?
        );
        db.upsert_target_slots(
            Some(&old.id),
            &[TransferFileBinding {
                info_hash: old.info_hash,
                file_index: 0,
                relative_path: "unmapped.mkv".into(),
                size_bytes: file.size_bytes,
                catalog_item_id: "alpha".into(),
                catalog_node_id: None,
                media_file_id: Some(details.media_file_id),
                dev: Some(file.dev),
                ino: Some(file.ino),
                match_source: Default::default(),
                confidence: 0.5,
                imported_at: Some(then),
                updated_at: then,
            }],
        )
        .await?;
        assert!(db.recovery_other_season_files("alpha", 2).await?.is_empty());
    }
    if scenario == Scenario::Pack {
        db.set_kv(
            STORAGE_POLICY_KEY,
            &json!({"enabled":true, "target_resolution":2160}),
        )
        .await?;
        assert!(
            !mgr.recover_stalled_tv(&transfer, &eligible, &stalled)
                .await?
        );
        assert!(downloaded.lock().unwrap().is_empty());
        db.set_kv(STORAGE_POLICY_KEY, &json!({"enabled":true}))
            .await?;
    }
    if scenario == Scenario::Throttled {
        let clock = Arc::new(monarr_indexers::ControllableIndexerClock::new(Utc::now()));
        mgr.indexers = IndexerHub::from_configs_with_clock(
            &[IndexerConfig {
                id: "mock-torznab".into(),
                name: "Mock Torznab".into(),
                kind: IndexerKind::Torznab,
                url: format!("{origin}/api"),
                enabled: true,
                categories: vec![5000],
                hunt_enabled: true,
                ..Default::default()
            }],
            db.clone(),
            mgr.events.clone(),
            clock.clone(),
        )?;
        let denied = mgr.recover_stalled_tv(&transfer, &eligible, &stalled).await;
        assert!(matches!(
            denied,
            Err(MonarrError::RateLimited {
                retry_after_ms: 30_000
            })
        ));
        assert!(downloaded.lock().unwrap().is_empty());
        assert_eq!(backend.dispatched.load(Ordering::SeqCst), 0);
        assert_eq!(db.list_transfer_bindings_for_item("alpha").await?.len(), 1);
        // Let the real indexer breaker expire. The daily recovery cooldown
        // must not force episode fallback after a refused pack request.
        clock.advance_secs(31);
    }
    let first = mgr.recover_stalled_tv(&transfer, &eligible, &stalled).await;
    if scenario == Scenario::Resumed {
        assert!(stalled.calls.load(Ordering::SeqCst) > 0);
        assert!(matches!(first, Ok(false) | Err(MonarrError::Policy(_))));
        assert_eq!(backend.dispatched.load(Ordering::SeqCst), 0);
        assert_eq!(db.list_transfer_bindings_for_item("alpha").await?.len(), 1);
        server.abort();
        return Ok(());
    }
    assert!(first?);
    let mut expected = vec![PACK];
    if matches!(scenario, Scenario::Episodes | Scenario::Profile) {
        assert!(
            mgr.recover_stalled_tv(&transfer, &eligible, &stalled)
                .await?
        );
        expected = vec![EP1, EP2];
    }
    assert!(
        !mgr.recover_stalled_tv(&transfer, &eligible, &stalled)
            .await?
    );
    assert_eq!(backend.dispatched.load(Ordering::SeqCst), expected.len());
    let mut fetched = downloaded.lock().unwrap().clone();
    fetched.sort_unstable();
    assert_eq!(
        fetched, expected,
        "old, unseeded and 1080p releases must not be fetched"
    );
    let mut bindings = db.list_transfer_bindings_for_item("alpha").await?;
    bindings.retain(|b| b.id != "other-pack");
    assert_eq!(bindings.len(), expected.len() + 1);
    let incumbent = bindings
        .iter()
        .find(|b| b.info_hash == source_hash)
        .unwrap();
    assert_eq!(incumbent.state, TransferBindingState::Snatched);
    assert!(incumbent.hnr_protected && !incumbent.blocklisted);
    for ep in ["ep1", "ep2"] {
        assert_eq!(
            bindings
                .iter()
                .filter(|b| b.info_hash != source_hash && b.node_ids.iter().any(|id| id == ep))
                .count(),
            1
        );
    }
    assert_eq!(backend.controls.load(Ordering::SeqCst), 0);
    let retained = backend.get_transfer(&source_hash).await?.unwrap();
    assert_eq!(json!(retained), json!(transfer));

    let mut roots = HashSet::new();
    let mut recovered = HashSet::new();
    for alternate in bindings.iter().filter(|b| b.info_hash != source_hash) {
        let root = finish_download(&backend, alternate)?;
        assert_eq!(root.parent(), Some(transfer.save_path.as_path()));
        assert!(
            roots.insert(root.clone()),
            "each alternate needs its own writer directory"
        );
        let imported = mgr
            .process_completed_transfer(&alternate.info_hash, &root)
            .await?;
        assert_eq!(imported.len(), alternate.node_ids.len());
        for file in imported {
            assert!(file.hardlinked && file.quality_label.contains("720p"));
            assert!(!saved_paths.contains(&file.dest_path));
            let details = db
                .get_media_file_details(&file.media_file_id)
                .await?
                .unwrap();
            assert_eq!(details.node_ids.len(), 1);
            assert!(alternate.node_ids.contains(&details.node_ids[0]));
            assert!(recovered.insert(details.node_ids[0].clone()));
            assert!(
                db.finish_import_effect(&file.media_file_id, "done", None)
                    .await?
            );
        }
        assert_eq!(
            db.find_transfer_bindings_by_hash(&alternate.info_hash)
                .await?[0]
                .state,
            TransferBindingState::Seeding
        );
    }
    assert_eq!(recovered, HashSet::from(["ep1".into(), "ep2".into()]));
    // A late resume must remain seedable, without reclaiming the episodes
    // from the successful alternate or publishing extra library copies.
    let root = finish_download(&backend, incumbent)?;
    assert!(mgr
        .process_completed_transfer(&source_hash, &root)
        .await?
        .is_empty());
    let library = db.list_media_files(Some("alpha".into())).await?;
    if scenario != Scenario::Profile {
        assert_eq!(library.len(), 4);
    } else {
        assert_eq!(
            library
                .iter()
                .filter(|f| f.quality_label.contains("720"))
                .count(),
            2
        );
    }
    assert!(library
        .iter()
        .all(|f| f.source_info_hash.as_ref() != Some(&source_hash)));
    assert_eq!(backend.controls.load(Ordering::SeqCst), 0);
    for path in saved_paths {
        assert_eq!(std::fs::metadata(path)?.len(), 8 * 1024 * 1024);
    }
    server.abort();
    Ok(())
}

#[tokio::test]
async fn stall_recovery_prefers_seeded_720p_pack_over_busy_singles() -> Result<()> {
    exercise_recovery(Scenario::Pack).await
}

#[tokio::test]
async fn stall_recovery_retries_the_same_pack_after_payload_throttle() -> Result<()> {
    exercise_recovery(Scenario::Throttled).await
}

#[tokio::test]
async fn stall_recovery_falls_back_to_distinct_episodes_without_regrabs() -> Result<()> {
    exercise_recovery(Scenario::Episodes).await
}

#[tokio::test]
async fn stall_recovery_rechecks_source_before_dispatch() -> Result<()> {
    exercise_recovery(Scenario::Resumed).await
}

#[tokio::test]
async fn stall_recovery_respects_profile_and_historical_btn_snatch_alias() -> Result<()> {
    exercise_recovery(Scenario::Profile).await
}
