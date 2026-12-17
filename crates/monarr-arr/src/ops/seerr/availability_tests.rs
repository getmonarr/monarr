use super::*;
use crate::ops::notifiarr::{
    import_channels, spawn_mock_receiver, CapturedRequests, NotificationsEngine,
};
use monarr_core::{CatalogNode, CatalogNodeKind, Module, NodeStatus};
use monarr_db::MediaFileEntry;
use std::time::Duration;
use tempfile::tempdir;
use tokio_util::sync::CancellationToken;

async fn add_verified_tv_file(
    db: &Database,
    root: &std::path::Path,
    cid: &str,
    id: &str,
    quality: &str,
) {
    let path = root.join(format!("{id}.mkv"));
    std::fs::write(&path, b"tv-fixture-bytes").unwrap();
    let identity = monarr_storage::StorageEngine::inspect_file(&path).unwrap();
    db.insert_media_file(&MediaFileEntry {
        id: id.into(),
        catalog_item_id: cid.into(),
        path,
        dev: identity.dev,
        ino: identity.ino,
        size_bytes: identity.size_bytes,
        quality_label: quality.into(),
        score: 1000,
        source_info_hash: None,
        imported_at: Utc::now(),
    })
    .await
    .unwrap();
}

async fn upsert_tv_episode(
    db: &Database,
    cid: &str,
    id: &str,
    season: i32,
    episode: i32,
    status: NodeStatus,
    now: DateTime<Utc>,
) {
    db.upsert_catalog_node(&CatalogNode {
        id: id.into(),
        catalog_item_id: cid.into(),
        parent_node_id: None,
        node_kind: CatalogNodeKind::Episode,
        index_number: Some(season),
        secondary_index: Some(episode),
        title: format!("S{season:02}E{episode:02}"),
        monitored: true,
        air_or_release_at: Some(now - ChronoDuration::days(10)),
        status,
        cutoff_met: status == NodeStatus::Available,
        domain_meta: json!({"episode_file_id": id}),
        created_at: now,
        updated_at: now,
    })
    .await
    .unwrap();
}

async fn read_availability_effects(
    db: &Database,
) -> Vec<(
    String,
    String,
    String,
    String,
    String,
    i64,
    Option<String>,
    String,
)> {
    db.with_conn(|conn| {
        let mut stmt = conn
            .prepare(
                "SELECT request_id, revision, catalog_item_id, kind, status, is_4k, season_numbers_json, state
                 FROM request_availability_effects
                 ORDER BY rowid ASC",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let iter = stmt
            .query_map([], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    r.get(7)?,
                ))
            })
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        iter.collect::<monarr_db::rusqlite::Result<Vec<_>>>()
            .map_err(|e| MonarrError::Database(e.to_string()))
    })
    .await
    .unwrap()
}

fn take_request_updates(
    rx: &mut tokio::sync::broadcast::Receiver<MonarrEvent>,
    expected_title: &str,
) -> Vec<(String, String, Option<String>)> {
    let mut out = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        if let MonarrEvent::MediaRequestUpdated {
            request_id,
            kind,
            title,
            status,
            requested_by,
            actor,
            reason,
            ..
        } = ev
        {
            assert_eq!(kind, MediaKind::Tv);
            assert_eq!(title, expected_title);
            assert_eq!(requested_by, "approved");
            assert_eq!(reason, None);
            out.push((request_id, status, actor));
        }
    }
    out
}

async fn drain_availability_outbox(
    addr: std::net::SocketAddr,
    db: &Database,
    expected_done: usize,
) {
    let engine = NotificationsEngine::new(import_channels(addr), db.clone(), EventBus::new(64));
    let cancel = CancellationToken::new();
    let worker = {
        let cancel = cancel.clone();
        let engine = engine.clone();
        tokio::spawn(async move { engine.run(cancel).await })
    };
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let effects = read_availability_effects(db).await;
            if effects.iter().filter(|e| e.7 == "done").count() >= expected_done
                && effects.iter().all(|e| e.7 != "pending")
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    // Allow an already-settled restart pass to complete at least one worker poll cycle.
    tokio::time::sleep(Duration::from_millis(25)).await;
    cancel.cancel();
    worker.await.unwrap().unwrap();
}

async fn assert_new_loopback_deliveries(
    received: &CapturedRequests,
    already_seen: &mut usize,
    expected_event_kind: &str,
    expected_status: &str,
) {
    let guard = received.lock().await;
    let slice = &guard[*already_seen..];
    assert_eq!(slice.len(), 2);
    let mut channels: Vec<String> = slice.iter().map(|(path, _, _)| path.clone()).collect();
    channels.sort();
    assert_eq!(channels, vec!["first".to_string(), "second".to_string()]);
    for (_, _, body) in slice {
        let payload: serde_json::Value = serde_json::from_slice(body).unwrap();
        assert_eq!(payload["event_kind"], expected_event_kind);
        assert_eq!(
            payload["title"],
            format!("Request {expected_status}: Seasons Show")
        );
        assert!(payload["message"].as_str().unwrap().contains("(approved)"));
    }
    *already_seen = guard.len();
}

#[tokio::test]
async fn availability_seasons_approved_partial_restart_and_file_loss() {
    let (addr, received, _) = spawn_mock_receiver().await;
    let mut delivered_count = 0usize;
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("availability_seasons.db");
    let db = Database::open(&db_path).unwrap();
    let events = EventBus::default();
    let mut rx = events.subscribe();
    let eng = RequestsEngine::new(Default::default(), db.clone(), events);
    let now = Utc::now();

    let cid = "tv-seasons-main";
    let unrelated_cid = "tv-seasons-other";
    for (item_id, title) in [(cid, "Seasons Show"), (unrelated_cid, "Other Show")] {
        db.upsert_catalog_item(&CatalogItem {
            id: item_id.into(),
            kind: MediaKind::Tv,
            title: title.into(),
            year: None,
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: dir.path().into(),
            status: "wanted".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
    }

    // Approved seasons 1 and 3; season 2 is NOT requested.
    let pending = eng
        .submit_labeled_request(
            "pending",
            serde_json::from_value(json!({
                "kind": "tv", "title": "Seasons Show", "season_numbers": [3, 1, 3]
            }))
            .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(pending.season_numbers, Some(vec![1, 3]));
    assert_eq!(pending.status, "pending");

    let mut declined = pending.clone();
    declined.id = "declined".into();
    declined.requested_by = "declined".into();
    declined.status = "declined".into();
    declined.media_status = "declined".into();
    upsert_full_media_request(&db, &declined).await.unwrap();

    let mut approved = pending.clone();
    approved.id = "approved".into();
    approved.requested_by = "approved".into();
    approved.status = "approved".into();
    approved.media_status = "processing".into();
    approved.approved_by = Some("moderator".into());
    upsert_full_media_request(&db, &approved).await.unwrap();

    let mut unrelated = approved.clone();
    unrelated.id = "unrelated".into();
    unrelated.title = "Other Show".into();
    unrelated.requested_by = "unrelated".into();
    unrelated.catalog_item_id = Some(unrelated_cid.into());
    upsert_full_media_request(&db, &unrelated).await.unwrap();

    // Drain initial MediaRequested event.
    while rx.try_recv().is_ok() {}

    // Season 1 complete, Season 2 (unrequested) mixed available/wanted, Season 3 has s3e2 blocked.
    for file_id in ["s1e1", "s1e2", "s2e1", "s3e1"] {
        add_verified_tv_file(&db, dir.path(), cid, file_id, "Webdl-1080p").await;
    }
    upsert_tv_episode(&db, cid, "s1e1", 1, 1, NodeStatus::Available, now).await;
    upsert_tv_episode(&db, cid, "s1e2", 1, 2, NodeStatus::Available, now).await;
    upsert_tv_episode(&db, cid, "s2e1", 2, 1, NodeStatus::Available, now).await;
    upsert_tv_episode(&db, cid, "s2e2", 2, 2, NodeStatus::Wanted, now).await;
    upsert_tv_episode(&db, cid, "s3e1", 3, 1, NodeStatus::Available, now).await;
    upsert_tv_episode(&db, cid, "s3e2", 3, 2, NodeStatus::Wanted, now).await;

    // 1. Reconcile with s3e2 blocked -> partially_available, seasons_available = [1] (no season 2).
    let partial = eng.reconcile_availability(Some(cid)).await.unwrap();
    assert_eq!(
        (
            partial.checked,
            partial.transitioned_partial,
            partial.transitioned_available
        ),
        (1, 1, 0)
    );
    assert_eq!(
        take_request_updates(&mut rx, "Seasons Show"),
        vec![(
            "approved".to_string(),
            "partially_available".to_string(),
            Some("availability_sync".to_string()),
        )]
    );

    let approved_partial = eng.get_request("approved").await.unwrap().unwrap();
    assert_eq!(approved_partial.status, "partially_available");
    assert_eq!(approved_partial.media_status, "partially_available");
    assert_eq!(approved_partial.seasons_available, vec![1]);
    assert_eq!(
        json!(eng.get_request(&pending.id).await.unwrap().unwrap()),
        json!(pending)
    );
    assert_eq!(
        json!(eng.get_request("declined").await.unwrap().unwrap()),
        json!(declined)
    );
    assert_eq!(
        json!(eng.get_request("unrelated").await.unwrap().unwrap()),
        json!(unrelated)
    );

    let effects = read_availability_effects(&db).await;
    assert_eq!(effects.len(), 1);
    assert_eq!(effects[0].0, "approved");
    assert_eq!(effects[0].1, approved_partial.updated_at.to_rfc3339());
    assert_eq!(effects[0].2, cid);
    assert_eq!(effects[0].3, "tv");
    assert_eq!(effects[0].4, "partially_available");
    assert_eq!(effects[0].5, 0);
    assert_eq!(effects[0].6.as_deref(), Some("[1,3]"));
    assert_eq!(effects[0].7, "pending");

    drain_availability_outbox(addr, &db, 1).await;
    assert_new_loopback_deliveries(
        &received,
        &mut delivered_count,
        "request_partially_available",
        "partially_available",
    )
    .await;

    // Replay is a no-op with deduplicated effects.
    let replay_partial = eng.reconcile_availability(Some(cid)).await.unwrap();
    assert_eq!(
        (replay_partial.checked, replay_partial.transitioned_partial),
        (1, 0)
    );
    assert!(take_request_updates(&mut rx, "Seasons Show").is_empty());
    assert_eq!(read_availability_effects(&db).await.len(), 1);
    assert_eq!(received.lock().await.len(), delivered_count);

    // 2. Restart while s3e2 is still blocked -> status stays partially_available, no duplicate effect.
    drop(eng);
    drop(db);
    let db = Database::open(&db_path).unwrap();
    let events = EventBus::default();
    let mut rx = events.subscribe();
    let eng = RequestsEngine::new(Default::default(), db.clone(), events);

    let after_reopen_blocked = eng.reconcile_availability(None).await.unwrap();
    assert_eq!(
        (
            after_reopen_blocked.checked,
            after_reopen_blocked.transitioned_partial,
            after_reopen_blocked.transitioned_available
        ),
        (2, 0, 0)
    );
    assert!(take_request_updates(&mut rx, "Seasons Show").is_empty());
    assert_eq!(read_availability_effects(&db).await.len(), 1);
    drain_availability_outbox(addr, &db, 1).await;
    assert_eq!(received.lock().await.len(), delivered_count);

    let reopened_partial = eng.get_request("approved").await.unwrap().unwrap();
    assert_eq!(reopened_partial.status, "partially_available");
    assert_eq!(reopened_partial.seasons_available, vec![1]);

    // 3. Unblock s3e2 -> all requested seasons [1, 3] available (unrequested s2e2 still wanted).
    add_verified_tv_file(&db, dir.path(), cid, "s3e2", "Webdl-1080p").await;
    upsert_tv_episode(&db, cid, "s3e2", 3, 2, NodeStatus::Available, now).await;

    let avail = eng.reconcile_availability(Some(cid)).await.unwrap();
    assert_eq!((avail.checked, avail.transitioned_available), (1, 1));
    assert_eq!(
        take_request_updates(&mut rx, "Seasons Show"),
        vec![(
            "approved".to_string(),
            "available".to_string(),
            Some("availability_sync".to_string()),
        )]
    );

    let approved_avail = eng.get_request("approved").await.unwrap().unwrap();
    assert_eq!(approved_avail.status, "available");
    assert_eq!(approved_avail.media_status, "available");
    assert_eq!(approved_avail.seasons_available, vec![1, 3]);
    assert_eq!(
        json!(eng.get_request(&pending.id).await.unwrap().unwrap()),
        json!(pending)
    );
    assert_eq!(
        json!(eng.get_request("declined").await.unwrap().unwrap()),
        json!(declined)
    );
    assert_eq!(
        json!(eng.get_request("unrelated").await.unwrap().unwrap()),
        json!(unrelated)
    );

    let effects = read_availability_effects(&db).await;
    assert_eq!(effects.len(), 2);
    assert_eq!(effects[1].0, "approved");
    assert_eq!(effects[1].1, approved_avail.updated_at.to_rfc3339());
    assert_eq!(effects[1].4, "available");
    assert_eq!(effects[1].6.as_deref(), Some("[1,3]"));

    drain_availability_outbox(addr, &db, 2).await;
    assert_new_loopback_deliveries(
        &received,
        &mut delivered_count,
        "request_available",
        "available",
    )
    .await;

    let replay_avail = eng.reconcile_availability(Some(cid)).await.unwrap();
    assert_eq!(
        (replay_avail.checked, replay_avail.transitioned_available),
        (1, 0)
    );
    assert!(take_request_updates(&mut rx, "Seasons Show").is_empty());
    assert_eq!(read_availability_effects(&db).await.len(), 2);
    assert_eq!(received.lock().await.len(), delivered_count);

    // 4. Lose an approved file (s3e2.mkv) -> regresses to partially_available, seasons_available = [1].
    std::fs::remove_file(dir.path().join("s3e2.mkv")).unwrap();
    let regressed = eng.reconcile_availability(Some(cid)).await.unwrap();
    assert_eq!((regressed.checked, regressed.transitioned_partial), (1, 1));
    assert_eq!(
        take_request_updates(&mut rx, "Seasons Show"),
        vec![(
            "approved".to_string(),
            "partially_available".to_string(),
            Some("availability_sync".to_string()),
        )]
    );

    let approved_regressed = eng.get_request("approved").await.unwrap().unwrap();
    assert_eq!(approved_regressed.status, "partially_available");
    assert_eq!(approved_regressed.media_status, "partially_available");
    assert_eq!(approved_regressed.seasons_available, vec![1]);
    assert_eq!(read_availability_effects(&db).await.len(), 3);

    drain_availability_outbox(addr, &db, 3).await;
    assert_new_loopback_deliveries(
        &received,
        &mut delivered_count,
        "request_partially_available",
        "partially_available",
    )
    .await;

    // 5. Reopen after file loss -> intended durable status preserved, no duplicate effects.
    drop(eng);
    drop(db);
    let db = Database::open(&db_path).unwrap();
    let events = EventBus::default();
    let mut rx = events.subscribe();
    let eng = RequestsEngine::new(Default::default(), db.clone(), events);

    let reopen_regressed = eng.reconcile_availability(None).await.unwrap();
    assert_eq!(
        (
            reopen_regressed.checked,
            reopen_regressed.transitioned_available,
            reopen_regressed.transitioned_partial,
            reopen_regressed.transitioned_processing
        ),
        (2, 0, 0, 0)
    );
    assert!(take_request_updates(&mut rx, "Seasons Show").is_empty());
    assert_eq!(read_availability_effects(&db).await.len(), 3);
    drain_availability_outbox(addr, &db, 3).await;
    assert_eq!(received.lock().await.len(), delivered_count);
    let final_effects = read_availability_effects(&db).await;
    assert_eq!(final_effects.len(), 3);
    assert!(final_effects
        .iter()
        .all(|e| e.0 == "approved" && e.7 == "done"));

    let final_approved = eng.get_request("approved").await.unwrap().unwrap();
    assert_eq!(final_approved.status, "partially_available");
    assert_eq!(final_approved.media_status, "partially_available");
    assert_eq!(final_approved.seasons_available, vec![1]);
    assert_eq!(
        json!(eng.get_request(&pending.id).await.unwrap().unwrap()),
        json!(pending)
    );
    assert_eq!(
        json!(eng.get_request("declined").await.unwrap().unwrap()),
        json!(declined)
    );
    assert_eq!(
        json!(eng.get_request("unrelated").await.unwrap().unwrap()),
        json!(unrelated)
    );
}

#[tokio::test]
async fn p08d_availability_enforces_verified_active_revisions_4k_vs_hd_isolation_and_missing_metadata(
) {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("avail_rev.db");
    let media_dir = dir.path().join("media");
    std::fs::create_dir_all(&media_dir).unwrap();

    let db = Database::open(&db_path).unwrap();
    let events = EventBus::default();
    let eng = RequestsEngine::new(Default::default(), db.clone(), events);
    let now = Utc::now();

    let movie_cid = "mov-dual-rev";
    db.upsert_catalog_item(&CatalogItem {
        id: movie_cid.into(),
        kind: MediaKind::Movie,
        title: "Dual Revision Movie".into(),
        year: Some(2025),
        external_id: Some("tmdb:55100".into()),
        monitored: true,
        quality_profile: "default".into(),
        root_path: media_dir.clone(),
        status: "wanted".into(),
        metadata_json: json!({}),
        created_at: now,
        updated_at: now,
    })
    .await
    .unwrap();

    let make_movie_req = |id: &str, is_4k: bool| MediaRequestRecord {
        id: id.into(),
        kind: MediaKind::Movie,
        title: "Dual Revision Movie".into(),
        external_id: Some("tmdb:55100".into()),
        requested_by: "alice".into(),
        status: "approved".into(),
        catalog_item_id: Some(movie_cid.into()),
        created_at: now,
        updated_at: now,
        user_id: Some("u-alice".into()),
        tmdb_id: Some(55100),
        tvdb_id: None,
        season_numbers: None,
        seasons_available: Vec::new(),
        quality_profile: Some(if is_4k { "UHD-2160p" } else { "HD-1080p" }.into()),
        root_path: None,
        is_4k,
        note: None,
        approved_by: Some("mod".into()),
        declined_reason: None,
        media_status: "processing".into(),
        plex_rating_key: None,
        poster_url: None,
        year: Some(2025),
    };
    upsert_full_media_request(&db, &make_movie_req("req-hd", false))
        .await
        .unwrap();
    upsert_full_media_request(&db, &make_movie_req("req-4k", true))
        .await
        .unwrap();

    // 1. Only a verified 1080p file exists: HD advances to available, 4K remains processing.
    add_verified_tv_file(&db, &media_dir, movie_cid, "mf-hd-1", "WEBDL-1080p").await;
    let rep1 = eng.reconcile_availability(Some(movie_cid)).await.unwrap();
    assert_eq!(rep1.transitioned_available, 1);
    assert_eq!(
        eng.get_request("req-hd").await.unwrap().unwrap().status,
        "available"
    );
    assert_eq!(
        eng.get_request("req-4k").await.unwrap().unwrap().status,
        "approved"
    );

    // 2. Adding a verified 2160p file advances 4K to available.
    add_verified_tv_file(&db, &media_dir, movie_cid, "mf-4k-1", "Remux-2160p").await;
    let rep2 = eng.reconcile_availability(Some(movie_cid)).await.unwrap();
    assert_eq!(rep2.transitioned_available, 1);
    assert_eq!(
        eng.get_request("req-4k").await.unwrap().unwrap().status,
        "available"
    );

    // 3. Superseding the 2160p media_file revision drops ONLY 4K back to processing while HD stays available.
    db.mark_media_file_superseded("mf-4k-1").await.unwrap();
    let rep3 = eng.reconcile_availability(Some(movie_cid)).await.unwrap();
    assert_eq!(rep3.transitioned_processing, 1);
    assert_eq!(
        eng.get_request("req-hd").await.unwrap().unwrap().status,
        "available"
    );
    assert_eq!(
        eng.get_request("req-4k").await.unwrap().unwrap().status,
        "approved"
    );
    assert_eq!(
        eng.get_request("req-4k")
            .await
            .unwrap()
            .unwrap()
            .media_status,
        "processing"
    );

    // 4. Adding a fresh 2160p file, then corrupting/truncating it on disk invalidates its active
    //    revision after DB reopen so 4K drops back to processing while HD stays available.
    add_verified_tv_file(&db, &media_dir, movie_cid, "mf-4k-2", "WEBDL-2160p").await;
    eng.reconcile_availability(Some(movie_cid)).await.unwrap();
    assert_eq!(
        eng.get_request("req-4k").await.unwrap().unwrap().status,
        "available"
    );

    std::fs::write(media_dir.join("mf-4k-2.mkv"), b"tampered").unwrap();
    drop(eng);
    drop(db);

    let db = Database::open(&db_path).unwrap();
    let eng = RequestsEngine::new(Default::default(), db.clone(), EventBus::default());
    let rep4 = eng.reconcile_availability(Some(movie_cid)).await.unwrap();
    assert_eq!(rep4.transitioned_processing, 1);
    assert_eq!(
        eng.get_request("req-hd").await.unwrap().unwrap().status,
        "available"
    );
    assert_eq!(
        eng.get_request("req-4k").await.unwrap().unwrap().status,
        "approved"
    );

    // 5. Missing TV metadata for requested Season 3 holds request at partially_available (never available).
    let tv_cid = "tv-missing-meta";
    db.upsert_catalog_item(&CatalogItem {
        id: tv_cid.into(),
        kind: MediaKind::Tv,
        title: "Missing Season Metadata".into(),
        year: Some(2025),
        external_id: Some("tmdb:55101".into()),
        monitored: true,
        quality_profile: "default".into(),
        root_path: media_dir.clone(),
        status: "wanted".into(),
        metadata_json: json!({}),
        created_at: now,
        updated_at: now,
    })
    .await
    .unwrap();
    add_verified_tv_file(&db, &media_dir, tv_cid, "s1e1", "WEBDL-1080p").await;
    upsert_tv_episode(&db, tv_cid, "s1e1", 1, 1, NodeStatus::Available, now).await;
    // Note: Season 3 has ZERO episode nodes in catalog_nodes (missing metadata).
    let tv_req = MediaRequestRecord {
        id: "req-tv-meta".into(),
        kind: MediaKind::Tv,
        title: "Missing Season Metadata".into(),
        external_id: Some("tmdb:55101".into()),
        requested_by: "alice".into(),
        status: "approved".into(),
        catalog_item_id: Some(tv_cid.into()),
        created_at: now,
        updated_at: now,
        user_id: Some("u-alice".into()),
        tmdb_id: Some(55101),
        tvdb_id: None,
        season_numbers: Some(vec![1, 3]),
        seasons_available: Vec::new(),
        quality_profile: None,
        root_path: None,
        is_4k: false,
        note: None,
        approved_by: Some("mod".into()),
        declined_reason: None,
        media_status: "processing".into(),
        plex_rating_key: None,
        poster_url: None,
        year: Some(2025),
    };
    upsert_full_media_request(&db, &tv_req).await.unwrap();
    eng.reconcile_availability(Some(tv_cid)).await.unwrap();
    let tv_after = eng.get_request("req-tv-meta").await.unwrap().unwrap();
    assert_eq!(tv_after.status, "partially_available");
    assert_eq!(tv_after.seasons_available, vec![1]);
}
