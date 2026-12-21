use super::repair_tests::{seed_tv_show_and_episodes, start_mock_indexer};
use super::*;

#[tokio::test]
async fn storage_replacement_downloads_only_smaller_matching_720p_and_keeps_both_files(
) -> Result<()> {
    let dir = tempdir()?;
    let tv = dir.path().join("tv");
    let movies = dir.path().join("movies");
    let titles = [
        "Arrival.2016.2160p.BluRay-GRP",
        "Arrival.2016.Extended.720p.BluRay-GRP",
        "Arrival.2016.720p.WEB-DL-GRP",
        "Show.Alpha.S01E01E02.720p.BluRay-GRP",
        "Show.Alpha.S01E02.720p.WEB-DL-GRP",
        "Show.Alpha.S01E01.720p.WEB-DL-GRP",
    ];
    let mut xml = String::from(
        r#"<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed"><channel>"#,
    );
    for (i, title) in titles.iter().enumerate() {
        xml.push_str(&format!(
            r#"<item><title>{title}</title><guid>release-{i}</guid>
                <link>magnet:?xt=urn:btih:{:040x}</link>
                <size>6291456</size><torznab:attr name="seeders" value="5" /></item>"#,
            i + 1
        ));
    }
    xml.push_str("</channel></rss>");
    let (url, calls, server) = start_mock_indexer(xml).await;
    let (mgr, db, backend) = setup_manager(
        MediaConfig {
            movie_root: movies.clone(),
            movie_automation_enabled: true,
            movie_automation_dry_run: false,
            tv_root: tv.clone(),
            tv_automation_enabled: true,
            tv_automation_dry_run: false,
            ..Default::default()
        },
        Some(url),
    )
    .await;
    mgr.set_storage_media_roots(vec![tv.clone(), movies.clone()]);
    seed_tv_show_and_episodes(&db, &tv, true, "alpha", &[("ep1", 1), ("ep2", 2)]).await;
    let mut show = db.get_catalog_item("alpha").await?.unwrap();
    show.metadata_json = json!({"runtime":1});
    db.upsert_catalog_item(&show).await?;
    let now = Utc::now();
    let root = movies.join("Arrival (2016)");
    std::fs::create_dir_all(&root)?;
    db.upsert_catalog_item(&CatalogItem {
        id: "arrival".into(),
        title: "Arrival".into(),
        kind: MediaKind::Movie,
        year: Some(2016),
        external_id: Some("tt2543164".into()),
        metadata_json: json!({
            "imdb_id":"tt2543164",
            "runtime":1,
            "digital_release":(now-ChronoDuration::days(5)).to_rfc3339()
        }),
        monitored: true,
        quality_profile: "default".into(),
        root_path: root,
        status: "available".into(),
        created_at: now,
        updated_at: now,
    })
    .await?;
    let source = dir.path().join("downloads");
    std::fs::create_dir_all(&source)?;
    mgr.set_storage_download_roots(vec![source.clone()]);
    for (id, node, ix) in [("arrival", None, 2), ("alpha", Some("ep1"), 5)] {
        db.set_kv("library.storage.v1", &json!({"enabled":false}))
            .await?;
        let original = titles[ix].replace("720p", "1080p");
        let src = source.join(format!("{original}.mkv"));
        std::fs::File::create(&src)?.set_len(8 * 1024 * 1024)?;
        let old = mgr.import_file_for_item(id, &src, &original, None).await?;
        let before = calls.load(Ordering::SeqCst);
        assert!(!mgr.search_720p_replacement(id, node).await?);
        db.set_kv("library.storage.v1", &json!({"enabled":true}))
            .await?;
        let item = db.get_catalog_item(id).await?.unwrap();
        let nodes = node.into_iter().map(str::to_owned).collect::<Vec<_>>();
        assert!(
            matches!(
                mgr.check_storage_automation(&item, &nodes, None).await,
                Err(MonarrError::Policy(_))
            ),
            "ordinary automation must wait for seed clearance on the original"
        );
        let mut cfg = mgr.media_cfg();
        cfg.movie_automation_dry_run = true;
        cfg.tv_automation_dry_run = true;
        mgr.update_media_config(cfg.clone());
        assert!(!mgr.search_720p_replacement(id, node).await?);
        assert_eq!(calls.load(Ordering::SeqCst), before);
        cfg.movie_automation_dry_run = false;
        cfg.tv_automation_dry_run = false;
        mgr.update_media_config(cfg);
        assert!(mgr.search_720p_replacement(id, node).await?, "{id}");
        let bindings = db.list_transfer_bindings_for_item(id).await?;
        assert_eq!(bindings.len(), 1);
        assert_eq!(bindings[0].release_title, titles[ix]);
        assert_eq!(bindings[0].node_ids, node.into_iter().collect::<Vec<_>>());
        assert!(!mgr.search_720p_replacement(id, node).await?);
        assert_eq!(
            bindings[0].grab_explanation[storage::REPLACEMENT_MARKER],
            true
        );
        let copy = source.join(format!("{}.mkv", titles[ix]));
        std::fs::File::create(&copy)?.set_len(6 * 1024 * 1024)?;
        {
            let mut transfers = backend.transfers.lock().unwrap();
            let live = transfers.last_mut().unwrap();
            live.name = titles[ix].into();
            live.state = TransferState::Seeding;
            live.progress = 1.0;
            live.save_path = source.clone();
            live.content_path = Some(copy.clone());
            live.total_bytes = 6 * 1024 * 1024;
            live.files = vec![monarr_core::TransferFile {
                path: copy,
                size_bytes: live.total_bytes,
                verified_bytes: live.total_bytes,
                progress: 1.0,
                ..Default::default()
            }];
        }
        let imported = mgr
            .process_completed_transfer(&bindings[0].info_hash, &source)
            .await?;
        assert_eq!(imported.len(), 1, "{id}");
        let new = &imported[0];
        assert!(new.hardlinked);
        assert!(
            db.finish_import_effect(&new.media_file_id, "done", None)
                .await?
        );
        assert_eq!(
            bindings[0].grab_explanation["parsed"]["quality_label"],
            new.quality_label
        );
        let receipt = db
            .get_media_file_details(&new.media_file_id)
            .await?
            .unwrap();
        assert_eq!(receipt.node_ids, bindings[0].node_ids);
        assert_eq!(
            db.list_transfer_bindings_for_item(id).await?[0].state,
            monarr_core::TransferBindingState::Seeding
        );
        assert_ne!(new.dest_path, old.dest_path);
        assert_eq!(std::fs::metadata(old.dest_path)?.len(), 8 * 1024 * 1024);
        assert_eq!(db.list_media_files(Some(id.into())).await?.len(), 2);
        assert!(matches!(
            mgr.check_storage_automation(&item, &nodes, None).await,
            Err(MonarrError::Policy(_))
        ));
        if node.is_some() {
            mgr.check_storage_automation(&item, &["ep2".into()], None)
                .await?;
        }
    }
    assert_eq!(backend.dispatched.load(Ordering::SeqCst), 2);
    server.abort();
    Ok(())
}

#[test]
fn storage_720p_preference_splits_mixed_groups_without_enabling_unwanted_formats() {
    use monarr_scoring::ArrQuality::{Bluray720p, Webdl1080p, Webdl720p, Webrip720p};
    let mut p = monarr_scoring::ArrQualityProfile::preset("HD-1080p", MediaKind::Movie);
    p.items.truncate(2);
    p.items[0].items.push(Webdl1080p);
    p.items[1].allowed = false;
    storage::prefer_720p(&mut p);
    assert!(p.compare_quality(Webdl720p, Webdl1080p).is_gt());
    assert!(p.compare_quality(Webdl720p, Webrip720p).is_eq());
    assert!(!p.is_quality_allowed(Bluray720p));
    assert_eq!(p.get_cutoff_index(), p.get_index(Webdl720p, false));
}

#[test]
fn storage_replacement_rejects_wrong_cut_episode_and_file_quality() {
    let movie = "Arrival.2016.720p.WEB-DL-GRP";
    let episode = "Show.Alpha.S01E01.720p.WEB-DL-GRP";
    for (kind, title, file) in [
        (
            MediaKind::Movie,
            movie,
            "Arrival.2016.Extended.720p.WEB-DL-GRP.mkv",
        ),
        (MediaKind::Movie, movie, "Arrival.2016.2160p.WEB-DL-GRP.mkv"),
        (
            MediaKind::Tv,
            episode,
            "Show.Alpha.S01E02.720p.WEB-DL-GRP.mkv",
        ),
        (
            MediaKind::Tv,
            episode,
            "Show.Alpha.S01E01E02.720p.WEB-DL-GRP.mkv",
        ),
    ] {
        assert!(!storage::matches_downloaded_video(
            kind,
            title,
            &[file.into()]
        ));
    }
}
