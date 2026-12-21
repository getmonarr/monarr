use super::repair_tests::{seed_tv_show_and_episodes, start_mock_indexer};
use super::*;

#[tokio::test]
async fn storage_replacement_preserves_originals_above_and_below_target() -> Result<()> {
    check_storage_replacement(720, "1080p", "default").await?;
    check_storage_replacement(720, "2160p", "default").await?;
    check_storage_replacement(1080, "480p", "HD-1080p").await?;
    // This profile does not include the original resolution.
    check_storage_replacement(2160, "720p", "uhd-remux").await
}

async fn check_storage_replacement(px: u32, from: &str, profile: &str) -> Result<()> {
    let resolution = StorageResolution::try_from(px).unwrap();
    let policy = if px == 720 {
        json!({"enabled":true})
    } else {
        json!({"enabled":true, "target_resolution": px})
    };
    let size = if px == 720 { 6 } else { 40 } * 1024 * 1024;
    let dir = tempdir()?;
    let tv = dir.path().join("tv");
    let movies = dir.path().join("movies");
    let titles = [
        format!("Arrival.2016.{from}.BluRay-GRP"),
        format!("Arrival.2016.Extended.{px}p.BluRay-GRP"),
        format!("Arrival.2016.{px}p.WEB-DL-GRP"),
        format!("Show.Alpha.S01E01E02.{px}p.BluRay-GRP"),
        format!("Show.Alpha.S01E02.{px}p.WEB-DL-GRP"),
        format!("Show.Alpha.S01E01.{px}p.WEB-DL-GRP"),
    ];
    let mut xml = String::from(
        r#"<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed"><channel>"#,
    );
    for (i, title) in titles.iter().enumerate() {
        xml.push_str(&format!(
            r#"<item><title>{title}</title><guid>release-{i}</guid>
                <link>magnet:?xt=urn:btih:{:040x}</link>
                <size>{size}</size><torznab:attr name="seeders" value="5" /></item>"#,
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
    show.quality_profile = profile.into();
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
        quality_profile: profile.into(),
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
        db.set_kv(STORAGE_POLICY_KEY, &json!({"enabled":false}))
            .await?;
        let original = titles[ix].replace(&format!("{px}p"), from);
        let src = source.join(format!("{original}.mkv"));
        std::fs::File::create(&src)?.set_len(8 * 1024 * 1024)?;
        let old = mgr.import_file_for_item(id, &src, &original, None).await?;
        let before = calls.load(Ordering::SeqCst);
        assert!(
            !mgr.search_resolution_replacement(id, node, resolution)
                .await?
        );
        db.set_kv(STORAGE_POLICY_KEY, &policy).await?;
        let item = db.get_catalog_item(id).await?.unwrap();
        let nodes = node.into_iter().map(str::to_owned).collect::<Vec<_>>();
        assert!(
            matches!(
                mgr.check_storage_automation(&item, &nodes, px, None).await,
                Err(MonarrError::Policy(_))
            ),
            "ordinary automation must wait for seed clearance on the original"
        );
        let mut cfg = mgr.media_cfg();
        cfg.movie_automation_dry_run = true;
        cfg.tv_automation_dry_run = true;
        mgr.update_media_config(cfg.clone());
        assert!(
            !mgr.search_resolution_replacement(id, node, resolution)
                .await?
        );
        assert_eq!(calls.load(Ordering::SeqCst), before);
        cfg.movie_automation_dry_run = false;
        cfg.tv_automation_dry_run = false;
        mgr.update_media_config(cfg);
        assert!(
            mgr.search_resolution_replacement(id, node, resolution)
                .await?,
            "{id} to {px}p"
        );
        let bindings = db.list_transfer_bindings_for_item(id).await?;
        assert_eq!(bindings.len(), 1);
        assert_eq!(bindings[0].release_title, titles[ix]);
        assert_eq!(bindings[0].node_ids, node.into_iter().collect::<Vec<_>>());
        assert!(
            !mgr.search_resolution_replacement(id, node, resolution)
                .await?
        );
        assert_eq!(
            bindings[0].grab_explanation[storage::REPLACEMENT_MARKER],
            px
        );
        let copy = source.join(format!("{}.mkv", titles[ix]));
        std::fs::File::create(&copy)?.set_len(size)?;
        {
            let mut transfers = backend.transfers.lock().unwrap();
            let live = transfers.last_mut().unwrap();
            live.name = titles[ix].clone();
            live.state = TransferState::Seeding;
            live.progress = 1.0;
            live.save_path = source.clone();
            live.content_path = Some(copy.clone());
            live.total_bytes = size;
            live.files = vec![monarr_core::TransferFile {
                path: copy,
                size_bytes: live.total_bytes,
                verified_bytes: live.total_bytes,
                progress: 1.0,
                ..Default::default()
            }];
        }
        if px == 2160 {
            // Saving a new target while the release is in flight must hold it.
            db.set_kv(
                STORAGE_POLICY_KEY,
                &json!({"enabled":true,"target_resolution":1080}),
            )
            .await?;
            assert!(mgr
                .process_completed_transfer(&bindings[0].info_hash, &source)
                .await?
                .is_empty());
            assert_eq!(db.list_media_files(Some(id.into())).await?.len(), 1);
            db.set_kv(STORAGE_POLICY_KEY, &policy).await?;
        }
        let imported = mgr
            .process_completed_transfer(&bindings[0].info_hash, &source)
            .await?;
        assert_eq!(imported.len(), 1, "{id} to {px}p");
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
            mgr.check_storage_automation(&item, &nodes, px, None).await,
            Err(MonarrError::Policy(_))
        ));
        if node.is_some() {
            mgr.check_storage_automation(&item, &["ep2".into()], px, None)
                .await?;
            let other = if px == 720 { 1080 } else { 720 };
            assert!(matches!(
                mgr.check_storage_automation(&item, &["ep2".into()], other, None)
                    .await,
                Err(MonarrError::Policy(_))
            ));
        }
    }
    assert_eq!(backend.dispatched.load(Ordering::SeqCst), 2);
    server.abort();
    Ok(())
}

#[test]
fn storage_requires_exact_resolution_without_enabling_unwanted_formats() {
    use monarr_scoring::ArrQuality::{Bluray720p, Webdl1080p, Webdl720p, Webrip720p};
    let mut p = monarr_scoring::ArrQualityProfile::preset("HD-1080p", MediaKind::Movie);
    p.items.truncate(2);
    p.items[0].items.push(Webdl1080p);
    p.items[1].allowed = false;
    storage::require_resolution(&mut p, StorageResolution::default());
    assert!(!p.is_quality_allowed(Webdl1080p));
    assert!(p.compare_quality(Webdl720p, Webdl1080p).is_gt());
    assert!(p.compare_quality(Webdl720p, Webrip720p).is_eq());
    assert!(!p.is_quality_allowed(Bluray720p));
    assert_eq!(p.get_cutoff_index(), p.get_index(Webdl720p, false));
    storage::require_resolution(&mut p, StorageResolution::try_from(2160).unwrap());
    assert!(p.items.is_empty());
}

#[test]
fn storage_replacement_rejects_wrong_cut_episode_and_file_quality() {
    assert_eq!(
        storage::replacement_resolution(&json!({"storage_720p_replacement":true})).unwrap(),
        Some(StorageResolution::default())
    );
    assert!(storage::replacement_resolution(&json!({(storage::REPLACEMENT_MARKER):480})).is_err());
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
            &[file.into()],
            StorageResolution::default(),
        ));
    }
}
