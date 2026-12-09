use super::*;
use crate::actor::{DB_ACTOR_HIGH_CAPACITY, DB_ACTOR_NORMAL_CAPACITY};
use crate::schema::{
    apply_migration_tx, ensure_table_columns, existing_table_columns, migration_applied,
    MIGRATION_0001, MIGRATION_0002, MIGRATION_0003, MIGRATION_0004, MIGRATION_0005, MIGRATION_0006,
    MIGRATION_0007, MIGRATION_0008, MIGRATION_0009, MIGRATION_0010, MIGRATION_0011, MIGRATION_0012,
    MIGRATION_0013, MIGRATION_0014, MIGRATION_0015, MIGRATION_0017, MIGRATION_0018,
};
use monarr_core::{
    BindingMatchSource, CatalogNode, CatalogNodeKind, ExternalIdRef, ExternalIdScheme,
    GrabHistoryRecord, InodeRecord, InodeStats, MediaRequestRecord, NodeStatus,
    TransferBackendKind, TransferFileBinding,
};
use rusqlite::{params, Connection, OptionalExtension};
use std::path::Path;
use tempfile::tempdir;

#[tokio::test]
async fn wal_mode_and_concurrent_writes_succeed() {
    let dir = tempdir().unwrap();
    let db = Database::open(&dir.path().join("monarr.db")).unwrap();
    assert_eq!(db.journal_mode().await.unwrap().to_lowercase(), "wal");

    let mut handles = Vec::new();
    for i in 0..32u64 {
        let db = db.clone();
        handles.push(tokio::spawn(async move {
            let rec = InodeRecord {
                path: PathBuf::from(format!("/data/file_{i}.mkv")),
                dev: 1,
                ino: 1000 + i,
                nlink: 2,
                size_bytes: 1024 * 1024,
                partial_hash: Some(format!("hash_{i}")),
                modified_at: Utc::now(),
                source_transfer_hash: Some("deadbeef".into()),
            };
            db.upsert_inode(&rec).await.unwrap();
            let found = db.find_inodes_by_size(1024 * 1024).await.unwrap();
            assert!(!found.is_empty());
        }));
    }

    for h in handles {
        h.await.unwrap();
    }
    assert_eq!(db.count_inodes().await.unwrap(), 32);
}

#[tokio::test]
async fn migration_v2_and_v3_fidelity_tables_and_cascades_work() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("graph.db");
    let db = Database::open(&db_path).unwrap();
    drop(db);
    let db = Database::open(&db_path).unwrap();

    let now = Utc::now();
    let item = CatalogItem {
        id: "tv-severance".into(),
        kind: MediaKind::Tv,
        title: "Severance".into(),
        year: Some(2022),
        external_id: Some("tt11280740".into()),
        monitored: true,
        quality_profile: "HD-1080p".into(),
        root_path: PathBuf::from("/media/tv"),
        status: "wanted".into(),
        metadata_json: serde_json::json!({}),
        created_at: now,
        updated_at: now,
    };
    db.upsert_catalog_item(&item).await.unwrap();
    assert_eq!(
        db.get_catalog_item(&item.id).await.unwrap().unwrap().title,
        "Severance"
    );

    db.upsert_external_id(&ExternalIdRef {
        catalog_item_id: item.id.clone(),
        scheme: ExternalIdScheme::Imdb,
        value: "tt11280740".into(),
    })
    .await
    .unwrap();
    db.upsert_external_id(&ExternalIdRef {
        catalog_item_id: item.id.clone(),
        scheme: ExternalIdScheme::Tvdb,
        value: "371980".into(),
    })
    .await
    .unwrap();
    assert_eq!(db.list_external_ids(&item.id).await.unwrap().len(), 2);

    let ep = CatalogNode {
        id: "sev-s01e01".into(),
        catalog_item_id: item.id.clone(),
        parent_node_id: None,
        node_kind: CatalogNodeKind::Episode,
        index_number: Some(1),
        secondary_index: Some(1),
        title: "Good News About Hell".into(),
        monitored: true,
        air_or_release_at: Some(now),
        status: NodeStatus::Wanted,
        cutoff_met: false,
        domain_meta: serde_json::json!({}),
        created_at: now,
        updated_at: now,
    };
    db.upsert_catalog_node(&ep).await.unwrap();
    assert_eq!(
        db.list_catalog_nodes_for_kind(MediaKind::Tv)
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        db.list_catalog_nodes_in_date_range(
            now - chrono::Duration::days(1),
            now + chrono::Duration::days(1)
        )
        .await
        .unwrap()
        .len(),
        1
    );

    db.upsert_quality_profile(&QualityProfileRow {
        id: "sonarr:1".into(),
        name: "HD-1080p".into(),
        kind: MediaKind::Tv,
        source_app: Some("sonarr".into()),
        profile_json: serde_json::json!({"upgrade_allowed": true}),
        updated_at: now,
    })
    .await
    .unwrap();
    assert!(db
        .get_quality_profile_by_name(MediaKind::Tv, "HD-1080p")
        .await
        .unwrap()
        .is_some());

    db.insert_blocklist_entry(&BlocklistEntryRow {
        id: "bl-1".into(),
        catalog_item_id: Some(item.id.clone()),
        node_ids: vec![ep.id.clone()],
        source_title: "Severance.S01E01.BAD-GRP".into(),
        info_hash: Some("AABBCCDDEEFF".into()),
        protocol: "torrent".into(),
        indexer: Some("btn".into()),
        quality_json: serde_json::json!({}),
        languages_json: serde_json::json!([]),
        message: Some("fake".into()),
        created_at: now,
    })
    .await
    .unwrap();
    assert!(db
        .is_release_blocklisted(Some("aabbccddeeff"), "Severance.S01E01.BAD-GRP")
        .await
        .unwrap());

    db.set_item_tags(&item.id, &["anime".into(), "4k".into()])
        .await
        .unwrap();
    assert_eq!(
        db.list_item_tags(&item.id).await.unwrap(),
        vec!["4k", "anime"]
    );
}

#[tokio::test]
async fn insert_postprocess_jobs_batch_inserts_and_updates_on_conflict() {
    let db = Database::open_in_memory().unwrap();
    let now = Utc::now();
    let item = CatalogItem {
        id: "mv-batch-1".into(),
        kind: MediaKind::Movie,
        title: "Batch Test".into(),
        year: Some(2025),
        external_id: None,
        monitored: true,
        quality_profile: "HD-1080p".into(),
        root_path: PathBuf::from("/movies/batch"),
        status: "wanted".into(),
        metadata_json: serde_json::json!({}),
        created_at: now,
        updated_at: now,
    };
    db.upsert_catalog_item(&item).await.unwrap();

    let jobs = vec![
        PostprocessJobRow {
            id: "checkrr:mf-1".into(),
            module_id: "integrity".into(),
            catalog_item_id: item.id.clone(),
            media_file_id: None,
            job_kind: "integrity_check".into(),
            status: "healthy".into(),
            inode_lock_checked: true,
            dry_run: true,
            detail_json: serde_json::json!({ "detail": "ok-1" }),
            created_at: now,
            updated_at: now,
        },
        PostprocessJobRow {
            id: "checkrr:mf-2".into(),
            module_id: "integrity".into(),
            catalog_item_id: item.id.clone(),
            media_file_id: None,
            job_kind: "integrity_check".into(),
            status: "corrupt".into(),
            inode_lock_checked: true,
            dry_run: true,
            detail_json: serde_json::json!({ "detail": "bad-2" }),
            created_at: now,
            updated_at: now,
        },
    ];
    assert_eq!(db.insert_postprocess_jobs_batch(&[]).await.unwrap(), 0);
    assert_eq!(db.insert_postprocess_jobs_batch(&jobs).await.unwrap(), 2);

    let mut updated = jobs;
    updated[1].status = "healthy".into();
    updated[1].detail_json = serde_json::json!({ "detail": "reverified" });
    assert_eq!(db.insert_postprocess_jobs_batch(&updated).await.unwrap(), 2);

    let rows = db.list_postprocess_jobs(Some(item.id)).await.unwrap();
    assert_eq!(rows.len(), 2);
    let row2 = rows.iter().find(|r| r.id == "checkrr:mf-2").unwrap();
    assert_eq!(row2.status, "healthy");
    assert_eq!(row2.detail_json["detail"], "reverified");
}

#[tokio::test]
async fn horizon_migration_and_crud_roundtrip() {
    use crate::horizon::{
        normalize_title_key, HorizonConflictRow, HorizonEventRow, HorizonNextQuery,
        HorizonObservationRow, HorizonPremieresQuery, HorizonRecentQuery, HorizonSourceStateRow,
        HorizonTitleRow,
    };
    use chrono::TimeZone;

    let db = Database::open_in_memory().unwrap();
    let now = Utc.with_ymd_and_hms(2026, 12, 2, 12, 0, 0).unwrap();

    let title = HorizonTitleRow {
        id: "movie:imdb:tt1234567".into(),
        kind: "movie".into(),
        title: "The Test Movie".into(),
        normalized_title: normalize_title_key("The Test Movie"),
        year: Some(2026),
        imdb_id: Some("tt1234567".into()),
        tmdb_id: Some(42),
        tvdb_id: None,
        tvmaze_id: None,
        network: Some("Netflix".into()),
        genre: Some("Sci-Fi".into()),
        overview: Some("Overview".into()),
        poster_url: None,
        backdrop_url: Some("https://example.com/backdrop.jpg".into()),
        popularity_users: 2500,
        heat_score: 0,
        heat_signals: serde_json::json!({}),
        show_type: None,
        language: None,
        rating: None,
        series_status: None,
        is_streaming: false,
        air_schedule: None,
        is_new_series: false,
        first_seen_at: now,
        source_added_at: Some(now),
        status: "upcoming".into(),
        curation_state: "active".into(),
        catalog_item_id: None,
        updated_at: now,
    };
    db.horizon_upsert_title(&title).await.unwrap();
    assert!(db
        .horizon_find_title_by_external_id("movie", Some("tt1234567"), None, None, None)
        .await
        .unwrap()
        .is_some());

    let obs = HorizonObservationRow {
        id: "obs-1".into(),
        source: "dvdsreleasedates".into(),
        kind: "movie".into(),
        raw_title: "The Test Movie".into(),
        normalized_title: "test movie".into(),
        year: Some(2026),
        imdb_id: Some("tt1234567".into()),
        tmdb_id: None,
        tvdb_id: None,
        tvmaze_id: None,
        milestone: "digital".into(),
        premiere_kind: Some("digital".into()),
        season: None,
        episode: None,
        episode_title: None,
        observed_time_utc: Some(now + chrono::Duration::days(2)),
        has_exact_time: false,
        network: Some("Netflix".into()),
        genre: Some("Sci-Fi".into()),
        backdrop_url: None,
        popularity_users: 2500,
        air_schedule: None,
        source_url: "https://www.dvdsreleasedates.com/digital-releases/".into(),
        excerpt: None,
        content_hash: "abc".into(),
        matched_title_id: Some(title.id.clone()),
        matched_event_id: Some("movie:imdb:tt1234567:digital".into()),
        observed_at: now,
    };
    db.horizon_upsert_observation(&obs).await.unwrap();

    let ev = HorizonEventRow {
        id: "movie:imdb:tt1234567:digital".into(),
        title_id: title.id.clone(),
        kind: "movie".into(),
        milestone: "digital".into(),
        premiere_kind: Some("digital".into()),
        season: None,
        episode: None,
        episode_title: None,
        release_time_utc: now + chrono::Duration::days(2),
        has_exact_time: false,
        overview: None,
        episode_flags: Vec::new(),
        primary_source: "dvdsreleasedates".into(),
        source_count: 1,
        confidence: 0.9,
        pinned_observation_id: None,
        updated_at: now,
    };
    db.horizon_upsert_event(&ev).await.unwrap();

    // Add TV new series + returning season in Dec 2026
    let tv_new = HorizonTitleRow {
        id: "tv:slug:trinity".into(),
        kind: "tv".into(),
        title: "Trinity".into(),
        normalized_title: "trinity".into(),
        year: Some(2026),
        imdb_id: None,
        tmdb_id: None,
        tvdb_id: None,
        tvmaze_id: None,
        network: Some("Netflix".into()),
        genre: Some("Thriller".into()),
        overview: Some("Naval officer conspiracy".into()),
        poster_url: None,
        backdrop_url: Some("https://pogd.es/assets/sibox/Trinity.jpg".into()),
        popularity_users: 2033,
        heat_score: 0,
        heat_signals: serde_json::json!({}),
        show_type: None,
        language: None,
        rating: None,
        series_status: None,
        is_streaming: false,
        air_schedule: Some("Tuesday, 11:59 pm".into()),
        is_new_series: true,
        first_seen_at: now,
        source_added_at: Some(now + chrono::Duration::minutes(1)),
        status: "upcoming".into(),
        curation_state: "active".into(),
        catalog_item_id: None,
        updated_at: now,
    };
    db.horizon_upsert_title(&tv_new).await.unwrap();
    db.horizon_upsert_event(&HorizonEventRow {
        id: "tv:slug:trinity:s01e01".into(),
        title_id: tv_new.id.clone(),
        kind: "tv".into(),
        milestone: "episode_air".into(),
        premiere_kind: Some("new_series".into()),
        season: Some(1),
        episode: Some(1),
        episode_title: Some("Pilot".into()),
        release_time_utc: now + chrono::Duration::days(1),
        has_exact_time: true,
        overview: Some("Pilot episode".into()),
        episode_flags: Vec::new(),
        primary_source: "pogdesign".into(),
        source_count: 2,
        confidence: 0.94,
        pinned_observation_id: None,
        updated_at: now,
    })
    .await
    .unwrap();

    let tv_ret = HorizonTitleRow {
        id: "tv:tvmaze:555".into(),
        kind: "tv".into(),
        title: "Bad Monkey".into(),
        normalized_title: "bad monkey".into(),
        year: Some(2024),
        imdb_id: None,
        tmdb_id: None,
        tvdb_id: None,
        tvmaze_id: Some(555),
        network: Some("Apple TV+".into()),
        genre: Some("Crime".into()),
        overview: Some("Andrew Yancy returns".into()),
        poster_url: None,
        backdrop_url: None,
        popularity_users: 4233,
        heat_score: 0,
        heat_signals: serde_json::json!({}),
        show_type: None,
        language: None,
        rating: None,
        series_status: None,
        is_streaming: false,
        air_schedule: None,
        is_new_series: false,
        first_seen_at: now - chrono::Duration::days(1),
        source_added_at: None,
        status: "upcoming".into(),
        curation_state: "active".into(),
        catalog_item_id: None,
        updated_at: now,
    };
    db.horizon_upsert_title(&tv_ret).await.unwrap();
    db.horizon_upsert_event(&HorizonEventRow {
        id: "tv:tvmaze:555:s02e01".into(),
        title_id: tv_ret.id.clone(),
        kind: "tv".into(),
        milestone: "episode_air".into(),
        premiere_kind: Some("returning_season".into()),
        season: Some(2),
        episode: Some(1),
        episode_title: Some("Return".into()),
        release_time_utc: now + chrono::Duration::days(3),
        has_exact_time: true,
        overview: None,
        episode_flags: Vec::new(),
        primary_source: "tvmaze".into(),
        source_count: 2,
        confidence: 0.94,
        pinned_observation_id: None,
        updated_at: now,
    })
    .await
    .unwrap();

    let (rows, total) = db
        .horizon_list_next_events(HorizonNextQuery {
            kind: Some("movie".into()),
            milestone: Some("digital".into()),
            limit: 10,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(total, 1);
    assert_eq!(rows[0].title, "The Test Movie");
    assert_eq!(rows[0].imdb_id.as_deref(), Some("tt1234567"));

    // Recent additions sorted by recent (Trinity newest) vs popularity (Bad Monkey highest)
    let (recent_cards, recent_total, nets, gens) = db
        .horizon_list_recent_additions(HorizonRecentQuery {
            limit: 10,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(recent_total, 3);
    assert_eq!(recent_cards[0].title, "Trinity");
    assert!(nets.contains(&"Netflix".to_string()));
    assert!(gens.contains(&"Thriller".to_string()));

    let (pop_cards, _, _, _) = db
        .horizon_list_recent_additions(HorizonRecentQuery {
            sort: Some("popularity".into()),
            limit: 10,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(pop_cards[0].title, "Bad Monkey");

    // Monthly premieres for 2026-12 splits cleanly into new_tv, returning_tv, movies
    let premieres = db
        .horizon_list_monthly_premieres(HorizonPremieresQuery {
            year: 2026,
            month: 12,
            kind: None,
            milestone: None,
            network: None,
            genre: None,
            hide_in_library: false,
            sort: Some("popularity".into()),
            q: None,
        })
        .await
        .unwrap();
    assert_eq!(premieres.month, "2026-12");
    assert_eq!(premieres.prev_month, "2026-11");
    assert_eq!(premieres.next_month, "2027-01");
    assert_eq!(premieres.new_tv.len(), 1);
    assert_eq!(premieres.new_tv[0].title, "Trinity");
    assert_eq!(premieres.returning_tv.len(), 1);
    assert_eq!(premieres.returning_tv[0].title, "Bad Monkey");
    assert_eq!(premieres.returning_tv[0].season, Some(2));
    assert_eq!(premieres.movies.len(), 1);
    assert_eq!(premieres.movies[0].title, "The Test Movie");

    let conflict = HorizonConflictRow {
        id: "conf-1".into(),
        conflict_kind: "date_discrepancy".into(),
        status: "open".into(),
        title_id: Some(title.id.clone()),
        event_id: Some(ev.id.clone()),
        summary: "Digital date differs".into(),
        observation_ids: vec!["obs-1".into()],
        candidate_title_ids: vec![],
        resolution_json: None,
        created_at: now,
        updated_at: now,
    };
    db.horizon_upsert_conflict(&conflict).await.unwrap();
    assert_eq!(
        db.horizon_list_conflicts(Some("open"), 10)
            .await
            .unwrap()
            .len(),
        1
    );

    db.horizon_record_source_state(&HorizonSourceStateRow {
        source: "dvdsreleasedates".into(),
        etag: Some("\"v1\"".into()),
        last_modified: None,
        last_sync_at: Some(now),
        last_success_at: Some(now),
        last_item_count: 25,
        consecutive_failures: 0,
        last_error: None,
    })
    .await
    .unwrap();
    assert_eq!(
        db.horizon_get_source_state("dvdsreleasedates")
            .await
            .unwrap()
            .unwrap()
            .last_item_count,
        25
    );

    db.horizon_append_audit(
        Some("conf-1"),
        "human",
        "pick_observation",
        "applied",
        Some(1.0),
        Some("verified"),
        &serde_json::json!({"chosen_observation_id": "obs-1"}),
    )
    .await
    .unwrap();
    assert_eq!(db.horizon_list_audit(10).await.unwrap().len(), 1);
}

#[tokio::test]
async fn tracker_snatch_ledger_prevents_repeat_snatch_and_tracks_account_state() {
    let db = Database::open_in_memory().unwrap();
    let now = Utc::now();
    let rec = TrackerSnatchRecord {
        tracker_domain: "broadcasthe.net".into(),
        torrent_id: Some("987654".into()),
        info_hash: "0123456789abcdef0123456789abcdef01234567".into(),
        release_title: "Show.S01E01.1080p.AMZN.WEB-DL.DDP5.1.H.264-NTb".into(),
        size_bytes: 2_500_000_000,
        release_kind: "episode".into(),
        origin: "Internal".into(),
        snatched_at: now,
        seed_time_secs: 3600,
        uploaded_bytes: 500_000,
        downloaded_bytes: 2_500_000_000,
        hnr_active: false,
        satisfied: false,
    };
    db.upsert_tracker_snatch(&rec).await.unwrap();

    assert!(db
        .has_been_snatched(
            "broadcasthe.net",
            Some("0123456789abcdef0123456789abcdef01234567"),
            None
        )
        .await
        .unwrap());
    assert!(db
        .has_been_snatched("broadcasthe.net", None, Some("987654"))
        .await
        .unwrap());
    assert!(!db
        .has_been_snatched("broadcasthe.net", Some("deadbeef"), Some("111"))
        .await
        .unwrap());

    let rows = db.list_tracker_snatches("broadcasthe.net").await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].release_kind, "episode");

    let acct = TrackerAccountStateRecord {
        tracker_domain: "broadcasthe.net".into(),
        hnr_count: 0,
        bonus_points: 125_000.5,
        lumens: 12.0,
        user_class: "Power User".into(),
        last_web_login_at: Some(now),
        synced_at: now,
    };
    db.upsert_tracker_account_state(&acct).await.unwrap();
    let loaded = db
        .get_tracker_account_state("broadcasthe.net")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(loaded.user_class, "Power User");
    assert_eq!(loaded.hnr_count, 0);
}

#[tokio::test]
async fn secrets_vault_migration_and_crud_work() {
    let db = Database::open_in_memory().unwrap();
    db.upsert_vault_secret(
        "btn.api_key",
        b"cipher_1",
        &[1u8; 12],
        "BTN API Key",
        "••••9999",
    )
    .await
    .unwrap();
    let meta = db.list_vault_secrets_meta().await.unwrap();
    assert_eq!(meta.len(), 1);
    assert_eq!(meta[0].key, "btn.api_key");
    assert_eq!(meta[0].hint, "••••9999");

    let blob = db
        .get_vault_secret_blob("btn.api_key")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(blob.ciphertext, b"cipher_1");
    assert_eq!(blob.nonce, vec![1u8; 12]);

    assert!(db.delete_vault_secret("btn.api_key").await.unwrap());
    assert!(db
        .get_vault_secret_blob("btn.api_key")
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn file_backed_db_enforces_exclusive_full_wal_checks_and_backup() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("hardened.db");
    let shm_path = dir.path().join("hardened.db-shm");
    let backup_path = dir.path().join("backups/snapshot.db");

    let db = Database::open(&db_path).unwrap();
    let (locking_mode, synchronous, journal_mode) = db
        .with_conn(|conn| {
            let lm: String = conn
                .query_row("PRAGMA locking_mode;", [], |r| r.get(0))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let sync_val: i64 = conn
                .query_row("PRAGMA synchronous;", [], |r| r.get(0))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let jm: String = conn
                .query_row("PRAGMA journal_mode;", [], |r| r.get(0))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok((lm, sync_val, jm))
        })
        .await
        .unwrap();

    assert_eq!(locking_mode.to_ascii_lowercase(), "exclusive");
    assert_eq!(synchronous, 2); // FULL
    assert_eq!(journal_mode.to_ascii_lowercase(), "wal");
    assert!(!shm_path.exists(), "exclusive WAL must not create -shm");

    assert_eq!(db.quick_check().await.unwrap(), vec!["ok".to_string()]);
    assert_eq!(db.integrity_check().await.unwrap(), vec!["ok".to_string()]);

    let (busy, _log, _ckpt) = db.checkpoint_truncate().await.unwrap();
    assert_eq!(busy, 0);

    db.backup_into(&backup_path).await.unwrap();
    assert!(backup_path.exists());

    // Dropping the Database must release the EXCLUSIVE file lock so reopening succeeds.
    drop(db);
    let reopened = Database::open(&db_path).unwrap();
    assert_eq!(
        reopened.quick_check().await.unwrap(),
        vec!["ok".to_string()]
    );
    drop(reopened);

    let restored = Database::open(&backup_path).unwrap();
    assert_eq!(
        restored.integrity_check().await.unwrap(),
        vec!["ok".to_string()]
    );
}

#[tokio::test]
async fn media_file_path_conflict_preserves_fk_and_superseded_filtering() {
    let db = Database::open_in_memory().unwrap();
    let now = Utc::now();
    let path = PathBuf::from("/media/tv/Severance/Season 01/S01E01.mkv");
    db.upsert_catalog_item(&CatalogItem {
        id: "tv-1".into(),
        kind: MediaKind::Tv,
        title: "Severance".into(),
        year: Some(2022),
        external_id: None,
        monitored: true,
        quality_profile: "default".into(),
        root_path: PathBuf::from("/media/tv/Severance"),
        status: "available".into(),
        metadata_json: serde_json::json!({}),
        created_at: now,
        updated_at: now,
    })
    .await
    .unwrap();

    let id1 = db
        .insert_media_file(&MediaFileEntry {
            id: "mf-orig".into(),
            catalog_item_id: "tv-1".into(),
            path: path.clone(),
            size_bytes: 1000,
            dev: 1,
            ino: 10,
            quality_label: "WEBDL-720p".into(),
            score: 10,
            source_info_hash: None,
            imported_at: now,
        })
        .await
        .unwrap();
    assert_eq!(id1, "mf-orig");

    // Re-insert same path with a new UUID: must return canonical persisted id and not break FK!
    let id2 = db
        .insert_media_file(&MediaFileEntry {
            id: "mf-new-uuid".into(),
            catalog_item_id: "tv-1".into(),
            path: path.clone(),
            size_bytes: 2000,
            dev: 1,
            ino: 11,
            quality_label: "WEBDL-1080p".into(),
            score: 50,
            source_info_hash: None,
            imported_at: now,
        })
        .await
        .unwrap();
    assert_eq!(id2, "mf-orig");
    db.upsert_media_file_details(&MediaFileDetailsRow {
        media_file_id: id2.clone(),
        node_ids: vec!["tv-1:s01e01".into()],
        quality_json: serde_json::json!({ "quality": "webdl_1080p" }),
        custom_formats_json: serde_json::json!([]),
        release_group: Some("NTb".into()),
        scene_name: None,
        edition: None,
        languages_json: serde_json::json!([]),
        original_file_path: None,
        updated_at: now,
    })
    .await
    .unwrap();

    db.mark_media_file_superseded(&id2).await.unwrap();
    assert!(db
        .list_media_files(Some("tv-1".into()))
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        db.list_media_files_including_superseded(Some("tv-1".into()))
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn upsert_tag_handles_renames_and_label_conflicts() {
    let db = Database::open_in_memory().unwrap();
    db.upsert_tag("sonarr:1", "4k-hdr").await.unwrap();
    // Rename existing upstream tag id -> new label must succeed without UNIQUE failure.
    db.upsert_tag("sonarr:1", "uhd-dv").await.unwrap();
    let tags = db.list_tags().await.unwrap();
    assert_eq!(tags.len(), 1);
    assert_eq!(tags[0].id, "sonarr:1");
    assert_eq!(tags[0].label, "uhd-dv");
}

#[tokio::test]
async fn wanted_cutoff_movies_and_grab_history_kind_isolation_work() {
    let db = Database::open_in_memory().unwrap();
    let now = Utc::now();
    for (id, kind, title, status) in [
        ("mv-1", MediaKind::Movie, "Arrival", "available"),
        ("tv-1", MediaKind::Tv, "Severance", "available"),
    ] {
        db.upsert_catalog_item(&CatalogItem {
            id: id.into(),
            kind,
            title: title.into(),
            year: Some(2016),
            external_id: None,
            monitored: true,
            quality_profile: "HD".into(),
            root_path: PathBuf::from(format!("/media/{id}")),
            status: status.into(),
            metadata_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
    }
    let mf_id = db
        .insert_media_file(&MediaFileEntry {
            id: "mf-mv-1".into(),
            catalog_item_id: "mv-1".into(),
            path: PathBuf::from("/media/mv-1/Arrival.mkv"),
            size_bytes: 5_000_000,
            dev: 1,
            ino: 2,
            quality_label: "WEBDL-720p".into(),
            score: 0,
            source_info_hash: None,
            imported_at: now,
        })
        .await
        .unwrap();
    db.upsert_media_file_details(&MediaFileDetailsRow {
        media_file_id: mf_id,
        node_ids: Vec::new(),
        quality_json: serde_json::json!({ "quality": "webdl_720p" }),
        custom_formats_json: serde_json::json!([]),
        release_group: None,
        scene_name: None,
        edition: None,
        languages_json: serde_json::json!([]),
        original_file_path: None,
        updated_at: now,
    })
    .await
    .unwrap();

    let cutoff_movies = db.list_wanted_cutoff_movies().await.unwrap();
    assert_eq!(cutoff_movies.len(), 1);
    assert_eq!(cutoff_movies[0].item.id, "mv-1");

    db.insert_grab_history(&GrabHistoryRecord {
        id: "gh-tv".into(),
        indexer_id: "btn".into(),
        catalog_item_id: "tv-1".into(),
        node_id: None,
        info_hash: None,
        release_title: "Severance.S01E01".into(),
        score: 100,
        outcome: "snatched".into(),
        reason: None,
        created_at: now,
    })
    .await
    .unwrap();
    db.insert_grab_history(&GrabHistoryRecord {
        id: "gh-mv".into(),
        indexer_id: "ptp".into(),
        catalog_item_id: "mv-1".into(),
        node_id: None,
        info_hash: None,
        release_title: "Arrival.2016".into(),
        score: 200,
        outcome: "snatched".into(),
        reason: None,
        created_at: now,
    })
    .await
    .unwrap();

    let tv_hist = db
        .list_grab_history_for_kind(MediaKind::Tv, 10, 0)
        .await
        .unwrap();
    assert_eq!(tv_hist.len(), 1);
    assert_eq!(tv_hist[0].catalog_item_id, "tv-1");

    let mv_hist = db
        .list_grab_history_for_kind(MediaKind::Movie, 10, 0)
        .await
        .unwrap();
    assert_eq!(mv_hist.len(), 1);
    assert_eq!(mv_hist[0].catalog_item_id, "mv-1");
}

#[tokio::test]
async fn compat_id_map_and_arr_commands_roundtrip() {
    let db = Database::open_in_memory().unwrap();

    // Preferred ID honored on first assign and idempotent on repeat
    let c1 = db
        .get_or_assign_compat_id("radarr", "item", "radarr:329865", Some(329865))
        .await
        .unwrap();
    assert_eq!(c1, 329865);
    let c1_again = db
        .get_or_assign_compat_id("radarr", "item", "radarr:329865", Some(999))
        .await
        .unwrap();
    assert_eq!(c1_again, 329865);

    // Collision on preferred ID falls back to MAX + 1 instead of failing
    let c2 = db
        .get_or_assign_compat_id("radarr", "item", "fs:movie:abc", Some(329865))
        .await
        .unwrap();
    assert_eq!(c2, 329866);
    assert_eq!(
        db.resolve_compat_id("radarr", "item", 329865)
            .await
            .unwrap()
            .as_deref(),
        Some("radarr:329865")
    );
    assert_eq!(
        db.delete_compat_id_for_internal("radarr", "item", "radarr:329865")
            .await
            .unwrap(),
        1
    );
    assert!(db
        .resolve_compat_id("radarr", "item", 329865)
        .await
        .unwrap()
        .is_none());

    // arr_commands lifecycle and 200-row retention
    let cmd1 = db
        .insert_arr_command(
            "radarr",
            "MoviesSearch",
            &serde_json::json!({"movieIds": [1]}),
        )
        .await
        .unwrap();
    assert_eq!(cmd1.status, "started");
    let finished = db
        .finish_arr_command(
            cmd1.id,
            "completed",
            "successful",
            Some("Completed"),
            &serde_json::json!({"searched": 1}),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(finished.status, "completed");
    assert_eq!(finished.result.as_deref(), Some("successful"));

    for i in 0..210u32 {
        db.insert_arr_command("radarr", "RssSync", &serde_json::json!({"seq": i}))
            .await
            .unwrap();
    }
    let listed = db.list_arr_commands("radarr", 500).await.unwrap();
    assert_eq!(listed.len(), 200);
    assert!(listed[0].id > listed[1].id);
    // cmd1 was evicted by 200-row cap
    assert!(db
        .get_arr_command("radarr", cmd1.id)
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn migration_0015_companion_tables_and_request_queries_roundtrip() {
    let dir = tempdir().unwrap();
    let db = Database::open(&dir.path().join("companion_0015.db")).unwrap();
    let now = Utc::now();

    let req = MediaRequestRecord {
        id: "req-1".into(),
        kind: MediaKind::Movie,
        title: "Arrival".into(),
        external_id: Some("tmdb:329865".into()),
        requested_by: "alice".into(),
        status: "pending".into(),
        catalog_item_id: None,
        created_at: now,
        updated_at: now,
        user_id: None,
        tmdb_id: None,
        tvdb_id: None,
        season_numbers: None,
        seasons_available: Vec::new(),
        quality_profile: None,
        root_path: None,
        is_4k: false,
        note: None,
        approved_by: None,
        declined_reason: None,
        media_status: "pending".to_string(),
        plex_rating_key: None,
        poster_url: None,
        year: None,
    };
    db.upsert_media_request(&req).await.unwrap();
    assert_eq!(
        db.get_media_request("req-1").await.unwrap().unwrap().title,
        "Arrival"
    );
    assert_eq!(
        db.count_user_requests_since("alice", now - chrono::Duration::hours(1))
            .await
            .unwrap(),
        1
    );
    assert!(db
        .find_active_duplicate_request(MediaKind::Movie, "arrival", Some("tmdb:329865"))
        .await
        .unwrap()
        .is_some());
    assert!(db.delete_media_request("req-1").await.unwrap());
    assert!(db.get_media_request("req-1").await.unwrap().is_none());

    let sync_state = PolicySyncStateRow {
        bundle_id: "trash-uhd-remux".into(),
        etag: Some("\"etag-v1\"".into()),
        upstream_sha: Some("sha123".into()),
        last_checked_at: now,
        last_applied_at: Some(now),
        last_diff_json: serde_json::json!({"added": ["DV"]}),
    };
    db.upsert_policy_sync_state(&sync_state).await.unwrap();
    assert_eq!(
        db.get_policy_sync_state("trash-uhd-remux")
            .await
            .unwrap()
            .unwrap()
            .etag
            .as_deref(),
        Some("\"etag-v1\"")
    );
    assert_eq!(db.list_policy_sync_states().await.unwrap().len(), 1);

    let rule = RetentionRuleRow {
        id: "rule-1".into(),
        name: "Stale Movies".into(),
        media_kind: MediaKind::Movie,
        min_unwatched_days: 180,
        grace_days: 14,
        respect_hnr_lock: true,
        respect_hardlinks: true,
        dry_run: true,
        enabled: true,
        updated_at: now,
    };
    db.upsert_retention_rule(&rule).await.unwrap();
    assert_eq!(db.list_retention_rules().await.unwrap().len(), 1);

    let item = CatalogItem {
        id: "movie-1".into(),
        kind: MediaKind::Movie,
        title: "Arrival".into(),
        year: Some(2016),
        external_id: Some("tmdb:329865".into()),
        monitored: true,
        quality_profile: "default".into(),
        root_path: std::path::PathBuf::from("/movies"),
        status: "available".into(),
        metadata_json: serde_json::json!({}),
        created_at: now,
        updated_at: now,
    };
    db.upsert_catalog_item(&item).await.unwrap();

    let qrow = RetentionQueueRow {
        id: "rq-1".into(),
        rule_id: "rule-1".into(),
        catalog_item_id: "movie-1".into(),
        title: "Arrival".into(),
        status: "queued".into(),
        queued_at: now,
        eligible_at: now + chrono::Duration::days(14),
        verdict_json: serde_json::json!({"safe": true}),
        updated_at: now,
    };
    db.upsert_retention_queue_entry(&qrow).await.unwrap();
    assert_eq!(
        db.list_retention_queue(Some("queued")).await.unwrap().len(),
        1
    );
    assert!(db.delete_retention_queue_entry("rq-1").await.unwrap());
    assert!(db.delete_retention_rule("rule-1").await.unwrap());

    let rf = RacerFilterRow {
        id: "rf-1".into(),
        name: "FLAC ZeroDay".into(),
        enabled: true,
        priority: 10,
        filter_json: serde_json::json!({"categories": ["FLAC"]}),
        updated_at: now,
    };
    db.upsert_racer_filter(&rf).await.unwrap();
    assert_eq!(db.list_racer_filters().await.unwrap().len(), 1);
    assert!(db.delete_racer_filter("rf-1").await.unwrap());
}

#[tokio::test]
async fn native_indexers_migration_and_crud_roundtrip() {
    let db = Database::open_in_memory().unwrap();
    let now = Utc::now();
    let mut extra_params = std::collections::BTreeMap::new();
    extra_params.insert("freeleech_only".to_string(), "false".to_string());
    let row = NativeIndexerRow {
        id: "ptp-native".into(),
        name: "PassThePopcorn".into(),
        preset_id: Some("ptp".into()),
        kind: "ptp".into(),
        url: "https://passthepopcorn.me".into(),
        enabled: true,
        priority: 10,
        categories: vec![2000],
        requests_per_minute: 6,
        burst: 2,
        max_queries_per_hour: Some(150),
        interactive_reserve: Some(30),
        hunt_enabled: true,
        privacy: "private".into(),
        api_key_slot: Some("ptp.api_key".into()),
        api_user_slot: Some("ptp.api_user".into()),
        passkey_slot: None,
        cookie_slot: None,
        extra_params,
        created_at: now,
        updated_at: now,
        seed_ratio: Some(2.5),
        seed_time_mins: Some(1440),
        flaresolverr_enabled: true,
    };
    db.upsert_native_indexer(&row).await.unwrap();
    let fetched = db.get_native_indexer("ptp-native").await.unwrap().unwrap();
    assert_eq!(fetched.name, "PassThePopcorn");
    assert_eq!(fetched.kind, "ptp");
    assert_eq!(fetched.api_key_slot.as_deref(), Some("ptp.api_key"));
    assert_eq!(fetched.seed_ratio, Some(2.5));
    assert_eq!(fetched.seed_time_mins, Some(1440));
    assert!(fetched.flaresolverr_enabled);
    assert_eq!(
        fetched
            .extra_params
            .get("freeleech_only")
            .map(String::as_str),
        Some("false")
    );

    let list = db.list_native_indexers().await.unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].seed_ratio, Some(2.5));
    assert_eq!(list[0].seed_time_mins, Some(1440));
    assert!(list[0].flaresolverr_enabled);
    assert!(db.delete_native_indexer("ptp-native").await.unwrap());
    assert!(!db.delete_native_indexer("ptp-native").await.unwrap());
    assert!(db.list_native_indexers().await.unwrap().is_empty());
}

#[tokio::test]
async fn migration_0017_burnin_indexes_present_and_idempotent() {
    let db = Database::open_in_memory().unwrap();
    let (has_17, idx_names): (bool, Vec<String>) = db
        .with_conn(|conn| {
            let v17: Option<i64> = conn
                .query_row(
                    "SELECT version FROM schema_migrations WHERE version = 17",
                    [],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut stmt = conn
                .prepare(
                    "SELECT name FROM sqlite_master WHERE type = 'index' AND name IN (
                        'idx_grab_history_created',
                        'idx_watch_events_watched_at',
                        'idx_guardian_audit_created'
                    )",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map([], |r| r.get::<_, String>(0))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut names = Vec::new();
            for row in rows {
                names.push(row.map_err(|e| MonarrError::Database(e.to_string()))?);
            }
            Ok((v17 == Some(17), names))
        })
        .await
        .unwrap();
    assert!(has_17);
    assert!(idx_names.contains(&"idx_grab_history_created".to_string()));
    assert!(idx_names.contains(&"idx_watch_events_watched_at".to_string()));
    assert!(idx_names.contains(&"idx_guardian_audit_created".to_string()));

    // Re-running migrations on an already-migrated DB must be idempotent.
    db.run_migrations().await.unwrap();
}

#[tokio::test]
async fn horizon_monthly_premieres_not_truncated_by_regular_episodes() {
    use crate::horizon::{HorizonEventRow, HorizonPremieresQuery, HorizonTitleRow};
    let db = Database::open_in_memory().unwrap();
    let month_start = chrono::DateTime::parse_from_rfc3339("2026-12-01T01:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let now = month_start;

    let filler_show = HorizonTitleRow {
        id: "tv:filler:1".into(),
        kind: "tv".into(),
        title: "Daily Filler".into(),
        normalized_title: "daily filler".into(),
        year: Some(2020),
        imdb_id: None,
        tmdb_id: None,
        tvdb_id: None,
        tvmaze_id: None,
        network: Some("Network".into()),
        genre: Some("Drama".into()),
        overview: None,
        poster_url: None,
        backdrop_url: None,
        popularity_users: 100,
        heat_score: 10,
        heat_signals: serde_json::json!({}),
        show_type: None,
        language: None,
        rating: None,
        series_status: None,
        is_streaming: false,
        air_schedule: None,
        is_new_series: false,
        first_seen_at: now,
        source_added_at: None,
        status: "upcoming".into(),
        curation_state: "active".into(),
        catalog_item_id: None,
        updated_at: now,
    };
    db.horizon_upsert_title(&filler_show).await.unwrap();

    // Insert 650 non-premiere TV episodes earlier in the month than the premiere.
    db.with_conn(move |conn| {
        let tx = conn.transaction().map_err(|e| MonarrError::Database(e.to_string()))?;
        for i in 0..650i64 {
            let air_dt = month_start + chrono::Duration::minutes(i);
            tx.execute(
                "INSERT INTO horizon_events (
                    id, title_id, kind, milestone, premiere_kind, season, episode,
                    episode_title, release_time_utc, has_exact_time, primary_source,
                    source_count, confidence, updated_at
                ) VALUES (?1, 'tv:filler:1', 'tv', 'episode_air', NULL, 2, ?2, 'Ep', ?3, 1, 'tvmaze', 1, 0.9, ?3)",
                params![format!("ev:filler:{i}"), i + 2, air_dt.to_rfc3339()],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        }
        tx.commit().map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    })
    .await
    .unwrap();

    let premiere_show = HorizonTitleRow {
        id: "tv:premiere:999".into(),
        kind: "tv".into(),
        title: "Late Month Premiere".into(),
        normalized_title: "late month premiere".into(),
        year: Some(2026),
        imdb_id: None,
        tmdb_id: None,
        tvdb_id: None,
        tvmaze_id: Some(999),
        network: Some("HBO".into()),
        genre: Some("Sci-Fi".into()),
        overview: None,
        poster_url: None,
        backdrop_url: None,
        popularity_users: 500,
        heat_score: 80,
        heat_signals: serde_json::json!({}),
        show_type: None,
        language: None,
        rating: None,
        series_status: None,
        is_streaming: false,
        air_schedule: None,
        is_new_series: true,
        first_seen_at: now,
        source_added_at: None,
        status: "upcoming".into(),
        curation_state: "active".into(),
        catalog_item_id: None,
        updated_at: now,
    };
    db.horizon_upsert_title(&premiere_show).await.unwrap();
    db.horizon_upsert_event(&HorizonEventRow {
        id: "tv:premiere:999:s01e01".into(),
        title_id: premiere_show.id.clone(),
        kind: "tv".into(),
        milestone: "episode_air".into(),
        premiere_kind: Some("new_series".into()),
        season: Some(1),
        episode: Some(1),
        episode_title: Some("Pilot".into()),
        release_time_utc: month_start + chrono::Duration::days(20),
        has_exact_time: true,
        overview: None,
        episode_flags: Vec::new(),
        primary_source: "tvmaze".into(),
        source_count: 1,
        confidence: 0.95,
        pinned_observation_id: None,
        updated_at: now,
    })
    .await
    .unwrap();

    let premieres = db
        .horizon_list_monthly_premieres(HorizonPremieresQuery {
            year: 2026,
            month: 12,
            kind: None,
            milestone: None,
            network: None,
            genre: None,
            hide_in_library: false,
            sort: None,
            q: None,
        })
        .await
        .unwrap();
    assert_eq!(premieres.new_tv.len(), 1);
    assert_eq!(premieres.new_tv[0].title, "Late Month Premiere");
}

#[tokio::test]
async fn batched_db_ops_and_tag_rename_delete_work() {
    let db = Database::open_in_memory().unwrap();
    let now = Utc::now();

    let items = vec![
        CatalogItem {
            id: "radarr:101".into(),
            kind: MediaKind::Movie,
            title: "Movie One".into(),
            year: Some(2024),
            external_id: Some("tmdb:101".into()),
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: PathBuf::from("/movies/one"),
            status: "available".into(),
            metadata_json: serde_json::json!({ "tmdb_id": 101 }),
            created_at: now,
            updated_at: now,
        },
        CatalogItem {
            id: "radarr:102".into(),
            kind: MediaKind::Movie,
            title: "Movie Two".into(),
            year: Some(2025),
            external_id: Some("tmdb:102".into()),
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: PathBuf::from("/movies/two"),
            status: "available".into(),
            metadata_json: serde_json::json!({ "tmdb_id": 102 }),
            created_at: now,
            updated_at: now,
        },
    ];
    db.upsert_catalog_items_batch(&items).await.unwrap();

    // Batch compat ID assignment assigns preferred IDs without collisions
    let assigned = db
        .get_or_assign_compat_ids_batch(
            "radarr",
            "item",
            &[
                ("radarr:101".into(), Some(101)),
                ("radarr:102".into(), Some(101)), // collides with 101 -> gets 102
            ],
        )
        .await
        .unwrap();
    assert_eq!(assigned.get("radarr:101"), Some(&101));
    assert_eq!(assigned.get("radarr:102"), Some(&102));

    // Repeat call is idempotent and returns same IDs
    let repeat = db
        .get_or_assign_compat_ids_batch(
            "radarr",
            "item",
            &[
                ("radarr:101".into(), Some(999)),
                ("radarr:102".into(), Some(999)),
            ],
        )
        .await
        .unwrap();
    assert_eq!(repeat, assigned);

    // Batch media files + details
    let mf_rows = vec![
        MediaFileEntry {
            id: "mf:1".into(),
            catalog_item_id: "radarr:101".into(),
            path: PathBuf::from("/movies/one/movie1.mkv"),
            size_bytes: 1_000_000,
            dev: 1,
            ino: 11,
            quality_label: "WEBDL-1080p".into(),
            score: 10,
            source_info_hash: None,
            imported_at: now,
        },
        MediaFileEntry {
            id: "mf:2".into(),
            catalog_item_id: "radarr:102".into(),
            path: PathBuf::from("/movies/two/movie2.mkv"),
            size_bytes: 2_000_000,
            dev: 1,
            ino: 12,
            quality_label: "Bluray-2160p".into(),
            score: 20,
            source_info_hash: None,
            imported_at: now,
        },
    ];
    let mf_map = db.insert_media_files_batch(&mf_rows).await.unwrap();
    assert_eq!(mf_map.get("mf:1").map(String::as_str), Some("mf:1"));
    assert_eq!(mf_map.get("mf:2").map(String::as_str), Some("mf:2"));

    db.upsert_media_file_details_batch(&[
        MediaFileDetailsRow {
            media_file_id: "mf:1".into(),
            node_ids: vec![],
            quality_json: serde_json::json!({}),
            custom_formats_json: serde_json::json!([]),
            release_group: Some("GRP1".into()),
            scene_name: None,
            edition: None,
            languages_json: serde_json::json!([]),
            original_file_path: None,
            updated_at: now,
        },
        MediaFileDetailsRow {
            media_file_id: "mf:2".into(),
            node_ids: vec![],
            quality_json: serde_json::json!({}),
            custom_formats_json: serde_json::json!([]),
            release_group: Some("GRP2".into()),
            scene_name: None,
            edition: None,
            languages_json: serde_json::json!([]),
            original_file_path: None,
            updated_at: now,
        },
    ])
    .await
    .unwrap();
    let all_details = db.list_all_media_file_details().await.unwrap();
    assert_eq!(all_details.len(), 2);
    assert_eq!(
        all_details["radarr:101"][0].release_group.as_deref(),
        Some("GRP1")
    );
    assert_eq!(
        all_details["radarr:102"][0].release_group.as_deref(),
        Some("GRP2")
    );

    // Batch tags + rename_tag + delete_tag
    db.upsert_tags_batch(&[
        ("radarr:11".into(), "4k".into()),
        ("radarr:12".into(), "remux".into()),
    ])
    .await
    .unwrap();
    db.set_items_tags_batch(&[
        ("radarr:101".into(), vec!["4k".into()]),
        ("radarr:102".into(), vec!["remux".into()]),
    ])
    .await
    .unwrap();
    let tags_map = db.list_all_item_tags().await.unwrap();
    assert_eq!(tags_map.get("radarr:101"), Some(&vec!["4k".to_string()]));
    assert_eq!(tags_map.get("radarr:102"), Some(&vec!["remux".to_string()]));

    // Rename missing returns None
    assert!(db.rename_tag("radarr:999", "nope").await.unwrap().is_none());
    // Rename existing tag to new label preserves ID
    let renamed = db.rename_tag("radarr:11", "uhd").await.unwrap().unwrap();
    assert_eq!(renamed.id, "radarr:11");
    assert_eq!(renamed.label, "uhd");
    // Rename to conflicting label merges catalog_tags without duplicating IDs
    let merged = db.rename_tag("radarr:12", "uhd").await.unwrap().unwrap();
    assert_eq!(merged.id, "radarr:12");
    let tags_after_merge = db.list_tags().await.unwrap();
    assert_eq!(tags_after_merge.len(), 1);
    assert_eq!(tags_after_merge[0].id, "radarr:12");
    let merged_item_tags = db.list_all_item_tags().await.unwrap();
    assert_eq!(
        merged_item_tags.get("radarr:101"),
        Some(&vec!["uhd".to_string()])
    );
    assert_eq!(
        merged_item_tags.get("radarr:102"),
        Some(&vec!["uhd".to_string()])
    );

    // Delete tag removes tag & cascades catalog_tags; deleting missing returns 0
    assert_eq!(db.delete_tag("radarr:12").await.unwrap(), 1);
    assert_eq!(db.delete_tag("radarr:12").await.unwrap(), 0);
    assert!(db.list_tags().await.unwrap().is_empty());
    assert!(db.list_all_item_tags().await.unwrap().is_empty());
}

#[tokio::test]
async fn migration_0030_transition_sessions_and_snapshots_roundtrip() {
    let db = Database::open_in_memory().unwrap();
    let has_30: Option<i64> = db
        .with_conn(|conn| {
            conn.query_row(
                "SELECT version FROM schema_migrations WHERE version = 30",
                [],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();
    assert_eq!(has_30, Some(30));

    // Re-running migrations must remain idempotent.
    db.run_migrations().await.unwrap();

    let now = Utc::now();
    let sess = TransitionSessionRow {
        id: "sess-1".into(),
        phase: "discovered".into(),
        discovery_json: serde_json::json!({ "apps": ["sonarr", "radarr"] }),
        topology_json: serde_json::json!({ "hardlink_ok": true }),
        plan_json: serde_json::json!({ "modules": ["media-tv", "media-movies"] }),
        parity_json: serde_json::json!({}),
        cutover_domains: vec!["tv".into()],
        last_error: None,
        created_at: now,
        updated_at: now,
    };
    db.upsert_transition_session(&sess).await.unwrap();

    let fetched = db.get_latest_transition_session().await.unwrap().unwrap();
    assert_eq!(fetched.id, "sess-1");
    assert_eq!(fetched.phase, "discovered");
    assert_eq!(fetched.cutover_domains, vec!["tv".to_string()]);

    let snap = TransitionSnapshotRow {
        id: "snap-1".into(),
        session_id: "sess-1".into(),
        label: "pre-shadow".into(),
        config_overlay_json: serde_json::json!({ "media": { "tv_automation_dry_run": true } }),
        modules_json: serde_json::json!({ "media_tv": true }),
        db_backup_path: Some("/tmp/pre-shadow.db".into()),
        created_at: now,
    };
    db.insert_transition_snapshot(&snap).await.unwrap();

    let snaps = db.list_transition_snapshots("sess-1").await.unwrap();
    assert_eq!(snaps.len(), 1);
    assert_eq!(snaps[0].label, "pre-shadow");
    let by_id = db.get_transition_snapshot("snap-1").await.unwrap().unwrap();
    assert_eq!(by_id.db_backup_path.as_deref(), Some("/tmp/pre-shadow.db"));
}

#[tokio::test]
async fn guardian_audit_log_lists_most_recent_with_limit() {
    let db = Database::open_in_memory().unwrap();
    db.record_guardian_audit_batch(
        vec![
            (
                "hash1".into(),
                "Unregistered".into(),
                "would_prune".into(),
                true,
                "tracker reported unregistered".into(),
            ),
            (
                "hash2".into(),
                "EligibleForPrune".into(),
                "would_prune".into(),
                true,
                "seeding requirements satisfied".into(),
            ),
        ],
        14,
    )
    .await
    .unwrap();
    db.record_guardian_audit(
        "hash3",
        "Unregistered",
        "pruned",
        false,
        "approved by operator",
    )
    .await
    .unwrap();

    let top2 = db.list_guardian_audit_log(2).await.unwrap();
    assert_eq!(top2.len(), 2);
    assert_eq!(top2[0].info_hash, "hash3");
    assert_eq!(top2[0].action, "pruned");
    assert!(!top2[0].dry_run);
    assert_eq!(top2[1].info_hash, "hash2");
    assert!(top2[1].dry_run);

    let all = db.list_guardian_audit_log(10).await.unwrap();
    assert_eq!(all.len(), 3);
    assert_eq!(all[2].info_hash, "hash1");
}

#[tokio::test]
async fn transfer_file_bindings_preserve_manual_override_and_resolve_inode_siblings() {
    let db = Database::open_in_memory().unwrap();
    let now = Utc::now();

    let auto_b = TransferFileBinding {
        info_hash: "AA11".into(),
        file_index: 2,
        relative_path: "Show.S01E03.mkv".into(),
        size_bytes: 500_000,
        catalog_item_id: "item-1".into(),
        catalog_node_id: Some("ep-3".into()),
        media_file_id: None,
        dev: None,
        ino: None,
        match_source: BindingMatchSource::MetainfoSlot,
        confidence: 0.9,
        imported_at: None,
        updated_at: now,
    };
    db.upsert_transfer_file_binding(&auto_b).await.unwrap();

    let manual_b = TransferFileBinding {
        info_hash: "aa11".into(),
        file_index: 2,
        relative_path: "Show.S01E03.mkv".into(),
        size_bytes: 500_000,
        catalog_item_id: "item-1".into(),
        catalog_node_id: Some("ep-3-override".into()),
        media_file_id: Some("mf-3".into()),
        dev: Some(42),
        ino: Some(9001),
        match_source: BindingMatchSource::ManualOverride,
        confidence: 1.0,
        imported_at: Some(now),
        updated_at: now,
    };
    db.upsert_transfer_file_binding(&manual_b).await.unwrap();

    // Automated re-sync must NOT overwrite ManualOverride.
    db.upsert_transfer_file_binding(&TransferFileBinding {
        catalog_node_id: Some("ep-wrong".into()),
        ..auto_b
    })
    .await
    .unwrap();

    let by_hash = db
        .list_transfer_file_bindings_by_hash("AA11")
        .await
        .unwrap();
    assert_eq!(by_hash.len(), 1);
    assert_eq!(by_hash[0].catalog_node_id.as_deref(), Some("ep-3-override"));
    assert_eq!(by_hash[0].match_source, BindingMatchSource::ManualOverride);

    // Second cross-seed sharing the exact same (dev, ino)
    let sibling_b = TransferFileBinding {
        info_hash: "BB22".into(),
        file_index: 0,
        relative_path: "Show.S01E03.REPACK.mkv".into(),
        size_bytes: 500_000,
        catalog_item_id: "item-1".into(),
        catalog_node_id: Some("ep-3-override".into()),
        media_file_id: Some("mf-3".into()),
        dev: Some(42),
        ino: Some(9001),
        match_source: BindingMatchSource::InodeCrossSeed,
        confidence: 1.0,
        imported_at: Some(now),
        updated_at: now,
    };
    db.upsert_transfer_file_binding(&sibling_b).await.unwrap();

    let siblings = db.find_sibling_hashes_by_inode(42, 9001).await.unwrap();
    assert_eq!(siblings, vec!["aa11".to_string(), "bb22".to_string()]);
    let by_node = db
        .list_transfer_file_bindings_by_node("ep-3-override")
        .await
        .unwrap();
    assert_eq!(by_node.len(), 2);
}

#[tokio::test]
async fn wave7_indexes_compat_map_and_watch_progress_profile_work() {
    let db = Database::open_in_memory().unwrap();
    let idx_names: Vec<String> = db
        .with_conn(|conn| {
            let mut stmt = conn
                .prepare("SELECT name FROM sqlite_master WHERE type = 'index'")
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map([], |r| r.get::<_, String>(0))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
            }
            Ok(out)
        })
        .await
        .unwrap();
    assert!(idx_names.contains(&"idx_blocklist_lower_hash".to_string()));
    assert!(idx_names.contains(&"idx_blocklist_source_title".to_string()));
    assert!(idx_names.contains(&"idx_transfer_bindings_title_bl".to_string()));
    assert!(idx_names.contains(&"idx_watch_progress_profile".to_string()));

    let now = Utc::now();
    let item = CatalogItem {
        id: "radarr:555".into(),
        kind: MediaKind::Movie,
        title: "Dune".into(),
        year: Some(2021),
        external_id: Some("438631".into()),
        monitored: true,
        quality_profile: "default".into(),
        root_path: PathBuf::from("/movies/Dune"),
        status: "available".into(),
        metadata_json: serde_json::json!({}),
        created_at: now,
        updated_at: now,
    };
    db.upsert_catalog_item(&item).await.unwrap();
    db.insert_media_file(&MediaFileEntry {
        id: "mf-555".into(),
        catalog_item_id: "radarr:555".into(),
        path: PathBuf::from("/movies/Dune/Dune.mkv"),
        size_bytes: 1024,
        dev: 1,
        ino: 555,
        quality_label: "Bluray-1080p".into(),
        score: 100,
        source_info_hash: None,
        imported_at: now,
    })
    .await
    .unwrap();
    db.upsert_watch_progress(&WatchProgressRow {
        media_file_id: "mf-555".into(),
        profile_name: "alice".into(),
        position_secs: 120.0,
        duration_secs: 7200.0,
        completed: false,
        updated_at: now,
    })
    .await
    .unwrap();
    db.upsert_watch_progress(&WatchProgressRow {
        media_file_id: "mf-555".into(),
        profile_name: "bob".into(),
        position_secs: 45.0,
        duration_secs: 7200.0,
        completed: false,
        updated_at: now,
    })
    .await
    .unwrap();

    let alice_rows = db.list_watch_progress_for_profile("alice").await.unwrap();
    assert_eq!(alice_rows.len(), 1);
    assert_eq!(alice_rows[0].media_file_id, "mf-555");
    assert_eq!(alice_rows[0].position_secs, 120.0);

    let cid = db
        .get_or_assign_compat_id("radarr", "item", "radarr:555", Some(438631))
        .await
        .unwrap();
    let cmap = db.list_compat_id_map("radarr", "item").await.unwrap();
    assert_eq!(cmap.get("radarr:555"), Some(&cid));
}

#[tokio::test]
async fn migrations_0019_through_0029_fresh_db_and_idempotent() {
    let db = Database::open_in_memory().unwrap();
    let (versions, tables, fk_violations, default_sub_profiles, presets): (
        Vec<i64>,
        Vec<String>,
        usize,
        i64,
        i64,
    ) = db
        .with_conn(|conn| {
            let mut v_stmt = conn
                .prepare("SELECT version FROM schema_migrations ORDER BY version ASC")
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let v_rows = v_stmt
                .query_map([], |r| r.get::<_, i64>(0))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut versions = Vec::new();
            for v in v_rows {
                versions.push(v.map_err(|e| MonarrError::Database(e.to_string()))?);
            }

            let mut t_stmt = conn
                .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name ASC")
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let t_rows = t_stmt
                .query_map([], |r| r.get::<_, String>(0))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut tables = Vec::new();
            for t in t_rows {
                tables.push(t.map_err(|e| MonarrError::Database(e.to_string()))?);
            }

            let mut fk_stmt = conn
                .prepare("PRAGMA foreign_key_check")
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let fk_count = fk_stmt
                .query_map([], |_| Ok(()))
                .map_err(|e| MonarrError::Database(e.to_string()))?
                .count();

            let sub_p: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM subtitle_language_profiles WHERE id = 'default-en'",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let yt_p: i64 = conn
                .query_row("SELECT COUNT(*) FROM youtube_presets", [], |r| r.get(0))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok((versions, tables, fk_count, sub_p, yt_p))
        })
        .await
        .unwrap();

    for ver in 19..=29 {
        assert!(versions.contains(&ver), "missing migration version {ver}");
    }
    assert_eq!(fk_violations, 0);
    assert_eq!(default_sub_profiles, 1);
    assert_eq!(yt_p_count_ok(presets), 3);

    for tbl in [
        "policy_sync_configs",
        "import_lists",
        "import_list_items",
        "import_list_runs",
        "subtitle_language_profiles",
        "item_subtitle_profiles",
        "subtitle_tracks",
        "subtitle_blacklist",
        "subtitle_history",
        "subtitle_provider_state",
        "users",
        "user_sessions",
        "user_invites",
        "user_invite_redemptions",
        "media_issues",
        "media_issue_comments",
        "notification_deliveries",
        "racer_networks",
        "racer_actions",
        "racer_announces",
        "crossseed_search_state",
        "crossseed_rss_seen",
        "guardian_tracker_rules",
        "guardian_share_limit_rules",
        "guardian_automation_rules",
        "guardian_orphan_recycle",
        "cleanuperr_audit_log",
        "youtube_presets",
        "rss_feeds",
        "rss_feed_items",
        "kometa_rules",
        "kometa_collection_members",
        "kometa_overlay_state",
        "bt_categories",
        "bt_tags",
    ] {
        assert!(tables.contains(&tbl.to_string()), "missing table {tbl}");
    }

    // Re-running migrations must be 100% idempotent.
    db.run_migrations().await.unwrap();
}

fn yt_p_count_ok(c: i64) -> i64 {
    c
}

#[tokio::test]
async fn upgrades_existing_v18_nas_db_to_v29_preserving_rows() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("nas_v18.db");

    // Build a synthetic v18 database before migrations 0019..0029 existed.
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        for sql in [
            MIGRATION_0001,
            MIGRATION_0002,
            MIGRATION_0003,
            MIGRATION_0004,
            MIGRATION_0005,
            MIGRATION_0006,
            MIGRATION_0007,
            MIGRATION_0008,
            MIGRATION_0009,
            MIGRATION_0010,
            MIGRATION_0011,
            MIGRATION_0012,
            MIGRATION_0013,
            MIGRATION_0014,
            MIGRATION_0015,
            MIGRATION_0017,
            MIGRATION_0018,
        ] {
            conn.execute_batch(sql).unwrap();
        }
        for ver in [1i64, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 17, 18] {
            conn.execute(
                "INSERT INTO schema_migrations (version, applied_at) VALUES (?1, '2026-01-01T00:00:00Z')",
                params![ver],
            )
            .unwrap();
        }
        // Also simulate the 0015 ALTER TABLE columns that v18 NAS DBs already carry.
        ensure_table_columns(
            &conn,
            "v18_setup",
            "media_requests",
            &[
                (
                    "tmdb_id",
                    "ALTER TABLE media_requests ADD COLUMN tmdb_id INTEGER",
                ),
                (
                    "tvdb_id",
                    "ALTER TABLE media_requests ADD COLUMN tvdb_id INTEGER",
                ),
                (
                    "season_numbers_json",
                    "ALTER TABLE media_requests ADD COLUMN season_numbers_json TEXT",
                ),
                (
                    "quality_profile",
                    "ALTER TABLE media_requests ADD COLUMN quality_profile TEXT",
                ),
                (
                    "root_path",
                    "ALTER TABLE media_requests ADD COLUMN root_path TEXT",
                ),
                ("note", "ALTER TABLE media_requests ADD COLUMN note TEXT"),
            ],
        )
        .unwrap();
        ensure_table_columns(
            &conn,
            "v18_setup",
            "retention_rules",
            &[
                (
                    "grace_days",
                    "ALTER TABLE retention_rules ADD COLUMN grace_days INTEGER NOT NULL DEFAULT 7",
                ),
                (
                    "enabled",
                    "ALTER TABLE retention_rules ADD COLUMN enabled INTEGER NOT NULL DEFAULT 1",
                ),
            ],
        )
        .unwrap();

        // Seed pre-existing rows across tables that 0019..0029 alter or rebuild.
        conn.execute(
            "INSERT INTO catalog_items (id, kind, title, year, external_id, monitored, quality_profile, root_path, status, metadata_json, created_at, updated_at)
             VALUES ('item-1', 'tv', 'Legacy Show', 2024, '12345', 1, 'HD-1080p', '/tv/legacy', 'wanted', '{}', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO postprocess_jobs (id, module_id, catalog_item_id, media_file_id, job_kind, status, inode_lock_checked, dry_run, detail_json, created_at, updated_at)
             VALUES ('pp-1', 'integrity', 'item-1', 'dangling-mf', 'integrity_check', 'healthy', 1, 1, '{\"ok\":true}', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO media_requests (id, kind, title, requested_by, status, created_at, updated_at)
             VALUES ('req-1', 'movie', 'Dune', 'alice', 'pending', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO transfers (info_hash, name, backend, state, is_private, save_path, total_bytes, added_at, updated_at)
             VALUES ('abcd', 'Legacy.Torrent', 'qbittorrent', 'seeding', 1, '/dl', 1024, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO indexer_health (indexer_id, consecutive_failures, total_requests, total_errors, updated_at)
             VALUES ('btn', 0, 10, 0, '2026-01-01T00:00:00Z')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO youtube_channels (channel_id, title, channel_url, created_at, updated_at)
             VALUES ('ch-1', 'PBS', 'https://youtube.com/@pbs', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
            [],
        )
        .unwrap();
    }

    // Now open with Monarr's Database::open() -> upgrades v18 -> v29 cleanly.
    let db = Database::open(&db_path).unwrap();
    db.with_conn(|conn| {
        let (status, mf_id, next_run): (String, Option<String>, String) = conn
            .query_row(
                "SELECT status, media_file_id, next_run_at FROM postprocess_jobs WHERE id = 'pp-1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        assert_eq!(status, "healthy");
        assert_eq!(mf_id, None); // dangling FK nulled safely
        assert!(!next_run.is_empty());

        let req_status: String = conn
            .query_row(
                "SELECT media_status FROM media_requests WHERE id = 'req-1'",
                [],
                |r| r.get(0),
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        assert_eq!(req_status, "pending");

        let yt_kind: String = conn
            .query_row(
                "SELECT source_kind FROM youtube_channels WHERE channel_id = 'ch-1'",
                [],
                |r| r.get(0),
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        assert_eq!(yt_kind, "channel");

        let tx_tags: String = conn
            .query_row(
                "SELECT tags_json FROM transfers WHERE info_hash = 'abcd'",
                [],
                |r| r.get(0),
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        assert_eq!(tx_tags, "[]");

        let grabs: i64 = conn
            .query_row(
                "SELECT total_grabs FROM indexer_health WHERE indexer_id = 'btn'",
                [],
                |r| r.get(0),
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        assert_eq!(grabs, 0);

        let mut fk_stmt = conn
            .prepare("PRAGMA foreign_key_check")
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        assert_eq!(
            fk_stmt
                .query_map([], |_| Ok(()))
                .map_err(|e| MonarrError::Database(e.to_string()))?
                .count(),
            0
        );
        Ok(())
    })
    .await
    .unwrap();

    db.run_migrations().await.unwrap();
}

#[tokio::test]
async fn count_catalog_items_returns_series_and_movie_counts() {
    let db = Database::open_in_memory().unwrap();
    assert_eq!(db.count_catalog_items().await.unwrap(), (0, 0));
    assert_eq!(db.count_all_catalog_items().await.unwrap(), 0);

    let now = Utc::now();
    let entries = [
        ("tv-1", MediaKind::Tv, "Severance"),
        ("tv-2", MediaKind::Tv, "Andor"),
        ("mv-1", MediaKind::Movie, "Dune"),
        ("mu-1", MediaKind::Music, "Random Access Memories"),
    ];
    for (id, kind, title) in entries {
        db.upsert_catalog_item(&CatalogItem {
            id: id.to_string(),
            kind,
            title: title.to_string(),
            year: Some(2022),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: PathBuf::from("/media"),
            status: "wanted".into(),
            metadata_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
    }

    assert_eq!(db.count_catalog_items().await.unwrap(), (2, 1));
    assert_eq!(db.count_all_catalog_items().await.unwrap(), 4);
}

#[tokio::test]
async fn exclusive_locking_mode_synchronous_full_and_indexes_present() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("monarr.db");
    let shm_path = dir.path().join("monarr.db-shm");
    let db = Database::open(&db_path).unwrap();

    let (locking_mode, synchronous, journal_mode): (String, i64, String) = db
        .with_conn(|conn| {
            let lm: String = conn
                .query_row("PRAGMA locking_mode;", [], |r| r.get(0))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let sync: i64 = conn
                .query_row("PRAGMA synchronous;", [], |r| r.get(0))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let jm: String = conn
                .query_row("PRAGMA journal_mode;", [], |r| r.get(0))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok((lm, sync, jm))
        })
        .await
        .unwrap();
    assert_eq!(locking_mode.to_ascii_lowercase(), "exclusive");
    assert_eq!(synchronous, 2); // FULL = 2
    assert_eq!(journal_mode.to_ascii_lowercase(), "wal");

    let index_names: std::collections::HashSet<String> = db
        .with_conn(|conn| {
            let mut stmt = conn
                .prepare("SELECT name FROM sqlite_master WHERE type = 'index'")
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map([], |r| r.get::<_, String>(0))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut out = std::collections::HashSet::new();
            for row in rows {
                out.insert(row.map_err(|e| MonarrError::Database(e.to_string()))?);
            }
            Ok(out)
        })
        .await
        .unwrap();
    for expected in [
        "idx_catalog_items_kind_title",
        "idx_media_files_active_imported",
        "idx_media_files_active_item_path",
        "idx_media_files_active_covering",
        "idx_inode_nlink_shared",
        "idx_inode_dev_ino_size_nlink",
        "idx_media_files_item_active_path",
        "idx_media_files_active_imported_desc",
        "idx_media_files_all_imported_desc",
        "idx_catalog_items_kind_title_id",
        "idx_catalog_items_title_id",
        "idx_catalog_nodes_wanted_tv",
        "idx_catalog_nodes_wanted_missing_tv",
        "idx_catalog_nodes_wanted_cutoff_tv",
        "idx_plex_items_title_rk",
        "idx_plex_items_sec_title_rk",
        "idx_transfers_added_hash",
        "idx_catalog_artwork_kind_item_pinned",
        "idx_metadata_sync_retry_item",
        "idx_postprocess_jobs_prio_upd",
        "idx_postprocess_jobs_claim_due_v2",
        "idx_postprocess_jobs_prio_upd_id",
        "idx_postprocess_jobs_item_prio_upd_id",
        "idx_postprocess_jobs_mod_stat_dry_prio",
        "idx_postprocess_jobs_stat_dry_prio",
        "idx_media_files_dev_ino",
        "idx_transfer_bindings_upd_id",
        "idx_catalog_artwork_pinned",
        "idx_guardian_orphan_state_first_seen",
        "idx_guardian_orphan_updated",
    ] {
        assert!(index_names.contains(expected), "missing index {expected}");
    }

    let wal_auto: i64 = db
        .with_conn(|conn| {
            conn.query_row("PRAGMA wal_autocheckpoint;", [], |r| r.get(0))
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();
    assert_eq!(wal_auto, 256);

    // Perform concurrent DB reads/writes and ensure -shm never materializes.
    let now = Utc::now();
    let item = CatalogItem {
        id: "excl-item-1".into(),
        kind: MediaKind::Movie,
        title: "Exclusive Check".into(),
        year: Some(2025),
        external_id: Some("tmdb:100".into()),
        monitored: true,
        quality_profile: "default".into(),
        root_path: PathBuf::from("/media"),
        status: "wanted".into(),
        metadata_json: serde_json::json!({"overview": "ok", "tmdb_id": 100}),
        created_at: now,
        updated_at: now,
    };
    db.upsert_catalog_items_batch(&[item]).await.unwrap();
    let _ = db.list_catalog_items(None).await.unwrap();
    let _ = db.load_protected_inode_raw().await.unwrap();
    let _ = db.metadata_coverage_stats().await.unwrap();

    assert!(
        !shm_path.exists(),
        "monarr.db-shm must never be created under PRAGMA locking_mode = EXCLUSIVE"
    );
}

#[tokio::test]
async fn inode_stats_cache_returns_exact_results_and_invalidates_on_mutations() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("monarr.db");
    let shm_path = dir.path().join("monarr.db-shm");
    let db = Database::open(&db_path).unwrap();
    let now = Utc::now();

    let empty = db.inode_stats().await.unwrap();
    assert_eq!(empty, InodeStats::default());

    // Raw SQL insert via with_conn must trigger temp trigger invalidation.
    let now_s = now.to_rfc3339();
    db.with_conn({
        let now_s = now_s.clone();
        move |conn| {
            conn.execute(
                "INSERT INTO inode_index (path, dev, ino, nlink, size_bytes, modified_at)
                 VALUES ('/data/a.mkv', 1, 100, 2, 1000, ?1),
                        ('/data/b.mkv', 1, 100, 2, 1000, ?1)",
                params![now_s],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        }
    })
    .await
    .unwrap();

    let s1 = db.inode_stats().await.unwrap();
    assert_eq!(s1.total_files, 2);
    assert_eq!(s1.unique_inodes, 1);
    assert_eq!(s1.shared_hardlink_files, 2);
    assert_eq!(s1.total_bytes, 2000);
    assert_eq!(s1.unique_bytes, 1000);
    assert_eq!(s1.saved_bytes, 1000);

    // Cache hit should keep exact stats and avoid scanning.
    let s1_cached = db.inode_stats().await.unwrap();
    assert_eq!(s1_cached, s1);

    // Rolled-back transaction must preserve valid cache.
    db.with_conn({
        let now_s = now_s.clone();
        move |conn| {
            let tx = conn.transaction().unwrap();
            tx.execute(
                "INSERT INTO inode_index (path, dev, ino, nlink, size_bytes, modified_at)
                 VALUES ('/data/rolled-back.mkv', 1, 999, 1, 5000, ?1)",
                params![now_s],
            )
            .unwrap();
            drop(tx);
            Ok(())
        }
    })
    .await
    .unwrap();
    assert_eq!(db.inode_stats().await.unwrap(), s1);

    // Upsert via API invalidates and updates exact counts.
    db.upsert_inode(&InodeRecord {
        path: PathBuf::from("/data/c.mkv"),
        dev: 1,
        ino: 200,
        nlink: 1,
        size_bytes: 500,
        partial_hash: None,
        source_transfer_hash: None,
        modified_at: now,
    })
    .await
    .unwrap();
    let s2 = db.inode_stats().await.unwrap();
    assert_eq!(s2.total_files, 3);
    assert_eq!(s2.unique_inodes, 2);
    assert_eq!(s2.total_bytes, 2500);
    assert_eq!(s2.unique_bytes, 1500);

    // Remove via API invalidates and updates exact counts.
    db.remove_inode(Path::new("/data/b.mkv")).await.unwrap();
    let s3 = db.inode_stats().await.unwrap();
    assert_eq!(s3.total_files, 2);
    assert_eq!(s3.unique_inodes, 2);
    assert_eq!(s3.total_bytes, 1500);
    assert_eq!(s3.unique_bytes, 1500);
    assert_eq!(s3.saved_bytes, 0);
    assert!(!shm_path.exists());
}

#[tokio::test]
async fn postprocess_claim_query_plan_and_keyset_chunking_scale_without_temp_btree() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("monarr.db");
    let shm_path = dir.path().join("monarr.db-shm");
    let db = Database::open(&db_path).unwrap();
    let now = Utc::now();
    let now_s = now.to_rfc3339();
    let past_s = (now - chrono::Duration::minutes(5)).to_rfc3339();

    // Seed catalog item, media file, 300 transfer bindings, and 13,603 postprocess_jobs.
    db.with_conn({
        let now_s = now_s.clone();
        let past_s = past_s.clone();
        move |conn| {
            let tx = conn.transaction().unwrap();
            tx.execute(
                "INSERT INTO catalog_items (id, kind, title, year, external_id, monitored, quality_profile, root_path, status, metadata_json, created_at, updated_at)
                 VALUES ('item-1', 'tv', 'Test Show', 2025, 'tvdb:1', 1, 'default', '/data/tv/Test', 'available', '{}', ?1, ?1)",
                params![now_s],
            )
            .unwrap();
            {
                let mut mf = tx
                    .prepare(
                        "INSERT INTO media_files (id, catalog_item_id, path, size_bytes, dev, ino, quality_label, score, source_info_hash, imported_at, superseded)
                         VALUES (?1, 'item-1', ?2, 1000, 7, ?3, 'WEBDL-1080p', 100, ?4, ?5, 0)",
                    )
                    .unwrap();
                mf.execute(params![
                    "mf-1",
                    "/data/tv/Test/ep1.mkv",
                    777i64,
                    "hash-sib-1",
                    now_s
                ])
                .unwrap();
                for i in 2..=60usize {
                    mf.execute(params![
                        format!("mf-{i}"),
                        format!("/data/tv/Test/ep{i}.mkv"),
                        (1_000 + i) as i64,
                        format!("hash-other-{i}"),
                        now_s
                    ])
                    .unwrap();
                }
            }
            {
                let mut tb = tx
                    .prepare(
                        "INSERT INTO transfer_bindings (id, info_hash, catalog_item_id, node_ids_json, indexer_id, release_title, grab_score, grab_explanation_json, state, hnr_protected, blocklisted, blocklist_reason, created_at, updated_at, grab_cf_score)
                         VALUES (?1, ?2, 'item-1', '[]', 'idx-1', ?3, 50, '{}', 'seeding', 0, 0, NULL, ?4, ?4, 0)",
                    )
                    .unwrap();
                for i in 0..300usize {
                    tb.execute(params![
                        format!("tb-{i:04}"),
                        format!("ih{i:038}"),
                        format!("Rel {i}"),
                        now_s
                    ])
                    .unwrap();
                }
            }
            {
                let mut pj = tx
                    .prepare(
                        "INSERT INTO postprocess_jobs (id, module_id, catalog_item_id, media_file_id, job_kind, status, priority, attempts, max_attempts, next_run_at, inode_lock_checked, dry_run, detail_json, result_json, created_at, updated_at)
                         VALUES (?1, 'subtitles', 'item-1', 'mf-1', 'subtitle_fetch', 'retry_wait', ?2, 1, 5, ?3, 1, 0, '{}', '{}', ?4, ?5)",
                    )
                    .unwrap();
                for i in 0..13_603usize {
                    let prio = if i == 13_602 { 90 } else { 50 };
                    let next_at = if i >= 13_000 { &past_s } else { &now_s };
                    pj.execute(params![
                        format!("pp-{i:05}"),
                        prio,
                        next_at,
                        format!("2026-01-01T00:00:{:02}Z", i % 60),
                        now_s
                    ])
                    .unwrap();
                }
            }
            tx.commit().unwrap();
            Ok(())
        }
    })
    .await
    .unwrap();

    // Reopen DB so startup `PRAGMA optimize(0x10002)` populates `sqlite_stat1` identically to NAS boot.
    drop(db);
    let db = Database::open(&db_path).unwrap();

    // Verify EXPLAIN QUERY PLAN uses partial covering claim index without TEMP B-TREE,
    // find_sibling_hashes_by_inode uses idx_media_files_dev_ino, and keyset listings omit sorts.
    db.with_conn(|conn| {
        let mut stmt = conn
            .prepare(
                "EXPLAIN QUERY PLAN
                 SELECT id FROM postprocess_jobs
                 WHERE status IN ('queued', 'retry_wait')
                   AND dry_run = 0
                   AND next_run_at <= ?1
                   AND module_id IN ('subtitles', 'collections')
                 ORDER BY priority DESC, created_at ASC
                 LIMIT 1",
            )
            .unwrap();
        let details: Vec<String> = stmt
            .query_map(params!["2026-12-06T00:00:00Z"], |r| r.get::<_, String>(3))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        let joined = details.join(" | ");
        assert!(
            joined.contains("idx_postprocess_jobs_claim_due_v2")
                && !joined.contains("TEMP B-TREE"),
            "claim query plan unexpected: {joined}"
        );

        let mut sib = conn
            .prepare(
                "EXPLAIN QUERY PLAN
                 SELECT source_info_hash FROM media_files
                 WHERE dev = ?1 AND ino = ?2 AND source_info_hash IS NOT NULL AND TRIM(source_info_hash) != ''",
            )
            .unwrap();
        let sib_plan: Vec<String> = sib
            .query_map(params![7i64, 777i64], |r| r.get::<_, String>(3))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        let sib_joined = sib_plan.join(" | ");
        assert!(
            sib_joined.contains("idx_media_files_dev_ino"),
            "sibling lookup should use idx_media_files_dev_ino: {sib_joined}"
        );
        Ok(())
    })
    .await
    .unwrap();

    // Claim speed check on 13,603 jobs must finish rapidly (both with due jobs and 0 due jobs).
    let claim_started = std::time::Instant::now();
    let now_arg = now_s.clone();
    let claimed: String = db
        .with_conn(move |conn| {
            conn.query_row(
                "SELECT id FROM postprocess_jobs
                 WHERE status IN ('queued', 'retry_wait')
                   AND dry_run = 0
                   AND next_run_at <= ?1
                   AND module_id IN ('subtitles')
                 ORDER BY priority DESC, created_at ASC
                 LIMIT 1",
                params![now_arg],
                |r| r.get(0),
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();
    assert_eq!(claimed, "pp-13602");
    let claim_ms = claim_started.elapsed().as_millis();
    assert!(claim_ms < 100, "claim scan unexpectedly slow: {claim_ms}ms");

    let empty_started = std::time::Instant::now();
    let none_due: Option<String> = db
        .with_conn(|conn| {
            conn.query_row(
                "SELECT id FROM postprocess_jobs
                 WHERE status IN ('queued', 'retry_wait')
                   AND dry_run = 0
                   AND next_run_at <= '1999-01-01T00:00:00Z'
                   AND module_id IN ('subtitles')
                 ORDER BY priority DESC, created_at ASC
                 LIMIT 1",
                [],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();
    assert!(none_due.is_none());
    let empty_ms = empty_started.elapsed().as_millis();
    assert!(
        empty_ms < 100,
        "empty claim scan across 13.6k rows unexpectedly slow: {empty_ms}ms"
    );

    // Chunked bindings & postprocess jobs preserve complete, exact counts across chunk boundaries.
    let bindings = db.list_all_transfer_bindings().await.unwrap();
    assert_eq!(bindings.len(), 300);

    let jobs = db.list_postprocess_jobs_v2(None).await.unwrap();
    assert_eq!(jobs.len(), 13_603);
    assert_eq!(jobs[0].id, "pp-13602");
    let filtered_jobs = db
        .list_postprocess_jobs_v2(Some("item-1".to_string()))
        .await
        .unwrap();
    assert_eq!(filtered_jobs.len(), 13_603);

    let siblings = db.find_sibling_hashes_by_inode(7, 777).await.unwrap();
    assert_eq!(siblings, vec!["hash-sib-1".to_string()]);
    assert!(!shm_path.exists());
}

#[tokio::test]
async fn upsert_inodes_batch_sorted_and_skips_write_tx_when_unchanged() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("monarr.db");
    let db = Database::open(&db_path).unwrap();
    let now = Utc::now();

    // Feed intentionally reversed paths spanning multiple 100-row chunks.
    let mut records: Vec<InodeRecord> = (0..250usize)
        .rev()
        .map(|i| InodeRecord {
            path: PathBuf::from(format!("/data/media/file-{i:04}.mkv")),
            dev: 1,
            ino: 50_000 + i as u64,
            nlink: 1,
            size_bytes: 1_000_000 + i as u64,
            partial_hash: None,
            source_transfer_hash: None,
            modified_at: now,
        })
        .collect();
    assert_eq!(db.upsert_inodes_batch(&records).await.unwrap(), 250);
    let before_changes: i64 = db
        .with_conn(|conn| Ok(conn.total_changes() as i64))
        .await
        .unwrap();

    // Re-running with identical metadata must perform zero SQLite write changes.
    assert_eq!(db.upsert_inodes_batch(&records).await.unwrap(), 250);
    let after_noop_changes: i64 = db
        .with_conn(|conn| Ok(conn.total_changes() as i64))
        .await
        .unwrap();
    assert_eq!(after_noop_changes, before_changes);

    // Mutating 1 record + adding a duplicate-path override inside the same batch updates cleanly.
    records[10].size_bytes += 4096;
    records.push(InodeRecord {
        path: records[10].path.clone(),
        dev: 1,
        ino: records[10].ino,
        nlink: 2,
        size_bytes: records[10].size_bytes,
        partial_hash: Some("ph-new".to_string()),
        source_transfer_hash: None,
        modified_at: now,
    });
    assert_eq!(db.upsert_inodes_batch(&records).await.unwrap(), 251);
    let stats = db.inode_stats().await.unwrap();
    assert_eq!(stats.total_files, 250);
    assert_eq!(stats.shared_hardlink_files, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn with_conn_map_releases_mutex_before_post_op_and_scales_concurrently() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("monarr.db");
    let shm_path = dir.path().join("monarr.db-shm");
    let db = Database::open(&db_path).unwrap();

    // 1. Prove mutex is released BEFORE post_op executes.
    let (tx_locked, rx_locked) = tokio::sync::oneshot::channel();
    let db_slow = db.clone();
    let slow_handle = tokio::spawn(async move {
        db_slow
            .with_conn_map(
                |_conn| {
                    let _ = tx_locked.send(());
                    Ok(())
                },
                |()| {
                    std::thread::sleep(std::time::Duration::from_millis(80));
                    Ok(())
                },
            )
            .await
            .unwrap();
    });
    rx_locked.await.unwrap();
    let wait_start = std::time::Instant::now();
    db.with_conn(|_conn| Ok(())).await.unwrap();
    let acquire_ms = wait_start.elapsed().as_millis();
    assert!(
        acquire_ms < 25,
        "second caller waited {acquire_ms}ms for mutex while post_op slept 80ms"
    );
    slow_handle.await.unwrap();

    // 2. Seed realistic batch data and verify concurrent readers stay fast and consistent.
    let now = Utc::now();
    let count = 300usize;
    let items: Vec<CatalogItem> = (0..count)
        .map(|i| CatalogItem {
            id: format!("item-{i:04}"),
            kind: if i % 2 == 0 {
                MediaKind::Movie
            } else {
                MediaKind::Tv
            },
            title: format!("Title {i:04}"),
            year: Some(2024),
            external_id: Some(format!("tmdb:{}", 1000 + i)),
            monitored: true,
            quality_profile: "default".into(),
            root_path: PathBuf::from(format!("/media/item-{i:04}")),
            status: "available".into(),
            metadata_json: serde_json::json!({
                "tmdb_id": 1000 + i,
                "poster_url": format!("https://img.example/{i}.jpg"),
                "fanart_url": format!("https://fan.example/{i}.jpg"),
                "overview": "A lengthy overview payload to exercise off-lock JSON decode."
            }),
            created_at: now,
            updated_at: now,
        })
        .collect();
    db.upsert_catalog_items_batch(&items).await.unwrap();

    let media_files: Vec<MediaFileEntry> = (0..count)
        .map(|i| MediaFileEntry {
            id: format!("mf-{i:04}"),
            catalog_item_id: format!("item-{i:04}"),
            path: PathBuf::from(format!("/media/item-{i:04}/file.mkv")),
            size_bytes: 1_000_000 + i as u64,
            dev: 1,
            ino: 10_000 + i as u64,
            quality_label: "WEBDL-1080p".into(),
            score: 500,
            source_info_hash: Some(format!("hash{i:04}")),
            imported_at: now,
        })
        .collect();
    db.insert_media_files_batch(&media_files).await.unwrap();
    db.mark_media_file_superseded("mf-0000").await.unwrap();

    let inodes: Vec<InodeRecord> = (0..count)
        .map(|i| InodeRecord {
            path: PathBuf::from(format!("/dl/item-{i:04}/file.mkv")),
            dev: 1,
            ino: 20_000 + i as u64,
            nlink: if i % 5 == 0 { 2 } else { 1 },
            size_bytes: 1_000_000,
            partial_hash: None,
            source_transfer_hash: None,
            modified_at: now,
        })
        .collect();
    db.upsert_inodes_batch(&inodes).await.unwrap();

    let mut tasks = Vec::new();
    let concurrent_start = std::time::Instant::now();
    for worker in 0..12usize {
        let db_w = db.clone();
        tasks.push(tokio::spawn(async move {
            match worker % 6 {
                0 => {
                    let list = db_w.list_catalog_items(None).await.unwrap();
                    assert_eq!(list.len(), count);
                }
                1 => {
                    let cov = db_w.metadata_coverage_stats().await.unwrap();
                    assert_eq!(cov.total_items, count);
                    assert_eq!(cov.missing_poster, 0);
                }
                2 => {
                    let files = db_w.list_media_files(None).await.unwrap();
                    assert_eq!(files.len(), count - 1);
                }
                3 => {
                    let raw = db_w.load_protected_inode_raw().await.unwrap();
                    assert_eq!(raw.media_files.len(), count - 1);
                    assert_eq!(raw.inode_count, count as u64);
                    assert_eq!(raw.shared_inodes.len(), count / 5);
                }
                4 => {
                    assert!(!db_w
                        .is_release_blocklisted(Some("nonexistenthash"), "Nonexistent Release")
                        .await
                        .unwrap());
                }
                _ => {
                    let nodes = db_w
                        .list_catalog_nodes_for_kind(MediaKind::Tv)
                        .await
                        .unwrap();
                    assert!(nodes.is_empty());
                }
            }
        }));
    }
    for t in tasks {
        t.await.unwrap();
    }
    let elapsed_ms = concurrent_start.elapsed().as_millis();
    assert!(
        elapsed_ms < 2000,
        "12 concurrent DB reads unexpectedly slow: {elapsed_ms}ms"
    );
    assert!(!shm_path.exists());
}

#[tokio::test]
async fn chunked_queries_preserve_exact_results_across_cursor_boundaries_without_shm() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("monarr.db");
    let shm_path = dir.path().join("monarr.db-shm");
    let db = Database::open(&db_path).unwrap();
    let now_s = Utc::now().to_rfc3339();
    let shared_added_s = "2026-01-15T12:00:00Z".to_string();

    db.with_conn(move |conn| {
        let tx = conn.transaction().unwrap();
        {
            // 260 catalog items (> 100 chunk size) with duplicate titles to verify (title, id) cursors.
            let mut cat = tx
                .prepare(
                    "INSERT INTO catalog_items
                        (id, kind, title, year, external_id, monitored, quality_profile, root_path, status, metadata_json, created_at, updated_at)
                     VALUES (?1, ?2, ?3, 2024, ?4, 1, 'default', '/data/media/item', 'available', ?5, ?6, ?6)",
                )
                .unwrap();
            for i in 0..260usize {
                let kind = if i < 130 { "tv" } else { "movie" };
                let title = if i % 10 == 0 {
                    "Duplicate Title".to_string()
                } else {
                    format!("Title {i:04}")
                };
                let meta = if i % 2 == 0 {
                    r#"{"tmdb_id":123,"poster_url":"p.jpg","fanart_url":"f.jpg","overview":"ok"}"#
                } else {
                    "{}"
                };
                cat.execute(params![
                    format!("item-{i:04}"),
                    kind,
                    title,
                    format!("tmdb:{}", 1000 + i),
                    meta,
                    now_s
                ])
                .unwrap();
            }
        }
        {
            // 2250 media_files (2150 active, 100 superseded; duplicate imported_at across chunks) + details.
            let mut mf = tx
                .prepare(
                    "INSERT INTO media_files
                        (id, catalog_item_id, path, size_bytes, dev, ino, quality_label, score, source_info_hash, imported_at, superseded)
                     VALUES (?1, ?2, ?3, 1000000, 1, ?4, 'Bluray-1080p', 100, ?5, ?6, ?7)",
                )
                .unwrap();
            let mut mfd = tx
                .prepare(
                    "INSERT INTO media_file_details
                        (media_file_id, node_ids_json, quality_json, custom_formats_json, languages_json, mediainfo_json, mediainfo_probed_at, updated_at)
                     VALUES (?1, '[]', '{}', '[]', '[]', '{}', ?2, ?2)",
                )
                .unwrap();
            for i in 0..2250usize {
                let item_idx = i % 260;
                let sup = if i >= 2150 { 1 } else { 0 };
                let imp = if i < 2100 { &shared_added_s } else { &now_s };
                let id = format!("mf-{i:05}");
                mf.execute(params![
                    id,
                    format!("item-{item_idx:04}"),
                    format!("/data/media/library/item-{item_idx:04}/file-{i:05}.mkv"),
                    (100_000 + i) as i64,
                    format!("hash{:05}", i % 450),
                    imp,
                    sup
                ])
                .unwrap();
                mfd.execute(params![id, now_s]).unwrap();
            }
        }
        {
            // 5400 inodes (100 pairs with nlink=2, 100 duplicate (dev, ino) pairs with nlink=1, 5000 unique => 5200 unique groups).
            let mut ino = tx
                .prepare(
                    "INSERT INTO inode_index (path, dev, ino, nlink, size_bytes, partial_hash, source_transfer_hash, modified_at)
                     VALUES (?1, 1, ?2, ?3, ?4, NULL, NULL, ?5)",
                )
                .unwrap();
            for i in 0..5400usize {
                let (inode_num, nlink) = if i < 200 {
                    (1000 + (i / 2) as i64, 2i64)
                } else if i < 400 {
                    (2000 + ((i - 200) / 2) as i64, 1i64)
                } else {
                    (10_000 + i as i64, 1i64)
                };
                ino.execute(params![
                    format!("/data/downloads/item-{i:05}.mkv"),
                    inode_num,
                    nlink,
                    1_000i64,
                    now_s
                ])
                .unwrap();
            }
        }
        {
            // 450 transfers with duplicate added_at across 400-row chunk boundary.
            let mut tr = tx
                .prepare(
                    "INSERT INTO transfers
                        (info_hash, name, backend, state, is_private, tracker_domain, save_path, total_bytes, downloaded_bytes, uploaded_bytes, ratio, seed_time_secs, added_at, updated_at)
                     VALUES (?1, ?2, 'qbittorrent', 'Seeding', 1, 'tracker.org', '/data/downloads', 1000, 1000, 2000, 2.0, 86400, ?3, ?4)",
                )
                .unwrap();
            for i in 0..450usize {
                tr.execute(params![
                    format!("hash{i:036}"),
                    format!("Release {i:04}"),
                    shared_added_s,
                    now_s
                ])
                .unwrap();
            }
        }
        {
            // 240 catalog_nodes across 12 monitored TV items (> ITEM_CHUNK).
            let mut cn = tx
                .prepare(
                    "INSERT INTO catalog_nodes
                        (id, catalog_item_id, parent_node_id, node_kind, index_number, secondary_index, title, monitored, air_or_release_at, status, cutoff_met, domain_meta_json, created_at, updated_at)
                     VALUES (?1, ?2, NULL, 'episode', ?3, ?4, ?5, 1, ?6, ?7, 0, ?8, ?6, ?6)",
                )
                .unwrap();
            for i in 0..240usize {
                let show = i % 12;
                let season = (i / 120) + 1;
                let ep = (i / 12) + 1;
                let status = if i % 4 == 0 { "wanted" } else { "available" };
                cn.execute(params![
                    format!("node-{i:04}"),
                    format!("item-{show:04}"),
                    season as i64,
                    ep as i64,
                    format!("Ep {i}"),
                    now_s,
                    status,
                    format!(r#"{{"episode_file_id":"mf-{:05}"}}"#, i)
                ])
                .unwrap();
            }
        }
        {
            // 1150 plex_items across 2 sections with duplicate titles spanning 1000-row chunk boundary.
            let mut px = tx
                .prepare(
                    "INSERT INTO plex_items
                        (rating_key, section_key, item_type, parent_rating_key, title, year, catalog_item_id, match_confidence, file_path, guid_json, thumb_path, art_path, view_count, updated_at)
                     VALUES (?1, ?2, 'movie', NULL, ?3, 2024, NULL, 'exact', ?4, '[]', NULL, NULL, 0, ?5)",
                )
                .unwrap();
            for i in 0..1150usize {
                let sec = if i % 2 == 0 { "1" } else { "2" };
                let title = if i % 15 == 0 {
                    "Dup Plex".to_string()
                } else {
                    format!("Plex {i:04}")
                };
                px.execute(params![
                    format!("rk-{i:04}"),
                    sec,
                    title,
                    format!("/plex/{i:04}.mkv"),
                    now_s
                ])
                .unwrap();
            }
        }
        {
            // 240 external_ids and 50 watch_events.
            let mut ext = tx
                .prepare(
                    "INSERT INTO external_ids (id, catalog_item_id, scheme, value) VALUES (?1, ?2, 'tmdb', ?3)",
                )
                .unwrap();
            for i in 0..240usize {
                ext.execute(params![
                    format!("ext-{i:04}"),
                    format!("item-{:04}", i),
                    format!("{}", 5000 + i)
                ])
                .unwrap();
            }
            let mut we = tx
                .prepare(
                    "INSERT INTO watch_events (id, catalog_item_id, media_file_id, profile_name, position_secs, duration_secs, completed, watched_at)
                     VALUES (?1, ?2, ?3, 'default', 100.0, 200.0, 1, ?4)",
                )
                .unwrap();
            for i in 0..50usize {
                we.execute(params![
                    format!("we-{i:03}"),
                    format!("item-{:04}", i),
                    format!("mf-{i:05}"),
                    now_s
                ])
                .unwrap();
            }
        }
        tx.commit().unwrap();
        Ok(())
    })
    .await
    .unwrap();

    let (
        all_cat,
        tv_cat,
        mv_cat,
        active_mf,
        all_mf,
        transfers,
        stats,
        raw_ctx,
        tv_nodes,
        miss_tv,
        cutoff_tv,
        cutoff_mv,
        mfd_map,
        cov,
        all_plex,
        sec1_plex,
        ext_ids,
        watch_map,
    ) = tokio::join!(
        db.list_catalog_items(None),
        db.list_catalog_items(Some(MediaKind::Tv)),
        db.list_catalog_items(Some(MediaKind::Movie)),
        db.list_media_files(None),
        db.list_media_files_including_superseded(None),
        db.list_persisted_transfers(),
        db.inode_stats(),
        db.load_protected_inode_raw(),
        db.list_catalog_nodes_for_kind(MediaKind::Tv),
        db.list_wanted_missing_tv_nodes(),
        db.list_wanted_cutoff_tv_nodes(),
        db.list_wanted_cutoff_movies(),
        db.list_all_media_file_details(),
        db.metadata_coverage_stats(),
        db.list_plex_items(None),
        db.list_plex_items(Some("1")),
        db.list_all_external_ids(),
        db.list_latest_watch_events_map(),
    );

    let all_cat = all_cat.unwrap();
    let tv_cat = tv_cat.unwrap();
    let mv_cat = mv_cat.unwrap();
    assert_eq!(all_cat.len(), 260);
    assert_eq!(tv_cat.len(), 130);
    assert_eq!(mv_cat.len(), 130);
    assert_eq!(
        all_cat
            .iter()
            .map(|c| c.id.as_str())
            .collect::<std::collections::HashSet<_>>()
            .len(),
        260
    );

    let active_mf = active_mf.unwrap();
    let all_mf = all_mf.unwrap();
    assert_eq!(active_mf.len(), 2150);
    assert_eq!(all_mf.len(), 2250);
    assert_eq!(
        all_mf
            .iter()
            .map(|m| m.id.as_str())
            .collect::<std::collections::HashSet<_>>()
            .len(),
        2250
    );

    let transfers = transfers.unwrap();
    assert_eq!(transfers.len(), 450);
    assert_eq!(
        transfers
            .iter()
            .map(|t| t.info_hash.as_str())
            .collect::<std::collections::HashSet<_>>()
            .len(),
        450
    );

    let stats = stats.unwrap();
    assert_eq!(stats.total_files, 5400);
    assert_eq!(stats.unique_inodes, 5200);
    assert_eq!(stats.shared_hardlink_files, 200);
    assert_eq!(stats.total_bytes, 5_400_000);
    assert_eq!(stats.unique_bytes, 5_200_000);
    assert_eq!(stats.saved_bytes, 200_000);

    let raw_ctx = raw_ctx.unwrap();
    assert_eq!(raw_ctx.media_files.len(), 2150);
    assert_eq!(raw_ctx.inode_count, 5400);
    assert_eq!(raw_ctx.shared_inodes.len(), 200);

    assert_eq!(tv_nodes.unwrap().len(), 240);
    assert_eq!(miss_tv.unwrap().len(), 60);
    assert_eq!(cutoff_tv.unwrap().len(), 180);
    assert_eq!(cutoff_mv.unwrap().len(), 130);

    let total_details: usize = mfd_map.unwrap().values().map(|v| v.len()).sum();
    assert_eq!(total_details, 2250);

    let cov = cov.unwrap();
    assert_eq!(cov.total_items, 260);
    assert_eq!(cov.missing_poster, 130);

    assert_eq!(all_plex.unwrap().len(), 1150);
    assert_eq!(sec1_plex.unwrap().len(), 575);
    assert_eq!(ext_ids.unwrap().len(), 240);
    assert_eq!(watch_map.unwrap().len(), 50);

    // Verify keyset plans avoid temporary B-tree sorts on primary index-backed scans.
    db.with_conn(|conn| {
        for (label, sql) in [
            ("cat_items kind", "EXPLAIN QUERY PLAN SELECT id FROM catalog_items WHERE kind = 'tv' AND (title, id) > ('A', '1') ORDER BY title ASC, id ASC LIMIT 100"),
            ("mf active", "EXPLAIN QUERY PLAN SELECT id FROM media_files WHERE superseded = 0 AND (imported_at, id) < ('2026-01-01', '1') ORDER BY imported_at DESC, id DESC LIMIT 2000"),
            ("transfers", "EXPLAIN QUERY PLAN SELECT info_hash FROM transfers WHERE (added_at, info_hash) < ('2026-01-01', '1') ORDER BY added_at DESC, info_hash DESC LIMIT 400"),
            ("inode_stats", "EXPLAIN QUERY PLAN SELECT dev, ino, COUNT(*), COALESCE(SUM(CASE WHEN nlink > 1 THEN 1 ELSE 0 END), 0), COALESCE(SUM(size_bytes), 0), COALESCE(MAX(size_bytes), 0) FROM inode_index WHERE (dev, ino) > (1, 1000) GROUP BY dev, ino ORDER BY dev ASC, ino ASC LIMIT 2500"),
            ("plex sec", "EXPLAIN QUERY PLAN SELECT rating_key FROM plex_items WHERE section_key = '1' AND (title, rating_key) > ('A', '1') ORDER BY title ASC, rating_key ASC LIMIT 1000"),
        ] {
            let mut stmt = conn.prepare(sql).unwrap();
            let plan: String = stmt
                .query_map([], |r| r.get::<_, String>(3))
                .unwrap()
                .filter_map(|r| r.ok())
                .collect::<Vec<_>>()
                .join(" | ");
            assert!(
                !plan.contains("TEMP B-TREE"),
                "{label} unexpectedly used temp B-tree sort: {plan}"
            );
        }
        Ok(())
    })
    .await
    .unwrap();

    assert!(
        !shm_path.exists(),
        "monarr.db-shm must never materialize under PRAGMA locking_mode = EXCLUSIVE"
    );
}

#[tokio::test]
async fn upsert_inodes_batch_chunks_and_skips_unchanged_rows() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("monarr.db");
    let shm_path = dir.path().join("monarr.db-shm");
    let db = Database::open(&db_path).unwrap();
    let fixed_mod = DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
        .unwrap()
        .with_timezone(&Utc);

    let mut records: Vec<InodeRecord> = (0..450usize)
        .map(|i| InodeRecord {
            path: PathBuf::from(format!("/data/downloads/file-{i:04}.mkv")),
            dev: 1,
            ino: 10_000 + i as u64,
            nlink: 1,
            size_bytes: 500_000 + i as u64,
            partial_hash: (i == 0).then(|| "ph-1".to_string()),
            source_transfer_hash: (i == 0).then(|| "th-1".to_string()),
            modified_at: fixed_mod,
        })
        .collect();

    let inserted = db.upsert_inodes_batch(&records).await.unwrap();
    assert_eq!(inserted, 450);

    let changes_before: i64 = db
        .with_conn(|conn| {
            conn.query_row("SELECT total_changes()", [], |r| r.get(0))
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();

    // Re-upserting identical rows (with None hashes) must skip SQLite row writes while preserving hashes.
    records[0].partial_hash = None;
    records[0].source_transfer_hash = None;
    let re_processed = db.upsert_inodes_batch(&records).await.unwrap();
    assert_eq!(re_processed, 450);

    let (changes_after_noop, preserved_ph, preserved_th): (i64, Option<String>, Option<String>) =
        db.with_conn(|conn| {
            let tc: i64 = conn
                .query_row("SELECT total_changes()", [], |r| r.get(0))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let (ph, th): (Option<String>, Option<String>) = conn
                .query_row(
                    "SELECT partial_hash, source_transfer_hash FROM inode_index WHERE path = '/data/downloads/file-0000.mkv'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok((tc, ph, th))
        })
        .await
        .unwrap();
    assert_eq!(
        changes_after_noop, changes_before,
        "unchanged inode re-scan must not issue redundant SQLite row updates"
    );
    assert_eq!(preserved_ph.as_deref(), Some("ph-1"));
    assert_eq!(preserved_th.as_deref(), Some("th-1"));

    // Modifying 1 row must update only that row and return total batch size.
    records[0].size_bytes = 999_999;
    records[0].partial_hash = Some("ph-2".to_string());
    let updated = db.upsert_inodes_batch(&records).await.unwrap();
    assert_eq!(updated, 450);

    let (changes_after_one, new_size, new_ph): (i64, i64, Option<String>) = db
        .with_conn(|conn| {
            let tc: i64 = conn
                .query_row("SELECT total_changes()", [], |r| r.get(0))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let (sz, ph): (i64, Option<String>) = conn
                .query_row(
                    "SELECT size_bytes, partial_hash FROM inode_index WHERE path = '/data/downloads/file-0000.mkv'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok((tc, sz, ph))
        })
        .await
        .unwrap();
    assert_eq!(changes_after_one, changes_before + 1);
    assert_eq!(new_size, 999_999);
    assert_eq!(new_ph.as_deref(), Some("ph-2"));
    assert!(!shm_path.exists());
}

#[tokio::test]
async fn caller_attribution_and_chunked_readers_match_across_boundaries() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("monarr.db");
    let shm_path = dir.path().join("monarr.db-shm");
    let db = Database::open(&db_path).unwrap();

    // 1. Fresh handle starts with `last_caller == None` and populates callsite locations on
    //    `with_conn`, `with_conn_map`, and `with_managed_conn` outside helper internals.
    assert!(db
        .with_managed_conn(|m| Ok(m.last_caller))
        .await
        .unwrap()
        .is_none());

    let expected_with_conn_line = line!() + 1;
    db.with_conn(|_conn| Ok(())).await.unwrap();
    let conn_caller = db
        .with_managed_conn(|m| Ok(m.last_caller))
        .await
        .unwrap()
        .expect("with_conn must record last_caller");
    assert_eq!(conn_caller.file(), file!());
    assert_eq!(conn_caller.line(), expected_with_conn_line);

    let expected_with_conn_map_line = line!() + 1;
    let mapped = db.with_conn_map(|_| Ok(21), |v| Ok(v * 2)).await.unwrap();
    assert_eq!(mapped, 42);

    let expected_with_managed_line = line!() + 1;
    let prev_in_managed = db.with_managed_conn(|m| Ok(m.last_caller)).await.unwrap();
    assert_eq!(
        prev_in_managed.map(|l| (l.file(), l.line())),
        Some((file!(), expected_with_conn_map_line))
    );
    let managed_caller = db
        .with_managed_conn(|m| Ok(m.last_caller))
        .await
        .unwrap()
        .expect("with_managed_conn must record last_caller");
    assert_eq!(managed_caller.file(), file!());
    assert_eq!(managed_caller.line(), expected_with_managed_line);

    // Exercise contention attribution path (wait_ms >= 25) and verify waiter caller overwrites.
    let (tx_locked, rx_locked) = tokio::sync::oneshot::channel();
    let db_holder = db.clone();
    let holder = tokio::spawn(async move {
        db_holder
            .with_conn(move |_conn| {
                let _ = tx_locked.send(());
                std::thread::sleep(std::time::Duration::from_millis(35));
                Ok(())
            })
            .await
            .unwrap();
    });
    rx_locked.await.unwrap();
    let expected_waiter_line = line!() + 1;
    db.with_conn(|_conn| Ok(())).await.unwrap();
    holder.await.unwrap();
    let waiter_caller = db
        .with_managed_conn(|m| Ok(m.last_caller))
        .await
        .unwrap()
        .expect("contended waiter must record last_caller");
    assert_eq!(waiter_caller.file(), file!());
    assert_eq!(waiter_caller.line(), expected_waiter_line);

    // 2. Seed multi-chunk boundaries:
    //    - 10 TV catalog items (> ITEM_CHUNK = 4 -> 3 chunks) + 4 Movie items, with nodes
    //    - 1050 active media files (> MEDIA_FILE_CHUNK = 1000 -> 2 chunks) + 20 superseded
    //    - 1050 media_file_details (> DETAIL_CHUNK = 400 -> 3 chunks)
    let now = Utc::now();
    let shared_imported = DateTime::parse_from_rfc3339("2026-02-01T12:00:00Z")
        .unwrap()
        .with_timezone(&Utc);

    let mut items = Vec::with_capacity(14);
    let mut nodes = Vec::with_capacity(38);
    for i in 0..10usize {
        let item_id = format!("tv-{i:02}");
        items.push(CatalogItem {
            id: item_id.clone(),
            kind: MediaKind::Tv,
            title: format!("Series {i:02}"),
            year: Some(2025),
            external_id: Some(format!("tvdb:{}", 2000 + i)),
            monitored: true,
            quality_profile: "default".into(),
            root_path: PathBuf::from(format!("/media/tv/series-{i:02}")),
            status: "continuing".into(),
            metadata_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        });
        for ep in 1..=3i32 {
            nodes.push(CatalogNode {
                id: format!("tv-{i:02}-s01e{ep:02}"),
                catalog_item_id: item_id.clone(),
                parent_node_id: None,
                node_kind: CatalogNodeKind::Episode,
                index_number: Some(1),
                secondary_index: Some(ep),
                title: format!("Episode {ep}"),
                monitored: true,
                air_or_release_at: Some(now),
                status: NodeStatus::Available,
                cutoff_met: true,
                domain_meta: serde_json::json!({ "ep": ep }),
                created_at: now,
                updated_at: now,
            });
        }
    }
    for i in 0..4usize {
        let item_id = format!("mv-{i:02}");
        items.push(CatalogItem {
            id: item_id.clone(),
            kind: MediaKind::Movie,
            title: format!("Movie {i:02}"),
            year: Some(2025),
            external_id: Some(format!("tmdb:{}", 3000 + i)),
            monitored: true,
            quality_profile: "default".into(),
            root_path: PathBuf::from(format!("/media/movies/movie-{i:02}")),
            status: "available".into(),
            metadata_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        });
        nodes.push(CatalogNode {
            id: format!("mv-{i:02}-node-0"),
            catalog_item_id: item_id,
            parent_node_id: None,
            node_kind: CatalogNodeKind::Edition,
            index_number: Some(1),
            secondary_index: None,
            title: "Theatrical".into(),
            monitored: true,
            air_or_release_at: None,
            status: NodeStatus::Available,
            cutoff_met: true,
            domain_meta: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        });
    }
    db.upsert_catalog_items_batch(&items).await.unwrap();
    db.upsert_catalog_nodes_batch(&nodes).await.unwrap();

    let active_count = 1_050usize;
    let superseded_count = 20usize;
    let mut media_files = Vec::with_capacity(active_count + superseded_count);
    let mut detail_rows = Vec::with_capacity(active_count);
    for i in 0..(active_count + superseded_count) {
        let item_idx = i % items.len();
        let item_id = items[item_idx].id.clone();
        let mf_id = format!("mf-b4-{i:04}");
        let imported_at = if i < 1_020 { shared_imported } else { now };
        media_files.push(MediaFileEntry {
            id: mf_id.clone(),
            catalog_item_id: item_id,
            path: PathBuf::from(format!("/media/lib/{}/file-{i:04}.mkv", items[item_idx].id)),
            size_bytes: 2_000_000 + i as u64,
            dev: 1,
            ino: 50_000 + i as u64,
            quality_label: "Bluray-1080p".into(),
            score: 100 + (i % 17) as i32,
            source_info_hash: Some(format!("hash-b4-{i:04}")),
            imported_at,
        });
        if i < active_count {
            detail_rows.push(MediaFileDetailsRow {
                media_file_id: mf_id,
                node_ids: vec![format!("n-{i:04}")],
                quality_json: serde_json::json!({ "quality": "Bluray-1080p" }),
                custom_formats_json: serde_json::json!(["x265"]),
                release_group: Some(format!("GRP{}", i % 5)),
                scene_name: Some(format!("Scene.Release.{i:04}")),
                edition: None,
                languages_json: serde_json::json!(["English"]),
                original_file_path: Some(format!("/dl/orig-{i:04}.mkv")),
                updated_at: now,
            });
        }
    }
    db.insert_media_files_batch(&media_files).await.unwrap();
    for i in active_count..(active_count + superseded_count) {
        db.mark_media_file_superseded(&format!("mf-b4-{i:04}"))
            .await
            .unwrap();
    }
    db.upsert_media_file_details_batch(&detail_rows)
        .await
        .unwrap();

    // Compare chunked `list_media_files(None)` against per-item `list_media_files(Some(id))`.
    let mut chunked_active = db.list_media_files(None).await.unwrap();
    assert_eq!(chunked_active.len(), active_count);
    let all_inc_sup = db
        .list_media_files_including_superseded(None)
        .await
        .unwrap();
    assert_eq!(all_inc_sup.len(), active_count + superseded_count);

    let mut expected_active = Vec::new();
    for item in &items {
        expected_active.extend(db.list_media_files(Some(item.id.clone())).await.unwrap());
    }
    chunked_active.sort_by(|a, b| a.id.cmp(&b.id));
    expected_active.sort_by(|a, b| a.id.cmp(&b.id));
    let summarize_mf = |v: &[MediaFileEntry]| {
        v.iter()
            .map(|m| {
                (
                    m.id.clone(),
                    m.catalog_item_id.clone(),
                    m.path.clone(),
                    m.size_bytes,
                    m.quality_label.clone(),
                    m.score,
                    m.source_info_hash.clone(),
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        summarize_mf(&chunked_active),
        summarize_mf(&expected_active)
    );

    // Compare chunked `list_all_media_file_details()` against per-item queries.
    let chunked_details = db.list_all_media_file_details().await.unwrap();
    let total_details: usize = chunked_details.values().map(|v| v.len()).sum();
    assert_eq!(total_details, active_count);
    for item in &items {
        let mut got = chunked_details.get(&item.id).cloned().unwrap_or_default();
        let mut expected = db.list_media_file_details_for_item(&item.id).await.unwrap();
        got.sort_by(|a, b| a.media_file_id.cmp(&b.media_file_id));
        expected.sort_by(|a, b| a.media_file_id.cmp(&b.media_file_id));
        let summarize_det = |v: &[MediaFileDetailsRow]| {
            v.iter()
                .map(|d| {
                    (
                        d.media_file_id.clone(),
                        d.node_ids.clone(),
                        d.release_group.clone(),
                        d.scene_name.clone(),
                        d.original_file_path.clone(),
                    )
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(summarize_det(&got), summarize_det(&expected));
    }

    // Compare chunked `list_catalog_nodes_for_kind(MediaKind::Tv)` (> 4 TV items) against per-item.
    let chunked_tv_nodes = db.list_catalog_nodes_for_kind(MediaKind::Tv).await.unwrap();
    assert_eq!(chunked_tv_nodes.len(), 30);
    let mut expected_tv_nodes = Vec::new();
    for i in 0..10usize {
        expected_tv_nodes.extend(db.list_catalog_nodes(&format!("tv-{i:02}")).await.unwrap());
    }
    let summarize_nodes = |v: &[CatalogNode]| {
        v.iter()
            .map(|n| {
                (
                    n.id.clone(),
                    n.catalog_item_id.clone(),
                    n.index_number,
                    n.secondary_index,
                    n.title.clone(),
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        summarize_nodes(&chunked_tv_nodes),
        summarize_nodes(&expected_tv_nodes)
    );

    // Verify PRAGMA locking_mode = EXCLUSIVE, PRAGMA synchronous = FULL, and no `-shm`.
    let (locking_mode, synchronous): (String, i64) = db
        .with_conn(|conn| {
            let lm: String = conn
                .query_row("PRAGMA locking_mode;", [], |r| r.get(0))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let sync: i64 = conn
                .query_row("PRAGMA synchronous;", [], |r| r.get(0))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok((lm, sync))
        })
        .await
        .unwrap();
    assert!(locking_mode.eq_ignore_ascii_case("exclusive"));
    assert_eq!(synchronous, 2);
    assert!(!shm_path.exists());
}

#[tokio::test]
async fn fast_kind_and_aggregate_queries_match_full_rows() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(&dir.path().join("fast_compat.db")).unwrap();
    let now = Utc::now();

    let tv = CatalogItem {
        id: "tv-1".into(),
        kind: MediaKind::Tv,
        title: "Alpha Show".into(),
        year: Some(2024),
        external_id: None,
        monitored: true,
        quality_profile: "default".into(),
        root_path: PathBuf::from("/tv/Alpha Show"),
        status: "partial".into(),
        metadata_json: serde_json::json!({}),
        created_at: now,
        updated_at: now,
    };
    let mv = CatalogItem {
        id: "mv-1".into(),
        kind: MediaKind::Movie,
        title: "Beta Movie".into(),
        year: Some(2023),
        external_id: None,
        monitored: true,
        quality_profile: "default".into(),
        root_path: PathBuf::from("/movies/Beta Movie"),
        status: "available".into(),
        metadata_json: serde_json::json!({}),
        created_at: now,
        updated_at: now,
    };
    db.upsert_catalog_item(&tv).await.unwrap();
    db.upsert_catalog_item(&mv).await.unwrap();

    let nodes = vec![
        CatalogNode {
            id: "tv-1:s01".into(),
            catalog_item_id: "tv-1".into(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Season,
            index_number: Some(1),
            secondary_index: None,
            title: "Season 1".into(),
            monitored: true,
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        },
        CatalogNode {
            id: "tv-1:s01e01".into(),
            catalog_item_id: "tv-1".into(),
            parent_node_id: Some("tv-1:s01".into()),
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(1),
            title: "Ep 1".into(),
            monitored: true,
            air_or_release_at: Some(now - chrono::Duration::days(10)),
            status: NodeStatus::Available,
            cutoff_met: false,
            domain_meta: serde_json::json!({ "episode_file_id": "mf-tv-1" }),
            created_at: now,
            updated_at: now,
        },
        CatalogNode {
            id: "tv-1:s01e02".into(),
            catalog_item_id: "tv-1".into(),
            parent_node_id: Some("tv-1:s01".into()),
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(2),
            title: "Ep 2".into(),
            monitored: true,
            air_or_release_at: Some(now - chrono::Duration::days(3)),
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        },
        CatalogNode {
            id: "tv-1:s01e03".into(),
            catalog_item_id: "tv-1".into(),
            parent_node_id: Some("tv-1:s01".into()),
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(3),
            title: "Ep 3 Future".into(),
            monitored: true,
            air_or_release_at: Some(now + chrono::Duration::days(5)),
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        },
    ];
    db.upsert_catalog_nodes_batch(&nodes).await.unwrap();

    db.insert_media_file(&MediaFileEntry {
        id: "mf-tv-1".into(),
        catalog_item_id: "tv-1".into(),
        path: PathBuf::from("/tv/Alpha Show/S01E01.mkv"),
        size_bytes: 1_000,
        dev: 1,
        ino: 1,
        quality_label: "WEBDL-720p".into(),
        score: 100,
        source_info_hash: None,
        imported_at: now,
    })
    .await
    .unwrap();
    db.insert_media_file(&MediaFileEntry {
        id: "mf-mv-1".into(),
        catalog_item_id: "mv-1".into(),
        path: PathBuf::from("/movies/Beta Movie/Beta.mkv"),
        size_bytes: 2_000,
        dev: 1,
        ino: 2,
        quality_label: "Bluray-1080p".into(),
        score: 200,
        source_info_hash: None,
        imported_at: now,
    })
    .await
    .unwrap();

    assert_eq!(
        db.list_media_files_for_kind(MediaKind::Movie)
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        db.list_media_files_for_kind(MediaKind::Tv)
            .await
            .unwrap()
            .len(),
        1
    );

    let aggs = db.list_tv_series_season_aggregates(now).await.unwrap();
    let s1 = &aggs["tv-1"][0];
    assert_eq!(s1.season_number, 1);
    assert_eq!(s1.episode_count, 3);
    assert_eq!(s1.available_count, 1);
    assert_eq!(s1.monitored_count, 3);
    assert!(s1.next_airing.is_some());

    let (missing_tot, missing_rows) = db
        .list_sonarr_compat_wanted_page(false, now, 10, 0)
        .await
        .unwrap();
    assert_eq!(missing_tot, 1);
    assert_eq!(missing_rows[0].node_id, "tv-1:s01e02");

    let (cutoff_tot, cutoff_rows) = db
        .list_sonarr_compat_wanted_page(true, now, 10, 0)
        .await
        .unwrap();
    assert_eq!(cutoff_tot, 1);
    assert_eq!(cutoff_rows[0].node_id, "tv-1:s01e01");
    assert_eq!(
        cutoff_rows[0].current_quality.as_deref(),
        Some("WEBDL-720p")
    );

    let drift_dirs = db.list_active_media_sample_dirs().await.unwrap();
    assert_eq!(drift_dirs["tv-1"], "/tv/Alpha Show");
    assert_eq!(drift_dirs["mv-1"], "/movies/Beta Movie");
}

#[tokio::test]
async fn corrupt_db_fails_closed_on_open_and_opens_readonly_for_recovery() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("corrupt.db");
    let now = Utc::now();

    let (root_page, page_size): (i64, usize) = {
        let db = Database::open(&db_path).unwrap();
        db.upsert_catalog_item(&CatalogItem {
            id: "cat-survive".into(),
            kind: MediaKind::Movie,
            title: "Intact Movie".into(),
            year: Some(2024),
            external_id: Some("tmdb:999".into()),
            monitored: true,
            quality_profile: "HD".into(),
            root_path: PathBuf::from("/movies/Intact Movie"),
            status: "wanted".into(),
            metadata_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
        db.with_conn(|conn| {
            let rp: i64 = conn
                .query_row(
                    "SELECT rootpage FROM sqlite_master WHERE type = 'index' AND name = 'idx_mcp_audit_created'",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let ps: i64 = conn
                .query_row("PRAGMA page_size;", [], |r| r.get(0))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok((rp, usize::try_from(ps).unwrap_or(4096)))
        })
        .await
        .unwrap()
    };

    // Flip B-tree page header bytes on `idx_mcp_audit_created` so quick_check(1) detects corruption.
    let mut bytes = std::fs::read(&db_path).unwrap();
    let page_offset = usize::try_from(root_page - 1).unwrap() * page_size;
    assert!(page_offset + 16 <= bytes.len());
    bytes[page_offset] = 0xFF;
    bytes[page_offset + 1] = 0xFF;
    bytes[page_offset + 5] = 0xFF;
    std::fs::write(&db_path, &bytes).unwrap();

    let err = match Database::open(&db_path) {
        Ok(_) => panic!("corrupt DB must fail closed on Database::open"),
        Err(err) => err,
    };
    let msg = err.to_string();
    assert!(
        msg.contains("monarr db check --full --allow-corrupt-readonly")
            && msg.contains("monarr db recover"),
        "unexpected corruption error message: {msg}"
    );

    assert!(Database::open_with_options(
        &db_path,
        DatabaseOpenOptions {
            read_only: true,
            allow_corrupt_readonly: false,
        },
    )
    .is_err());

    let recovery_db = Database::open_readonly_for_recovery(&db_path).unwrap();
    let items = recovery_db.list_catalog_items(None).await.unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].id, "cat-survive");
}

#[test]
fn migration_failure_rolls_back_atomically_inside_immediate_tx() {
    let mut conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE schema_migrations (version INTEGER PRIMARY KEY, applied_at TEXT NOT NULL);
         CREATE TABLE test_atomic (id TEXT PRIMARY KEY);",
    )
    .unwrap();

    let err = apply_migration_tx(&mut conn, 999, "migration 0999", |tx| {
        tx.execute("ALTER TABLE test_atomic ADD COLUMN leaked_col TEXT", [])
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        tx.execute_batch("INVALID SQL STATEMENT;")
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    })
    .unwrap_err();
    assert!(!err.to_string().is_empty());

    let cols = existing_table_columns(&conn, "test_atomic").unwrap();
    assert!(!cols.contains("leaked_col"));
    assert!(!migration_applied(&conn, 999).unwrap());
}

#[tokio::test]
async fn migration_0032_recorded_and_idempotent_from_v31() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("v31.db");
    {
        let mut conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "PRAGMA locking_mode = EXCLUSIVE;
             PRAGMA journal_mode = WAL;
             PRAGMA synchronous = FULL;
             PRAGMA foreign_keys = ON;",
        )
        .unwrap();
        Database::run_migrations_up_to(&mut conn, 31).unwrap();
        assert!(migration_applied(&conn, 31).unwrap());
        assert!(!migration_applied(&conn, 32).unwrap());
    }

    let db = Database::open(&db_path).unwrap();
    let (has_32, has_tables, has_vod_idx) = db
        .with_conn(|conn| {
            let v32 = migration_applied(conn, 32)?;
            let tbl_cnt: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name IN (
                        'mcp_audit_log', 'release_timing_metrics', 'transfer_file_bindings'
                     )",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let vod_idx: Option<String> = conn
                .query_row(
                    "SELECT name FROM sqlite_master WHERE type = 'index' AND name = 'idx_livetv_vod_mappings_kind_ext'",
                    [],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok((v32, tbl_cnt == 3, vod_idx.is_some()))
        })
        .await
        .unwrap();
    assert!(has_32);
    assert!(has_tables);
    assert!(has_vod_idx);

    db.run_migrations().await.unwrap();
}

#[tokio::test]
async fn backup_into_is_atomic_0600_and_preserves_existing_backup_on_error() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("source.db");
    let backup_dir = dir.path().join("backups");
    let backup_path = backup_dir.join("snapshot.db");
    let db = Database::open(&db_path).unwrap();
    db.set_kv("backup.test", &serde_json::json!("ok"))
        .await
        .unwrap();

    db.backup_into(&backup_path).await.unwrap();
    assert!(backup_path.exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&backup_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }
    let entries: Vec<String> = std::fs::read_dir(&backup_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(entries, vec!["snapshot.db".to_string()]);

    // Existing destination must remain untouched if VACUUM INTO fails.
    let sentinel = b"EXISTING_BACKUP_SENTINEL";
    std::fs::write(&backup_path, sentinel).unwrap();
    let err = db
        .backup_into_with(&backup_path, |_conn, _tmp| {
            Err(MonarrError::Database("injected vacuum failure".into()))
        })
        .await
        .unwrap_err();
    assert!(err.to_string().contains("injected vacuum failure"));
    assert_eq!(std::fs::read(&backup_path).unwrap(), sentinel);
    let entries_after: Vec<String> = std::fs::read_dir(&backup_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(entries_after, vec!["snapshot.db".to_string()]);

    // Symlink destination must be rejected fail-closed.
    #[cfg(unix)]
    {
        let target = dir.path().join("victim.db");
        std::fs::write(&target, b"VICTIM").unwrap();
        let symlink_dest = backup_dir.join("link.db");
        std::os::unix::fs::symlink(&target, &symlink_dest).unwrap();
        assert!(db.backup_into(&symlink_dest).await.is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"VICTIM");
    }
}

#[test]
fn db_actor_never_starves_under_saturated_spawn_blocking_pool() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(4)
        .enable_all()
        .build()
        .unwrap();

    rt.block_on(async {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("actor.db");
        let db = Database::open(&db_path).unwrap();

        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let release_rx = Arc::new(std::sync::Mutex::new(release_rx));
        let (entered_tx, mut entered_rx) = tokio::sync::mpsc::channel::<()>(4);

        let mut blockers = Vec::new();
        for _ in 0..4 {
            let rx = Arc::clone(&release_rx);
            let etx = entered_tx.clone();
            blockers.push(tokio::task::spawn_blocking(move || {
                let _ = etx.try_send(());
                let _ = rx.lock().unwrap().recv();
            }));
        }
        for _ in 0..4 {
            entered_rx.recv().await.unwrap();
        }

        let qc = tokio::time::timeout(std::time::Duration::from_millis(150), db.quick_check())
            .await
            .expect("db.quick_check() must not starve under saturated spawn_blocking pool")
            .unwrap();
        assert_eq!(qc, vec!["ok".to_string()]);

        // Verify high-priority `with_conn` preempts queued `with_conn_background` tasks.
        let log = Arc::new(std::sync::Mutex::new(Vec::<&'static str>::new()));
        let (hold_tx, hold_rx) = tokio::sync::oneshot::channel::<()>();
        let (unblock_tx, unblock_rx) = std::sync::mpsc::channel::<()>();
        let holder_db = db.clone();
        let holder = tokio::spawn(async move {
            holder_db
                .with_conn(move |_| {
                    let _ = hold_tx.send(());
                    let _ = unblock_rx.recv();
                    Ok(())
                })
                .await
                .unwrap();
        });
        hold_rx.await.unwrap();

        let mut bg_handles = Vec::new();
        for _ in 0..4 {
            let bdb = db.clone();
            let l = Arc::clone(&log);
            bg_handles.push(tokio::spawn(async move {
                bdb.with_conn_background(move |_| {
                    l.lock().unwrap().push("bg");
                    Ok(())
                })
                .await
                .unwrap();
            }));
        }
        let hdb = db.clone();
        let hi_log = Arc::clone(&log);
        let hi_handle = tokio::spawn(async move {
            hdb.with_conn(move |_| {
                hi_log.lock().unwrap().push("high");
                Ok(())
            })
            .await
            .unwrap();
        });

        let high_tx = db.actor.high_tx.as_ref().unwrap();
        let normal_tx = db.actor.normal_tx.as_ref().unwrap();
        while high_tx.capacity() == DB_ACTOR_HIGH_CAPACITY
            || normal_tx.capacity() > DB_ACTOR_NORMAL_CAPACITY - 4
        {
            tokio::task::yield_now().await;
        }
        let _ = unblock_tx.send(());

        holder.await.unwrap();
        hi_handle.await.unwrap();
        for h in bg_handles {
            h.await.unwrap();
        }
        assert_eq!(log.lock().unwrap().first().copied(), Some("high"));

        drop(release_tx);
        for h in blockers {
            let _ = h.await;
        }
    });
}

#[tokio::test]
async fn legacy_native_bt_transfer_rows_load_as_qbittorrent() {
    let db = Database::open_in_memory().unwrap();
    db.with_conn(|conn| {
        conn.execute(
            "INSERT INTO transfers (info_hash, name, backend, state, is_private, save_path, total_bytes, added_at, updated_at)
             VALUES ('deadbeef00000000000000000000000000000001', 'Legacy.NativeBt.Row', 'native_bt', 'Seeding', 1, '/dl', 4096, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
            [],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    })
    .await
    .unwrap();

    let rows = db.list_persisted_transfers().await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].backend, TransferBackendKind::Qbittorrent);
    assert_eq!(rows[0].instance_id, "qbittorrent");
}

#[test]
fn existing_table_columns_rejects_unsafe_table_identifiers() {
    let conn = Connection::open_in_memory().unwrap();
    for bad in [
        "",
        "users; DROP TABLE users",
        "a-b",
        "foo.bar",
        "x y",
        "t\0",
    ] {
        assert!(
            existing_table_columns(&conn, bad).is_err(),
            "expected invalid table identifier rejection for '{bad}'"
        );
    }
    conn.execute("CREATE TABLE safe_table_1 (id INTEGER)", [])
        .unwrap();
    let cols = existing_table_columns(&conn, "safe_table_1").unwrap();
    assert!(cols.contains("id"));
}

#[tokio::test]
async fn database_open_waits_for_transient_exclusive_lock_via_early_busy_timeout() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("monarr.db");
    {
        let _init = Database::open(&db_path).unwrap();
    }

    let holder_path = db_path.clone();
    let (locked_tx, locked_rx) = std::sync::mpsc::channel();
    let holder = std::thread::spawn(move || {
        let conn = Connection::open(&holder_path).unwrap();
        conn.execute_batch("PRAGMA locking_mode = EXCLUSIVE; BEGIN EXCLUSIVE;")
            .unwrap();
        locked_tx.send(()).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(120));
        conn.execute_batch("COMMIT;").unwrap();
    });
    locked_rx.recv().unwrap();

    let db = Database::open(&db_path)
        .expect("busy_timeout before EXCLUSIVE+WAL must wait past transient lock");
    holder.join().unwrap();
    let (busy_ms, locking, sync_mode): (i64, String, i64) = db
        .with_conn(|c| {
            Ok((
                c.query_row("PRAGMA busy_timeout;", [], |r| r.get(0))
                    .map_err(|e| MonarrError::Database(e.to_string()))?,
                c.query_row("PRAGMA locking_mode;", [], |r| r.get(0))
                    .map_err(|e| MonarrError::Database(e.to_string()))?,
                c.query_row("PRAGMA synchronous;", [], |r| r.get(0))
                    .map_err(|e| MonarrError::Database(e.to_string()))?,
            ))
        })
        .await
        .unwrap();
    assert_eq!(busy_ms, 5000);
    assert_eq!(locking.to_ascii_lowercase(), "exclusive");
    assert_eq!(sync_mode, 2);
    assert!(!dir.path().join("monarr.db-shm").exists());
}
