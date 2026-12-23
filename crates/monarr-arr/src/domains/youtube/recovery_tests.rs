use super::*;
use monarr_db::rusqlite::params;
use tempfile::tempdir;

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

#[cfg(unix)]
fn write_failing_yt_dlp_stub(stub_path: &Path, invoked_marker: &Path) {
    use std::os::unix::fs::PermissionsExt;

    let marker_str = invoked_marker.to_string_lossy();
    let script = format!(
        r#"#!/bin/sh
if [ "$1" = "--version" ]; then
  echo "2026.12.12"
  exit 0
fi
printf "invoked\n" > "{marker_str}"
echo "stub yt-dlp must not be invoked during recovery" >&2
exit 1
"#
    );
    std::fs::write(stub_path, script).unwrap();
    std::fs::set_permissions(stub_path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

async fn count_youtube_publication_receipts(db: &Database) -> i64 {
    db.with_conn(|conn| {
        conn.query_row(
            "SELECT COUNT(*) FROM kv_settings WHERE key LIKE 'publication.youtube.v1.%'",
            [],
            |r| r.get(0),
        )
        .map_err(|e| MonarrError::Database(e.to_string()))
    })
    .await
    .unwrap()
}

#[cfg(unix)]
#[tokio::test]
async fn youtube_recovery_wanted_resumes_pending_publication_without_redownload_or_fallback() {
    let tmp = tempdir().unwrap();
    let db_path = tmp.path().join("monarr-recovery-wanted.db");
    let show_root = tmp.path().join("youtube").join("RecovShow");
    let video_id = "vidRecov001";
    let staging_dir = show_root
        .join(".staging")
        .join(format!("wanted-{}", sanitize_path_segment(video_id)));
    let unrelated_marker = show_root
        .join(".staging")
        .join("unrelated-keep")
        .join("marker.txt");
    std::fs::create_dir_all(&staging_dir).unwrap();
    std::fs::create_dir_all(unrelated_marker.parent().unwrap()).unwrap();
    std::fs::write(&unrelated_marker, b"keep-me-untouched").unwrap();

    let payload = b"offline-pending-wanted-mp4-v1";
    let expected_sha = sha256_hex(payload);
    let src_file = staging_dir.join(format!("{video_id}.mp4"));
    std::fs::write(&src_file, payload).unwrap();

    let stub_bin = tmp.path().join("stub-yt-dlp-wanted.sh");
    let fallback_invoked = tmp.path().join("fallback-invoked-wanted.marker");
    write_failing_yt_dlp_stub(&stub_bin, &fallback_invoked);

    let now = Utc::now();
    let item = CatalogItem {
        id: "sonarr:recov-show".into(),
        kind: MediaKind::Tv,
        title: "RecovShow".into(),
        year: Some(2026),
        external_id: None,
        monitored: true,
        quality_profile: "default".into(),
        root_path: show_root.clone(),
        status: "wanted".into(),
        metadata_json: json!({}),
        created_at: now,
        updated_at: now,
    };
    let ep1 = CatalogNode {
        id: "ep-recov-1".into(),
        catalog_item_id: item.id.clone(),
        parent_node_id: None,
        node_kind: monarr_core::CatalogNodeKind::Episode,
        index_number: Some(1),
        secondary_index: Some(1),
        title: "Recovery Episode".into(),
        monitored: true,
        air_or_release_at: Some(now),
        status: NodeStatus::Wanted,
        cutoff_met: false,
        domain_meta: json!({}),
        created_at: now,
        updated_at: now,
    };
    let expected_dest = show_root
        .join("Season 01")
        .join("RecovShow - S01E01 - Recovery Episode [vidRecov001].mp4");

    let original_file_id = {
        let db = Database::open(&db_path).unwrap();
        db.upsert_catalog_item(&item).await.unwrap();
        db.upsert_catalog_nodes_batch(std::slice::from_ref(&ep1))
            .await
            .unwrap();

        let pub_handle = publication::reserve_publication(
            &db,
            video_id,
            &item.id,
            Some(&ep1.id),
            &src_file,
            &expected_dest,
            Some(&staging_dir),
            &show_root,
        )
        .await
        .unwrap();
        pub_handle.publish().await.unwrap();
        assert!(expected_dest.exists());
        assert!(src_file.exists());
        assert_eq!(count_youtube_publication_receipts(&db).await, 1);
        pub_handle.file_id
    };

    // Simulate process restart with offline/failing stub downloader.
    let db = Database::open(&db_path).unwrap();
    let cfg = FeedsDomainConfig {
        root_path: tmp.path().join("youtube"),
        yt_dlp_bin: stub_bin.to_string_lossy().to_string(),
        sleep_between_downloads_secs: 0,
        ..Default::default()
    };
    let engine = YouTubeEngine::new(cfg, db.clone(), EventBus::default());

    let out = engine
        .grab_wanted_video(
            &item.id,
            Some(&ep1.id),
            &format!("https://www.youtube.com/watch?v={video_id}"),
        )
        .await
        .unwrap();

    assert_eq!(out["ok"], true);
    assert_eq!(out["media_file_id"], original_file_id);
    assert_eq!(
        PathBuf::from(out["file_path"].as_str().unwrap()),
        expected_dest
    );
    assert_eq!(std::fs::read(&expected_dest).unwrap(), payload);
    assert_eq!(
        sha256_hex(&std::fs::read(&expected_dest).unwrap()),
        expected_sha
    );
    assert!(!src_file.exists(), "staged source must be retired");
    assert_eq!(
        std::fs::read(&unrelated_marker).unwrap(),
        b"keep-me-untouched"
    );
    assert!(
        !fallback_invoked.exists(),
        "external fallback must not be invoked on recovered publication"
    );
    assert_eq!(count_youtube_publication_receipts(&db).await, 0);
    assert_eq!(
        db.list_catalog_nodes(&item.id).await.unwrap()[0].status,
        NodeStatus::Available
    );
    assert!(db
        .verified_media_file(&original_file_id)
        .await
        .unwrap()
        .is_some());
}

#[tokio::test]
async fn youtube_recovery_rejects_stale_or_mismatched_receipt_without_blanket_deletion() {
    let tmp = tempdir().unwrap();
    let show_root = tmp.path().join("youtube").join("MismatchShow");
    let video_id = "vidStale001";
    let staging_dir = show_root
        .join(".staging")
        .join(format!("wanted-{}", sanitize_path_segment(video_id)));
    let unrelated_marker = show_root
        .join(".staging")
        .join("unrelated-keep")
        .join("marker.txt");
    std::fs::create_dir_all(&staging_dir).unwrap();
    std::fs::create_dir_all(unrelated_marker.parent().unwrap()).unwrap();
    std::fs::write(&unrelated_marker, b"untouched-marker").unwrap();

    let payload = b"stale-control-mp4-bytes";
    let src_file = staging_dir.join(format!("{video_id}.mp4"));
    std::fs::write(&src_file, payload).unwrap();
    let dest_file = show_root
        .join("Season 01")
        .join("MismatchShow - S01E01 - Ep [vidStale001].mp4");

    let db = Database::open_in_memory().unwrap();
    let pub_handle = publication::reserve_publication(
        &db,
        video_id,
        "cat-owner-a",
        Some("node-a"),
        &src_file,
        &dest_file,
        Some(&staging_dir),
        &show_root,
    )
    .await
    .unwrap();
    pub_handle.publish().await.unwrap();

    // Owner None must hold with Policy error without exposing raw paths or deleting staging.
    let err_none = publication::recover_staging(
        &db,
        video_id,
        None,
        Some("node-a"),
        &staging_dir,
        &show_root,
    )
    .await
    .unwrap_err();
    assert!(matches!(err_none, MonarrError::Policy(_)));
    assert!(!err_none
        .to_string()
        .contains(&*staging_dir.to_string_lossy()));
    assert!(!err_none.to_string().contains(&*show_root.to_string_lossy()));

    // Mismatched owner, node_id, or video_id must fail without deleting source, dest, or receipt.
    for (vid, owner, node) in [
        (video_id, "cat-owner-b", Some("node-a")),
        (video_id, "cat-owner-a", Some("node-b")),
        ("vidOther001", "cat-owner-a", Some("node-a")),
    ] {
        let err =
            publication::recover_staging(&db, vid, Some(owner), node, &staging_dir, &show_root)
                .await
                .unwrap_err();
        assert!(!err.to_string().contains(&*staging_dir.to_string_lossy()));
        assert!(!err.to_string().contains(&*show_root.to_string_lossy()));
    }

    // Tampered destination bytes (stale/corrupt) must fail validation and preserve both files.
    std::fs::write(&dest_file, b"tampered-bytes").unwrap();
    let err_tampered = publication::recover_staging(
        &db,
        video_id,
        Some("cat-owner-a"),
        Some("node-a"),
        &staging_dir,
        &show_root,
    )
    .await
    .unwrap_err();
    assert!(!err_tampered
        .to_string()
        .contains(&*staging_dir.to_string_lossy()));
    assert!(src_file.exists());
    assert_eq!(std::fs::read(&dest_file).unwrap(), b"tampered-bytes");
    assert_eq!(
        std::fs::read(&unrelated_marker).unwrap(),
        b"untouched-marker"
    );
    assert_eq!(count_youtube_publication_receipts(&db).await, 1);
}

#[cfg(unix)]
#[tokio::test]
async fn youtube_recovery_queue_path_resumes_pending_publication_after_restart() {
    let tmp = tempdir().unwrap();
    let db_path = tmp.path().join("monarr-recovery-queue.db");
    let feeds_root = tmp.path().join("feeds-queue");
    let video_id = "vidRecovQ01";
    let staging_dir = feeds_root
        .join(".staging")
        .join(sanitize_path_segment(video_id));
    let unrelated_marker = feeds_root
        .join(".staging")
        .join("unrelated-keep")
        .join("marker.txt");
    std::fs::create_dir_all(&staging_dir).unwrap();
    std::fs::create_dir_all(unrelated_marker.parent().unwrap()).unwrap();
    std::fs::write(&unrelated_marker, b"queue-keep-untouched").unwrap();

    let payload = b"offline-pending-queue-mp4-v1";
    let expected_sha = sha256_hex(payload);
    let src_file = staging_dir.join(format!("{video_id}.mp4"));
    std::fs::write(&src_file, payload).unwrap();

    let stub_bin = tmp.path().join("stub-yt-dlp-queue.sh");
    let fallback_invoked = tmp.path().join("fallback-invoked-queue.marker");
    write_failing_yt_dlp_stub(&stub_bin, &fallback_invoked);

    let cfg = FeedsDomainConfig {
        root_path: feeds_root.clone(),
        yt_dlp_bin: stub_bin.to_string_lossy().to_string(),
        sleep_between_downloads_secs: 0,
        ..Default::default()
    };

    let published_at = DateTime::parse_from_rfc3339("2026-12-12T00:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let channel_id = "UC_RECOV_Q_0000000000001";
    let owner_id = format!("yt-ch-{channel_id}");

    let (expected_dest, original_file_id) = {
        let db = Database::open(&db_path).unwrap();
        db.upsert_manual_youtube_channel(
            channel_id,
            "QueueRecovShow",
            None,
            &format!("https://www.youtube.com/channel/{channel_id}"),
            None,
            true,
            None,
        )
        .await
        .unwrap();
        let ch_row = db.get_youtube_channel(channel_id).await.unwrap().unwrap();
        let now = Utc::now();
        db.upsert_catalog_item(&CatalogItem {
            id: owner_id.clone(),
            kind: MediaKind::ChannelFeed,
            title: ch_row.title.clone(),
            year: None,
            external_id: Some(channel_id.into()),
            monitored: true,
            quality_profile: "feeds-video".into(),
            root_path: feeds_root.join(sanitize_path_segment(&ch_row.title)),
            status: "continuing".into(),
            metadata_json: json!({ "source": "youtube" }),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
        db.set_youtube_channel_catalog_item(channel_id, &owner_id)
            .await
            .unwrap();

        let spec = presets::ResolvedDownloadSpec::resolve(&cfg, &[], Some(&ch_row));
        let ctx = presets::TemplateContext {
            subscription_name: ch_row.title.clone(),
            uploader: ch_row.title.clone(),
            title: "Queue Recovery Clip".into(),
            uid: video_id.into(),
            ext: "mp4".into(),
            published_at,
            season: 2026,
            episode: 1212,
            episode_numbering_mode: spec.episode_numbering_mode.clone(),
            playlist_index: None,
            playlist_title: None,
        };
        let dest = presets::render_output_path(&spec, &ctx).unwrap();

        db.upsert_youtube_video_queued(&NewYouTubeVideoInput {
            video_id: video_id.into(),
            channel_id: Some(channel_id.into()),
            extractor: "youtube".into(),
            title: "Queue Recovery Clip".into(),
            webpage_url: format!("https://www.youtube.com/watch?v={video_id}"),
            published_at: Some(published_at),
            status: "queued".into(),
            ..Default::default()
        })
        .await
        .unwrap();

        let pub_handle = publication::reserve_publication(
            &db,
            video_id,
            &owner_id,
            None,
            &src_file,
            &dest,
            Some(&staging_dir),
            &feeds_root,
        )
        .await
        .unwrap();
        pub_handle.publish().await.unwrap();
        (dest, pub_handle.file_id)
    };

    // Simulate process restart and run queue batch.
    let db = Database::open(&db_path).unwrap();
    let engine = YouTubeEngine::new(cfg, db.clone(), EventBus::default());
    let batch = engine.process_queue_batch(1).await.unwrap();

    assert_eq!(batch["succeeded"], 1);
    assert_eq!(batch["failed"], 0);
    assert!(!fallback_invoked.exists());
    assert!(!src_file.exists());
    assert_eq!(std::fs::read(&expected_dest).unwrap(), payload);
    assert_eq!(
        sha256_hex(&std::fs::read(&expected_dest).unwrap()),
        expected_sha
    );
    assert_eq!(
        std::fs::read(&unrelated_marker).unwrap(),
        b"queue-keep-untouched"
    );
    assert_eq!(count_youtube_publication_receipts(&db).await, 0);

    let row = db.get_youtube_video(video_id).await.unwrap().unwrap();
    assert_eq!(row.status, "downloaded");
    assert_eq!(
        row.media_file_id.as_deref(),
        Some(original_file_id.as_str())
    );
    assert_eq!(
        row.file_path.as_deref(),
        Some(expected_dest.to_string_lossy().as_ref())
    );
}

#[tokio::test]
async fn youtube_recovery_committed_receipt_finishes_on_recovery() {
    let tmp = tempdir().unwrap();
    let show_root = tmp.path().join("youtube").join("CommittedShow");
    let video_id = "vidCommit01";
    let staging_dir = show_root
        .join(".staging")
        .join(format!("wanted-{}", sanitize_path_segment(video_id)));
    std::fs::create_dir_all(&staging_dir).unwrap();

    let payload = b"committed-but-unretired-bytes";
    let src_file = staging_dir.join(format!("{video_id}.mp4"));
    std::fs::write(&src_file, payload).unwrap();
    let dest_file = show_root
        .join("Season 01")
        .join("CommittedShow - S01E01 - Ep [vidCommit01].mp4");

    let db = Database::open_in_memory().unwrap();
    let now = Utc::now();
    let item = CatalogItem {
        id: "sonarr:committed-show".into(),
        kind: MediaKind::Tv,
        title: "CommittedShow".into(),
        year: Some(2026),
        external_id: None,
        monitored: true,
        quality_profile: "default".into(),
        root_path: show_root.clone(),
        status: "wanted".into(),
        metadata_json: json!({}),
        created_at: now,
        updated_at: now,
    };
    db.upsert_catalog_item(&item).await.unwrap();

    let pub_handle = publication::reserve_publication(
        &db,
        video_id,
        &item.id,
        Some("ep-commit-1"),
        &src_file,
        &dest_file,
        Some(&staging_dir),
        &show_root,
    )
    .await
    .unwrap();
    pub_handle.publish().await.unwrap();

    let meta = std::fs::metadata(&dest_file).unwrap();
    let mut mf = MediaFileEntry::discovered(&item.id, dest_file.clone(), &meta);
    mf.id = pub_handle.file_id.clone();
    db.insert_media_file(&mf).await.unwrap();
    let rev = Database::capture_media_revision(&mf).await.unwrap();

    let key = pub_handle.key.clone();
    let file_id = pub_handle.file_id.clone();
    let mut committed = pub_handle.pending.clone();
    committed["committed"] = json!(true);
    committed["retire"] = json!(true);
    let committed_json = serde_json::to_string(&committed).unwrap();
    db.with_conn(move |conn| {
        rev.record(conn, &file_id)?;
        conn.execute(
            "UPDATE kv_settings SET value_json = ?2, updated_at = ?3 WHERE key = ?1",
            params![key, committed_json, Utc::now().to_rfc3339()],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    })
    .await
    .unwrap();

    let recovered = publication::recover_staging(
        &db,
        video_id,
        Some(&item.id),
        Some("ep-commit-1"),
        &staging_dir,
        &show_root,
    )
    .await
    .unwrap();
    match recovered {
        publication::Recovery::Committed {
            file_id,
            destination,
        } => {
            assert_eq!(file_id, pub_handle.file_id);
            assert_eq!(destination, dest_file);
        }
        publication::Recovery::Fresh => panic!("expected Recovery::Committed, got Fresh"),
        publication::Recovery::Pending { .. } => {
            panic!("expected Recovery::Committed, got Pending")
        }
    }

    assert!(!src_file.exists(), "committed recovery must retire source");
    assert_eq!(std::fs::read(&dest_file).unwrap(), payload);
    assert_eq!(count_youtube_publication_receipts(&db).await, 0);
}
